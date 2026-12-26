//! What a stream reports, from whichever thread the backend reports it on, to the control side.

use crate::DeviceError;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, OnceLock, Weak};
use tutti_rt_metrics::{SharedCounter, SharedCounterWriter, shared_counter};
use tutti_rt_notify::Notifier;

/// The notices kept until the app reads them.
const MAX_NOTICES: usize = 16;

/// Something a stream reported after it opened: a problem or a change.
///
/// Read events with [`Output::next_event`](crate::Output::next_event) or
/// [`Input::next_event`](crate::Input::next_event). Short glitches are not events; they are
/// counted in [`OutputStatus::dropouts`](crate::OutputStatus::dropouts).
///
/// Up to 16 notices and one loss wait to be read. What arrives while there is no room is dropped
/// and counted in [`OutputStatus::events_lost`](crate::OutputStatus::events_lost). The loss has its
/// own place, so a flood of notices cannot push it out.
///
/// # Examples
///
/// ```no_run
/// use tutti_audio_device::{Event, Output};
///
/// /// Returns `false` when the stream has to be replaced.
/// fn check(output: &Output<f32>) -> bool {
///     while let Some(event) = output.next_event() {
///         match event {
///             Event::Notice(error) => println!("{error}"),
///             other => {
///                 println!("{other:?}");
///                 return false;
///             }
///         }
///     }
///     true
/// }
/// ```
#[derive(Debug)]
#[non_exhaustive]
pub enum Event {
    /// The stream is over and a new one has to be opened.
    ///
    /// Its device is gone, its configuration no longer holds, or the audio system it belongs to is
    /// gone. It is read once for a stream: what a backend reports as lost after that is the same
    /// loss, and is neither read again nor counted in
    /// [`OutputStatus::events_lost`](crate::OutputStatus::events_lost).
    Lost(DeviceError),
    /// The stream goes on, but something changed or went wrong.
    ///
    /// For example it moved to another device, it was refused real-time priority (so glitches are
    /// more likely under load), or the backend reported an error of some other kind.
    Notice(DeviceError),
    /// The stream's callback panicked. Reported once.
    ///
    /// An output plays silence from here on, and an input records nothing more. Open a new stream.
    Panicked,
}

/// Tells an [`Output`](crate::Output) or [`Input`](crate::Input) what went wrong with its stream.
///
/// A backend gets one in [`OutputDevice::open_output`](crate::OutputDevice::open_output). Its
/// clones report to the same stream, and it never waits, so it can be used on the audio thread. The
/// stream counts as closed once the callback and all reporters are dropped.
#[derive(Clone)]
pub struct Reporter {
    loss_sender: SyncSender<DeviceError>,
    notice_sender: SyncSender<DeviceError>,
    dropouts: SharedCounterWriter<u64>,
    events_lost: SharedCounterWriter<u64>,
    flags: StreamFlags,
    /// Dropped with the last of the backend's callbacks.
    _notify_on_close: Arc<NotifyOnClose>,
}

/// What the callbacks hold together: the control side sees by its count that they are gone, and
/// its drop, which comes after the count is 0, notifies the app.
struct NotifyOnClose(StreamFlags);

impl Drop for NotifyOnClose {
    fn drop(&mut self) {
        self.0.notify();
    }
}

/// What both sides use.
#[derive(Clone)]
struct StreamFlags {
    has_panicked: Arc<AtomicBool>,
    /// The stream has been reported lost.
    is_lost: Arc<AtomicBool>,
    notifier: Arc<OnceLock<Notifier>>,
}

/// The control side.
pub(crate) struct EventReceiver {
    loss_receiver: Receiver<DeviceError>,
    notice_receiver: Receiver<DeviceError>,
    dropouts: SharedCounter<u64>,
    events_lost: SharedCounter<u64>,
    flags: StreamFlags,
    notify_on_close: Weak<NotifyOnClose>,
}

pub(crate) fn event_channel() -> (Reporter, EventReceiver) {
    // A slot of its own for the loss, so that notices cannot crowd it out.
    let (loss_sender, loss_receiver) = sync_channel(1);
    let (notice_sender, notice_receiver) = sync_channel(MAX_NOTICES);
    let (dropouts_writer, dropouts) = shared_counter();
    let (events_lost_writer, events_lost) = shared_counter();
    let flags = StreamFlags {
        has_panicked: Arc::new(AtomicBool::new(false)),
        is_lost: Arc::new(AtomicBool::new(false)),
        notifier: Arc::new(OnceLock::new()),
    };
    let notify_on_close = Arc::new(NotifyOnClose(flags.clone()));
    let receiver = EventReceiver {
        loss_receiver,
        notice_receiver,
        dropouts,
        events_lost,
        flags: flags.clone(),
        notify_on_close: Arc::downgrade(&notify_on_close),
    };
    let reporter = Reporter {
        loss_sender,
        notice_sender,
        dropouts: dropouts_writer,
        events_lost: events_lost_writer,
        flags,
        _notify_on_close: notify_on_close,
    };
    (reporter, receiver)
}

impl core::fmt::Debug for Reporter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Reporter").finish_non_exhaustive()
    }
}

impl Reporter {
    /// Reports `error`, which its [kind](DeviceError::kind) makes a loss or a notice.
    ///
    /// The stream is over if [`DeviceErrorKind::is_loss`](crate::DeviceErrorKind::is_loss) says so.
    /// Only the first such report is kept.
    /// If nobody has read the earlier reports, this one can be dropped here, which frees its
    /// message on this thread.
    pub fn report_error(&self, error: DeviceError) {
        let is_loss = error.kind().is_loss();
        // Only which report is first matters, and nothing else is published by it.
        if is_loss && self.flags.is_lost.swap(true, Ordering::Relaxed) {
            return;
        }
        let queue = if is_loss {
            &self.loss_sender
        } else {
            &self.notice_sender
        };
        if queue.try_send(error).is_err() {
            self.events_lost.add(1);
        }
        self.flags.notify();
    }

    /// Counts a glitch: the device needed sound, or room for it, that was not there in time.
    pub fn report_dropout(&self) {
        self.dropouts.add(1);
    }

    /// The callback panicked.
    pub(crate) fn report_panic(&self) {
        self.flags.has_panicked.store(true, Ordering::Release);
        self.flags.notify();
    }
}

impl StreamFlags {
    /// Notifies the app, if it gave a notifier.
    fn notify(&self) {
        // Against `EventReceiver::set_notifier`: either this sees its notifier, or its own
        // notification comes after what was reported here.
        fence(Ordering::SeqCst);
        if let Some(notifier) = self.notifier.get() {
            notifier.notify();
        }
    }
}

impl EventReceiver {
    /// A panic, then the loss of the stream, then the oldest notice.
    pub(crate) fn next_event(&self) -> Option<Event> {
        if self.flags.has_panicked.swap(false, Ordering::Acquire) {
            return Some(Event::Panicked);
        }
        if let Ok(error) = self.loss_receiver.try_recv() {
            return Some(Event::Lost(error));
        }
        self.notice_receiver.try_recv().ok().map(Event::Notice)
    }

    /// Whether the backend has dropped its callbacks.
    pub(crate) fn is_closed(&self) -> bool {
        let is_closed = self.notify_on_close.strong_count() == 0;
        if is_closed {
            // What they reported is there to read.
            fence(Ordering::Acquire);
        }
        is_closed
    }

    /// Has each report notify `notifier` from here on, and notifies it once for those before.
    ///
    /// # Panics
    ///
    /// On a second notifier.
    pub(crate) fn set_notifier(&self, notifier: Notifier) {
        assert!(
            self.flags.notifier.set(notifier).is_ok(),
            "the stream has a notifier already"
        );
        self.flags.notify();
    }

    pub(crate) fn dropouts(&self) -> u64 {
        self.dropouts.get()
    }

    pub(crate) fn events_lost(&self) -> u64 {
        self.events_lost.get()
    }
}
