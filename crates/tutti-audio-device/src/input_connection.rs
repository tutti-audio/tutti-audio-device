//! An inlet that is fed by whichever device there is.

use crate::connection::{
    self, DeviceConnection, DeviceStream, FoundDevice, OpenFailure, OpenResult, SharedStream,
    lock_stream,
};
use crate::{
    ConnectionConfig, ConnectionError, ConnectionEvent, DeviceError, Event, Input, InputDevice,
    InputStatus, OpenDevice, StopError,
};
use core::fmt;
use std::sync::{Arc, Mutex};
use tutti_graph::{Float, Frame, Seconds};
use tutti_nodes_inlet::{InletPositions, InletWriter};
use web_time::Instant;

/// A microphone or line input of a graph, which stays while devices come and go.
///
/// An [`Input`] is one open device. An `InputConnection` opens one, notices when it is gone, opens
/// the next, and changes to a better one when it is plugged in. The inlet of the graph is silent
/// while there is none.
///
/// It works as an [`OutputConnection`](crate::OutputConnection) does: a function gives the devices,
/// the best first, and the same rules say which one records. A device at another sample rate than
/// the inlet's is converted.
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
/// use tutti_audio_device::tutti_nodes_inlet::InletWriter;
/// use tutti_audio_device::web_time::Instant;
/// use tutti_audio_device::{ConnectionConfig, InputConnection, InputDevice};
///
/// fn record<D: InputDevice + 'static>(
///     writer: InletWriter<f32>,
///     devices: impl FnMut() -> Vec<D> + Send + 'static,
/// ) {
///     let mut connection = InputConnection::new(writer, ConnectionConfig::new(), devices);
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
    /// `find_devices` is called on the thread that polls, which it may block. It must not panic.
    #[must_use]
    pub fn new<D, I>(
        writer: InletWriter<F>,
        config: ConnectionConfig,
        mut find_devices: impl FnMut() -> I + Send + 'static,
    ) -> Self
    where
        D: InputDevice + 'static,
        I: IntoIterator<Item = D>,
    {
        let find_devices = move || {
            let to_found_device = |device: D| FoundDevice {
                id: device.input_id(),
                name: device.to_string(),
                open_stream: Box::new(move |writer, config: &ConnectionConfig| {
                    open_input(&device, writer, config)
                }),
            };
            find_devices().into_iter().map(to_found_device).collect()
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
) -> OpenResult<Input<F>> {
    let graph_rate = writer.sample_rate();
    let inlet_channels = writer.map().channels();
    let settings = device
        .input_config(Some(graph_rate))
        .map_err(ConnectionError::from)
        .and_then(|mut stream_config| {
            config.check_sample_rate(&stream_config, graph_rate)?;
            config.set_buffer_size(&mut stream_config, graph_rate);
            let device_channel_count = stream_config.channels.channels();
            let channels = match &config.channels {
                Some(chosen) => {
                    connection::ensure_channels(&mut stream_config, chosen);
                    chosen.clone()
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

    fn stop(self) -> Result<InletWriter<F>, StopError> {
        Self::stop(self)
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

    fn ask_again(&self) -> Result<(), DeviceError> {
        Self::play(self)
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

/// What a clock reads, whatever the float of the graph.
trait ReadInput: Send + Sync {
    fn status(&self) -> Option<InputStatus>;
}

impl<F: Float> ReadInput for Mutex<SharedStream<Input<F>>> {
    fn status(&self) -> Option<InputStatus> {
        lock_stream(self).stream.as_ref().map(Input::status)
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
