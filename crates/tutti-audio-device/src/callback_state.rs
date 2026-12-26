//! State that a backend's callback uses and that goes back to the control side when the callback
//! is dropped, on whatever thread that is.
//!
//! The state is sent to the callback after the stream is built, so a build that fails leaves it
//! with the caller. The callback takes it on its first call, and its drop moves it into a
//! one-slot channel. Both channels have their other end with the caller, so the callback frees
//! nothing.
//!
//! A backend may drop the callback after the call that drops its stream returns, so the control
//! side waits for the state when it lets go of its end, which it does after the stream.

use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

/// How long to wait for a backend to drop the callback of a stream that has been dropped. The
/// docs of `Output` and `Output::stop` state it.
#[cfg(not(target_arch = "wasm32"))]
const DROP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The control side's end.
pub(crate) struct CallbackState<S> {
    to_callback: SyncSender<S>,
    returned: Receiver<S>,
    /// Whether the state is with the callback.
    is_sent: bool,
    #[cfg(not(target_arch = "wasm32"))]
    timeout: std::time::Duration,
}

/// The callback's end, which it owns.
pub(crate) struct CallbackStateSlot<S> {
    state: Option<S>,
    from_control: Receiver<S>,
    returned: SyncSender<S>,
}

pub(crate) fn channel<S>() -> (CallbackState<S>, CallbackStateSlot<S>) {
    let (to_callback, from_control) = sync_channel(1);
    let (return_sender, returned) = sync_channel(1);
    let callback_state = CallbackState {
        to_callback,
        returned,
        is_sent: false,
        #[cfg(not(target_arch = "wasm32"))]
        timeout: DROP_TIMEOUT,
    };
    let slot = CallbackStateSlot {
        state: None,
        from_control,
        returned: return_sender,
    };
    (callback_state, slot)
}

impl<S> CallbackState<S> {
    /// Sends the state to the callback; `Err` with it when the callback was already dropped.
    pub(crate) fn send(&mut self, state: S) -> Result<(), S> {
        self.to_callback.send(state).map_err(|error| error.0)?;
        self.is_sent = true;
        Ok(())
    }

    /// The state back, waiting for the callback to be dropped: call it once the stream has
    /// been. `None` when it was not sent, has been taken, or the backend still has the callback.
    pub(crate) fn take(&mut self) -> Option<S> {
        if !std::mem::take(&mut self.is_sent) {
            return None;
        }
        #[cfg(not(target_arch = "wasm32"))]
        let state = self.returned.recv_timeout(self.timeout);
        // The web has one thread, which cannot wait, and no clock to wait by.
        #[cfg(target_arch = "wasm32")]
        let state = self.returned.try_recv();
        state.ok()
    }
}

impl<S> Drop for CallbackState<S> {
    fn drop(&mut self) {
        // Freed here, on the control side.
        drop(self.take());
    }
}

impl<S> CallbackStateSlot<S> {
    /// The state, `None` until it has been sent.
    pub(crate) fn get(&mut self) -> Option<&mut S> {
        if self.state.is_none() {
            self.state = self.from_control.try_recv().ok();
        }
        self.state.as_mut()
    }
}

impl<S> Drop for CallbackStateSlot<S> {
    fn drop(&mut self) {
        let state = self
            .state
            .take()
            .or_else(|| self.from_control.try_recv().ok());
        if let Some(state) = state {
            // The slot is empty and its receiver is with the control side, which drops the
            // stream, and so this, before it.
            let _ = self.returned.try_send(state);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn a_callback_that_is_kept_past_the_wait_gives_no_state() {
        let (mut callback_state, mut slot) = channel();
        callback_state.send(7).unwrap();
        assert_eq!(slot.get(), Some(&mut 7));
        callback_state.timeout = std::time::Duration::ZERO;
        assert_eq!(callback_state.take(), None);
        // It does not wait for it a second time.
        drop(slot);
        assert_eq!(callback_state.take(), None);
    }

    #[test]
    fn a_state_no_callback_has_taken_comes_back() {
        let (mut callback_state, slot) = channel();
        callback_state.send(7).unwrap();
        drop(slot);
        assert_eq!(callback_state.take(), Some(7));
    }
}
