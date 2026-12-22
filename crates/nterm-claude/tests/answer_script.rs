//! Runs the real script that waits for an answer, with nterm's side of it.
#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use nterm_claude::answer::{Ask, find};
use nterm_claude::install::{ANSWER_SCRIPT, HOOK_SCRIPT};
use nterm_claude::protocol::{Question, parse_json};
use serde_json::{Value, json};

/// The hooks of a Claude Code config directory of their own.
struct Hooks(PathBuf);

impl Hooks {
    /// `None` without `jq`: the feature is off then.
    fn new() -> Option<Self> {
        static N: AtomicUsize = AtomicUsize::new(0);
        Command::new("jq").arg("--version").output().ok().filter(|o| o.status.success())?;
        let dir = std::env::temp_dir().join(format!("nterm answer {}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("nterm-hook.sh"), HOOK_SCRIPT).unwrap();
        std::fs::write(dir.join("nterm-answer.sh"), ANSWER_SCRIPT).unwrap();
        Some(Self(dir))
    }

    fn run(&self, args: &[&str], envs: &[(&str, &str)], input: &Value) -> Child {
        let mut cmd = Command::new("sh");
        cmd.arg(self.0.join("nterm-hook.sh")).args(args);
        for var in ["WT_SESSION", "TMUX", "STY", "ZELLIJ", "SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", "CLAUDE_PID", "CLAUDE_CODE_SESSION_ATTENDED", "NTERM_CLAUDE", "NTERM_CLAUDE_JQ"] {
            cmd.env_remove(var);
        }
        cmd.envs([("TERM_PROGRAM", "nterm"), ("NTERM_ANSWERS", "1"), ("CLAUDE_CODE_ENTRYPOINT", "cli")]).envs(envs.iter().copied());
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        // One that has nothing to wait for may be gone before it reads this.
        let _ = child.stdin.take().unwrap().write_all(input.to_string().as_bytes());
        child
    }

    /// The hook that waits, once its question can be found.
    fn waiting(&self, input: &Value) -> (Child, Ask) {
        let child = self.run(&["--answer"], &[], input);
        (child, self.ask(input).expect("a question to answer"))
    }

    /// What nterm finds of the question in `input`, within a few seconds.
    fn ask(&self, input: &Value) -> Option<Ask> {
        let shown = shown(input);
        let find = || find(&self.0.join("ask"), "s1", &shown);
        let start = Instant::now();
        while find().is_none() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        find()
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.0.join("ask")).into_iter().flatten().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    /// Runs the hook that listens to `event`.
    fn event(&self, name: &str, fields: Value) {
        let mut event = json!({ "session_id": "s1", "hook_event_name": name });
        event.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        let out = done(self.run(&[], &[], &event));
        assert!(out.contains("terminalSequence"), "{name} still goes to nterm: {out}");
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The question as an event of the other hook shows it.
fn shown(input: &Value) -> Vec<Question> {
    let mut event = input.clone();
    event["hook_event_name"] = json!("PreToolUse");
    let nterm_claude::HookEvent::PreToolUse(call) = parse_json(&event.to_string()).unwrap().event else { unreachable!() };
    call.questions()
}

/// What a hook printed when it ended, which it must soon, and without complaint.
fn done(mut child: Child) -> String {
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(5) {
            child.kill().unwrap();
            panic!("the hook still waits");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn options(labels: &[&str]) -> Value {
    labels.iter().map(|l| json!({ "label": l, "description": format!("about {l}") })).collect()
}

/// As Claude Code sends it, for these questions.
fn request(questions: Value) -> Value {
    json!({
        "session_id": "s1", "transcript_path": "/x/projects/p/s1.jsonl", "cwd": "/x", "permission_mode": "default",
        "hook_event_name": "PermissionRequest", "tool_name": "AskUserQuestion", "tool_input": { "questions": questions, "metadata": { "source": "x" } },
    })
}

fn fruit() -> Value {
    json!({ "question": "Which \"fruit\"?", "header": "Fruit", "multiSelect": false, "options": options(&["Apple", "Banana"]) })
}

fn toppings() -> Value {
    json!({ "question": "Какво отгоре? 🍒", "header": "Toppings", "multiSelect": true, "options": options(&["Nuts", "Honey, raw", "Крем \\ $(x) `y`"]) })
}

#[test]
fn an_answer_goes_to_claude_in_its_own_words() {
    let Some(hooks) = Hooks::new() else { return };
    let input = request(json!([fruit(), toppings()]));
    let (child, ask) = hooks.waiting(&input);
    assert_eq!((ask.questions.len(), ask.questions[1].multi_select), (2, true));
    assert_eq!(ask.questions[0].options[1].description.as_deref(), Some("about Banana"));
    // For nobody else to read, or to answer.
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&hooks.0.join("ask")), mode(ask.id())), (0o700, 0o600));

    ask.send(&[vec![1], vec![2, 0]]).unwrap();
    let out: Value = serde_json::from_str(&done(child)).unwrap();
    let mut updated = input["tool_input"].clone();
    updated["answers"] = json!({ "Which \"fruit\"?": "Banana", "Какво отгоре? 🍒": "Nuts, Крем \\ $(x) `y`" });
    assert_eq!(out, json!({ "hookSpecificOutput": { "hookEventName": "PermissionRequest", "decision": { "behavior": "allow", "updatedInput": updated } } }));
    assert!(hooks.files().is_empty());
}

/// As the keyboard answers in Claude Code 2.1.354.
#[test]
fn a_label_never_reads_as_several() {
    let Some(hooks) = Hooks::new() else { return };
    let stores = json!(["Postgres", "Redis", "Postgres, Redis", "the \"new\" one", "back\\slash"]);
    let labels: Vec<&str> = stores.as_array().unwrap().iter().map(|l| l.as_str().unwrap()).collect();
    let question = |multi: bool| json!({ "question": format!("Several: {multi}?"), "header": "Stores", "multiSelect": multi, "options": options(&labels) });
    let input = request(json!([question(true), question(false)]));
    for (several, one, expected) in [
        (vec![0, 1], 0, ("Postgres, Redis", "Postgres")),
        (vec![2], 2, ("\"Postgres, Redis\"", "Postgres, Redis")),
        (vec![4, 3, 1], 3, (r#"Redis, "the \"new\" one", back\slash"#, "the \"new\" one")),
    ] {
        let (child, ask) = hooks.waiting(&input);
        ask.send(&[several, vec![one]]).unwrap();
        let out: Value = serde_json::from_str(&done(child)).unwrap();
        let answers = &out["hookSpecificOutput"]["decision"]["updatedInput"]["answers"];
        assert_eq!(*answers, json!({ "Several: true?": expected.0, "Several: false?": expected.1 }));
    }
}

#[test]
fn a_doubtful_answer_is_none() {
    if Hooks::new().is_none() {
        return;
    }
    let input = request(json!([fruit(), toppings()]));
    let answers = [
        r#"{"sum":"SUM","answers":[[1],[0]]"#, "", "null", "[]", r#""x""#,
        r#"{"answers":[[1],[0]]}"#, r#"{"sum":"1 2","answers":[[1],[0]]}"#,
        r#"{"sum":"SUM"}"#, r#"{"sum":"SUM","answers":{"0":[1],"1":[0]}}"#,
        r#"{"sum":"SUM","answers":[[1]]}"#, r#"{"sum":"SUM","answers":[[1],[]]}"#, r#"{"sum":"SUM","answers":[[1],[0],[0]]}"#,
        r#"{"sum":"SUM","answers":[[0,1],[0]]}"#, r#"{"sum":"SUM","answers":[[2],[0]]}"#, r#"{"sum":"SUM","answers":[[-1],[0]]}"#,
        r#"{"sum":"SUM","answers":[[0.5],[0]]}"#, r#"{"sum":"SUM","answers":[["1"],[0]]}"#, r#"{"sum":"SUM","answers":[1,0]}"#,
        r#"{"sum":"SUM","answers":[[1],[0,0]]}"#, r#"{"sum":"SUM","answers":[["Apple"],["Nuts"]]}"#,
        r#"{"sum":"SUM","answers":[[1],[0]]}{"sum":"SUM","answers":[[1],[0]]}"#,
    ];
    // The right one, to know that only the answers are wrong.
    let good = r#"{"sum":"SUM","answers":[[1],[0]]}"#;
    std::thread::scope(|scope| {
        for answer in answers.into_iter().chain([good]) {
            let input = &input;
            scope.spawn(move || {
                let hooks = Hooks::new().unwrap();
                let (child, ask) = hooks.waiting(input);
                let sum = Command::new("cksum").stdin(std::fs::File::open(ask.id()).unwrap()).output().unwrap().stdout;
                let tmp = ask.id().with_extension("by-hand");
                std::fs::write(&tmp, answer.replace("SUM", String::from_utf8(sum).unwrap().trim())).unwrap();
                std::fs::rename(&tmp, ask.id().with_extension("answer")).unwrap();
                assert_eq!(done(child).is_empty(), answer != good, "{answer}");
                assert!(hooks.files().is_empty(), "{answer}");
            });
        }
    });
}

#[test]
fn no_waiting_where_nobody_answers() {
    let Some(hooks) = Hooks::new() else { return };
    let input = request(json!([fruit()]));
    for env in [
        ("NTERM_ANSWERS", "0"), ("NTERM_ANSWERS", ""), ("TERM_PROGRAM", "vscode"), ("TERM_PROGRAM", ""), ("TERM_PROGRAM", "tmux"),
        ("TMUX", "/tmp/tmux-1000/default,1,0"), ("STY", "1.pts"), ("SSH_CONNECTION", "10.0.0.1 1 10.0.0.2 22"), ("SSH_TTY", "/dev/pts/1"),
        ("CLAUDE_CODE_ENTRYPOINT", "sdk-cli"), ("CLAUDE_CODE_ENTRYPOINT", ""), ("CLAUDE_CODE_SESSION_ATTENDED", "0"),
        ("NTERM_CLAUDE", "0"), ("NTERM_CLAUDE_JQ", "0"),
    ] {
        assert_eq!(done(hooks.run(&["--answer"], &[env], &input)), "", "{env:?}");
        assert!(!hooks.0.join("ask").exists(), "{env:?}");
    }
    // Nor for what can't be answered without a doubt.
    let agent = |mut v: Value| {
        v["agent_id"] = json!("a1");
        v
    };
    let mut bash = input.clone();
    bash["tool_name"] = json!("Bash");
    let mut same_labels = fruit();
    same_labels["options"][1]["label"] = json!("Apple");
    let mut no_label = fruit();
    no_label["options"][1] = json!({ "description": "x" });
    let mut session = input.clone();
    session["session_id"] = json!("../x");
    for input in [json!({}), agent(input.clone()), bash, session, request(json!([])), request(json!(null)), request(json!([fruit(), fruit()])), request(json!([same_labels])), request(json!([no_label])), request(json!([{ "question": " ", "options": options(&["A"]) }])), request(json!([{ "question": "A?" }]))] {
        assert_eq!(done(hooks.run(&["--answer"], &[], &input)), "", "{input}");
        assert!(!hooks.0.join("ask").exists(), "{input}");
    }
}

#[test]
fn it_stops_waiting_when_the_question_is_over() {
    let Some(hooks) = Hooks::new() else { return };
    let input = request(json!([fruit()]));
    let (mut child, ask) = hooks.waiting(&input);
    // These say nothing about it. A message can be sent under the dialog.
    hooks.event("UserPromptSubmit", json!({ "prompt": "my note" }));
    hooks.event("Notification", json!({ "message": "Claude needs your permission", "notification_type": "permission_prompt" }));
    hooks.event("PostToolUse", json!({ "tool_name": "Bash", "tool_use_id": "b", "tool_input": { "command": "echo '\"tool_name\":\"AskUserQuestion\"'" } }));
    // Another one of the same message was answered in the pane.
    let answered = |q: Value| json!({ "tool_name": "AskUserQuestion", "tool_use_id": "q", "tool_input": { "questions": [q], "answers": {} } });
    hooks.event("PostToolUse", answered(toppings()));
    let mut other = input.clone();
    other["session_id"] = json!("s10");
    let theirs = hooks.run(&["--answer"], &[], &other);
    hooks.event("PostToolUse", answered(toppings()));
    std::thread::sleep(Duration::from_millis(700));
    assert!(child.try_wait().unwrap().is_none() && ask.id().exists());

    hooks.event("PostToolUse", answered(fruit()));
    assert_eq!(done(child), "");
    for (name, fields) in [("PostToolUseFailure", answered(fruit())), ("Stop", json!({})), ("StopFailure", json!({})), ("Interrupt", json!({})), ("SessionEnd", json!({})), ("SessionStart", json!({ "source": "resume" }))] {
        let (child, ask) = hooks.waiting(&input);
        hooks.event(name, fields);
        assert!(!ask.id().exists(), "{name}");
        assert_eq!(done(child), "", "{name}");
    }
    // Another session's question stays.
    let left = hooks.files();
    assert!(left.len() == 1 && left[0].starts_with("s10."), "{left:?}");
    std::fs::remove_file(hooks.0.join("ask").join(&left[0])).unwrap();
    assert_eq!(done(theirs), "");
}

#[test]
fn what_a_crash_left_goes_with_the_next_start() {
    let Some(hooks) = Hooks::new() else { return };
    let ask = hooks.0.join("ask");
    std::fs::create_dir_all(&ask).unwrap();
    for name in ["s1.aa.ask", "s1.aa.answer", "s2.old.ask", "s2.new.ask"] {
        std::fs::write(ask.join(name), "{}").unwrap();
    }
    let old = std::fs::File::options().write(true).open(ask.join("s2.old.ask")).unwrap();
    old.set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 3600)).unwrap();
    hooks.event("SessionStart", json!({ "source": "resume" }));
    assert_eq!(hooks.files(), ["s2.new.ask"]);
}

#[test]
fn it_leaves_with_claude_and_before_its_timeout() {
    let Some(hooks) = Hooks::new() else { return };
    let input = request(json!([fruit()]));
    // Killed: what stands for Claude Code here is the shell that starts the hook.
    let file = hooks.0.join("input.json");
    std::fs::write(&file, input.to_string()).unwrap();
    let mut claude = Command::new("sh")
        .args(["-c", r#"sh "$0/nterm-hook.sh" --answer <"$0/input.json"; :"#])
        .arg(&hooks.0)
        .env_remove("CLAUDE_PID")
        .envs([("TERM_PROGRAM", "nterm"), ("NTERM_ANSWERS", "1"), ("CLAUDE_CODE_ENTRYPOINT", "cli")])
        .envs(["TMUX", "STY", "ZELLIJ", "SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"].map(|v| (v, "")))
        .env_remove("CLAUDE_CODE_SESSION_ATTENDED")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert!(hooks.ask(&input).is_some());
    claude.kill().unwrap();
    claude.wait().unwrap();
    let start = Instant::now();
    while !hooks.files().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(5), "it waits for nobody: {:?}", hooks.files());
        std::thread::sleep(Duration::from_millis(50));
    }
    // Told to stop.
    let (child, _) = hooks.waiting(&input);
    Command::new("kill").arg(child.id().to_string()).status().unwrap();
    assert_eq!(done(child), "");
    assert!(hooks.files().is_empty());
    // Out of time.
    assert_eq!(done(hooks.run(&["--answer"], &[("NTERM_ANSWER_SECS", "0")], &input)), "");
    assert!(hooks.files().is_empty());
}
