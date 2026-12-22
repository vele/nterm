//! Answering Claude's questions from the side panel: which question a pane has open,
//! the options picked so far, and whether the answer arrived. The files that carry it
//! are [`nterm_claude::answer`]'s; nothing is ever typed into the pane.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use nterm_claude::ClaudeSession;
use nterm_claude::answer::{Ask, folder};
use nterm_claude::protocol::Question;
use nterm_config::Profile;

/// The variable that tells the hook in a pane whether to wait for an answer.
const ENV: &str = "NTERM_ANSWERS";

/// How long Claude has to take an answer.
pub const TAKEN_WITHIN: Duration = Duration::from_secs(3);

/// How long to wait before each look for a question's file: the hook that writes it
/// starts along with the one that announces the question.
const LOOKS: [u64; 7] = [50, 100, 200, 350, 500, 800, 1000];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Choosing,
    /// It's on its way. It goes out once, whatever becomes of it.
    Sent,
    /// Claude didn't take it: the pane is the place to answer.
    NotTaken,
}

/// The question that a pane's session has open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answering {
    /// [`ClaudeSession::open_question`], as of the last look for its file, and now.
    looked: Option<u64>,
    open: u64,
    /// That look isn't done yet.
    looking: bool,
    /// `None` until it's found, and when it can only be answered in the pane.
    ask: Option<Arc<Ask>>,
    /// The options picked of each question.
    chosen: Vec<Vec<usize>>,
    progress: Progress,
}

impl Answering {
    fn new(open: u64) -> Self {
        Self { looked: None, open, looking: false, ask: None, chosen: Vec::new(), progress: Progress::Choosing }
    }

    pub fn ask(&self) -> Option<&Ask> {
        self.ask.as_deref()
    }

    pub fn progress(&self) -> Progress {
        self.progress
    }

    pub fn is_chosen(&self, question: usize, option: usize) -> bool {
        self.chosen.get(question).is_some_and(|c| c.contains(&option))
    }

    /// Whether Send would send something.
    pub fn ready(&self) -> bool {
        self.progress == Progress::Choosing && self.ask().is_some_and(|a| a.answered_by(&self.chosen))
    }

    fn set_ask(&mut self, ask: Option<Ask>) {
        self.chosen = vec![Vec::new(); ask.as_ref().map_or(0, |a| a.questions.len())];
        self.progress = Progress::Choosing;
        self.ask = ask.map(Arc::new);
    }

    /// Whether to look for the question's file: something was heard about it since the
    /// last time. Returns what to tell [`Answering::found`].
    pub fn look(&mut self) -> Option<u64> {
        if self.looking || self.looked == Some(self.open) {
            return None;
        }
        self.looking = true;
        self.looked = Some(self.open);
        self.looked
    }

    /// The outcome of the look that started at `open`. What you picked, and that it was
    /// sent, stays only for the very same dialog.
    pub fn found(&mut self, open: u64, ask: Option<Ask>) {
        self.looking = false;
        if open != self.open || ask.as_ref().map(Ask::id) == self.ask().map(Ask::id) {
            return;
        }
        // The file goes when the answer is taken, a moment before Claude says so.
        if ask.is_none() && self.progress != Progress::Choosing {
            return;
        }
        self.set_ask(ask);
    }

    fn is_at(&self, ask: &Path) -> bool {
        self.ask().is_some_and(|a| a.id() == ask)
    }

    /// A click on an option of the dialog `ask`: it picks that one, or for a question
    /// that takes several adds or removes it.
    pub fn choose(&mut self, ask: &Path, question: usize, option: usize) {
        if !self.is_at(ask) || self.progress != Progress::Choosing {
            return;
        }
        let Some(q) = self.ask.as_ref().and_then(|a| a.questions.get(question)).filter(|q| option < q.options.len()) else { return };
        let chosen = &mut self.chosen[question];
        if !q.multi_select {
            *chosen = vec![option];
        } else if let Some(i) = chosen.iter().position(|o| *o == option) {
            chosen.remove(i);
        } else {
            chosen.push(option);
            chosen.sort_unstable();
        }
    }

    /// A click on Send: what to send, the first time.
    pub fn send(&mut self, ask: &Path) -> Option<(Arc<Ask>, Vec<Vec<usize>>)> {
        if !self.is_at(ask) || !self.ready() {
            return None;
        }
        self.progress = Progress::Sent;
        Some((self.ask.clone()?, self.chosen.clone()))
    }

    /// The question is still open well after its answer was sent, or sending failed.
    pub fn not_taken(&mut self, ask: &Path) {
        if self.is_at(ask) {
            self.progress = Progress::NotTaken;
        }
    }
}

/// `profile` for a new pane, where Claude's hook waits for answers if the setting is
/// `on`. Said either way: nterm may itself have been started in one of its panes.
pub fn profile_for(profile: &Profile, on: bool) -> Profile {
    let mut profile = profile.clone();
    profile.env.insert(ENV.into(), if on { "1" } else { "0" }.into());
    profile
}

/// Brings `answering` in line with what `session` asks `now`; `on` is the setting.
pub fn follow(answering: &mut Option<Answering>, session: Option<&ClaudeSession>, on: bool, now: SystemTime) {
    let Some((session, open)) = session.filter(|_| on).and_then(|s| Some((s, s.open_question()?))) else {
        *answering = None;
        return;
    };
    let a = answering.get_or_insert_with(|| Answering::new(open));
    a.open = open;
    // The next one is on screen, and the look for it isn't done. Or nobody waits for the
    // answer any more; one that was sent says itself what became of it.
    let too_late = |ask: &Ask| a.progress == Progress::Choosing && ask.is_over(now);
    if a.ask().is_some_and(|ask| !ask.is_shown_as(&session.questions) || too_late(ask)) {
        a.set_ask(None);
    }
}

/// Looks for the file of the question that `session` has open, on a thread of its own,
/// and passes on what it finds.
pub fn look(session: &ClaudeSession, done: impl FnOnce(Option<Ask>) + Send + 'static) {
    let (Some(dir), Some(id)) = (folder(session, cfg!(windows)), session.session_id.clone()) else { return done(None) };
    let shown: Vec<Question> = session.questions.clone();
    std::thread::spawn(move || {
        let found = LOOKS.iter().find_map(|ms| {
            std::thread::sleep(Duration::from_millis(*ms));
            nterm_claude::answer::find(&dir, &id, &shown)
        });
        done(found);
    });
}

/// Sends an answer, on a thread of its own, and calls `not_taken` if that fails, or
/// after the time that Claude has to take it: what it took by then is over anyway.
pub fn send(ask: Arc<Ask>, chosen: Vec<Vec<usize>>, not_taken: impl FnOnce(&Path) + Send + 'static) {
    std::thread::spawn(move || {
        match ask.send(&chosen) {
            Ok(()) => {
                std::thread::sleep(TAKEN_WITHIN);
                ask.withdraw();
            }
            Err(e) => log::warn!("answer not sent: {e}"),
        }
        not_taken(ask.id());
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use nterm_claude::protocol::parse_json;

    fn apply(s: &mut ClaudeSession, event: &str) {
        s.apply(&parse_json(event).unwrap(), SystemTime::now());
    }

    fn asks(name: &str, question: &str) -> String {
        // A permission request doesn't say which call it's about.
        let id = if name == "PermissionRequest" { String::new() } else { format!(r#""tool_use_id":"{question}","#) };
        format!(r#"{{"hook_event_name":"{name}","session_id":"s","hook_version":3,{id}"tool_name":"AskUserQuestion","tool_input":{{"questions":[{{"question":"{question}"}}]}}}}"#)
    }

    /// The dialog in the file `name`: one question for one option, one for any number.
    fn ask(name: &str, question: &str) -> Ask {
        let options = r#""options":[{"label":"A","description":null},{"label":"B","description":null},{"label":"C","description":null}]"#;
        let file = format!(
            r#"{{"session_id":"s","questions":[{{"question":"{question}","header":null,"multiSelect":false,{options}}},{{"question":"And?","header":null,"multiSelect":true,{options}}}]}}"#
        );
        Ask::parse(name.into(), file.as_bytes(), "s").unwrap()
    }

    /// A session that asks "Which?", with its dialog found in the file "1".
    fn open() -> (ClaudeSession, Option<Answering>) {
        let mut s = ClaudeSession::new(SystemTime::now());
        apply(&mut s, &asks("PreToolUse", "Which?"));
        let mut a = None;
        follow(&mut a, Some(&s), true, SystemTime::now());
        let open = a.as_mut().unwrap().look().unwrap();
        a.as_mut().unwrap().found(open, Some(ask("1", "Which?")));
        (s, a)
    }

    fn pick(a: &mut Answering, id: &str) {
        a.choose(Path::new(id), 0, 1);
        a.choose(Path::new(id), 1, 2);
    }

    #[test]
    fn panes_tell_the_hook_whether_anyone_answers() {
        assert!(nterm_claude::install::ANSWER_SCRIPT.contains(r#"[ "${NTERM_ANSWERS:-}" = 1 ]"#));
        let shell = Profile { env: [("A".to_string(), "b".to_string())].into(), ..Default::default() };
        let env = |on| profile_for(&shell, on).env;
        assert_eq!(env(true), [("A", "b"), ("NTERM_ANSWERS", "1")].map(|(k, v)| (k.to_string(), v.to_string())).into());
        assert_eq!(profile_for(&profile_for(&shell, true), false).env["NTERM_ANSWERS"], "0");
    }

    #[test]
    fn it_goes_out_once_and_only_when_complete() {
        let mut a = open().1.unwrap();
        let at = Path::new("1");
        assert!((0..3).all(|o| !a.is_chosen(0, o) && !a.is_chosen(1, o)), "nothing is picked for you");
        assert!(!a.ready() && a.send(at).is_none());
        // One of these, any number of those.
        a.choose(at, 0, 0);
        a.choose(at, 0, 2);
        a.choose(at, 0, 2);
        assert!(!a.is_chosen(0, 0) && a.is_chosen(0, 2) && a.send(at).is_none());
        for o in [2, 1, 0, 1] {
            a.choose(at, 1, o);
        }
        a.choose(at, 1, 3);
        a.choose(at, 2, 0);
        assert!(a.ready() && a.send(Path::new("2")).is_none(), "that's another dialog");
        let (sent, chosen) = a.send(at).unwrap();
        assert_eq!((sent.id(), chosen), (at, vec![vec![2], vec![0, 2]]));
        // Never twice, whatever is clicked and becomes of it.
        for over in [false, true] {
            if over {
                a.not_taken(Path::new("2"));
                assert_eq!(a.progress(), Progress::Sent);
                a.not_taken(at);
                assert_eq!(a.progress(), Progress::NotTaken);
            }
            a.choose(at, 0, 1);
            assert!(!a.is_chosen(0, 1) && !a.ready() && a.send(at).is_none());
        }
    }

    #[test]
    fn what_you_picked_is_for_that_dialog_only() {
        let (mut s, mut answering) = open();
        let a = answering.as_mut().unwrap();
        pick(a, "2");
        assert!(!a.ready(), "a click meant for another");
        pick(a, "1");
        assert!(a.ready());
        // More is heard of the same one.
        apply(&mut s, &asks("PermissionRequest", "Which?"));
        follow(&mut answering, Some(&s), true, SystemTime::now());
        let a = answering.as_mut().unwrap();
        let first = a.look().unwrap();
        assert_eq!(a.look(), None, "one look at a time");
        a.found(first, Some(ask("1", "Which?")));
        assert!(a.ready());
        // The same question again, in a dialog of its own.
        apply(&mut s, &asks("PermissionRequest", "Which?"));
        follow(&mut answering, Some(&s), true, SystemTime::now());
        let a = answering.as_mut().unwrap();
        a.found(first, Some(ask("1", "Which?")));
        assert!(a.look().is_some_and(|open| open > first), "that was from before");
        a.found(first + 1, Some(ask("2", "Which?")));
        assert!(!a.ready() && !a.is_chosen(0, 1) && a.ask().unwrap().id() == Path::new("2"));
        // Another question: not a moment under the old options.
        pick(a, "2");
        apply(&mut s, &asks("PreToolUse", "What now?"));
        follow(&mut answering, Some(&s), true, SystemTime::now());
        let a = answering.as_ref().unwrap();
        assert!(a.ask().is_none() && !a.ready());
        // Several at once, or none that can be found: only in the pane.
        let (_, mut answering) = open();
        let a = answering.as_mut().unwrap();
        a.found(a.open, None);
        assert!(a.ask().is_none());
    }

    #[test]
    fn over_when_the_hook_stops_waiting() {
        let later = |secs| SystemTime::now() + Duration::from_secs(secs);
        let asked = |sent: bool| {
            let (s, mut a) = open();
            let mut dialog = ask("1", "Which?");
            dialog.asked = Some(SystemTime::now());
            a.as_mut().unwrap().set_ask(Some(dialog));
            pick(a.as_mut().unwrap(), "1");
            assert_eq!(sent, sent && a.as_mut().unwrap().send(Path::new("1")).is_some());
            (s, a)
        };
        let (s, mut a) = asked(false);
        follow(&mut a, Some(&s), true, later(3000));
        assert!(a.as_ref().unwrap().ready());
        follow(&mut a, Some(&s), true, later(3400));
        let a = a.as_mut().unwrap();
        assert!(a.ask().is_none() && !a.ready() && a.send(Path::new("1")).is_none());
        assert_eq!(a.look(), None, "there's nothing to find");
        // One that was sent just before still says that it wasn't taken.
        let (s, mut a) = asked(true);
        follow(&mut a, Some(&s), true, later(3400));
        a.as_mut().unwrap().not_taken(Path::new("1"));
        assert_eq!(a.unwrap().progress(), Progress::NotTaken);
    }

    #[test]
    fn over_when_answered_or_turned_off() {
        let (mut s, mut a) = open();
        follow(&mut a, Some(&s), false, SystemTime::now());
        assert_eq!(a, None);
        let (_, mut a) = open();
        follow(&mut a, None, true, SystemTime::now());
        assert_eq!(a, None);
        // The file goes first, then Claude says it.
        let (_, mut answering) = open();
        let a = answering.as_mut().unwrap();
        pick(a, "1");
        a.send(Path::new("1")).unwrap();
        a.found(a.open, None);
        assert_eq!(a.progress(), Progress::Sent);
        apply(&mut s, &asks("PostToolUse", "Which?"));
        follow(&mut answering, Some(&s), true, SystemTime::now());
        assert_eq!(answering, None);
    }
}
