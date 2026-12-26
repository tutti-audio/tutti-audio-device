//! Catches the panics of a callback: after a panic the callback's work is not entered again.

use crate::events::Reporter;
use tutti_rt_panic::{Fuse, Fused, Payload};

pub(crate) struct PanicCatcher {
    fuse: Fuse,
    /// Kept so that the audio thread does not free it: it goes with the callback's state.
    panic_payload: Option<Payload>,
}

impl PanicCatcher {
    pub(crate) fn new() -> Self {
        Self {
            fuse: Fuse::new(),
            panic_payload: None,
        }
    }

    /// Whether the work panicked.
    pub(crate) fn has_panicked(&self) -> bool {
        self.fuse.is_blown()
    }

    /// Does `work` on `buffer`, which the caller has filled with `silence`. When it panics, the
    /// buffer is silenced again and the panic reported; later calls leave the buffer as it is.
    pub(crate) fn run_unless_panicked<T: Copy>(
        &mut self,
        buffer: &mut [T],
        silence: T,
        reporter: &Reporter,
        work: impl FnOnce(&mut [T]),
    ) {
        match self.fuse.run(|| work(&mut *buffer)) {
            Fused::Ran(()) | Fused::Skipped => {}
            Fused::Panicked(payload) | Fused::AlsoPanicked(payload) => {
                self.panic_payload = Some(payload);
                buffer.fill(silence);
                reporter.report_panic();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{Event, event_channel};
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Waker};
    use tutti_rt_notify::Notifiers;

    #[test]
    fn a_panic_silences_the_buffer_and_the_work_is_not_entered_again() {
        let (reporter, event_receiver) = event_channel();
        let mut panic_catcher = PanicCatcher::new();
        let mut buffer = [0.0_f32; 4];
        panic_catcher.run_unless_panicked(&mut buffer, 0.0, &reporter, |buffer| {
            buffer[0] = 1.0;
            panic!("in the callback");
        });
        assert_eq!(buffer, [0.0; 4]);
        assert!(panic_catcher.has_panicked());
        assert!(matches!(event_receiver.next_event(), Some(Event::Panicked)));
        assert!(event_receiver.next_event().is_none());

        panic_catcher.run_unless_panicked(&mut buffer, 0.0, &reporter, |buffer| buffer.fill(1.0));
        assert_eq!(buffer, [0.0; 4]);
    }

    #[test]
    fn a_panic_notifies() {
        let (notifiers, _tick) = Notifiers::new();
        let (notifier, mut listener) = notifiers.notifier();
        let mut notified = || {
            let mut context = Context::from_waker(Waker::noop());
            pin!(listener.notified()).poll(&mut context).is_ready()
        };
        let (reporter, event_receiver) = event_channel();
        event_receiver.set_notifier(notifier);
        assert!(notified() && !notified());
        PanicCatcher::new().run_unless_panicked(&mut [0.0_f32; 4], 0.0, &reporter, |_| {
            panic!("in the callback")
        });
        assert!(notified());
        assert!(matches!(event_receiver.next_event(), Some(Event::Panicked)));
    }
}
