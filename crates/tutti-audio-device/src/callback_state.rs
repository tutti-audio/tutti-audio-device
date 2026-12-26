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
pub(crate) struct CallbackStateSender<S> {
    to_callback: SyncSender<S>,
    return_receiver: Receiver<S>,
    /// Whether the state is with the callback.
    is_sent: bool,
    #[cfg(not(target_arch = "wasm32"))]
    timeout: std::time::Duration,
}

/// The callback's end, which it owns.
pub(crate) struct CallbackStateReceiver<S> {
    state: Option<S>,
    from_control: Receiver<S>,
    return_sender: SyncSender<S>,
}

pub(crate) fn callback_state_channel<S>() -> (CallbackStateSender<S>, CallbackStateReceiver<S>) {
    let (to_callback, from_control) = sync_channel(1);
    let (return_sender, return_receiver) = sync_channel(1);
    let state_sender = CallbackStateSender {
        to_callback,
        return_receiver,
        is_sent: false,
        #[cfg(not(target_arch = "wasm32"))]
        timeout: DROP_TIMEOUT,
    };
    let state_receiver = CallbackStateReceiver {
        state: None,
        from_control,
        return_sender,
    };
    (state_sender, state_receiver)
}

impl<S> CallbackStateSender<S> {
    /// Sends the state to the callback; `Err` with it when the callback was already dropped.
    pub(crate) fn send(&mut self, state: S) -> Result<(), S> {
        self.to_callback.send(state).map_err(|error| error.0)?;
        self.is_sent = true;
        Ok(())
    }

    /// The state back, waiting for the callback to be dropped: call it once the stream has
    /// been. `None` when it was not sent, has been taken, or the backend still has the callback.
    pub(crate) fn take_back(&mut self) -> Option<S> {
        if !std::mem::take(&mut self.is_sent) {
            return None;
        }
        #[cfg(not(target_arch = "wasm32"))]
        let state = self.return_receiver.recv_timeout(self.timeout);
        // The web has one thread, which cannot wait, and no clock to wait by.
        #[cfg(target_arch = "wasm32")]
        let state = self.return_receiver.try_recv();
        state.ok()
    }
}

impl<S> Drop for CallbackStateSender<S> {
    fn drop(&mut self) {
        // Freed here, on the control side.
        drop(self.take_back());
    }
}

impl<S> CallbackStateReceiver<S> {
    /// The state, `None` until it has been sent.
    pub(crate) fn receive_state(&mut self) -> Option<&mut S> {
        if self.state.is_none() {
            self.state = self.from_control.try_recv().ok();
        }
        self.state.as_mut()
    }
}

impl<S> Drop for CallbackStateReceiver<S> {
    fn drop(&mut self) {
        let state = self
            .state
            .take()
            .or_else(|| self.from_control.try_recv().ok());
        if let Some(state) = state {
            // The return channel is empty and its receiver is with the control side, which drops
            // the stream, and so this, before it.
            let _ = self.return_sender.try_send(state);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn a_callback_that_is_kept_past_the_wait_gives_no_state() {
        let (mut state_sender, mut state_receiver) = callback_state_channel();
        state_sender.send(7).unwrap();
        assert_eq!(state_receiver.receive_state(), Some(&mut 7));
        state_sender.timeout = std::time::Duration::ZERO;
        assert_eq!(state_sender.take_back(), None);
        // It does not wait for it a second time.
        drop(state_receiver);
        assert_eq!(state_sender.take_back(), None);
    }

    #[test]
    fn a_state_no_callback_has_taken_comes_back() {
        let (mut state_sender, state_receiver) = callback_state_channel();
        state_sender.send(7).unwrap();
        drop(state_receiver);
        assert_eq!(state_sender.take_back(), Some(7));
    }
}
