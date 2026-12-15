//! What a stream's consumer is doing, shared between the `PipeWire` thread,
//! which learns it, and capture, which acts on it.

use std::{
    io::Write,
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use super::buffers::BufferPool;

/// Wakes the thread that captures, which otherwise sleeps on its compositor's
/// socket.
#[derive(Debug, Default)]
pub(super) struct Waker(Mutex<Option<UnixStream>>);

impl Waker {
    /// Write to `to` from now on when something changes.
    pub(super) fn set(&self, to: UnixStream) {
        if let Ok(mut waker) = self.0.lock() {
            *waker = Some(to);
        }
    }

    fn wake(&self) {
        if let Ok(mut waker) = self.0.lock()
            && let Some(to) = waker.as_mut()
        {
            // A full pipe already has a wake-up waiting.
            let _ = to.write(&[0]);
        }
    }
}

/// One stream's side of its negotiation, as capture needs it.
#[derive(Debug, Default)]
pub(super) struct StreamSignals {
    /// The time between frames, in nanoseconds: Negotiated, or the offered
    /// rate's.
    pub(super) frame_interval: AtomicU64,
    streaming: AtomicBool,
    /// The consumer paused or left, which from `PipeWire` 1.6 can leave the
    /// stream streaming.
    untaken: AtomicBool,
    pool: Mutex<BufferPool>,
    waker: OnceLock<Arc<Waker>>,
}

impl StreamSignals {
    pub(super) fn new(frame_interval: u64) -> Self {
        Self {
            frame_interval: AtomicU64::new(frame_interval),
            ..Self::default()
        }
    }

    /// The stream's buffers that the consumer isn't holding.
    pub(super) fn pool(&self) -> MutexGuard<'_, BufferPool> {
        // Nothing that holds the lock can panic halfway through a change.
        self.pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Wake capture, which waits for a buffer.
    pub(super) fn wake_capture(&self) {
        if let Some(waker) = self.waker.get() {
            waker.wake();
        }
    }

    /// Wake `waker` when the stream starts or stops.
    pub(super) fn wake(&self, waker: Arc<Waker>) {
        let _ = self.waker.set(waker);
    }

    /// Whether a consumer is taking frames.
    pub(super) fn is_streaming(&self) -> bool {
        self.streaming.load(Ordering::Relaxed)
    }

    pub(super) fn set_streaming(&self, streaming: bool) {
        self.change(&self.streaming, streaming);
    }

    pub(super) fn is_untaken(&self) -> bool {
        self.untaken.load(Ordering::Relaxed)
    }

    pub(super) fn set_untaken(&self, untaken: bool) {
        self.change(&self.untaken, untaken);
    }

    fn change(&self, flag: &AtomicBool, to: bool) {
        if flag.swap(to, Ordering::Relaxed) != to
            && let Some(waker) = self.waker.get()
        {
            waker.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn capture_is_woken_only_when_streaming_changes() {
        let (to, mut from) = UnixStream::pair().expect("pair");
        from.set_nonblocking(true).expect("nonblocking");
        let waker = Arc::new(Waker::default());
        waker.set(to);
        let signals = StreamSignals::new(1);
        signals.wake(Arc::clone(&waker));
        let mut wakes = move || {
            let mut bytes = [0; 16];
            from.read(&mut bytes).unwrap_or(0)
        };

        signals.set_streaming(false);
        assert_eq!(wakes(), 0);
        signals.set_streaming(true);
        signals.set_streaming(true);
        assert_eq!(wakes(), 1);
        assert!(signals.is_streaming());
        signals.set_streaming(false);
        assert_eq!(wakes(), 1);
        signals.set_untaken(true);
        assert_eq!(wakes(), 1);
        assert!(signals.is_untaken());
    }
}
