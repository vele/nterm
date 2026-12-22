//! Answers a question of Claude's (`AskUserQuestion`) from nterm.
//!
//! While such a dialog is open, `scripts/nterm-answer.sh` waits next to the hooks
//! with what is asked in `ask/<session>.<random>.ask`. nterm shows that and writes
//! the options you picked to `<same name>.answer`; the script checks them against
//! what Claude Code told it and prints them as its hook's decision. So an answer
//! reaches the one call it's meant for, or nothing. No key is ever sent.
//!
//! Everything here reads or writes files, over `\\wsl.localhost` when Claude Code
//! runs in WSL and nterm on Windows: keep it off the UI thread.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use serde_json::json;

use crate::install::wsl_unc_path;
use crate::protocol::Question;
use crate::state::ClaudeSession;

/// The folder of these files, next to the hook script.
pub const FOLDER: &str = "ask";

/// The first hooks that wait for an answer.
const SINCE_VERSION: u32 = 3;

/// How long the script waits, and how much earlier it's too late to start answering.
const WAITS_SECS: u64 = 3400;
const TOO_LATE_SECS: u64 = 10;

/// No question is that long.
const MAX_BYTES: u64 = 1024 * 1024;

/// How the hook script cuts what it forwards: see [`Ask::is_shown_as`].
const QUESTION_CUT: usize = 200;
const LABEL_CUT: usize = 60;

/// A question dialog that can be answered from here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    /// Its `.ask` file.
    path: PathBuf,
    /// The checksum of that file, which goes back with the answer: it says what was
    /// read and shown.
    sum: String,
    /// When it was asked, if [`find`] found it.
    pub asked: Option<SystemTime>,
    pub questions: Vec<AskQuestion>,
}

/// One question in full.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AskQuestion {
    pub question: String,
    /// A label of a word or two.
    pub header: Option<String>,
    #[serde(rename = "multiSelect")]
    pub multi_select: bool,
    pub options: Vec<AskOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AskOption {
    pub label: String,
    pub description: Option<String>,
}

#[derive(Deserialize)]
struct AskFile {
    session_id: String,
    questions: Vec<AskQuestion>,
}

impl Ask {
    /// The question in the contents of the file at `path`, if it's one of `session`.
    pub fn parse(path: PathBuf, bytes: &[u8], session: &str) -> Option<Self> {
        let file: AskFile = serde_json::from_slice(bytes).ok()?;
        let ok = file.session_id == session && !file.questions.is_empty() && file.questions.iter().all(|q| !q.options.is_empty());
        ok.then(|| Self { path, sum: cksum(bytes), asked: None, questions: file.questions })
    }

    /// What tells this dialog from every other, also one that asks the same.
    pub fn id(&self) -> &Path {
        &self.path
    }

    /// Whether the script has stopped waiting by `now`, or is about to: nothing tells
    /// nterm when it does. The dialog stays open in the pane.
    pub fn is_over(&self, now: SystemTime) -> bool {
        let waited = self.asked.and_then(|asked| now.duration_since(asked).ok());
        waited.is_some_and(|t| t >= Duration::from_secs(WAITS_SECS - TOO_LATE_SECS))
    }

    /// Whether these are the `shown` questions, which came with an event: cut, and
    /// without options or later questions where they didn't fit.
    pub fn is_shown_as(&self, shown: &[Question]) -> bool {
        let same = |full: &AskQuestion, q: &Question| {
            q.question.as_ref().is_some_and(|t| *t == cut(&full.question, QUESTION_CUT))
                && q.options.iter().zip(&full.options).all(|(s, f)| s.label == cut(&f.label, LABEL_CUT))
        };
        !shown.is_empty() && shown.len() <= self.questions.len() && self.questions.iter().zip(shown).all(|(full, q)| same(full, q))
    }

    /// Whether `chosen` answers it: an option for every question, and only one where
    /// only one can be chosen.
    pub fn answered_by(&self, chosen: &[Vec<usize>]) -> bool {
        let answers = |(q, c): (&AskQuestion, &Vec<usize>)| {
            !c.is_empty() && (c.len() == 1 || q.multi_select) && c.iter().enumerate().all(|(i, o)| *o < q.options.len() && !c[..i].contains(o))
        };
        chosen.len() == self.questions.len() && self.questions.iter().zip(chosen).all(answers)
    }

    /// Hands the chosen options of each question to the script that waits. An error
    /// means that nothing was handed over: the question is over, say.
    pub fn send(&self, chosen: &[Vec<usize>]) -> io::Result<()> {
        if !self.answered_by(chosen) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not an answer to every question"));
        }
        if cksum(&fs::read(&self.path)?) != self.sum {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "another question"));
        }
        let tmp = self.path.with_extension("new");
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let written = options.open(&tmp).and_then(|mut f| f.write_all(format!("{}\n", json!({ "sum": self.sum, "answers": chosen })).as_bytes()));
        written.and_then(|()| fs::rename(&tmp, self.path.with_extension("answer"))).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }

    /// Takes an answer back that nobody took. The script won't find it any more, so
    /// what you do in the pane from now on is what counts.
    pub fn withdraw(&self) {
        let _ = fs::remove_file(self.path.with_extension("answer"));
    }
}

/// Where the question of `session` would be, if its hooks wait for answers and nterm
/// can reach their files; `windows` when nterm runs there. Claude Code on Windows
/// itself has no such hook yet.
pub fn folder(session: &ClaudeSession, windows: bool) -> Option<PathBuf> {
    if session.hook_version? < SINCE_VERSION {
        return None;
    }
    // <config>/projects/<project>/<session>.jsonl; the hooks are in <config>/nterm.
    let transcript = session.transcript_path.as_deref()?;
    let mut parts = transcript.rsplitn(4, '/');
    let (file, _, projects, config) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if !file.ends_with(".jsonl") || projects != "projects" || !config.starts_with('/') {
        return None;
    }
    // Any program in the pane could have sent this: no way out of the distro.
    if config.contains('\\') || config.split('/').any(|p| p == "..") {
        return None;
    }
    let folder = format!("{config}/nterm/{FOLDER}");
    if !windows {
        return Some(folder.into());
    }
    let distro = session.wsl_distro.as_deref()?;
    let plain = distro.chars().all(|c| c.is_alphanumeric() || "_.- ".contains(c)) && distro.chars().any(char::is_alphanumeric);
    plain.then(|| wsl_unc_path(distro, &folder))
}

/// The dialog in `folder` that asks what is `shown` for `session`. `None` while there
/// is none, once it's answered, and also when several are open: then it isn't sure
/// which one is on screen.
pub fn find(folder: &Path, session: &str, shown: &[Question]) -> Option<Ask> {
    let names: Vec<String> = fs::read_dir(folder).ok()?.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
    let mut asks = names.iter().filter(|n| n.strip_suffix(".ask").and_then(|n| n.rsplit_once('.')).is_some_and(|(s, _)| s == session));
    let (name, None) = (asks.next()?, asks.next()) else { return None };
    let path = folder.join(name);
    let meta = fs::metadata(&path).ok()?;
    if meta.len() > MAX_BYTES || path.with_extension("answer").exists() {
        return None;
    }
    let ask = Ask::parse(path.clone(), &fs::read(&path).ok()?, session).filter(|a| a.is_shown_as(shown))?;
    Some(Ask { asked: meta.modified().ok(), ..ask })
}

fn cut(text: &str, n: usize) -> String {
    match text.char_indices().nth(n) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// What POSIX `cksum` prints for these bytes on its standard input.
fn cksum(bytes: &[u8]) -> String {
    let step = |crc: u32, byte: u8| {
        (0..8).fold(crc ^ (u32::from(byte) << 24), |crc, _| if crc >> 31 == 1 { (crc << 1) ^ 0x04c1_1db7 } else { crc << 1 })
    };
    let mut crc = bytes.iter().fold(0, |crc, b| step(crc, *b));
    let mut len = bytes.len();
    while len > 0 {
        crc = step(crc, len as u8);
        len >>= 8;
    }
    format!("{} {}", !crc, bytes.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::parse_json;
    use std::time::SystemTime;

    const FILE: &str = r#"{"session_id":"s1","questions":[
        {"question":"Which fruit?","header":"Fruit","multiSelect":false,"options":[{"label":"Apple","description":"Red"},{"label":"Pear","description":null}]},
        {"question":"Which toppings?","header":null,"multiSelect":true,"options":[{"label":"Nuts","description":"x"},{"label":"Cream","description":"y"}]}]}"#;

    fn ask() -> Ask {
        Ask::parse("x.ask".into(), FILE.as_bytes(), "s1").unwrap()
    }

    fn shown(questions: serde_json::Value) -> Vec<Question> {
        questions.as_array().unwrap().iter().map(|q| Question::deserialize(q).unwrap()).collect()
    }

    #[test]
    fn the_checksum_is_that_of_cksum() {
        // From `printf ... | cksum`.
        for (text, sum) in [("", "4294967295 0"), ("a\n", "2418082923 2"), ("123456789", "930766865 9")] {
            assert_eq!(cksum(text.as_bytes()), sum);
        }
        #[cfg(unix)]
        {
            let text = "Кой плод? 🍐\n".repeat(50_000);
            let file = std::env::temp_dir().join(format!("nterm-cksum-{}", std::process::id()));
            fs::write(&file, &text).unwrap();
            let out = std::process::Command::new("cksum").stdin(fs::File::open(&file).unwrap()).output().unwrap();
            let _ = fs::remove_file(&file);
            assert_eq!(cksum(text.as_bytes()), String::from_utf8(out.stdout).unwrap().trim());
        }
    }

    #[test]
    fn only_a_whole_answer_counts() {
        let answered = |chosen: &[&[usize]]| ask().answered_by(&chosen.iter().map(|c| c.to_vec()).collect::<Vec<_>>());
        assert!(answered(&[&[1], &[0]]) && answered(&[&[0], &[1, 0]]));
        for bad in [&[&[1][..]][..], &[&[], &[0]], &[&[0], &[]], &[&[0, 1], &[0]], &[&[2], &[0]], &[&[0], &[1, 1]], &[&[0], &[0], &[0]], &[]] {
            assert!(!answered(bad), "{bad:?}");
        }
    }

    #[test]
    fn it_can_be_answered_as_long_as_the_script_waits() {
        assert!(crate::install::ANSWER_SCRIPT.contains(&format!("${{NTERM_ANSWER_SECS:-{WAITS_SECS}}}")));
        let asked = SystemTime::now();
        let over = |secs| Ask { asked: Some(asked), ..ask() }.is_over(asked + Duration::from_secs(secs));
        assert!(!over(0) && !over(3300) && over(3400) && over(9999));
        // A clock that is behind, or none.
        assert!(!Ask { asked: Some(asked + Duration::from_secs(60)), ..ask() }.is_over(asked) && !ask().is_over(asked));
    }

    #[test]
    fn it_must_ask_what_is_shown() {
        let fruit = json!({"question": "Which fruit?", "options": [{"label": "Apple"}, {"label": "Pear"}]});
        assert!(ask().is_shown_as(&shown(json!([fruit, {"question": "Which toppings?"}]))));
        assert!(ask().is_shown_as(&shown(json!([fruit]))), "the others didn't fit");
        for other in [json!([]), json!([{"question": "Which toppings?"}]), json!([{"question": "Which fruit?", "options": [{"label": "Fig"}]}]), json!([fruit, fruit]), json!([{}])] {
            assert!(!ask().is_shown_as(&shown(other.clone())), "{other}");
        }
        // As the hook cuts long ones.
        let (q, l) = ("ж".repeat(201), "🍐".repeat(61));
        let long = json!({"session_id": "s1", "questions": [{"question": q, "header": null, "multiSelect": false, "options": [{"label": l, "description": null}]}]});
        let long = Ask::parse("x.ask".into(), long.to_string().as_bytes(), "s1").unwrap();
        let cut = json!([{"question": format!("{}…", "ж".repeat(200)), "options": [{"label": format!("{}…", "🍐".repeat(60))}]}]);
        assert!(long.is_shown_as(&shown(cut)));
        assert!(!long.is_shown_as(&shown(json!([{"question": "ж".repeat(200)}]))));
    }

    #[test]
    fn files_of_other_sessions_and_broken_ones_are_none() {
        assert!(Ask::parse("x".into(), FILE.as_bytes(), "s2").is_none());
        assert!(Ask::parse("x".into(), &FILE.as_bytes()[..200], "s1").is_none());
        assert!(Ask::parse("x".into(), br#"{"session_id":"s1","questions":[]}"#, "s1").is_none());
    }

    #[test]
    fn found_only_when_it_is_sure() {
        let dir = std::env::temp_dir().join(format!("nterm-ask-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let q = shown(json!([{"question": "Which fruit?"}]));
        assert!(find(&dir, "s1", &q).is_none(), "no folder yet");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("s1.aa.tmp"), FILE).unwrap();
        fs::write(dir.join("s1.x.aa.ask"), FILE).unwrap(); // session "s1.x"
        assert!(find(&dir, "s1", &q).is_none());
        fs::write(dir.join("s1.aa.ask"), FILE).unwrap();
        let ask = find(&dir, "s1", &q).unwrap();
        assert_eq!(ask.id(), dir.join("s1.aa.ask"));
        // It's as old as its file.
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        assert!(!ask.is_over(SystemTime::now()));
        fs::File::options().write(true).open(ask.id()).unwrap().set_modified(hour_ago).unwrap();
        assert!(find(&dir, "s1", &q).unwrap().is_over(SystemTime::now()));
        assert!(find(&dir, "s1", &shown(json!([{"question": "Which size?"}]))).is_none());
        // Two at once.
        fs::write(dir.join("s1.bb.ask"), FILE).unwrap();
        assert!(find(&dir, "s1", &q).is_none());
        fs::remove_file(dir.join("s1.bb.ask")).unwrap();

        assert!(ask.send(&[vec![0]]).is_err() && !dir.join("s1.aa.answer").exists());
        ask.send(&[vec![1], vec![0, 1]]).unwrap();
        let sent: serde_json::Value = serde_json::from_str(&fs::read_to_string(dir.join("s1.aa.answer")).unwrap()).unwrap();
        assert_eq!(sent, json!({"sum": cksum(FILE.as_bytes()), "answers": [[1], [0, 1]]}));
        assert!(find(&dir, "s1", &q).is_none(), "answered already");
        ask.withdraw();
        assert!(!dir.join("s1.aa.answer").exists());
        // Over, or something else by now.
        fs::write(dir.join("s1.aa.ask"), FILE.replace("Pear", "Fig")).unwrap();
        assert!(ask.send(&[vec![1], vec![0]]).is_err());
        fs::remove_file(dir.join("s1.aa.ask")).unwrap();
        assert!(ask.send(&[vec![1], vec![0]]).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2, "nothing left behind");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn where_the_files_are() {
        let at = |version: u32, path: &str, distro: Option<&str>, windows| {
            let event = json!({"hook_event_name": "Stop", "hook_version": version, "transcript_path": path, "wsl_distro": distro});
            folder(&ClaudeSession::from_message(&parse_json(&event.to_string()).unwrap(), SystemTime::now()), windows)
        };
        let path = "/home/u/.claude/projects/-src-api/s1.jsonl";
        assert_eq!(at(3, path, None, false), Some("/home/u/.claude/nterm/ask".into()));
        assert_eq!(at(3, path, Some("Ubuntu-24.04"), true), Some(r"\\wsl.localhost\Ubuntu-24.04\home\u\.claude\nterm\ask".into()));
        assert_eq!(at(2, path, None, false), None, "older hooks don't wait");
        // Another machine or a container, and Windows itself.
        assert_eq!(at(3, path, None, true), None);
        assert_eq!(at(3, r"C:\Users\u\.claude\projects\x\s1.jsonl", None, true), None);
        for odd in ["/s1.jsonl", "/home/u/other/x/s1.jsonl", "/a/../b/projects/x/s1.jsonl", r"/a\..\b/projects/x/s1.jsonl", "projects/x/s1.jsonl", "/a/projects/x/s1"] {
            assert_eq!(at(3, odd, Some("Ubuntu"), true), None, "{odd}");
        }
        for odd in ["..", r"a\b", "", "a/b"] {
            assert_eq!(at(3, path, Some(odd), true), None, "{odd}");
        }
    }
}
