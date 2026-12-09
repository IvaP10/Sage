//! Schedule turns sent to the selected local model. Every admitted turn
//! owns the slot until its request future settles or is dropped.

use std::{collections::VecDeque, sync::Mutex};

use tokio::sync::Notify;
use uuid::Uuid;

use crate::{CoreError, CoreResult};

const MAX_WAITERS_PER_PRIORITY: usize = 16;
const MAX_INTERACTIVE_BURST: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Priority {
    Interactive,
    Background,
}

#[derive(Default)]
pub(crate) struct GenerationQueue {
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Default)]
struct State {
    active: bool,
    interactive: VecDeque<Uuid>,
    background: VecDeque<Uuid>,
    interactive_burst: usize,
}

impl State {
    fn queue(&mut self, priority: Priority) -> &mut VecDeque<Uuid> {
        match priority {
            Priority::Interactive => &mut self.interactive,
            Priority::Background => &mut self.background,
        }
    }

    fn preferred(&self) -> Priority {
        if self.interactive.is_empty()
            || (!self.background.is_empty() && self.interactive_burst == MAX_INTERACTIVE_BURST)
        {
            Priority::Background
        } else {
            Priority::Interactive
        }
    }
}

struct Waiter<'a> {
    queue: &'a GenerationQueue,
    id: Uuid,
    priority: Priority,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        let mut state = self.queue.state.lock().expect("generation queue poisoned");
        let queue = state.queue(self.priority);
        if let Some(index) = queue.iter().position(|id| *id == self.id) {
            queue.remove(index);
            if state.background.is_empty() {
                state.interactive_burst = 0;
            }
            drop(state);
            self.queue.changed.notify_waiters();
        }
    }
}

pub(crate) struct GenerationPermit<'a>(&'a GenerationQueue);

impl Drop for GenerationPermit<'_> {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .expect("generation queue poisoned")
            .active = false;
        self.0.changed.notify_waiters();
    }
}

impl GenerationQueue {
    pub(crate) async fn acquire(&self, priority: Priority) -> CoreResult<GenerationPermit<'_>> {
        let waiter = self.enqueue(priority)?;
        loop {
            // Register before inspecting the state so release, cancellation
            // and a newly eligible front can never leave a waiter sleeping.
            let changed = self.changed.notified();
            if self.admit(&waiter) {
                return Ok(GenerationPermit(self));
            }
            changed.await;
        }
    }

    fn enqueue(&self, priority: Priority) -> CoreResult<Waiter<'_>> {
        let mut state = self.state.lock().expect("generation queue poisoned");
        let queue = state.queue(priority);
        if queue.len() == MAX_WAITERS_PER_PRIORITY {
            return Err(CoreError::Busy(
                "The local model request queue is full.".into(),
            ));
        }
        let id = Uuid::new_v4();
        queue.push_back(id);
        Ok(Waiter {
            queue: self,
            id,
            priority,
        })
    }

    fn admit(&self, waiter: &Waiter<'_>) -> bool {
        let mut state = self.state.lock().expect("generation queue poisoned");
        if state.active || state.preferred() != waiter.priority {
            return false;
        }
        let queue = state.queue(waiter.priority);
        if queue.front() != Some(&waiter.id) {
            return false;
        }
        queue.pop_front();
        state.active = true;
        if waiter.priority == Priority::Interactive && !state.background.is_empty() {
            state.interactive_burst += 1;
        } else {
            state.interactive_burst = 0;
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn waiting(&self, priority: Priority) -> usize {
        self.state
            .lock()
            .expect("generation queue poisoned")
            .queue(priority)
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    #[tokio::test]
    async fn interactive_overtakes_queued_background_after_the_active_turn() {
        let queue = GenerationQueue::default();
        let active = queue.acquire(Priority::Background).await.unwrap();
        let mut old = Box::pin(queue.acquire(Priority::Background));
        let mut voice = Box::pin(queue.acquire(Priority::Interactive));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(old.as_mut().poll(&mut cx).is_pending());
        assert!(voice.as_mut().poll(&mut cx).is_pending());
        drop(active);
        assert!(old.as_mut().poll(&mut cx).is_pending());
        let Poll::Ready(Ok(voice_permit)) = voice.as_mut().poll(&mut cx) else {
            panic!("Interactive turn did not receive the next slot");
        };
        assert!(old.as_mut().poll(&mut cx).is_pending());
        drop(voice_permit);
        old.await.unwrap();
    }

    #[tokio::test]
    async fn background_turns_get_a_slot_under_sustained_interactive_demand() {
        let queue = GenerationQueue::default();
        let active = queue.acquire(Priority::Background).await.unwrap();
        let mut background = Box::pin(queue.acquire(Priority::Background));
        let mut interactive = (0..=MAX_INTERACTIVE_BURST)
            .map(|_| Box::pin(queue.acquire(Priority::Interactive)))
            .collect::<Vec<_>>();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(background.as_mut().poll(&mut cx).is_pending());
        for turn in &mut interactive {
            assert!(turn.as_mut().poll(&mut cx).is_pending());
        }
        drop(active);
        let mut extra = interactive.pop().unwrap();
        for turn in interactive {
            assert!(extra.as_mut().poll(&mut cx).is_pending());
            drop(turn.await.unwrap());
        }
        assert!(extra.as_mut().poll(&mut cx).is_pending());
        drop(background.await.unwrap());
        extra.await.unwrap();
    }

    #[tokio::test]
    async fn cancelling_a_waiter_frees_its_slot_without_sending_the_request() {
        let queue = GenerationQueue::default();
        let active = queue.acquire(Priority::Background).await.unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        let mut waiting = (0..MAX_WAITERS_PER_PRIORITY)
            .map(|_| {
                let mut request = Box::pin(queue.acquire(Priority::Interactive));
                assert!(request.as_mut().poll(&mut cx).is_pending());
                request
            })
            .collect::<Vec<_>>();
        assert!(matches!(
            queue.acquire(Priority::Interactive).await,
            Err(CoreError::Busy(_))
        ));
        assert_eq!(
            queue.waiting(Priority::Interactive),
            MAX_WAITERS_PER_PRIORITY
        );
        drop(waiting.remove(0));
        let mut replacement = Box::pin(queue.acquire(Priority::Interactive));
        assert!(replacement.as_mut().poll(&mut cx).is_pending());
        drop(waiting);
        drop(active);
        replacement.await.unwrap();
    }
}
