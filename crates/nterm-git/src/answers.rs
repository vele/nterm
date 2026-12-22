//! GitHub's answers by path, kept to ask again with their ETag: GitHub doesn't count a
//! 304 against the rate limit, so re-polling an unchanged list is free.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// How long an answer is kept that isn't asked for again. Paths with a commit or a run in
/// them are asked for a while and then never again, and one answer can be 150 KB. What is
/// polled comes round within half an hour, and a rate limit is over in an hour.
const UNUSED: Duration = Duration::from_secs(2 * 60 * 60);

/// How many answers all clients hold, and their bytes, for the log.
static COUNT: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);

/// How many of GitHub's answers are kept right now, and how many bytes they are.
pub fn cached_answers() -> (usize, usize) {
    (COUNT.load(Ordering::Relaxed), BYTES.load(Ordering::Relaxed))
}

struct Answer {
    etag: String,
    body: Box<str>,
    /// When it was last asked for, whether or not it had changed.
    used: Instant,
}

/// The last 200 body of each path one client asked for.
#[derive(Default)]
pub(crate) struct Answers {
    by_path: HashMap<String, Answer>,
    /// This client's share of [`COUNT`] and [`BYTES`].
    counted: (usize, usize),
}

impl Answers {
    /// The ETag to ask for `path` with, if there's an answer. Forgets what wasn't asked
    /// for in a long time.
    pub(crate) fn ask(&mut self, path: &str, now: Instant) -> Option<&str> {
        if let Some(answer) = self.by_path.get_mut(path) {
            answer.used = now;
        }
        self.by_path.retain(|_, a| now.saturating_duration_since(a.used) < UNUSED);
        self.count();
        self.by_path.get(path).map(|a| a.etag.as_str())
    }

    pub(crate) fn body(&self, path: &str) -> Option<&str> {
        self.by_path.get(path).map(|a| &*a.body)
    }

    pub(crate) fn keep(&mut self, path: &str, etag: &str, body: String, now: Instant) {
        self.by_path.insert(path.to_owned(), Answer { etag: etag.to_owned(), body: body.into_boxed_str(), used: now });
        self.count();
    }

    pub(crate) fn remove(&mut self, path: &str) {
        self.by_path.remove(path);
        self.count();
    }

    pub(crate) fn clear(&mut self) {
        self.by_path.clear();
        self.count();
    }

    /// How many there are, and their bytes.
    fn size(&self) -> (usize, usize) {
        (self.by_path.len(), self.by_path.iter().map(|(path, a)| path.len() + a.etag.len() + a.body.len()).sum())
    }

    /// Bring the totals up to date.
    fn count(&mut self) {
        let (before, now) = (self.counted, self.size());
        self.counted = now;
        for (total, before, now) in [(&COUNT, before.0, now.0), (&BYTES, before.1, now.1)] {
            total.fetch_add(now, Ordering::Relaxed);
            total.fetch_sub(before, Ordering::Relaxed);
        }
    }
}

impl Drop for Answers {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_nobody_asks_for_again_are_forgotten() {
        let start = Instant::now();
        let at = |min: u64| start + Duration::from_secs(min * 60);
        let mut answers = Answers::default();
        answers.keep("/list", "l", "[]".into(), at(0));
        // Asked for every half hour, like the slowest polls.
        answers.keep("/orgs", "o", "[]".into(), at(0));
        for min in 1..=600 {
            assert_eq!(answers.ask("/list", at(min)), Some("l"));
            if min % 30 == 0 {
                assert_eq!(answers.ask("/orgs", at(min)), Some("o"));
            }
            // A new commit every minute.
            let commit = format!("/commits/{min}");
            assert_eq!(answers.ask(&commit, at(min)), None);
            answers.keep(&commit, "c", "x".repeat(1000), at(min));
        }
        assert_eq!(answers.size().0, 2 + 120);
        assert!(answers.size().1 < 130_000);
        assert!(answers.body("/commits/481").is_some() && answers.body("/commits/480").is_none());
        // Long after a pause of its own it's still worth asking with, and the others go
        // though nothing new arrives.
        assert_eq!(answers.ask("/list", at(2000)), Some("l"));
        assert_eq!(answers.size(), (1, "/list".len() + 1 + 2));
        assert_eq!(answers.counted, answers.size());
        // The totals are of all clients, so other tests' too.
        assert!(cached_answers().0 >= 1 && cached_answers().1 >= 8);
        answers.clear();
        assert_eq!(answers.counted, (0, 0));
    }
}
