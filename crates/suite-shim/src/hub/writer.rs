//! The endpoint writer: one thread per link, so the event loop never blocks on
//! the hub socket. A byte counter bounds what is queued and not yet written.

use std::{
    io::Write,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::Duration,
};

/// Queued bytes above which a new frame is not queued (the Bun relay's
/// `writableLength > LINE_LIMIT` rule at agent-hub v0.59.0).
pub(super) const BACKLOG_LIMIT: usize = 1024 * 1024;
/// A write that makes no progress for this long closes the link.
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Writer {
    frames: Option<Sender<Vec<u8>>>,
    queued: Arc<AtomicUsize>,
    done: Receiver<()>,
}

impl Writer {
    pub(super) fn start(stream: UnixStream) -> Self {
        let (frames, receiver) = mpsc::channel::<Vec<u8>>();
        let (finished, done) = mpsc::channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let counter = queued.clone();
        thread::spawn(move || {
            let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
            for frame in receiver {
                if (&stream).write_all(&frame).is_err() {
                    // The reader then sees the close and reports it.
                    let _ = stream.shutdown(Shutdown::Both);
                    break;
                }
                counter.fetch_sub(frame.len(), Ordering::SeqCst);
            }
            let _ = finished.send(());
        });
        Self {
            frames: Some(frames),
            queued,
            done,
        }
    }

    /// Whether the queue is past the backlog limit.
    pub(super) fn full(&self) -> bool {
        self.queued.load(Ordering::SeqCst) > BACKLOG_LIMIT
    }

    /// Queue one frame; false when the writer has stopped.
    pub(super) fn send(&self, frame: Vec<u8>) -> bool {
        let Some(frames) = &self.frames else {
            return false;
        };
        let length = frame.len();
        self.queued.fetch_add(length, Ordering::SeqCst);
        if frames.send(frame).is_err() {
            self.queued.fetch_sub(length, Ordering::SeqCst);
            return false;
        }
        true
    }

    /// Stop accepting frames and wait up to `bound` for the queue to drain.
    pub(super) fn finish(&mut self, bound: Duration) {
        if self.frames.take().is_some() {
            let _ = self.done.recv_timeout(bound);
        }
    }
}
