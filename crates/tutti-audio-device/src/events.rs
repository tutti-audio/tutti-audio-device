//! What a stream reports, from whichever thread the backend reports it on, to the control side.

use crate::DeviceError;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, OnceLock, Weak};
use tutti_rt_metrics::{SharedCounter, SharedCounterWriter, shared_counter};
use tutti_rt_notify::Notifier;

/// The notices kept until the app reads them.
const NOTICES: usize = 16;

/// Something a stream reported after it opened: a problem or a change.
///
/// Read events with [`Output::next_event`](crate::Output::next_event) or
/// [`Input::next_event`](crate::Input::next_event). Short glitches are not events; they are
/// counted in [`Status::dropouts`](crate::Status::dropouts).
///
/// Up to 16 notices and one loss wait to be read. What arrives while there is no room is
/// dropped and counted in [`Status::events_lost`](crate::Status::events_lost). The loss has its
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
    /// [`Status::events_lost`](crate::Status::events_lost).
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
    lost: SyncSender<DeviceError>,
    notices: SyncSender<DeviceError>,
    dropouts: SharedCounterWriter<u64>,
    events_lost: SharedCounterWriter<u64>,
    shared: Shared,
    /// Dropped with the last of the backend's callbacks.
    _open: Arc<Open>,
}

/// What the callbacks hold together: the control side sees by its count that they are gone, and
/// its drop, which comes after the count is 0, notifies the app.
struct Open(Shared);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.notify();
    }
}

/// What both sides use.
#[derive(Clone)]
struct Shared {
    panicked: Arc<AtomicBool>,
    /// The stream has been reported lost.
    is_lost: Arc<AtomicBool>,
    notifier: Arc<OnceLock<Notifier>>,
}

/// The control side.
pub(crate) struct Events {
    lost: Receiver<DeviceError>,
    notices: Receiver<DeviceError>,
    dropouts: SharedCounter<u64>,
    events_lost: SharedCounter<u64>,
    shared: Shared,
    open: Weak<Open>,
}

pub(crate) fn channel() -> (Reporter, Events) {
    // A slot of its own for the loss, so that notices cannot crowd it out.
    let (lost_sender, lost) = sync_channel(1);
    let (notice_sender, notices) = sync_channel(NOTICES);
    let (dropouts_writer, dropouts) = shared_counter();
    let (events_lost_writer, events_lost) = shared_counter();
    let shared = Shared {
        panicked: Arc::new(AtomicBool::new(false)),
        is_lost: Arc::new(AtomicBool::new(false)),
        notifier: Arc::new(OnceLock::new()),
    };
    let open = Arc::new(Open(shared.clone()));
    let events = Events {
        lost,
        notices,
        dropouts,
        events_lost,
        shared: shared.clone(),
        open: Arc::downgrade(&open),
    };
    let report = Reporter {
        lost: lost_sender,
        notices: notice_sender,
        dropouts: dropouts_writer,
        events_lost: events_lost_writer,
        shared,
        _open: open,
    };
    (report, events)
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
    pub fn error(&self, error: DeviceError) {
        let is_loss = error.kind().is_loss();
        // Only which report is first matters, and nothing else is published by it.
        if is_loss && self.shared.is_lost.swap(true, Ordering::Relaxed) {
            return;
        }
        let queue = if is_loss { &self.lost } else { &self.notices };
        if queue.try_send(error).is_err() {
            self.events_lost.add(1);
        }
        self.shared.notify();
    }

    /// Counts a glitch: the device needed sound, or room for it, that was not there in time.
    pub fn dropout(&self) {
        self.dropouts.add(1);
    }

    /// The callback panicked.
    pub(crate) fn panicked(&self) {
        self.shared.panicked.store(true, Ordering::Release);
        self.shared.notify();
    }
}

impl Shared {
    /// Notifies the app, if it gave a notifier.
    fn notify(&self) {
        // Against `Events::notify_with`: either this sees its notifier, or its own notification
        // comes after what was reported here.
        fence(Ordering::SeqCst);
        if let Some(notifier) = self.notifier.get() {
            notifier.notify();
        }
    }
}

impl Events {
    /// A panic, then the loss of the stream, then the oldest notice.
    pub(crate) fn next_event(&self) -> Option<Event> {
        if self.shared.panicked.swap(false, Ordering::Acquire) {
            return Some(Event::Panicked);
        }
        if let Ok(error) = self.lost.try_recv() {
            return Some(Event::Lost(error));
        }
        self.notices.try_recv().ok().map(Event::Notice)
    }

    /// Whether the backend has dropped its callbacks.
    pub(crate) fn is_closed(&self) -> bool {
        let closed = self.open.strong_count() == 0;
        if closed {
            // What they reported is there to read.
            fence(Ordering::Acquire);
        }
        closed
    }

    /// Has each report notify `notifier` from here on, and notifies it once for those before.
    ///
    /// # Panics
    ///
    /// On a second notifier.
    pub(crate) fn notify_with(&self, notifier: Notifier) {
        assert!(
            self.shared.notifier.set(notifier).is_ok(),
            "the stream has a notifier already"
        );
        self.shared.notify();
    }

    pub(crate) fn dropouts(&self) -> u64 {
        self.dropouts.get()
    }

    pub(crate) fn events_lost(&self) -> u64 {
        self.events_lost.get()
    }
}
