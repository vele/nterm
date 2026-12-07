//! A PTY wrapper that lets the OSC scanner see output bytes on their way to the parser.

use std::io::{self, Read};
use std::sync::Arc;

use alacritty_terminal::event::{OnResize, WindowSize};
use alacritty_terminal::tty::{ChildEvent, EventedPty, EventedReadWrite};
use parking_lot::Mutex;
use polling::{Event, PollMode, Poller};

use crate::history::HistoryWriter;
use crate::osc::{OscScanner, Signals};

pub struct TeePty<P> {
    inner: P,
    scanner: OscScanner,
    signals: Arc<Mutex<Signals>>,
    history: Option<HistoryWriter>,
    /// Scanner output that didn't fit in the caller's buffer yet.
    pending: Vec<u8>,
    scratch: Vec<u8>,
}

impl<P> TeePty<P> {
    pub fn new(inner: P, signals: Arc<Mutex<Signals>>, history: Option<HistoryWriter>) -> Self {
        Self { inner, scanner: OscScanner::default(), signals, history, pending: Vec::new(), scratch: Vec::new() }
    }
}

impl<P: EventedReadWrite> Read for TeePty<P> {
    /// Reads from the PTY and hands on the scanner's output: the same bytes, except
    /// for shell-integration marks, which can make it a little longer or shorter. A
    /// read that yields nothing yet (a mark split across reads) returns 0, which
    /// alacritty treats as "nothing more for now", not end of file.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pending.is_empty() {
            // Leave room for marks to grow the output.
            let limit = (buf.len() / 2).max(1);
            let n = self.inner.reader().read(&mut buf[..limit])?;
            if n == 0 {
                return Ok(0);
            }
            if let Some(h) = self.history.as_mut() {
                h.feed(&buf[..n]);
            }
            self.scratch.clear();
            self.scanner.feed(&buf[..n], &mut self.signals.lock(), &mut self.scratch);
            std::mem::swap(&mut self.pending, &mut self.scratch);
        }
        let n = self.pending.len().min(buf.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Ok(n)
    }
}

impl<P: EventedReadWrite> EventedReadWrite for TeePty<P> {
    type Reader = Self;
    type Writer = P::Writer;

    unsafe fn register(&mut self, poll: &Arc<Poller>, event: Event, mode: PollMode) -> io::Result<()> {
        unsafe { self.inner.register(poll, event, mode) }
    }

    fn reregister(&mut self, poll: &Arc<Poller>, event: Event, mode: PollMode) -> io::Result<()> {
        self.inner.reregister(poll, event, mode)
    }

    fn deregister(&mut self, poll: &Arc<Poller>) -> io::Result<()> {
        self.inner.deregister(poll)
    }

    fn reader(&mut self) -> &mut Self::Reader {
        self
    }

    fn writer(&mut self) -> &mut Self::Writer {
        self.inner.writer()
    }
}

impl<P: EventedPty> EventedPty for TeePty<P> {
    fn next_child_event(&mut self) -> Option<ChildEvent> {
        self.inner.next_child_event()
    }
}

impl<P: OnResize> OnResize for TeePty<P> {
    fn on_resize(&mut self, size: WindowSize) {
        self.inner.on_resize(size);
    }
}
