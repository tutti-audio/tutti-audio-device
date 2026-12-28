//! An inlet that is fed by whichever device there is.

use crate::connection::{
    self, DeviceConnection, DeviceStream, FoundDevice, OpenFailure, OpenResult, SharedStream,
};
use crate::{
    ConnectionConfig, ConnectionError, ConnectionEvent, ConnectionState, DeviceError, DeviceId,
    Event, Input, InputDevice, InputStatus, ListedDevice, OpenDevice, OutputClock, StopError,
};
use core::fmt;
use std::sync::Arc;
use tutti_buffers::ChannelMap;
use tutti_graph::{Float, Frame, SampleRate, Samples, Seconds};
use tutti_nodes_inlet::{FollowReadings, FollowingInlet, InletPositions, InletWriter};
use tutti_rt_lock::Mutex;
use web_time::Instant;

/// A microphone or line input of a graph, which stays while devices come and go.
///
/// An [`Input`] is one open device. An `InputConnection` opens one, notices when it is gone, opens
/// the next, and changes to a better one when it is plugged in. The inlet of the graph is silent
/// while there is none.
///
/// It works as an [`OutputConnection`](crate::OutputConnection) does: a function gives the devices,
/// the best first, and the same rules say which one records, the chosen one among them. A device at
/// another sample rate than the inlet's is converted.
///
/// Without [`ConnectionConfig::channels`] the inlet gets the first channels of the device. A device
/// with only one is recorded on all channels of the inlet, and one with fewer than the inlet has
/// does not fit.
///
/// # Examples
///
/// Recording from `devices` until the program ends:
///
/// ```no_run
/// use std::thread;
/// use tutti_audio_device::tutti_graph::Samples;
/// use tutti_audio_device::tutti_nodes_inlet::InletWriter;
/// use tutti_audio_device::web_time::Instant;
/// use tutti_audio_device::{ConnectionConfig, DeviceId, InputConnection, InputDevice};
///
/// fn record<D: InputDevice + 'static>(
///     writer: InletWriter<f32>,
///     max_block: Samples,
///     devices: impl FnMut(Option<&DeviceId>) -> Vec<D> + Send + 'static,
/// ) {
///     let config = ConnectionConfig::new();
///     let mut connection = InputConnection::new(writer, max_block, config, devices);
///     while let Some(next) = connection.poll(Instant::now()) {
///         while let Some(event) = connection.next_event() {
///             println!("{event:?}");
///         }
///         thread::park_timeout(next.saturating_duration_since(Instant::now()));
///     }
/// }
/// ```
pub struct InputConnection<F: Float> {
    connection: DeviceConnection<Input<F>>,
    positions: InletPositions,
}

impl<F: Float + rubato::Sample> InputConnection<F> {
    /// Creates a connection that opens its first device at the first [`poll`](Self::poll).
    ///
    /// `max_block` is the largest number of frames that the graph of the inlet renders at once
    /// (its `max_block`). A device is asked for that many at a time without a
    /// [buffer size](ConnectionConfig::buffer_size).
    ///
    /// `find_devices` is called on the thread that polls, which it may block. A search that panics
    /// finds no device.
    #[must_use]
    pub fn new<D, I>(
        writer: InletWriter<F>,
        max_block: Samples,
        config: ConnectionConfig,
        mut find_devices: impl FnMut(Option<&DeviceId>) -> I + Send + 'static,
    ) -> Self
    where
        D: InputDevice + 'static,
        I: IntoIterator<Item = D>,
    {
        let find_devices = move |chosen: Option<&DeviceId>| {
            let to_found_device = |device: D| FoundDevice {
                id: device.input_id(),
                name: device.to_string(),
                open_stream: Box::new(move |writer, config: &ConnectionConfig| {
                    open_input(&device, writer, config, max_block)
                }),
            };
            find_devices(chosen)
                .into_iter()
                .map(to_found_device)
                .collect()
        };
        Self {
            positions: writer.positions(),
            connection: DeviceConnection::new(writer, config, Box::new(find_devices)),
        }
    }
}

impl<F: Float> InputConnection<F> {
    /// Does what there is to do at `now`, and returns when to call it again. Returns `None` after
    /// it has reported that the connection [ended](ConnectionEvent::Ended).
    ///
    /// See [`OutputConnection::poll`](crate::OutputConnection::poll).
    #[must_use = "it says when to poll again"]
    pub fn poll(&mut self, now: Instant) -> Option<Instant> {
        self.connection.poll(now)
    }

    /// Returns the next thing that happened, or `None` if there is nothing to read.
    #[must_use]
    pub fn next_event(&mut self) -> Option<ConnectionEvent> {
        self.connection.next_event()
    }

    /// Returns `true` while the browser holds the recording back until the user does something.
    ///
    /// It is as for [`OutputConnection`](crate::OutputConnection::is_waiting_for_user).
    #[must_use]
    pub fn is_waiting_for_user(&self) -> bool {
        self.connection.is_waiting_for_user()
    }

    /// Returns the device that is open.
    #[must_use]
    pub const fn device(&self) -> Option<&OpenDevice> {
        self.connection.device()
    }

    /// Returns where the connection is: opening, running, without a device or over.
    ///
    /// It changes in [`poll`](Self::poll), and in [`set_config`](Self::set_config) and
    /// [`reopen`](Self::reopen) when they close a device.
    #[must_use]
    pub fn state(&self) -> ConnectionState {
        self.connection.state()
    }

    /// Returns the devices that the last search found, in the order of the search.
    ///
    /// All of them, also those that the [`ConnectionConfig`] leaves out. A change after the first
    /// search is reported as [`ConnectionEvent::DevicesChanged`]. The search runs at a
    /// [`poll`](Self::poll), at least every two seconds.
    #[must_use]
    pub fn devices(&self) -> &[ListedDevice] {
        self.connection.devices()
    }

    /// Returns how many recorded frames were lost, because the inlet had no room for them or its
    /// node was gone.
    ///
    /// It counts frames of the inlet from all devices since the connection was made, and only
    /// grows. [`InputStatus::dropped_frames`] has the count of the open device alone. The silence
    /// that the inlet played because no sound had come is not in it.
    #[must_use]
    pub fn losses(&self) -> Samples {
        let shared_stream = self.connection.shared_stream().lock();
        let stream = shared_stream.stream.as_ref();
        let dropped_frames = stream.map_or(0, DeviceStream::dropped_frames);
        Samples::saturating_from(shared_stream.earlier_dropped_frames + dropped_frames)
    }

    /// Returns a clock that says which frame was recorded when.
    #[must_use]
    pub fn clock(&self) -> InputClock
    where
        F: 'static,
    {
        InputClock {
            stream: Arc::clone(self.connection.shared_stream()) as Arc<dyn ReadInput>,
            positions: self.positions.clone(),
        }
    }

    /// Changes the configuration, and opens the device again with it if it has to, at the calls of
    /// [`poll`](Self::poll) that come next.
    pub fn set_config(&mut self, config: ConnectionConfig, now: Instant) {
        self.connection.set_config(config, now);
    }

    /// Opens the best device again, also if it is the one that records or one that did not open.
    ///
    /// See [`OutputConnection::reopen`](crate::OutputConnection::reopen).
    pub fn reopen(&mut self, now: Instant) {
        self.connection.reopen(now);
    }

    /// Closes the device and returns the writer.
    ///
    /// # Errors
    ///
    /// Those of [`Input::stop`]. After [`ConnectionEvent::Ended`], the reason it ended.
    pub fn stop(self) -> Result<InletWriter<F>, StopError> {
        self.connection.stop()
    }
}

impl<F: Float> fmt::Debug for InputConnection<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InputConnection")
            .field("device", &self.device())
            .finish_non_exhaustive()
    }
}

/// Opens `device` for all channels of the inlet.
fn open_input<F: Float + rubato::Sample>(
    device: &impl InputDevice,
    writer: InletWriter<F>,
    config: &ConnectionConfig,
    max_block: Samples,
) -> OpenResult<Input<F>> {
    let graph_rate = writer.sample_rate();
    let inlet_channels = writer.map().channels();
    let settings = device
        .input_config(Some(graph_rate))
        .map_err(ConnectionError::from)
        .and_then(|mut stream_config| {
            config.check_sample_rate(&stream_config, graph_rate)?;
            config.set_buffer_size(&mut stream_config, graph_rate, max_block);
            let device_channel_count = stream_config.channels.channels();
            let channels = match config.check_channels(inlet_channels)? {
                Some(chosen) => {
                    connection::ensure_channels(&mut stream_config, chosen);
                    chosen.to_vec()
                }
                None if device_channel_count.count() == 1 => vec![0; inlet_channels.count()],
                None => (0..u16::from(device_channel_count.min(inlet_channels))).collect(),
            };
            if channels.len() != inlet_channels.count() {
                return Err(ConnectionError::ChannelMismatch {
                    device: connection::to_channel_count(&channels),
                    graph: inlet_channels,
                });
            }
            Ok((stream_config, channels))
        });
    let (stream_config, channels) = match settings {
        Ok(settings) => settings,
        Err(error) => return Err(OpenFailure::new(error, writer)),
    };
    match Input::open_resampled(device, stream_config, &channels, writer) {
        Ok(input) => {
            let opened_config = input.config();
            Ok((input, opened_config))
        }
        Err(refused) => {
            let error = connection::to_connection_error(refused.kind());
            Err(OpenFailure::new(error, refused.into_inner()))
        }
    }
}

impl<F: Float> DeviceStream for Input<F> {
    type GraphEnd = InletWriter<F>;

    fn play(&self) -> Result<(), DeviceError> {
        Self::play(self)
    }

    fn stop(self) -> (Result<InletWriter<F>, StopError>, u64) {
        self.stop_and_count()
    }

    fn is_closed(&self) -> bool {
        Self::is_closed(self)
    }

    fn next_event(&self) -> Option<Event> {
        Self::next_event(self)
    }

    fn callback_count(&self) -> u64 {
        self.status().callbacks
    }

    fn is_waiting_for_user(&self) -> bool {
        Self::is_waiting_for_user(self)
    }

    fn ask_to_play_again(&self) -> Result<(), DeviceError> {
        Self::play(self)
    }

    fn dropped_frames(&self) -> u64 {
        self.status().dropped_frames
    }

    // A recording that ends is not heard, so there is nothing to fade.
    fn fade_out(&self) {}

    fn is_silent(&self) -> bool {
        true
    }

    fn set_latency_offset(&mut self, offset: Seconds) {
        Self::set_latency_offset(self, offset);
    }
}

/// The inlet of a graph that an [`InputConnection`] records into, with sizes that fit a
/// configuration. It comes from [`ConnectionConfig::input_inlet`].
#[non_exhaustive]
pub struct InputInlet<F: Float + rubato::Sample> {
    /// The node to add to the graph.
    pub inlet: FollowingInlet<F>,
    /// What to give [`InputConnection::new`].
    pub writer: InletWriter<F>,
    /// What the node counts.
    pub readings: FollowReadings,
}

impl<F: Float + rubato::Sample> fmt::Debug for InputInlet<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InputInlet").finish_non_exhaustive()
    }
}

impl ConnectionConfig {
    /// Creates the inlet for an input with this configuration, in a graph that renders at most
    /// `max_block` frames at once at `sample_rate`.
    ///
    /// The inlet is mono, or has as many channels as [`channels`](Self::channels) chooses, so
    /// without them it records the first channel of the device. A list that no device can have
    /// gives a mono inlet, and no device is opened with it. The inlet holds enough to ride out the
    /// difference between the two clocks and the bursts of the device, whose
    /// [buffer size](Self::buffer_size) is taken to be `max_block` if none is set.
    ///
    /// # Examples
    ///
    /// ```
    /// use tutti_audio_device::ConnectionConfig;
    /// use tutti_audio_device::tutti_graph::{SampleRate, Samples};
    ///
    /// let parts = ConnectionConfig::new()
    ///     .channels([2, 3])
    ///     .input_inlet::<f32>(Samples::new(512), SampleRate::HZ_48000);
    /// assert_eq!(parts.writer.map().channels().count(), 2);
    /// ```
    #[must_use]
    pub fn input_inlet<F: Float + rubato::Sample>(
        &self,
        max_block: Samples,
        sample_rate: SampleRate,
    ) -> InputInlet<F> {
        let buffer_size = self.buffer_size.unwrap_or(max_block);
        // Twice what each side should move at once, for devices with larger buffers. No device
        // has a second in a buffer, but saved settings can say anything.
        let second = Seconds::new(1.0).to_samples_ceil(sample_rate);
        let target = (buffer_size.min(second) + max_block) * 2;
        let chosen = self.chosen_channels();
        // A list that no device can have is refused when one is opened.
        let chosen = chosen.filter(|chosen| connection::can_be_chosen(chosen));
        let channels = match chosen.map(connection::to_channel_count) {
            None => ChannelMap::MONO,
            Some(count) if count.count() == 1 => ChannelMap::MONO,
            Some(count) if count.count() == 2 => ChannelMap::STEREO,
            Some(count) => ChannelMap::Discrete(count),
        };
        let (inlet, writer, readings) =
            FollowingInlet::new(channels, target * 4, sample_rate, target);
        InputInlet {
            inlet,
            writer,
            readings,
        }
    }
}

/// How far apart, in seconds, the moments are at which [`InputClock::delay_behind`] looks.
const DELAY_SEARCH_STEP: f64 = 0.01;

/// What a clock reads, whatever the float of the graph.
trait ReadInput: Send + Sync {
    fn status(&self) -> Option<InputStatus>;
}

impl<F: Float> ReadInput for Mutex<SharedStream<Input<F>>> {
    fn status(&self) -> Option<InputStatus> {
        self.lock().stream.as_ref().map(Input::status)
    }
}

/// Says which frame was recorded when, whichever device an [`InputConnection`] records from.
///
/// It comes from [`InputConnection::clock`]. All clones are one clock. A clock can be read on any
/// thread but the audio thread, and does not keep the device open.
#[derive(Clone)]
pub struct InputClock {
    stream: Arc<dyn ReadInput>,
    positions: InletPositions,
}

impl InputClock {
    /// Returns the counts and timings of the device that is open, or `None` if none is.
    ///
    /// Its frames begin again with each device. [`InputStatus::inlet_frame`] gives the number
    /// that the inlet has for one, which goes on.
    #[must_use]
    pub fn status(&self) -> Option<InputStatus> {
        self.stream.status()
    }

    /// Returns the frame of the graph at which the inlet plays what was recorded at `at`.
    ///
    /// A recording comes into the graph late: the device takes time to bring it, and it waits in
    /// the inlet. A tap behind the inlet stamps it with this frame, so this is where to find it.
    ///
    /// The answer is worked out from what the inlet played last, so ask while it is recent. It is
    /// as exact as the times that the devices report, which
    /// [`ConnectionConfig::latency_offset`](crate::ConnectionConfig::latency_offset) can correct.
    /// For a moment that the inlet has not played yet it is a guess.
    ///
    /// Returns `None`:
    ///
    /// - until the device has brought the moment, and if it does not say when it recorded,
    /// - until the inlet has played something from the device that is open,
    /// - for a moment before that device was opened, and if none is open,
    /// - if the inlet ran out of sound between the moment and what it played last, or never played
    ///   the moment,
    /// - for a moment before frames were dropped. See [`InputStatus::inlet_frame`].
    ///
    /// # Examples
    ///
    /// A singer hears frame `start` of the song. This is the frame at which a tap has what was sung
    /// at that moment:
    ///
    /// ```no_run
    /// use tutti_audio_device::tutti_graph::Frame;
    /// use tutti_audio_device::{InputClock, OutputClock};
    ///
    /// fn recorded_with(output: &OutputClock, input: &InputClock, start: Frame) -> Option<Frame> {
    ///     input.graph_frame_at(output.heard_at(start)?)
    /// }
    /// ```
    ///
    /// The distance from `start` to that frame is how far the recording has to move back.
    #[must_use]
    pub fn graph_frame_at(&self, at: Instant) -> Option<Frame> {
        self.status()?.graph_frame_at(at, self.positions.latest()?)
    }

    /// Returns how much later the inlet plays a moment than the speakers of `output` do, which is
    /// how far a recording of it has to move back to line up with what was heard.
    ///
    /// It is measured on the newest moment that the device has brought, within the last second of
    /// what `output` rendered. Returns `None` until there is one, and if either clock has no device
    /// or no times. The reasons of [`graph_frame_at`](Self::graph_frame_at) apply.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::tutti_graph::Frame;
    /// use tutti_audio_device::{InputClock, OutputClock};
    ///
    /// /// Where a tap has what was sung while `start` was heard.
    /// fn recorded_with(input: &InputClock, output: &OutputClock, start: Frame) -> Option<Frame> {
    ///     Some(start + input.delay_behind(output)?)
    /// }
    /// ```
    #[must_use]
    pub fn delay_behind(&self, output: &OutputClock) -> Option<Samples> {
        let input = self.status()?;
        let position = self.positions.latest()?;
        let output = output.status()?;
        let step = (output.sample_rate()?.get() * DELAY_SEARCH_STEP).round() as u64;
        (0..100).find_map(|steps| {
            let heard = Frame::new(output.rendered.get().checked_sub(step * steps)?);
            let recorded = input.graph_frame_at(output.heard_at(heard)?, position)?;
            recorded.checked_samples_since(heard)
        })
    }
}

impl fmt::Debug for InputClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InputClock").finish_non_exhaustive()
    }
}

const _: () = {
    const fn is_send<T: Send>() {}
    const fn is_sync<T: Sync>() {}
    is_send::<InputConnection<f32>>();
    is_send::<InputClock>();
    is_sync::<InputClock>();
};
