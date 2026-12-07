//! Polls a future with one waker that keeps its identity across polls.
//!
//! rs-matter's timers use embassy-time's generic queue, which keeps one entry
//! per waker and recognises a repeat registration with `Waker::will_wake`.
//! Tokio's `current_thread` `block_on` passes a borrowed waker whose vtable
//! differs from the vtable of its clones, so `will_wake` never matches the
//! stored clone. Every timer poll then adds a new queue entry; once the 64
//! slots fill, each insert evicts and wakes the oldest entry, which is this
//! same task. The task never sleeps and burns a core or more at idle, adding
//! scheduling jitter to every report. Polling through a waker built from an
//! `Arc` gives every poll the same data pointer and vtable, so the queue
//! updates its single entry and the task parks until real work arrives.
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Wake, Waker},
};

#[derive(Default)]
struct Forward(Mutex<Option<Waker>>);

impl Wake for Forward {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let waker = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

pub(crate) struct StableWaker<F> {
    inner: Pin<Box<F>>,
    forward: Arc<Forward>,
    waker: Waker,
}

impl<F: Future> StableWaker<F> {
    pub(crate) fn new(inner: F) -> Self {
        let forward = Arc::new(Forward::default());
        Self {
            inner: Box::pin(inner),
            waker: Waker::from(forward.clone()),
            forward,
        }
    }
}

impl<F: Future> Future for StableWaker<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        {
            let mut slot = self.forward.0.lock().unwrap_or_else(|e| e.into_inner());
            if !slot.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
                *slot = Some(cx.waker().clone());
            }
        }
        let this = &mut *self;
        this.inner
            .as_mut()
            .poll(&mut Context::from_waker(&this.waker))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn inner_waker_keeps_its_identity() {
        let mut seen: Option<Waker> = None;
        let mut polls = 0;
        StableWaker::new(std::future::poll_fn(|cx| {
            if let Some(previous) = &seen {
                assert!(previous.will_wake(cx.waker()));
            }
            seen = Some(cx.waker().clone());
            polls += 1;
            if polls < 4 {
                cx.waker().wake_by_ref();
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        }))
        .await;
        assert_eq!(polls, 4);
    }
}
