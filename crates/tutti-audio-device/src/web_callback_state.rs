//! The state that a backend's callback uses, in a web page.
//!
//! It does what [`callback_state`](mod@crate::callback_state) does on the other systems. There the
//! state comes back when the backend drops the callback. In a web page the callback is a JavaScript
//! closure that cpal never drops, so here both sides share the state, and the control side takes it
//! out.
//!
//! The callback runs on the page's only thread, so the lock is free, except after a panic in the
//! callback: that ends the callback with the lock. Nothing here waits for it, since a page cannot
//! wait. The state is then lost. It would also be lost if a backend rendered on another thread and
//! were rendering at that moment, which cpal's WebAudio does not.

#![expect(
    clippy::disallowed_types,
    reason = "the state of a callback that panicked is half changed, and only std's lock knows it"
)]

use std::sync::{Arc, Mutex};

/// The control side's end.
pub(crate) struct CallbackStateSender<S>(Arc<Mutex<Option<S>>>);

/// The callback's end, which it owns.
pub(crate) struct CallbackStateReceiver<S>(Arc<Mutex<Option<S>>>);

pub(crate) fn callback_state_channel<S>() -> (CallbackStateSender<S>, CallbackStateReceiver<S>) {
    let state = Arc::new(Mutex::new(None));
    (
        CallbackStateSender(Arc::clone(&state)),
        CallbackStateReceiver(state),
    )
}

impl<S> CallbackStateSender<S> {
    /// Sends the state to the callback; `Err` with it when the callback was already dropped.
    pub(crate) fn send(&mut self, state: S) -> Result<(), S> {
        if Arc::strong_count(&self.0) == 1 {
            return Err(state);
        }
        match self.0.try_lock() {
            Ok(mut shared_state) => {
                *shared_state = Some(state);
                Ok(())
            }
            Err(_) => Err(state),
        }
    }

    /// The state back, whether or not the backend still has the callback, which is silent from
    /// then on. `None` when it was not sent, has been taken, or the callback panicked.
    pub(crate) fn take_back(&mut self) -> Option<S> {
        self.0.try_lock().ok()?.take()
    }
}

impl<S> Drop for CallbackStateSender<S> {
    fn drop(&mut self) {
        // Freed here: the callback may never be.
        drop(self.take_back());
    }
}

impl<S> CallbackStateReceiver<S> {
    /// Calls `use_state` with the state, unless there is none yet or it was taken back.
    pub(crate) fn with_state(&mut self, use_state: impl FnOnce(&mut S)) {
        if let Ok(mut state) = self.0.try_lock()
            && let Some(state) = &mut *state
        {
            use_state(state);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    fn read(state_receiver: &mut CallbackStateReceiver<i32>) -> Option<i32> {
        let mut seen = None;
        state_receiver.with_state(|state| seen = Some(*state));
        seen
    }

    #[test]
    fn the_state_comes_back_from_a_callback_that_is_never_dropped() {
        let (mut state_sender, mut state_receiver) = callback_state_channel();
        assert_eq!(read(&mut state_receiver), None);
        state_sender.send(7).unwrap();
        assert_eq!(read(&mut state_receiver), Some(7));
        assert_eq!(state_sender.take_back(), Some(7));
        assert_eq!(read(&mut state_receiver), None);
        assert_eq!(state_sender.take_back(), None);
    }

    #[test]
    fn the_state_is_freed_with_the_control_side() {
        let (mut state_sender, state_receiver) = callback_state_channel();
        let state = Arc::new(());
        state_sender.send(Arc::clone(&state)).unwrap();
        drop(state_sender);
        assert_eq!(Arc::strong_count(&state), 1);
        drop(state_receiver);
    }

    #[test]
    fn nothing_waits_for_a_callback_that_ended_with_the_lock() {
        let (mut state_sender, mut state_receiver) = callback_state_channel();
        state_sender.send(7).unwrap();
        let mut taken = Some(0);
        state_receiver.with_state(|_| taken = state_sender.take_back());
        assert_eq!(taken, None);
    }

    #[test]
    fn a_dropped_callback_takes_no_state() {
        let (mut state_sender, state_receiver) = callback_state_channel();
        drop(state_receiver);
        assert_eq!(state_sender.send(7), Err(7));
    }
}
