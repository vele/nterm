//! When to draw the next frame, and a count of what the last ones were for.
//!
//! A frame draws the whole window, so it costs the same whether a program filled the
//! screen or one mark pulsed. Nothing here touches the window: `app.rs` tells the
//! [`Pacer`] what happened and does what it answers.

use std::time::{Duration, Instant};

use nterm_term::{Pane, Progress};

/// At most one frame for output in this long, however many pieces it arrives in.
const OUTPUT_GAP: Duration = Duration::from_millis(16);
/// The same while you're in another window.
const OUTPUT_GAP_UNFOCUSED: Duration = Duration::from_millis(100);
/// The wheel works in a window without the keyboard. Output this soon after it is what
/// you're scrolling, so it's as smooth as in the focused window.
const IN_USE: Duration = Duration::from_millis(500);
/// Output this soon after a key press is most likely its echo: no waiting.
const ECHO: Duration = Duration::from_millis(100);
/// A frame asked for by a timer that never got drawn is asked for again after this.
const ASK_AGAIN: Duration = Duration::from_millis(250);

/// What a frame was drawn for: whatever asked for it first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Output,
    Animation,
    Monitor,
    /// News for the badges and side panels: git, runners, CI, usage, agent-32.
    Panels,
    Input,
    Other,
}

impl Cause {
    const ALL: [(Cause, &'static str); 6] = [
        (Cause::Output, "output"),
        (Cause::Animation, "animation"),
        (Cause::Monitor, "monitor"),
        (Cause::Panels, "git/panels"),
        (Cause::Input, "input"),
        (Cause::Other, "other"),
    ];
}

/// How long output that just arrived waits for its frame; zero draws it now. `since_use`
/// counts from the last key, click or turn of the wheel, if there was one.
fn output_wait(focused: bool, since_key: Duration, since_use: Option<Duration>, since_frame: Duration) -> Duration {
    if focused && since_key < ECHO {
        return Duration::ZERO;
    }
    let in_use = focused || since_use.is_some_and(|t| t < IN_USE);
    let gap = if in_use { OUTPUT_GAP } else { OUTPUT_GAP_UNFOCUSED };
    gap.saturating_sub(since_frame)
}

/// Whether output in a background tab changes what the window shows. `first` is the first
/// since you left the tab, which marks it; `drawn` is the progress its bar showed last.
pub fn background_output_shows(first: bool, drawn: Option<Progress>, progress: Option<Progress>) -> bool {
    first || drawn != progress
}

/// What on screen changes by itself.
#[derive(Debug, Clone, Copy, Default)]
pub struct Moving {
    /// Something moves or fades: a gliding cursor, a toast, the scrollbar, the intro.
    pub smooth: bool,
    /// A blinking caret.
    pub caret: bool,
    /// A progress bar without a percentage, which travels.
    pub sweeping: bool,
    /// A Claude session at work somewhere: its mark pulses about once a second.
    pub working: bool,
    /// A panel that says how long ago things were.
    pub ages: bool,
}

/// How soon to redraw for what moves on screen.
pub fn animation_interval(focused: bool, m: Moving) -> Duration {
    Duration::from_millis(if m.smooth {
        16
    } else if m.caret {
        33
    } else if m.sweeping && focused {
        40
    } else if m.sweeping || (m.working && focused) {
        // Slow enough a change to look the same at 10 frames a second.
        100
    } else if m.working {
        // You're in another window, and Claude can be at work all day: enough to see it is.
        250
    } else if m.ages {
        1000
    } else {
        // Nothing moves. A frame now and then still notices what only time changes,
        // such as a Claude session that ended a while ago.
        5000
    })
}

/// Decides when each frame is drawn.
pub struct Pacer {
    last_frame: Instant,
    /// The next frame on a timer. It's a moment, not a delay counted from the latest
    /// event: a steady stream of events would push that back for as long as it lasts.
    due: Option<(Instant, Cause)>,
    /// What asked for the frame about to be drawn.
    asked: Option<Cause>,
    /// Keys or the mouse were used since the last frame.
    input: bool,
    /// The last key, click or turn of the wheel.
    used: Option<Instant>,
    /// The window is being moved or resized: see [`Pacer::timer_stops`].
    no_timer: bool,
    /// The tick has passed since the last turn at [`Pacer::chores`].
    ticked: bool,
}

impl Pacer {
    pub fn new(now: Instant) -> Self {
        Self { last_frame: now, due: None, asked: None, input: false, used: None, no_timer: false, ticked: false }
    }

    /// Note why a frame is being asked for.
    pub fn ask(&mut self, cause: Cause) {
        self.asked.get_or_insert(cause);
    }

    /// A key, the mouse or the wheel: a frame nothing else asks for is theirs.
    pub fn input(&mut self) {
        self.input = true;
    }

    /// A key, a click or the wheel: what programs print next is probably the answer.
    pub fn used(&mut self, now: Instant) {
        self.used = Some(now);
    }

    /// Windows runs its own event loop while a window is moved or resized with the mouse.
    /// Events and frames still get through but the timer doesn't, so output can't wait.
    pub fn timer_stops(&mut self) {
        self.no_timer = true;
    }

    /// Our event loop is running, and the timer with it.
    pub fn timer_runs(&mut self) {
        self.no_timer = false;
    }

    /// The tick each second, which comes even while the window is dragged.
    pub fn tick(&mut self) {
        self.ticked = true;
    }

    /// Our event loop has done all there was to do. Once after each tick that is time for
    /// a few milliseconds of work that nobody waits for: panes that changed their width
    /// give back the memory that cost. True if one did. While the window is dragged the
    /// loop stands still, so that never happens in the middle of it; nor does it need a
    /// timer of its own. `divider` says that one between panes is being dragged.
    pub fn chores<'a>(&mut self, divider: bool, panes: impl IntoIterator<Item = &'a mut Pane>, now: Instant) -> bool {
        std::mem::take(&mut self.ticked) && !divider && nterm_term::rows::copy_rows(panes, now)
    }

    /// Output arrived. True: draw it now; otherwise its frame is on the timer.
    pub fn output(&mut self, now: Instant, focused: bool, last_key: Instant) -> bool {
        let since = |t: Instant| now.saturating_duration_since(t);
        let wait = output_wait(focused, since(last_key), self.used.map(since), since(self.last_frame));
        if wait.is_zero() || self.no_timer {
            self.ask(Cause::Output);
            return true;
        }
        self.schedule(now + wait, Cause::Output);
        false
    }

    /// Draw a frame at `at`, unless one is due sooner (which shows this too).
    pub fn schedule(&mut self, at: Instant, cause: Cause) {
        if self.due.is_none_or(|(due, _)| at < due) {
            self.due = Some((at, cause));
        }
    }

    /// When to wake up for the next frame on the timer.
    pub fn deadline(&self) -> Option<Instant> {
        self.due.map(|(at, _)| at)
    }

    /// Whether the timer's frame is due; true asks for it.
    pub fn fire(&mut self, now: Instant) -> bool {
        let Some((_, cause)) = self.due.filter(|(at, _)| *at <= now) else { return false };
        self.ask(cause);
        self.due = Some((now + ASK_AGAIN, cause));
        true
    }

    /// A frame is being drawn, with everything that arrived until now. Returns what it's
    /// for and how long after the last one it is.
    pub fn begin(&mut self, now: Instant) -> (Cause, Duration) {
        let since = now.saturating_duration_since(self.last_frame);
        let cause = self.asked.unwrap_or(if self.input { Cause::Input } else { Cause::Other });
        self.last_frame = now;
        self.rest();
        (cause, since)
    }

    /// Nothing is left to draw, or nothing can be seen (minimized): forget the timer.
    pub fn rest(&mut self) {
        self.due = None;
        self.asked = None;
        self.input = false;
    }
}

/// Frames drawn since the last report.
pub struct FrameCount {
    since: Instant,
    /// By cause, in the order of [`Cause::ALL`].
    frames: [u32; Cause::ALL.len()],
    /// Time spent drawing, including any wait for the display.
    drawing: Duration,
}

impl FrameCount {
    const REPORT_EVERY: Duration = Duration::from_secs(60 * 60);

    pub fn new(now: Instant) -> Self {
        Self { since: now, frames: Default::default(), drawing: Duration::ZERO }
    }

    pub fn add(&mut self, cause: Cause, took: Duration) {
        self.frames[cause as usize] += 1;
        self.drawing += took;
    }

    /// Once an hour, a line for the log; counting starts over.
    pub fn report(&mut self, now: Instant) -> Option<String> {
        let over = now.saturating_duration_since(self.since);
        if over < Self::REPORT_EVERY {
            return None;
        }
        let total: u32 = self.frames.iter().sum();
        let causes: Vec<String> = Cause::ALL.iter().zip(self.frames).map(|((_, name), n)| format!("{name} {n}")).collect();
        let line = format!(
            "{total} frames in {} min ({:.1} a second): {}; drawing took {:.1} s, {:.2} ms a frame",
            over.as_secs() / 60,
            total as f64 / over.as_secs_f64(),
            causes.join(", "),
            self.drawing.as_secs_f64(),
            self.drawing.as_secs_f64() * 1000.0 / total.max(1) as f64,
        );
        *self = Self::new(now);
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A made-up window: feeds events to a [`Pacer`] a millisecond at a time, as winit
    /// would, and collects when frames were drawn and how much output each one showed.
    struct Sim {
        start: Instant,
        now: Instant,
        pace: Pacer,
        focused: bool,
        last_key: Instant,
        moving: Moving,
        arrived: u32,
        /// When (ms), why, and how many pieces of output had arrived by then.
        frames: Vec<(u64, Cause, u32)>,
    }

    impl Sim {
        fn new(focused: bool, moving: Moving) -> Self {
            let start = Instant::now() + Duration::from_secs(60);
            let mut sim = Self { start, now: start, pace: Pacer::new(start), focused, last_key: start - Duration::from_secs(10), moving, arrived: 0, frames: Vec::new() };
            sim.draw();
            sim.frames.clear();
            sim
        }

        fn draw(&mut self) {
            let (cause, _) = self.pace.begin(self.now);
            self.pace.schedule(self.now + animation_interval(self.focused, self.moving), Cause::Animation);
            self.frames.push(((self.now - self.start).as_millis() as u64, cause, self.arrived));
        }

        fn output(&mut self) {
            self.arrived += 1;
            if self.pace.output(self.now, self.focused, self.last_key) {
                self.draw();
            }
        }

        /// Run for `n` ms, with output every `every` ms (0: none).
        fn run(&mut self, n: u64, every: u64) {
            for i in 1..=n {
                self.now += ms(1);
                if self.pace.fire(self.now) {
                    self.draw();
                }
                if every > 0 && i % every == 0 {
                    self.output();
                }
            }
        }

        /// The same while Windows' own loop runs the show: output, but no timer.
        fn run_without_timer(&mut self, n: u64, every: u64) {
            for i in 1..=n {
                self.now += ms(1);
                if every > 0 && i % every == 0 {
                    self.output();
                }
            }
        }

        fn count(&self, cause: Cause) -> usize {
            self.frames.iter().filter(|f| f.1 == cause).count()
        }
    }

    const WORKING: Moving = Moving { smooth: false, caret: false, sweeping: false, working: true, ages: false };

    #[test]
    fn intervals() {
        let still = Moving::default();
        for focused in [true, false] {
            assert_eq!(animation_interval(focused, Moving { smooth: true, ..WORKING }), ms(16));
            assert_eq!(animation_interval(focused, Moving { caret: true, ..WORKING }), ms(33));
            // The pulse is slow; it doesn't need more, and less while you're elsewhere.
            assert_eq!(animation_interval(focused, WORKING), ms(if focused { 100 } else { 250 }));
            assert_eq!(animation_interval(focused, Moving { ages: true, ..still }), ms(1000));
            assert_eq!(animation_interval(focused, still), ms(5000));
        }
        // This one travels, so it's smoother while you watch, Claude at work or not.
        assert_eq!(animation_interval(true, Moving { sweeping: true, ..WORKING }), ms(40));
        assert_eq!(animation_interval(false, Moving { sweeping: true, ..still }), ms(100));
    }

    #[test]
    fn gaps() {
        let long = Duration::from_secs(5);
        // Nothing drawn lately: right away, focused or not.
        assert_eq!(output_wait(true, long, None, long), Duration::ZERO);
        assert_eq!(output_wait(false, long, None, long), Duration::ZERO);
        assert_eq!(output_wait(true, long, None, ms(6)), ms(10));
        assert_eq!(output_wait(false, long, None, ms(6)), ms(94));
        // The echo of a key doesn't wait. Typing elsewhere isn't typing here.
        assert_eq!(output_wait(true, ms(99), None, ms(1)), Duration::ZERO);
        assert_eq!(output_wait(true, ms(100), None, ms(1)), ms(15));
        assert_eq!(output_wait(false, ms(5), None, ms(1)), ms(99));
        // The wheel turned over a window without the keyboard: as if it had it.
        assert_eq!(output_wait(false, long, Some(ms(5)), ms(6)), ms(10));
        assert_eq!(output_wait(false, long, Some(ms(499)), ms(6)), ms(10));
        assert_eq!(output_wait(false, long, Some(ms(500)), ms(6)), ms(94));
    }

    /// Programs that scroll by themselves (Claude Code, less, vim) answer the wheel with
    /// output, and Windows sends the wheel to the window under the mouse, focused or not.
    #[test]
    fn scrolling_an_unfocused_window_is_smooth() {
        for focused in [true, false] {
            let mut sim = Sim::new(focused, WORKING);
            for _ in 0..40 {
                sim.pace.used(sim.now);
                sim.run(5, 0);
                sim.output();
                sim.run(20, 0);
            }
            assert_eq!(sim.count(Cause::Output), 40, "focused {focused}");
        }
        // Once you stop, the background rate again.
        let mut sim = Sim::new(false, WORKING);
        sim.pace.used(sim.now);
        sim.run(500, 0);
        sim.frames.clear();
        sim.run(1000, 2);
        assert!((9..=11).contains(&sim.frames.len()), "{}", sim.frames.len());
    }

    /// The timer stands still while the window is dragged, so nothing may be left to it.
    #[test]
    fn output_is_drawn_while_the_window_is_dragged() {
        for focused in [true, false] {
            let mut sim = Sim::new(focused, WORKING);
            sim.pace.timer_stops();
            sim.run_without_timer(12, 4);
            assert_eq!(sim.arrived, 3);
            assert_eq!(sim.frames.last().map(|f| f.2), Some(3), "focused {focused}");
            // Let go: frames are shared again.
            sim.pace.timer_runs();
            sim.run(200, 0);
            sim.frames.clear();
            sim.run(1000, 2);
            assert!(sim.frames.len() <= 63, "{}", sim.frames.len());
        }
    }

    /// Moving the window from its system menu stops the timer too, without a word. Then
    /// the next event of any kind, such as the tick each second, gets the frame drawn.
    #[test]
    fn any_event_draws_an_overdue_frame() {
        let mut sim = Sim::new(true, Moving::default());
        sim.run_without_timer(12, 4);
        assert!(sim.frames.is_empty());
        sim.run_without_timer(988, 0);
        assert!(sim.pace.fire(sim.now));
        sim.draw();
        assert_eq!(sim.frames, [(1000, Cause::Output, 3)]);
    }

    #[cfg(unix)]
    #[test]
    fn rows_are_copied_once_a_tick_and_never_while_something_is_dragged() {
        use nterm_config::Profile;
        use nterm_term::GridSize;
        let size = |cols| GridSize { cols, lines: 20, cell_width: 8, cell_height: 16 };
        let cat = Profile { name: "cat".into(), command: "/bin/cat".into(), ..Default::default() };
        let mut pane = Pane::spawn(1, &cat, size(100), 1000, false, std::sync::Arc::new(|_, _| {})).unwrap();
        let later = || Instant::now() + Duration::from_secs(2);
        let mut pace = Pacer::new(Instant::now());
        pace.tick();
        assert!(!pace.chores(false, [&mut pane], later()), "the width never changed");

        pane.resize(size(101));
        assert!(!pace.chores(false, [&mut pane], later()), "whatever else wakes the loop until the next tick");
        pace.tick();
        assert!(!pace.chores(true, [&mut pane], later()), "a divider is dragged");
        assert!(!pace.chores(false, [&mut pane], later()), "let go, but no tick yet");
        pace.tick();
        assert!(pace.chores(false, [&mut pane], later()));
        pace.tick();
        assert!(!pace.chores(false, [&mut pane], later()), "copied already");

        // Five seconds of dragging the window: ticks, but no turn of the loop. Then one,
        // not five.
        (0..5).for_each(|_| pace.tick());
        pane.resize(size(100));
        assert!(pace.chores(false, [&mut pane], later()));
        pane.resize(size(101));
        assert!(!pace.chores(false, [&mut pane], later()));
        // It doesn't set the timer.
        assert_eq!(pace.deadline(), None);
    }

    #[test]
    fn background_progress_is_drawn_when_it_moves() {
        let at = |n| Some(Progress::Normal(n));
        // The first output marks the tab; more of it shows nothing new.
        assert!(background_output_shows(true, None, None));
        assert!(!background_output_shows(false, None, None));
        assert!(!background_output_shows(false, at(41), at(41)));
        // The bar appears, moves, changes color, goes away.
        assert!(background_output_shows(false, None, at(0)));
        assert!(background_output_shows(false, at(41), at(42)));
        assert!(background_output_shows(false, at(42), Some(Progress::Error(42))));
        assert!(background_output_shows(false, at(42), None));
    }

    /// The timer used to be set again after every event, so events closer together than
    /// the interval kept an animation from ever moving.
    #[test]
    fn steady_events_do_not_push_the_timer_back() {
        let mut pace = Pacer::new(Instant::now());
        let start = Instant::now();
        pace.schedule(start + ms(100), Cause::Animation);
        for i in 0..100 {
            let now = start + ms(i);
            assert!(!pace.fire(now));
            // What each event may do: ask for the same animation again, or bring output.
            pace.schedule(now + ms(100), Cause::Animation);
            pace.input();
            assert_eq!(pace.deadline(), Some(start + ms(100)));
        }
        assert!(pace.fire(start + ms(100)));
        assert_eq!(pace.begin(start + ms(100)).0, Cause::Animation);
    }

    #[test]
    fn output_shares_frames_and_the_pulse_rides_along() {
        // A piece of output every 2 ms for a second: 60 frames or so, not 500, and none
        // on top for the animation.
        let mut sim = Sim::new(true, WORKING);
        sim.run(1000, 2);
        assert!((55..=63).contains(&sim.frames.len()), "{}", sim.frames.len());
        assert_eq!(sim.count(Cause::Animation), 0);
        // In the background, ten.
        let mut sim = Sim::new(false, WORKING);
        sim.run(1000, 2);
        assert!((9..=11).contains(&sim.frames.len()), "{}", sim.frames.len());
        // No output: only the pulse.
        let mut sim = Sim::new(true, WORKING);
        sim.run(1000, 0);
        assert_eq!((sim.frames.len(), sim.count(Cause::Animation)), (10, 10));
    }

    /// However a burst falls against the gap, its last piece gets a frame, and soon.
    #[test]
    fn the_end_of_a_burst_is_always_drawn() {
        for (focused, gap) in [(true, OUTPUT_GAP), (false, OUTPUT_GAP_UNFOCUSED)] {
            for moving in [Moving::default(), WORKING] {
                for every in [1, 3, 7] {
                    for length in 1..=120 {
                        let mut sim = Sim::new(focused, moving);
                        sim.run(length, every);
                        if sim.arrived == 0 {
                            continue;
                        }
                        let last = length - length % every;
                        // No further events at all: the timer alone has to do it.
                        sim.run(gap.as_millis() as u64, 0);
                        let shown = sim.frames.iter().find(|f| f.2 == sim.arrived);
                        let at = shown.unwrap_or_else(|| panic!("focused {focused}, every {every} for {length} ms: the last output was never drawn")).0;
                        assert!(at <= last + gap.as_millis() as u64);
                    }
                }
            }
        }
    }

    #[test]
    fn typing_is_echoed_at_once() {
        let mut sim = Sim::new(true, WORKING);
        for _ in 0..20 {
            sim.run(30, 0);
            // A frame has just been drawn when the key's echo arrives.
            sim.last_key = sim.now;
            sim.now += ms(3);
            sim.draw();
            sim.now += ms(1);
            sim.output();
            let now = (sim.now - sim.start).as_millis() as u64;
            assert_eq!(sim.frames.last(), Some(&(now, Cause::Output, sim.arrived)));
        }
    }

    /// A frame the timer asked for but that wasn't drawn is asked for again, without
    /// spinning meanwhile.
    #[test]
    fn an_undrawn_frame_is_asked_for_again() {
        let start = Instant::now();
        let mut pace = Pacer::new(start);
        assert!(!pace.output(start + ms(1), true, start - ms(1000)));
        assert!(pace.fire(start + ms(16)));
        assert!(!pace.fire(start + ms(17)));
        assert!(pace.deadline().is_some_and(|d| d > start + ms(17)));
        assert!(pace.fire(start + ms(16) + ASK_AGAIN));
        // Minimized: no timer at all.
        pace.rest();
        assert_eq!(pace.deadline(), None);
    }

    #[test]
    fn frames_know_their_cause() {
        let now = Instant::now();
        let mut pace = Pacer::new(now);
        assert_eq!(pace.begin(now + ms(5)), (Cause::Other, ms(5)));
        pace.input();
        assert_eq!(pace.begin(now).0, Cause::Input);
        // Moving the mouse while the monitor asks: the monitor's.
        pace.input();
        pace.ask(Cause::Monitor);
        pace.ask(Cause::Panels);
        assert_eq!(pace.begin(now).0, Cause::Monitor);
        assert_eq!(pace.begin(now).0, Cause::Other, "each frame starts over");
        for (i, (cause, _)) in Cause::ALL.iter().enumerate() {
            assert_eq!(*cause as usize, i);
        }
    }

    #[test]
    fn frames_are_reported_once_an_hour() {
        let start = Instant::now();
        let hour = Duration::from_secs(3600);
        let mut count = FrameCount::new(start);
        for _ in 0..7200 {
            count.add(Cause::Animation, ms(1));
        }
        count.add(Cause::Input, ms(1));
        assert_eq!(count.report(start + hour - ms(1)), None);
        assert_eq!(
            count.report(start + hour).as_deref(),
            Some("7201 frames in 60 min (2.0 a second): output 0, animation 7200, monitor 0, git/panels 0, input 1, other 0; drawing took 7.2 s, 1.00 ms a frame")
        );
        // Counting starts over, and an hour without a frame says so.
        assert_eq!(count.report(start + hour + ms(1)), None);
        assert!(count.report(start + hour * 2).is_some_and(|l| l.starts_with("0 frames in 60 min (0.0 a second)") && l.ends_with("0.00 ms a frame")));
    }
}
