//! A slow endpoint must not block a mixer or play the oldest audio first
//! after a stall. Keep two ticks for ordinary scheduling jitter.
use super::{Mix, MixKind};
use crossbeam_queue::ArrayQueue;
use std::sync::Arc;
use tokio::sync::mpsc;

const TICKS: usize = 2;

#[derive(Clone)]
pub(crate) struct Sender {
    frames: Arc<ArrayQueue<Mix>>,
    ready: mpsc::Sender<()>,
}

pub(crate) struct Receiver {
    frames: Arc<ArrayQueue<Mix>>,
    ready: mpsc::Receiver<()>,
}

pub(crate) fn channel() -> (Sender, Receiver) {
    let frames = Arc::new(ArrayQueue::new(TICKS));
    let (tx, rx) = mpsc::channel(TICKS);
    (
        Sender {
            frames: frames.clone(),
            ready: tx,
        },
        Receiver { frames, ready: rx },
    )
}

impl Sender {
    // False means one tick was dropped. A capture-only wakeup cannot
    // displace audible output, even when it comes from the standby.
    pub(crate) fn push(&self, mix: Mix) -> bool {
        let dropped = if mix.kind == MixKind::Capture {
            self.frames.push(mix).is_err()
        } else {
            self.frames.force_push(mix).is_some()
        };
        // One token per occupied slot. Replacement reuses its token.
        // Publish after pushing, and consume the token before popping.
        !dropped && self.ready.try_send(()).is_ok()
    }

    pub(super) fn is_closed(&self) -> bool {
        self.ready.is_closed()
    }

    pub(super) async fn closed(&self) {
        self.ready.closed().await;
    }
}

impl Receiver {
    pub(crate) fn is_closed(&self) -> bool {
        self.ready.is_closed()
    }

    pub(crate) async fn recv(&mut self) -> Option<Mix> {
        self.ready.recv().await?;
        self.frames.pop()
    }

    #[cfg(test)]
    pub(crate) fn try_recv(&mut self) -> Result<Mix, mpsc::error::TryRecvError> {
        self.ready.try_recv()?;
        Ok(self.frames.pop().expect("ready mix"))
    }
}
