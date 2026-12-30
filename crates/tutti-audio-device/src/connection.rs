//! What an output and an input connection have in common: finding a device, noticing when it goes,
//! and changing to a better one.

use crate::{
    DeviceError, DeviceErrorKind, DeviceId, Event, OpenErrorKind, StallTimer, StopError,
    StreamConfig,
};
use core::ops::Range;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tutti_buffers::{ChannelCount, ChannelMap};
use tutti_graph::{Frame, SampleRate, Samples, Seconds};
use tutti_rt_lock::Mutex;
use web_time::Instant;

/// Between two looks at which devices there are.
const SEARCH_INTERVAL: Duration = Duration::from_secs(2);
/// The longest wait between two lookups of a chosen device that is missing or does not open.
const MAX_LOOKUP_DELAY: Duration = Duration::from_secs(60);
/// Between two looks at how the device does.
const CHECK_INTERVAL: Duration = Duration::from_millis(50);
/// Between two looks at whether the sound has faded out.
const FADE_CHECK_INTERVAL: Duration = Duration::from_millis(2);
/// How long to wait for the sound to fade out, on a device that may have stopped asking.
const FADE_TIMEOUT: Duration = Duration::from_millis(500);
/// How long a device may ask for nothing.
const STALL_TIMEOUT: Duration = Duration::from_secs(2);
/// The first wait before a device that failed is tried again, and the longest one. A device that
/// ran for the longest one works.
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(8);
/// How often in a row a device that works is lost and still interrupts another one to be tried
/// again.
const MAX_INTERRUPTING_LOSSES: u32 = 3;
/// The most events that wait to be read before notices are left out.
const MAX_PENDING_EVENTS: usize = 64;
/// No device has as many channels. Saved settings that name one are refused, so that they do not
/// reserve a buffer for each.
const MAX_CHANNELS: u16 = 1024;

/// How an [`OutputConnection`](crate::OutputConnection) or an
/// [`InputConnection`](crate::InputConnection) opens its devices.
///
/// The default suits most programs. Which devices there are to open is a function apart from this.
///
/// The fields can be read and changed, and the functions of the same names make one in one
/// expression. With the `serde` feature it can be saved; a field that is missing gets its default.
///
/// Comparing two compares their fields, with an empty list of channels as none, and a latency
/// offset that is infinite or not a number as zero.
///
/// # Examples
///
/// The outputs 3 and 4 of an audio interface, with a short delay:
///
/// ```
/// use tutti_audio_device::ConnectionConfig;
/// use tutti_audio_device::tutti_graph::Samples;
///
/// let config = ConnectionConfig::new()
///     .channels([2, 3])
///     .buffer_size(Samples::new(128));
/// assert_eq!(config.channels, Some(vec![2, 3]));
/// ```
#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
#[non_exhaustive]
pub struct ConnectionConfig {
    /// The device to open, or `None` for the first one of the search.
    pub device: Option<DeviceId>,
    /// Whether another device is opened while the chosen one is missing or does not open.
    pub has_fallback: bool,
    /// How many frames the device asks for at once, at the sample rate of the graph, or `None` for
    /// the graph's `max_block`.
    pub buffer_size: Option<Samples>,
    /// The channels of the device that are used, counted from 0, or `None` to leave it to the
    /// connection. An empty list is as `None`.
    #[cfg_attr(feature = "serde", serde(deserialize_with = "deserialize_channels"))]
    pub channels: Option<Vec<u16>>,
    /// What to add to the delay that the device states. One that is infinite or not a number
    /// corrects nothing.
    #[cfg_attr(feature = "serde", serde(serialize_with = "serialize_offset"))]
    pub latency_offset: Seconds,
    /// Whether a device is refused that does not have the sample rate of the graph.
    pub is_sample_rate_exact: bool,
}

impl PartialEq for ConnectionConfig {
    fn eq(&self, other: &Self) -> bool {
        // Each field is named, so that a new one cannot be forgotten here.
        let Self {
            device,
            has_fallback,
            buffer_size,
            channels: _,
            latency_offset: _,
            is_sample_rate_exact,
        } = self;
        *device == other.device
            && *has_fallback == other.has_fallback
            && *buffer_size == other.buffer_size
            && self.chosen_channels() == other.chosen_channels()
            && self.latency_correction() == other.latency_correction()
            && *is_sample_rate_exact == other.is_sample_rate_exact
    }
}

impl ConnectionConfig {
    /// Creates the default configuration.
    #[must_use]
    pub fn new() -> Self {
        Self {
            device: None,
            has_fallback: true,
            buffer_size: None,
            channels: None,
            latency_offset: Seconds::new(0.0),
            is_sample_rate_exact: false,
        }
    }

    /// Sets the device to open, by its [id](crate::OutputDevice::output_id).
    ///
    /// While it is missing or does not open, the others play or record in the order of the search,
    /// and the connection changes to it when it is back. Without it, the first one of the search
    /// is taken.
    ///
    /// # Examples
    ///
    /// ```
    /// use tutti_audio_device::{ConnectionConfig, DeviceId};
    ///
    /// # let saved = DeviceId::new("alsa:hw:CARD=Audio,DEV=0");
    /// let config = ConnectionConfig::new().device(saved).without_fallback();
    /// ```
    #[must_use]
    pub fn device(mut self, id: DeviceId) -> Self {
        self.device = Some(id);
        self
    }

    /// Opens no other device while the one of [`device`](Self::device) is missing or does not
    /// open. Without a chosen device it changes nothing.
    #[must_use]
    pub const fn without_fallback(mut self) -> Self {
        self.has_fallback = false;
        self
    }

    /// Returns whether a device with `id` would be in place of the chosen one.
    pub(crate) fn is_fallback(&self, id: Option<&DeviceId>) -> bool {
        self.device.is_some() && self.device.as_ref() != id
    }

    /// Returns whether a stream that is open with this configuration serves `other` too.
    fn is_same_stream(&self, other: &Self) -> bool {
        self.buffer_size == other.buffer_size
            && self.chosen_channels() == other.chosen_channels()
            && self.is_sample_rate_exact == other.is_sample_rate_exact
    }

    /// Sets how many frames the device asks for at once, at the sample rate of the graph. Fewer
    /// mean less delay and more risk of dropouts.
    ///
    /// Without it, they are as many as the graph renders at once at most (its `max_block`): an
    /// output knows that from its renderer, and an input is told it in
    /// [`InputConnection::new`](crate::InputConnection::new). A device that refuses the size is
    /// opened with its own.
    #[must_use]
    pub const fn buffer_size(mut self, frames: Samples) -> Self {
        self.buffer_size = Some(frames);
        self
    }

    /// Sets which channels of the device are used, counted from 0.
    ///
    /// The first takes channel 0 of the graph's output or of the inlet, the second channel 1, and
    /// so on. Without it, an output plays on the speakers with the same names, and an input records
    /// the first channels.
    ///
    /// An empty list is as if none were set. A list that has a channel twice, or a channel of
    /// 1024 or more, fits no device.
    #[must_use]
    pub fn channels(mut self, channels: impl IntoIterator<Item = u16>) -> Self {
        self.channels = to_chosen_channels(channels.into_iter().collect());
        self
    }

    /// Returns the chosen channels, if a device could have them all.
    pub(crate) fn check_channels(
        &self,
        graph: ChannelCount,
    ) -> Result<Option<&[u16]>, ConnectionError> {
        let Some(chosen) = self.chosen_channels() else {
            return Ok(None);
        };
        if can_be_chosen(chosen) {
            return Ok(Some(chosen));
        }
        Err(ConnectionError::ChannelMismatch {
            device: to_channel_count(chosen),
            graph,
        })
    }

    /// Corrects the delay that the device states, by adding `offset` to it.
    ///
    /// See [`Output::set_latency_offset`](crate::Output::set_latency_offset). One that is infinite
    /// or not a number corrects nothing.
    #[must_use]
    pub const fn latency_offset(mut self, offset: Seconds) -> Self {
        self.latency_offset = offset;
        self
    }

    /// Returns the chosen channels, if the list has any.
    pub(crate) fn chosen_channels(&self) -> Option<&[u16]> {
        self.channels
            .as_deref()
            .filter(|channels| !channels.is_empty())
    }

    /// Returns what the latency offset corrects.
    pub(crate) const fn latency_correction(&self) -> Seconds {
        to_latency_correction(self.latency_offset)
    }

    /// Refuses a device that does not have the sample rate of the graph, instead of converting the
    /// sound.
    #[must_use]
    pub const fn exact_sample_rate(mut self) -> Self {
        self.is_sample_rate_exact = true;
        self
    }

    /// Asks a device for the buffer size, in frames of its own.
    pub(crate) fn set_buffer_size(
        &self,
        stream_config: &mut StreamConfig,
        graph_rate: SampleRate,
        max_block: Samples,
    ) {
        let frames = self.buffer_size.unwrap_or(max_block).get() as f64;
        let frames = frames * stream_config.sample_rate.get() / graph_rate.get();
        stream_config.buffer_size = Some(Samples::new((frames as usize).max(1)));
    }

    /// The device has to have this rate, if the configuration says so.
    pub(crate) fn check_sample_rate(
        &self,
        stream_config: &StreamConfig,
        graph_rate: SampleRate,
    ) -> Result<(), ConnectionError> {
        if self.is_sample_rate_exact && stream_config.sample_rate != graph_rate {
            return Err(ConnectionError::SampleRateMismatch {
                device: stream_config.sample_rate,
                graph: graph_rate,
            });
        }
        Ok(())
    }
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns the list to keep, which is none for an empty one.
fn to_chosen_channels(channels: Vec<u16>) -> Option<Vec<u16>> {
    (!channels.is_empty()).then_some(channels)
}

/// Returns `offset`, or zero for one that is infinite or not a number.
const fn to_latency_correction(offset: Seconds) -> Seconds {
    if offset.get().is_finite() {
        offset
    } else {
        Seconds::new(0.0)
    }
}

/// Saves what the offset corrects, as some formats cannot say the other numbers.
#[cfg(feature = "serde")]
fn serialize_offset<S: serde::Serializer>(
    offset: &Seconds,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serde::Serialize::serialize(&to_latency_correction(*offset), serializer)
}

/// Returns whether a device could have these channels.
pub(crate) fn can_be_chosen(channels: &[u16]) -> bool {
    channels.len() <= usize::from(MAX_CHANNELS)
        && channels.iter().all(|&channel| channel < MAX_CHANNELS)
}

#[cfg(feature = "serde")]
fn deserialize_channels<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<u16>>, D::Error> {
    let channels = <Option<Vec<u16>> as serde::Deserialize>::deserialize(deserializer)?;
    Ok(channels.and_then(to_chosen_channels))
}

/// Why a connection has no device.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum ConnectionError {
    /// The function that finds the devices found none.
    #[error("there is no device")]
    NoDevice,
    /// The device does not have the sample rate of the graph, and
    /// [`ConnectionConfig::exact_sample_rate`] asks for it or the two cannot be converted.
    #[error("the device has {} Hz, and the graph {} Hz", .device.get(), .graph.get())]
    SampleRateMismatch {
        /// The rate that the device would have.
        device: SampleRate,
        /// The rate of the graph.
        graph: SampleRate,
    },
    /// The channels of the device do not fit those of the graph.
    #[error("the device has {} channels, which do not fit the graph's {}", .device.count(), .graph.count())]
    ChannelMismatch {
        /// The channels of the device, or as many as [`ConnectionConfig::channels`] chooses.
        device: ChannelCount,
        /// The channels of the graph's best output, or of the inlet.
        graph: ChannelCount,
    },
    /// The device could not be opened, or is gone.
    #[error("the device failed")]
    Device(#[from] DeviceError),
    /// The device has asked for nothing for two seconds.
    #[error("the device has stopped")]
    Stalled,
    /// The code that renders or records panicked.
    #[error("the code that runs on the audio thread panicked")]
    Panicked,
    /// The system did not let go of a device that was closed. In a web page it can also mean that
    /// the code that renders panicked.
    #[error("the system did not close the device")]
    NotClosed,
    /// The graph was built for offline rendering.
    #[error("a graph for offline rendering does not play on a device")]
    OfflineGraph,
}

impl From<StopError> for ConnectionError {
    fn from(error: StopError) -> Self {
        match error {
            StopError::Panicked => Self::Panicked,
            StopError::NotReturned => Self::NotClosed,
        }
    }
}

/// Returns why a device did not open.
pub(crate) fn to_connection_error(kind: &OpenErrorKind) -> ConnectionError {
    match kind {
        OpenErrorKind::Device(error) => ConnectionError::Device(error.clone()),
        OpenErrorKind::SampleRateMismatch { device, graph } => {
            ConnectionError::SampleRateMismatch {
                device: *device,
                graph: *graph,
            }
        }
        OpenErrorKind::OfflineGraph => ConnectionError::OfflineGraph,
        // A channel that is chosen twice, or that no stream can have.
        other => {
            let error = DeviceError::new(DeviceErrorKind::UnsupportedConfig);
            error.with_message(other.to_string()).into()
        }
    }
}

pub(crate) fn to_channel_count(channels: &[u16]) -> ChannelCount {
    ChannelCount::from_count(u16::try_from(channels.len()).unwrap_or(u16::MAX))
}

/// Gives the stream as many channels as the chosen ones need.
pub(crate) fn ensure_channels(stream_config: &mut StreamConfig, chosen_channels: &[u16]) {
    let needed_channel_count = chosen_channels
        .iter()
        .max()
        .map_or(0, |last| last.saturating_add(1));
    if needed_channel_count > u16::from(stream_config.channels.channels()) {
        stream_config.channels =
            ChannelMap::Discrete(ChannelCount::from_count(needed_channel_count));
    }
}

/// Something that happened to a connection.
///
/// [`OutputConnection::next_event`](crate::OutputConnection::next_event) has an example.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ConnectionEvent {
    /// A device was opened, and starts at the next poll.
    ///
    /// It is the first one, the next after a loss, or a better one. Nothing is heard of it yet, so
    /// this is the time to send the graph what it has to begin with.
    Opened(OpenDevice),
    /// The device that was opened runs.
    ///
    /// It comes again if [`set_config`](crate::OutputConnection::set_config) changes what
    /// [`OpenDevice::is_fallback`] says of the one that runs.
    Running,
    /// A web page plays no sound before the user has clicked on it or pressed a key. The device
    /// waits for that, and [`Running`](Self::Running) follows.
    WaitingForUser(OpenDevice),
    /// The [devices](crate::OutputConnection::devices) are not those of the search before.
    DevicesChanged,
    /// A better device did not open, so the one that is reported as opened next plays instead.
    NotOpened {
        /// Its name, to show to a user.
        name: String,
        /// Its id, if it has one.
        id: Option<DeviceId>,
        /// Why it did not open.
        error: ConnectionError,
    },
    /// There is no device. The connection goes on looking for one.
    ///
    /// It is reported again if the reason changes.
    Lost {
        /// Why there is none.
        error: ConnectionError,
        /// The frames of the graph that were rendered for the device that was lost and that
        /// nobody heard: they were still on their way to the speaker, as many as the latency at
        /// its last callback holds. The sound does not come back to them. It is the same however
        /// late the loss is noticed.
        ///
        /// The start of the range is good to one callback of the device, as the latency is
        /// measured when a callback starts: up to that many frames before it may not have been
        /// heard either.
        ///
        /// It is empty, and at the frame the sound goes on from, if no device that played was
        /// lost. For an input it is always empty.
        unheard_frames: Range<Frame>,
    },
    /// The device runs, but something changed or went wrong. See [`Event::Notice`].
    Notice(DeviceError),
    /// The connection is over, since what it played or recorded with is lost. Make a new one.
    Ended {
        /// Why it is over.
        error: ConnectionError,
        /// As for [`Lost`](Self::Lost), if a device that played was lost with it.
        unheard_frames: Range<Frame>,
    },
}

/// The device that a connection has open.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct OpenDevice {
    /// Its name, to show to a user.
    pub name: String,
    /// Its id, if it has one.
    pub id: Option<DeviceId>,
    /// What it was opened with. A device that refused the buffer size has another one, and so has
    /// one whose buffers are all longer or shorter.
    ///
    /// If the sample rate is not the graph's, the sound is converted.
    pub config: StreamConfig,
    /// Whether it is open in place of the one that [`ConnectionConfig::device`] chose.
    pub is_fallback: bool,
}

/// A device that a search found.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ListedDevice {
    /// Its id, if it has one. [`ConnectionConfig::device`] chooses it by that.
    pub id: Option<DeviceId>,
    /// Its name, to show to a user.
    pub name: String,
}

/// Where a connection is, from [`OutputConnection::state`](crate::OutputConnection::state).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ConnectionState {
    /// No device runs yet: the first is being opened, or another after the last was closed for it.
    Opening,
    /// A web page waits for the user to click on it or press a key, then the device runs.
    WaitingForUser(OpenDevice),
    /// The device runs.
    Running(OpenDevice),
    /// There is no device, for this reason. The connection goes on looking for one.
    Lost(ConnectionError),
    /// The connection is over, for this reason. Make a new one.
    Ended(ConnectionError),
}

/// What tells a device from the others.
#[derive(Clone, Debug)]
struct DeviceIdentity {
    id: Option<DeviceId>,
    name: String,
    /// How many devices with this name are listed before it.
    index: usize,
}

impl DeviceIdentity {
    /// Whether both are one device: by their ids, or by their names if one has none.
    fn is_same(&self, other: &Self) -> bool {
        match (&self.id, &other.id) {
            (Some(one), Some(other)) => one == other,
            _ => self.name == other.name && self.index == other.index,
        }
    }
}

/// What is known against a device, which says when it is tried.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Health {
    /// It did not open, or was lost. It is not tried while another device runs that is worse.
    Failed,
    /// It opened but never asked for anything. That takes long to notice, so it is tried after the
    /// others.
    Unresponsive,
    /// It was lost after it worked, and may be tried once while another device runs, which
    /// interrupts that one: it can be back so soon that it was never missing in the list.
    MayInterrupt,
}

/// A device that did not open or was lost, until it is gone or has run for long.
struct FailedDevice {
    identity: DeviceIdentity,
    /// How many times in a row it was lost after it worked, which is after it asked for something.
    loss_count: u32,
    /// How many times in a row it failed since the first loss, or since it was found.
    failure_count: u32,
    /// It is not tried earlier, also if there is no other.
    retry_at: Instant,
    health: Health,
    /// Why it did not open, if that is not reported yet.
    unreported_error: Option<ConnectionError>,
}

/// An open stream, for either direction.
pub(crate) trait DeviceStream: Send + Sized {
    /// What the stream renders with or records into, which goes from device to device.
    type GraphEnd;

    fn play(&self) -> Result<(), DeviceError>;
    /// Closes the stream. Returns also how many recorded frames it has dropped until its end.
    fn stop(self) -> (Result<Self::GraphEnd, StopError>, u64);
    fn is_closed(&self) -> bool;
    fn next_event(&self) -> Option<Event>;
    fn callback_count(&self) -> u64;
    fn is_waiting_for_user(&self) -> bool;
    /// Asks for the stream that waits for the user.
    fn ask_to_play_again(&self) -> Result<(), DeviceError>;
    fn fade_out(&self);
    fn is_silent(&self) -> bool;
    fn set_latency_offset(&mut self, offset: Seconds);
    /// The frames that nobody heard if the device is lost now.
    fn unheard_frames(&self) -> Range<Frame> {
        let next_frame = Frame::new(self.next_frame());
        next_frame..next_frame
    }
    /// The frame that `graph_end` goes on with, if a clock reads it.
    fn resume_frame(_graph_end: &Self::GraphEnd) -> u64 {
        0
    }
    /// The frame that the stream goes on with, if a clock reads it.
    fn next_frame(&self) -> u64 {
        0
    }
    /// How many recorded frames the stream has dropped so far.
    fn dropped_frames(&self) -> u64 {
        0
    }
}

/// Why a device did not open, and what was to be opened with it.
pub(crate) struct OpenFailure<P> {
    pub(crate) error: ConnectionError,
    pub(crate) graph_end: P,
}

impl<P> OpenFailure<P> {
    pub(crate) fn new(error: ConnectionError, graph_end: P) -> Box<Self> {
        Box::new(Self { error, graph_end })
    }
}

/// What opening a device gives.
pub(crate) type OpenResult<S> =
    Result<(S, StreamConfig), Box<OpenFailure<<S as DeviceStream>::GraphEnd>>>;

/// Opens a device that was found.
type OpenDeviceFn<S> =
    Box<dyn FnOnce(<S as DeviceStream>::GraphEnd, &ConnectionConfig) -> OpenResult<S>>;

/// A device that was found, and is not open.
pub(crate) struct FoundDevice<S: DeviceStream> {
    pub(crate) id: Option<DeviceId>,
    pub(crate) name: String,
    pub(crate) open_stream: OpenDeviceFn<S>,
}

/// The devices there are now, the best first.
/// It gets the id of the chosen device when that one is to be looked up.
pub(crate) type FindDevicesFn<S> = Box<dyn FnMut(Option<&DeviceId>) -> Vec<FoundDevice<S>> + Send>;

/// The stream that is open, which clocks read too.
pub(crate) struct SharedStream<S> {
    pub(crate) stream: Option<S>,
    /// The frame to go on with, while there is no stream.
    pub(crate) next_frame: u64,
    /// The highest frame that a clock has said was heard.
    pub(crate) highest_heard_frame: u64,
    /// How many streams there have been, to tell one from the next.
    pub(crate) stream_number: u64,
    /// The frames that the streams before this one dropped.
    pub(crate) earlier_dropped_frames: u64,
    /// The frames that the last stream taken away with sound on its way never played.
    pub(crate) unheard_frames: Range<Frame>,
}

/// Takes the stream out, to do what can take long without the lock: a clock would wait. It reads
/// meanwhile where the stream was.
fn take_stream<S: DeviceStream>(shared_stream: &Mutex<SharedStream<S>>) -> Option<S> {
    let mut shared_stream = shared_stream.lock();
    let stream = shared_stream.stream.take()?;
    shared_stream.next_frame = stream.next_frame();
    Some(stream)
}

/// Why a stream is closed.
#[derive(Clone, Copy, PartialEq)]
enum CloseReason {
    /// Its device is gone.
    Lost,
    /// The connection is done with it.
    Done,
}

/// Takes the stream out to close it, and keeps what of its sound was never played.
fn take_stream_to_close<S: DeviceStream>(
    shared_stream: &Mutex<SharedStream<S>>,
    reason: CloseReason,
) -> Option<S> {
    let stream = take_stream(shared_stream)?;
    // A stream that is silent has played all it had: it faded out, and the end of that was heard.
    // But silence is told by the time alone, which goes on for a device that is gone.
    if reason == CloseReason::Lost || !stream.is_silent() {
        let on_its_way = stream.unheard_frames();
        let mut shared_stream = shared_stream.lock();
        let end = Frame::new(shared_stream.next_frame);
        if !on_its_way.is_empty() && on_its_way.start < end {
            shared_stream.unheard_frames = on_its_way.start..end;
        }
    }
    Some(stream)
}

enum DevicePhase<G> {
    /// No device. There is always something to open one with.
    Closed(G),
    /// A device that does not run yet.
    Opened(OpenDevice),
    Running {
        device: OpenDevice,
        started_at: Instant,
        stall_timer: StallTimer,
        /// While the sound fades out before a change of the device, when to stop waiting for it.
        fade_deadline: Option<Instant>,
        /// Whether it waits for the user, as far as that was reported.
        is_waiting: bool,
    },
    /// What went through the devices is lost.
    Ended(StopError),
}

pub(crate) struct DeviceConnection<S: DeviceStream> {
    // The stream goes with the last clock, so it is taken out when this is dropped.
    shared_stream: Arc<Mutex<SharedStream<S>>>,
    phase: DevicePhase<S::GraphEnd>,
    config: ConnectionConfig,
    find_devices: FindDevicesFn<S>,
    pending_events: VecDeque<ConnectionEvent>,
    /// When to look for devices next. `None` is now.
    next_search_at: Option<Instant>,
    /// The device that is or was open last.
    current_device: Option<DeviceIdentity>,
    failed_devices: Vec<FailedDevice>,
    /// What was reported last, if there has been no device since.
    reported_loss: Option<ConnectionError>,
    is_end_reported: bool,
    /// What a device that was lost did not play, if the connection ended with it.
    unheard_frames_at_end: Option<Range<Frame>>,
    /// When to look the chosen device up again, while it is missing or does not open. `None` is
    /// at the next search.
    next_lookup_at: Option<Instant>,
    /// The wait after the next time that it is missing or does not open.
    lookup_delay: Duration,
    /// Whether the chosen device was among those of the last search that did not ask for it.
    was_chosen_listed_without_lookup: bool,
    /// Whether the chosen device is there, as far as is known, but the last search did not ask for
    /// it.
    is_chosen_assumed_present: bool,
    /// The devices beside the chosen one that searches without a lookup have found since the
    /// chosen one was last found or lost. `None` before the first of them.
    other_devices_seen: Option<Vec<ListedDevice>>,
    /// What the last search found, or `None` before the first one.
    listed_devices: Option<Vec<ListedDevice>>,
}

impl<S: DeviceStream> DeviceConnection<S> {
    pub(crate) fn new(
        graph_end: S::GraphEnd,
        config: ConnectionConfig,
        find_devices: FindDevicesFn<S>,
    ) -> Self {
        Self {
            shared_stream: Arc::new(Mutex::new(SharedStream {
                stream: None,
                next_frame: S::resume_frame(&graph_end),
                highest_heard_frame: 0,
                unheard_frames: Frame::ZERO..Frame::ZERO,
                stream_number: 0,
                earlier_dropped_frames: 0,
            })),
            phase: DevicePhase::Closed(graph_end),
            config,
            find_devices,
            pending_events: VecDeque::new(),
            next_search_at: None,
            current_device: None,
            failed_devices: Vec::new(),
            reported_loss: None,
            is_end_reported: false,
            unheard_frames_at_end: None,
            next_lookup_at: None,
            lookup_delay: SEARCH_INTERVAL,
            was_chosen_listed_without_lookup: false,
            is_chosen_assumed_present: false,
            other_devices_seen: None,
            listed_devices: None,
        }
    }

    pub(crate) const fn shared_stream(&self) -> &Arc<Mutex<SharedStream<S>>> {
        &self.shared_stream
    }

    pub(crate) fn next_event(&mut self) -> Option<ConnectionEvent> {
        self.pending_events.pop_front()
    }

    pub(crate) const fn device(&self) -> Option<&OpenDevice> {
        match &self.phase {
            DevicePhase::Opened(device) | DevicePhase::Running { device, .. } => Some(device),
            DevicePhase::Closed(_) | DevicePhase::Ended(_) => None,
        }
    }

    pub(crate) fn state(&self) -> ConnectionState {
        match &self.phase {
            DevicePhase::Running {
                device,
                is_waiting: true,
                ..
            } => ConnectionState::WaitingForUser(device.clone()),
            DevicePhase::Running { device, .. } => ConnectionState::Running(device.clone()),
            DevicePhase::Ended(error) => ConnectionState::Ended((*error).into()),
            DevicePhase::Closed(_) | DevicePhase::Opened(_) => match &self.reported_loss {
                Some(error) => ConnectionState::Lost(error.clone()),
                None => ConnectionState::Opening,
            },
        }
    }

    pub(crate) fn devices(&self) -> &[ListedDevice] {
        self.listed_devices.as_deref().unwrap_or_default()
    }

    pub(crate) fn is_waiting_for_user(&self) -> bool {
        self.shared_stream
            .lock()
            .stream
            .as_ref()
            .is_some_and(S::is_waiting_for_user)
    }

    pub(crate) fn set_config(&mut self, config: ConnectionConfig, now: Instant) {
        let offset = config.latency_correction();
        let old_config = std::mem::replace(&mut self.config, config);
        if let Some(stream) = &mut self.shared_stream.lock().stream {
            stream.set_latency_offset(offset);
        }
        let is_fallback_changed = self.config.has_fallback != old_config.has_fallback;
        let is_device_changed = self.config.device != old_config.device;
        // What is open may be what would be opened again.
        let mut is_right_device = false;
        let mut is_chosen_open = false;
        let mut is_report_changed = false;
        // A device that fades out is opened again with the new configuration, which reports it.
        let is_fading = matches!(
            self.phase,
            DevicePhase::Running {
                fade_deadline: Some(_),
                ..
            }
        );
        if let DevicePhase::Opened(device) | DevicePhase::Running { device, .. } = &mut self.phase {
            let is_fallback = self.config.is_fallback(device.id.as_ref());
            is_report_changed = device.is_fallback != is_fallback;
            device.is_fallback = is_fallback;
            is_right_device = !is_fallback;
            is_chosen_open = !is_fallback && self.config.device.is_some();
        }
        if !self.config.is_same_stream(&old_config)
            || (is_device_changed && !is_chosen_open)
            || (is_fallback_changed && !is_right_device)
        {
            self.reopen(now);
            return;
        }
        // The app may have set them because the chosen device is there now, so also equal ones.
        self.restart_lookup(now);
        if is_report_changed && !is_fading {
            self.report_running();
        }
    }

    /// Looks for the best device again at the next poll, also among those that failed.
    pub(crate) fn reopen(&mut self, now: Instant) {
        self.failed_devices.clear();
        self.next_search_at = None;
        self.reset_lookup_delay();
        self.was_chosen_listed_without_lookup = false;
        self.is_chosen_assumed_present = false;
        self.other_devices_seen = None;
        match &self.phase {
            DevicePhase::Running { .. } => self.begin_fade_out(now),
            DevicePhase::Opened(_) => self.close_device(CloseReason::Done),
            DevicePhase::Closed(_) | DevicePhase::Ended(_) => {}
        }
    }

    /// Looks the chosen device up at the next search, however long it has been missing.
    fn reset_lookup_delay(&mut self) {
        self.next_lookup_at = None;
        self.lookup_delay = SEARCH_INTERVAL;
    }

    /// Looks the chosen device up, and tries it if nothing else plays, at the next poll.
    fn restart_lookup(&mut self, now: Instant) {
        self.reset_lookup_delay();
        self.next_search_at = None;
        let chosen = self.config.device.as_ref();
        for failed in &mut self.failed_devices {
            if chosen.is_some() && failed.identity.id.as_ref() == chosen {
                failed.retry_at = failed.retry_at.min(now);
            }
        }
    }

    /// Waits longer before the chosen device is looked up again, once for each lookup.
    fn delay_lookup(&mut self, now: Instant) {
        if self.next_lookup_at.is_none_or(|time| time <= now) {
            self.next_lookup_at = Some(now + self.lookup_delay);
            self.lookup_delay = self.lookup_delay.saturating_mul(2).min(MAX_LOOKUP_DELAY);
        }
    }

    pub(crate) fn poll(&mut self, now: Instant) -> Option<Instant> {
        if matches!(
            self.phase,
            DevicePhase::Opened(_) | DevicePhase::Running { .. }
        ) {
            if let Some(error) = self.check_for_loss(now) {
                self.handle_loss(error, now);
            } else if let Some(next) = self.advance_stream(now) {
                return Some(next);
            }
            if matches!(self.phase, DevicePhase::Closed(_)) {
                // Opening the next one can take long, so what happened to this one is told first.
                return Some(now);
            }
        }
        if matches!(self.phase, DevicePhase::Closed(_)) {
            return Some(self.find_and_open_device(now));
        }
        if let DevicePhase::Ended(error) = &self.phase {
            if self.is_end_reported {
                return None;
            }
            // The next call returns `None`, so that a loop that ends there reads this first.
            self.is_end_reported = true;
            let error = (*error).into();
            let unheard_frames = self
                .unheard_frames_at_end
                .take()
                .unwrap_or_else(|| self.empty_unheard_range());
            let event = ConnectionEvent::Ended {
                error,
                unheard_frames,
            };
            self.pending_events.push_back(event);
        }
        Some(now)
    }

    /// Does the next thing with the stream that is open, and returns when to look again. Returns
    /// `None` if the stream was closed.
    fn advance_stream(&mut self, now: Instant) -> Option<Instant> {
        match &self.phase {
            DevicePhase::Opened(_) => {
                self.start_device(now);
                self.device().map(|_| now + FADE_CHECK_INTERVAL)
            }
            DevicePhase::Running {
                fade_deadline: Some(fade_deadline),
                ..
            } => {
                let is_silent = self
                    .shared_stream
                    .lock()
                    .stream
                    .as_ref()
                    .is_none_or(S::is_silent);
                if !is_silent && now < *fade_deadline {
                    return Some(now + FADE_CHECK_INTERVAL);
                }
                self.close_device(CloseReason::Done);
                None
            }
            DevicePhase::Running { started_at, .. } => {
                if now.saturating_duration_since(*started_at) >= MAX_RETRY_DELAY {
                    self.clear_failures();
                } else if self.has_responded() {
                    // It is back, so nothing has to be interrupted for it.
                    let current = self.current_device.clone();
                    if let Some(failed) = current.and_then(|device| self.find_failure(&device)) {
                        failed.health = Health::Failed;
                    }
                }
                if self.next_search_at.is_none_or(|time| time <= now) {
                    self.next_search_at = Some(now + SEARCH_INTERVAL);
                    if self.should_switch_device(now) {
                        self.begin_fade_out(now);
                        self.next_search_at = None;
                        return Some(now + FADE_CHECK_INTERVAL);
                    }
                }
                let search_at = self.next_search_at.unwrap_or(now);
                Some(search_at.min(now + CHECK_INTERVAL))
            }
            DevicePhase::Closed(_) | DevicePhase::Ended(_) => None,
        }
    }

    /// Starts the device that is open.
    fn start_device(&mut self, now: Instant) {
        let DevicePhase::Opened(device) = &self.phase else {
            return;
        };
        let device = device.clone();
        let stream = take_stream(&self.shared_stream);
        let Some(stream) = stream else {
            // A backend panicked while it started, and the stream went with it.
            self.phase = DevicePhase::Ended(StopError::NotReturned);
            return;
        };
        let play_result = stream.play();
        self.shared_stream.lock().stream = Some(stream);
        match play_result {
            Err(error) => {
                if let Some(device) = self.current_device.clone() {
                    self.record_failure(device, now);
                }
                self.close_device(CloseReason::Done);
                let unheard_frames = self.empty_unheard_range();
                self.report_loss(error.into(), unheard_frames);
                // For the next one.
                self.next_search_at = None;
            }
            Ok(()) => {
                let is_waiting = self.is_waiting_for_user();
                // With a long buffer it asks less often.
                let buffer_duration = device.config.buffer_size.unwrap_or_default().get() as f64;
                let buffer_duration = buffer_duration / device.config.sample_rate.get();
                let buffer_duration =
                    Duration::try_from_secs_f64(buffer_duration).unwrap_or_default();
                self.phase = DevicePhase::Running {
                    device,
                    started_at: now,
                    stall_timer: StallTimer::new(
                        STALL_TIMEOUT.max(buffer_duration.saturating_mul(2)),
                    ),
                    fade_deadline: None,
                    is_waiting,
                };
                self.report_running();
            }
        }
    }

    /// Says that the device runs, or that it waits for the user.
    fn report_running(&mut self) {
        let DevicePhase::Running {
            device, is_waiting, ..
        } = &self.phase
        else {
            return;
        };
        let event = if *is_waiting {
            ConnectionEvent::WaitingForUser(device.clone())
        } else {
            ConnectionEvent::Running
        };
        self.pending_events.push_back(event);
    }

    /// Fades the sound out, to close the device after it.
    fn begin_fade_out(&mut self, now: Instant) {
        if let DevicePhase::Running { fade_deadline, .. } = &mut self.phase
            && fade_deadline.is_none()
        {
            *fade_deadline = Some(now + FADE_TIMEOUT);
            if let Some(stream) = &self.shared_stream.lock().stream {
                stream.fade_out();
            }
        }
    }

    /// Passes on what the device reported, and returns why it is gone, if it is.
    fn check_for_loss(&mut self, now: Instant) -> Option<ConnectionError> {
        let shared = Arc::clone(&self.shared_stream);
        let shared_stream = shared.lock();
        let stream = shared_stream.stream.as_ref()?;
        let mut loss = None;
        let is_waiting_for_user = stream.is_waiting_for_user();
        let mut has_changed = false;
        if let DevicePhase::Running {
            stall_timer,
            fade_deadline,
            is_waiting,
            ..
        } = &mut self.phase
        {
            if is_waiting_for_user {
                // The timer starts at its first poll, after this.
                if let Err(error) = stream.ask_to_play_again() {
                    loss = Some(error.into());
                }
            } else if stall_timer.poll(stream.callback_count(), now) && fade_deadline.is_none() {
                loss = Some(ConnectionError::Stalled);
            }
            // Asking again may have been enough.
            let waits_still = is_waiting_for_user && stream.is_waiting_for_user();
            has_changed = *is_waiting != waits_still;
            *is_waiting = waits_still;
        }
        // What it reported before it closed is still there to read.
        if stream.is_closed() {
            let error = DeviceError::new(DeviceErrorKind::Invalidated);
            loss = Some(error.into());
        }
        while let Some(event) = stream.next_event() {
            match event {
                Event::Lost(error) => loss = Some(error.into()),
                Event::Panicked => loss = Some(ConnectionError::Panicked),
                Event::Notice(error) if self.pending_events.len() < MAX_PENDING_EVENTS => {
                    self.pending_events
                        .push_back(ConnectionEvent::Notice(error));
                }
                Event::Notice(_) => {}
            }
        }
        drop(shared_stream);
        if has_changed && loss.is_none() {
            self.report_running();
        }
        loss
    }

    /// Closes a device that is gone.
    fn handle_loss(&mut self, error: ConnectionError, now: Instant) {
        if let DevicePhase::Running { started_at, .. } = &self.phase
            && now.saturating_duration_since(*started_at) >= MAX_RETRY_DELAY
        {
            self.clear_failures();
        }
        let Some(device) = self.current_device.clone() else {
            return;
        };
        if self.config.device.is_some() && device.id == self.config.device {
            self.other_devices_seen = None;
        }
        if self.has_responded() {
            self.record_loss(device, now);
        } else {
            let failed = self.record_failure(device, now);
            if error == ConnectionError::Stalled {
                failed.health = Health::Unresponsive;
            }
        }
        self.next_search_at = None;
        let has_worked = self.has_responded();
        let unheard_frames = self
            .shared_stream
            .lock()
            .stream
            .as_ref()
            .map(S::unheard_frames);
        let unheard_frames = unheard_frames.unwrap_or_else(|| self.empty_unheard_range());
        // A device that worked is gone, so the chosen one may be back, or is it, and is opened at
        // once.
        if has_worked {
            self.reset_lookup_delay();
        }
        self.close_device(CloseReason::Lost);
        if matches!(self.phase, DevicePhase::Ended(_)) {
            self.unheard_frames_at_end = Some(unheard_frames);
        } else {
            self.report_loss(error, unheard_frames);
        }
    }

    /// An empty range at the frame the sound goes on from.
    fn empty_unheard_range(&self) -> Range<Frame> {
        let next_frame = Frame::new(self.shared_stream.lock().next_frame);
        next_frame..next_frame
    }

    /// Closes the device, and keeps what it played or recorded with.
    fn close_device(&mut self, reason: CloseReason) {
        let Some(stream) = take_stream_to_close(&self.shared_stream, reason) else {
            // A backend panicked while it closed, and the stream went with it.
            self.phase = DevicePhase::Ended(StopError::NotReturned);
            return;
        };
        let taken_at = Frame::new(self.shared_stream.lock().next_frame);
        let (stopped, dropped_frames) = stream.stop();
        let mut shared_stream = self.shared_stream.lock();
        shared_stream.earlier_dropped_frames += dropped_frames;
        match stopped {
            Ok(graph_end) => {
                shared_stream.next_frame = S::resume_frame(&graph_end);
                // A callback can still run while the stream stops. Nobody hears it either.
                let stopped_at = Frame::new(shared_stream.next_frame);
                if stopped_at > taken_at {
                    let unheard = shared_stream.unheard_frames.clone();
                    let goes_on = !unheard.is_empty() && unheard.end == taken_at;
                    let start = if goes_on { unheard.start } else { taken_at };
                    shared_stream.unheard_frames = start..stopped_at;
                }
                self.phase = DevicePhase::Closed(graph_end);
            }
            Err(error) => self.phase = DevicePhase::Ended(error),
        }
    }

    fn report_loss(&mut self, error: ConnectionError, unheard_frames: Range<Frame>) {
        let is_ended = matches!(self.phase, DevicePhase::Ended(_));
        if !is_ended && self.reported_loss.as_ref() != Some(&error) {
            self.pending_events.push_back(ConnectionEvent::Lost {
                error: error.clone(),
                unheard_frames,
            });
            self.reported_loss = Some(error);
        }
    }

    /// Returns `true` if the device that is open runs and has asked for something.
    fn has_responded(&self) -> bool {
        let callback_count = self
            .shared_stream
            .lock()
            .stream
            .as_ref()
            .map(S::callback_count);
        matches!(self.phase, DevicePhase::Running { .. }) && callback_count > Some(0)
    }

    /// Notes that a device was lost after it worked.
    fn record_loss(&mut self, device: DeviceIdentity, now: Instant) {
        let loss_count = self.find_or_add_failure(&device, now).loss_count;
        let failed = if loss_count == 0 {
            // It is opened again at once, since the time of its next try is over, and what it did
            // before it worked does not count.
            let failed = self.find_or_add_failure(&device, now);
            failed.failure_count = 0;
            failed
        } else {
            self.record_failure(device, now)
        };
        failed.loss_count = loss_count.saturating_add(1);
        failed.health = if failed.loss_count <= MAX_INTERRUPTING_LOSSES {
            Health::MayInterrupt
        } else {
            Health::Failed
        };
    }

    /// Notes that a device did not open or did nothing, and returns what is known of it.
    fn record_failure(&mut self, device: DeviceIdentity, now: Instant) -> &mut FailedDevice {
        let failed = self.find_or_add_failure(&device, now);
        let delay = FIRST_RETRY_DELAY.saturating_mul(1 << failed.failure_count.min(8));
        failed.retry_at = now + delay.min(MAX_RETRY_DELAY);
        failed.failure_count = failed.failure_count.saturating_add(1);
        if self.config.device.is_some() && device.id == self.config.device {
            self.delay_lookup(now);
        }
        // Found again, since the borrow of it ended.
        self.find_or_add_failure(&device, now)
    }

    fn find_or_add_failure(&mut self, device: &DeviceIdentity, now: Instant) -> &mut FailedDevice {
        let mut failures = self.failed_devices.iter();
        let known_index = failures.position(|failed| failed.identity.is_same(device));
        let index = known_index.unwrap_or_else(|| {
            self.failed_devices.push(FailedDevice {
                identity: device.clone(),
                loss_count: 0,
                failure_count: 0,
                retry_at: now,
                health: Health::Failed,
                unreported_error: None,
            });
            self.failed_devices.len() - 1
        });
        &mut self.failed_devices[index]
    }

    fn find_failure(&mut self, device: &DeviceIdentity) -> Option<&mut FailedDevice> {
        let mut failures = self.failed_devices.iter_mut();
        failures.find(|failed| failed.identity.is_same(device))
    }

    /// The device that is open works.
    fn clear_failures(&mut self) {
        if let Some(device) = &self.current_device {
            self.failed_devices
                .retain(|failed| !failed.identity.is_same(device));
        }
    }

    /// Returns the devices there are now. One that failed and is gone can be tried when it is back.
    fn list_devices(&mut self, now: Instant) -> Vec<(DeviceIdentity, OpenDeviceFn<S>)> {
        let mut devices: Vec<(DeviceIdentity, OpenDeviceFn<S>)> = Vec::new();
        let chosen = self.config.device.as_ref();
        // Looking a device up can cost much, so not for the one that runs, and less and less
        // often for one that stays missing.
        let is_chosen_open =
            chosen.is_some() && self.device().is_some_and(|open| !open.is_fallback);
        let is_looked_up = !is_chosen_open && self.next_lookup_at.is_none_or(|time| time <= now);
        let chosen = chosen.filter(|_| is_looked_up);
        let find_devices = &mut self.find_devices;
        // A search that panics finds nothing. The panic's message says what it was.
        let found = tutti_rt_panic::catch(|| find_devices(chosen));
        for FoundDevice {
            id,
            name,
            open_stream,
        } in found.unwrap_or_default()
        {
            let same_named = devices.iter().filter(|(device, _)| device.name == name);
            let index = same_named.count();
            devices.push((DeviceIdentity { id, name, index }, open_stream));
        }
        let kept = self.update_lookup(&devices, is_looked_up, now);
        self.store_listed_devices(&devices, kept);
        if self.config.device.is_some() {
            // The chosen one before the others, which are out without a fallback.
            let chosen = self.config.device.as_ref();
            devices.sort_by_key(|(device, _)| device.id.as_ref() != chosen);
            if !self.config.has_fallback {
                devices.retain(|(device, _)| device.id.as_ref() == chosen);
            }
        }
        let current = self
            .current_device
            .as_ref()
            .filter(|_| self.device().is_some());
        // While a device runs, an empty list only says that the system does not list any now.
        if !devices.is_empty() || current.is_none() {
            let chosen = self.config.device.as_ref();
            let is_chosen_assumed_present = self.is_chosen_assumed_present;
            self.failed_devices.retain(|failed| {
                if is_chosen_assumed_present && failed.identity.id.as_ref() == chosen {
                    return true;
                }
                let mut listed = devices.iter();
                // Nor may the one that runs be listed.
                current.is_some_and(|current| failed.identity.is_same(current))
                    || listed.any(|(found, _)| failed.identity.is_same(found))
            });
        }
        devices
    }

    /// Says when to look the chosen device up again after a search, and returns it if it is to
    /// stay in the list although this search did not ask for it.
    fn update_lookup(
        &mut self,
        devices: &[(DeviceIdentity, OpenDeviceFn<S>)],
        is_looked_up: bool,
        now: Instant,
    ) -> Option<ListedDevice> {
        self.is_chosen_assumed_present = false;
        let chosen = self.config.device.clone()?;
        let is_chosen = |id: Option<&DeviceId>| id == Some(&chosen);
        let is_found = devices
            .iter()
            .any(|(device, _)| is_chosen(device.id.as_ref()));

        // A device that is plugged in may be the chosen one, or come with it. Only searches without
        // a lookup are compared, as a lookup may list what they do not.
        if !is_looked_up {
            let others = devices
                .iter()
                .filter(|(device, _)| !is_chosen(device.id.as_ref()))
                .map(|(device, _)| {
                    let DeviceIdentity { id, name, .. } = device.clone();
                    ListedDevice { id, name }
                });
            if let Some(seen) = &mut self.other_devices_seen {
                // One that only comes and goes, as a program that records, is new once.
                let new: Vec<_> = others.filter(|device| !seen.contains(device)).collect();
                if !new.is_empty() {
                    seen.extend(new);
                    self.restart_lookup(now);
                }
            } else {
                self.other_devices_seen = Some(others.collect());
            }
        }

        let is_known_to_fail = self
            .failed_devices
            .iter()
            .any(|failed| is_chosen(failed.identity.id.as_ref()));
        // One that was not there is there, and is tried as a new one.
        if is_looked_up && is_found && !is_known_to_fail {
            self.reset_lookup_delay();
            self.other_devices_seen = None;
        }
        let failed = self
            .failed_devices
            .iter()
            .find(|failed| is_chosen(failed.identity.id.as_ref()));
        if is_looked_up {
            // One that is not to be tried now is not looked for all the time either.
            if !is_found || failed.is_some_and(|failed| failed.health != Health::MayInterrupt) {
                self.delay_lookup(now);
            }
            return None;
        }
        if self.device().is_some_and(|open| !open.is_fallback) {
            return None;
        }
        // One that the search lists by itself is gone when the search does not.
        let was_listed_without_lookup =
            std::mem::replace(&mut self.was_chosen_listed_without_lookup, is_found);
        if is_found || was_listed_without_lookup {
            return None;
        }
        let failed = failed?;
        let DeviceIdentity { id, name, .. } = failed.identity.clone();
        self.is_chosen_assumed_present = true;
        // It cannot be tried before it is looked up.
        if let Some(next_lookup_at) = self.next_lookup_at {
            for failed in &mut self.failed_devices {
                if failed.identity.id == id {
                    failed.retry_at = failed.retry_at.max(next_lookup_at);
                }
            }
        }
        Some(ListedDevice { id, name })
    }

    /// Keeps the list of the devices, and says when it has changed.
    fn store_listed_devices(
        &mut self,
        devices: &[(DeviceIdentity, OpenDeviceFn<S>)],
        kept: Option<ListedDevice>,
    ) {
        let mut listed: Vec<ListedDevice> = Vec::new();
        for (device, _) in devices {
            // A search may give one twice, as the default one and in the list.
            let is_known = device.id.is_some() && listed.iter().any(|one| one.id == device.id);
            if !is_known {
                let DeviceIdentity { id, name, .. } = device.clone();
                listed.push(ListedDevice { id, name });
            }
        }
        // The chosen one that runs was not looked up, so it may not be among them.
        if let Some(open) = self.device().filter(|open| !open.is_fallback)
            && self.config.device.is_some()
            && !listed.iter().any(|one| one.id == open.id)
        {
            let (id, name) = (open.id.clone(), open.name.clone());
            listed.push(ListedDevice { id, name });
        }
        listed.extend(kept);
        let old = self.listed_devices.as_deref();
        let is_changed = old.is_some_and(|old| !has_same_devices(old, &listed));
        self.listed_devices = Some(listed);
        let event = ConnectionEvent::DevicesChanged;
        if is_changed && !self.pending_events.contains(&event) {
            self.pending_events.push_back(event);
        }
    }

    /// Returns `true` if there is a better device to try than the one that runs.
    fn should_switch_device(&mut self, now: Instant) -> bool {
        let devices = self.list_devices(now);
        let Some(current) = &mut self.current_device else {
            return false;
        };
        let position = devices
            .iter()
            .position(|(found, _)| found.is_same(current))
            // One before it with the same name may be gone.
            .or_else(|| {
                let has_no_id = |device: &DeviceIdentity| device.id.is_none();
                let position = devices.iter().rposition(|(found, _)| {
                    has_no_id(found) && has_no_id(current) && found.name == current.name
                })?;
                current.index = devices[position].0.index;
                Some(position)
            });
        // Some systems do not list a device that is in use. That says nothing about the others.
        let mut better_devices = devices[..position.unwrap_or(0)].iter();
        better_devices.any(|(found, _)| match self.find_failure(found) {
            None => true,
            Some(failed) if failed.retry_at <= now && failed.health == Health::MayInterrupt => {
                // It interrupts once.
                failed.health = Health::Failed;
                true
            }
            Some(_) => false,
        })
    }

    /// Opens the best device that opens, if it is time to look, and returns when to look again.
    fn find_and_open_device(&mut self, now: Instant) -> Instant {
        let mut retry_times = self.failed_devices.iter().map(|failed| failed.retry_at);
        let is_retry_due = retry_times.any(|time| time <= now);
        if is_retry_due || self.next_search_at.is_none_or(|time| time <= now) {
            self.next_search_at = Some(now + SEARCH_INTERVAL);
            if self.open_first_available(now) {
                return now;
            }
        }
        let retry_times = self.failed_devices.iter().map(|failed| failed.retry_at);
        retry_times.chain(self.next_search_at).min().unwrap_or(now)
    }

    /// Opens the best device that opens, and returns whether one did.
    fn open_first_available(&mut self, now: Instant) -> bool {
        let devices = self.list_devices(now);
        if devices.is_empty() {
            // The reason that the chosen one did not open for stands.
            if !self.is_chosen_assumed_present {
                let unheard_frames = self.empty_unheard_range();
                self.report_loss(ConnectionError::NoDevice, unheard_frames);
            }
            return false;
        }
        let identities: Vec<DeviceIdentity> =
            devices.iter().map(|(device, _)| device.clone()).collect();
        let mut devices: Vec<_> = devices.into_iter().enumerate().collect();
        devices.sort_by_key(|(_, (device, _))| {
            let failed = self.find_failure(device);
            failed.is_some_and(|failed| failed.health == Health::Unresponsive)
        });
        // The best device that did not open now, and the best one that was not tried.
        let mut best_error: Option<(usize, ConnectionError)> = None;
        let mut best_skipped_position = None;
        for (position, (device, open_stream)) in devices {
            let failed = self.find_failure(&device);
            if failed.is_some_and(|failed| failed.retry_at > now) {
                best_skipped_position =
                    Some(best_skipped_position.map_or(position, |best: usize| best.min(position)));
                continue;
            }
            match self.open_device(device.clone(), open_stream, &identities[..position]) {
                Ok(()) => return true,
                Err(error) => {
                    self.record_failure(device, now).unreported_error = Some(error.clone());
                    if best_error.as_ref().is_none_or(|(best, _)| position < *best) {
                        best_error = Some((position, error));
                    }
                }
            }
        }
        if let Some((position, error)) = best_error {
            // The reason of a better one that waits for its next try still stands.
            let is_best = best_skipped_position.is_none_or(|skipped| position < skipped);
            if is_best || self.reported_loss.is_none() {
                let unheard_frames = self.empty_unheard_range();
                self.report_loss(error, unheard_frames);
            }
        }
        false
    }

    /// Opens `device`. The ones in `better_devices` are listed before it.
    fn open_device(
        &mut self,
        device: DeviceIdentity,
        open_stream: OpenDeviceFn<S>,
        better_devices: &[DeviceIdentity],
    ) -> Result<(), ConnectionError> {
        let DevicePhase::Closed(graph_end) = self.take_phase() else {
            unreachable!("a device is opened while there is none");
        };
        match open_stream(graph_end, &self.config) {
            Ok((mut stream, config)) => {
                stream.set_latency_offset(self.config.latency_correction());
                {
                    let mut shared_stream = self.shared_stream.lock();
                    shared_stream.stream = Some(stream);
                    shared_stream.stream_number += 1;
                }
                for failed in &mut self.failed_devices {
                    if let Some(error) = failed.unreported_error.take()
                        && better_devices
                            .iter()
                            .any(|better| failed.identity.is_same(better))
                    {
                        let DeviceIdentity { id, name, .. } = failed.identity.clone();
                        let event = ConnectionEvent::NotOpened { name, id, error };
                        self.pending_events.push_back(event);
                    }
                }
                self.reported_loss = None;
                self.current_device = Some(device.clone());
                let DeviceIdentity { id, name, .. } = device;
                let is_fallback = self.config.is_fallback(id.as_ref());
                let device = OpenDevice {
                    name,
                    id,
                    config,
                    is_fallback,
                };
                self.phase = DevicePhase::Opened(device.clone());
                self.pending_events
                    .push_back(ConnectionEvent::Opened(device));
                Ok(())
            }
            Err(failure) => {
                let OpenFailure { error, graph_end } = *failure;
                self.phase = DevicePhase::Closed(graph_end);
                Err(error)
            }
        }
    }

    fn take_phase(&mut self) -> DevicePhase<S::GraphEnd> {
        std::mem::replace(&mut self.phase, DevicePhase::Ended(StopError::NotReturned))
    }

    /// Fades the sound out, closes the device and returns what it played or recorded with.
    pub(crate) fn stop(mut self) -> Result<S::GraphEnd, StopError> {
        if matches!(self.phase, DevicePhase::Running { .. }) {
            // With the stream in its place: a clock goes on reading it while it fades, and what
            // the fade plays is not counted as unheard.
            let shared_stream = &self.shared_stream;
            if let Some(stream) = &shared_stream.lock().stream {
                stream.fade_out();
            }
            wait_until(|| {
                let shared_stream = shared_stream.lock();
                let stream = shared_stream.stream.as_ref();
                stream.is_none_or(|stream| stream.is_silent() || stream.is_closed())
            });
        }
        if matches!(
            self.phase,
            DevicePhase::Opened(_) | DevicePhase::Running { .. }
        ) {
            // It may have gone while it faded, or before that and unnoticed.
            let reason = match self.check_for_loss(Instant::now()) {
                Some(_) => CloseReason::Lost,
                None => CloseReason::Done,
            };
            self.close_device(reason);
        }
        match self.take_phase() {
            DevicePhase::Closed(graph_end) => Ok(graph_end),
            DevicePhase::Ended(error) => Err(error),
            DevicePhase::Opened(_) | DevicePhase::Running { .. } => Err(StopError::NotReturned),
        }
    }
}

/// Whether both lists have the same devices. Systems list them in an order that can change from one
/// time to the next.
fn has_same_devices(one: &[ListedDevice], other: &[ListedDevice]) -> bool {
    let count = |list: &[ListedDevice], device: &ListedDevice| {
        list.iter().filter(|listed| *listed == device).count()
    };
    one.len() == other.len()
        && one
            .iter()
            .all(|device| count(one, device) == count(other, device))
}

/// Waits until it is so, for a device that goes on, or for [`FADE_TIMEOUT`].
fn wait_until(condition: impl Fn() -> bool) {
    // The web has one thread, which cannot wait.
    if cfg!(target_arch = "wasm32") {
        return;
    }
    let deadline = Instant::now() + FADE_TIMEOUT;
    while !condition() && Instant::now() < deadline {
        std::thread::sleep(FADE_CHECK_INTERVAL);
    }
}

impl<S: DeviceStream> Drop for DeviceConnection<S> {
    fn drop(&mut self) {
        // Not left to a clock, which can live longer.
        drop(take_stream_to_close(&self.shared_stream, CloseReason::Done));
    }
}
