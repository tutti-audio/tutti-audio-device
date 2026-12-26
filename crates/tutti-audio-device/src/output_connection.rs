//! A graph that plays on whichever device there is.

use crate::connection::{
    self, DeviceConnection, DeviceStream, FoundDevice, OpenFailure, OpenResult, SharedStream,
    lock_stream,
};
use crate::{
    ConnectionConfig, ConnectionError, ConnectionEvent, DeviceError, Event, OpenDevice, Output,
    OutputDevice, OutputStatus, Routing, StopError, StreamConfig,
};
use core::fmt;
use std::sync::{Arc, Mutex};
use tutti_buffers::{ChannelCount, ChannelMap};
use tutti_graph::{Float, Frame, NodeKey, Renderer, Samples, Seconds};
use web_time::Instant;

/// An output of a graph that an [`OutputConnection`] can play.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct GraphOutput {
    /// The key it was added to the graph with.
    pub key: NodeKey,
    /// Its channels.
    pub channels: ChannelMap,
}

impl GraphOutput {
    /// Creates one from the key and the channels that the output was added to the graph with.
    #[must_use]
    pub const fn new(key: NodeKey, channels: ChannelMap) -> Self {
        Self { key, channels }
    }
}

/// An audio graph that keeps playing while devices come and go.
///
/// An [`Output`] is one open device. An `OutputConnection` opens one, notices when it is gone,
/// opens the next, and changes to a better one when it is plugged in. The graph goes on from the
/// frame where it was, and the sound fades out and in, so that nothing clicks.
///
/// Three things decide what it does:
///
/// * A function gives the devices there are now, the best first. The first one that opens plays.
///   List all of them that may be used, also those behind the best.
/// * A [`ConnectionConfig`] says how to open them.
/// * The [`GraphOutput`]s say what to play, the best first. The first one plays whose channels the
///   device has. A graph can have a surround output and a stereo one that way.
///
/// It has no thread of its own: call [`poll`](Self::poll) on one, as the example does. The rest of
/// the program reads the time through a [`clock`](Self::clock).
///
/// # Examples
///
/// Playing on `devices` until the program ends:
///
/// ```no_run
/// use std::thread;
/// use tutti_audio_device::tutti_graph::Renderer;
/// use tutti_audio_device::web_time::Instant;
/// use tutti_audio_device::{ConnectionConfig, GraphOutput, OutputConnection, OutputDevice};
///
/// fn play<D: OutputDevice + 'static>(
///     renderer: Renderer<f32>,
///     speakers: GraphOutput,
///     devices: impl FnMut() -> Vec<D> + Send + 'static,
/// ) {
///     let config = ConnectionConfig::new();
///     let mut connection = OutputConnection::new(renderer, [speakers], config, devices);
///     while let Some(next) = connection.poll(Instant::now()) {
///         while let Some(event) = connection.next_event() {
///             println!("{event:?}");
///         }
///         thread::park_timeout(next.saturating_duration_since(Instant::now()));
///     }
/// }
/// ```
///
/// # Which device plays
///
/// The function is called every two seconds, and when a device is lost or is to be tried again.
///
/// * If a device does not open, for example because another program uses it, the next one plays. It
///   is not tried again while that one plays, since each try interrupts the sound, but when it was
///   gone and is back, or after [`reopen`](Self::reopen).
/// * A device that is lost after it asked for sound is opened again at once, for example after its
///   settings changed. If that fails and another one plays, it is tried once more, for it may be
///   back so soon that the list never was without it. One that is lost more than three times, and
///   never ran for eight seconds, is left until no other one plays.
/// * If none opens, each is tried again after 1, 2, 4 and then every 8 seconds. A device that is
///   new in the list does not wait for that.
/// * A device that opens and never asks for sound is given up after two seconds, and then tried
///   after the others.
/// * A web page has no sound before the user has clicked on it or pressed a key. The connection
///   [waits](Self::is_waiting_for_user) for that and does not give the device up.
/// * A device that plays goes on if it is no longer in the list, until the system says that it is
///   gone, and no other one replaces it meanwhile. Some systems do not list a device that is in
///   use.
///
/// Devices are compared by their [`output_id`](OutputDevice::output_id), or by their names and
/// their order if they have none.
pub struct OutputConnection<F: Float> {
    connection: DeviceConnection<Output<F>>,
}

impl<F: Float + rubato::Sample> OutputConnection<F> {
    /// Creates a connection that opens its first device at the first [`poll`](Self::poll).
    ///
    /// `find_devices` is called on the thread that polls, which it may block. It must not panic.
    #[must_use]
    pub fn new<D, I>(
        renderer: Renderer<F>,
        graph_outputs: impl IntoIterator<Item = GraphOutput>,
        config: ConnectionConfig,
        mut find_devices: impl FnMut() -> I + Send + 'static,
    ) -> Self
    where
        D: OutputDevice + 'static,
        I: IntoIterator<Item = D>,
    {
        let graph_outputs: Arc<[GraphOutput]> = graph_outputs.into_iter().collect();
        let find_devices = move || {
            let to_found_device = |device: D| {
                let graph_outputs = Arc::clone(&graph_outputs);
                FoundDevice {
                    id: device.output_id(),
                    name: device.to_string(),
                    open_stream: Box::new(move |renderer, config: &ConnectionConfig| {
                        open_output(&device, renderer, &graph_outputs, config)
                    }),
                }
            };
            find_devices().into_iter().map(to_found_device).collect()
        };
        Self {
            connection: DeviceConnection::new(renderer, config, Box::new(find_devices)),
        }
    }
}

impl<F: Float> OutputConnection<F> {
    /// Does what there is to do at `now`, and returns when to call it again. Returns `None` after
    /// it has reported that the connection [ended](ConnectionEvent::Ended).
    ///
    /// It can be called earlier. Read the [events](Self::next_event) after each call.
    ///
    /// Opening and closing a device blocks, on some systems for seconds, so do not call it on the
    /// thread of the user interface.
    #[must_use = "it says when to poll again"]
    pub fn poll(&mut self, now: Instant) -> Option<Instant> {
        self.connection.poll(now)
    }

    /// Returns the next thing that happened, or `None` if there is nothing to read.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::{ConnectionEvent, OutputConnection};
    ///
    /// fn report(connection: &mut OutputConnection<f32>) {
    ///     while let Some(event) = connection.next_event() {
    ///         match event {
    ///             ConnectionEvent::Opened(device) => println!("playing on {}", device.name),
    ///             ConnectionEvent::Lost(error) => println!("no sound: {error}"),
    ///             _ => {}
    ///         }
    ///     }
    /// }
    /// ```
    #[must_use]
    pub fn next_event(&mut self) -> Option<ConnectionEvent> {
        self.connection.next_event()
    }

    /// Returns the device that is open.
    #[must_use]
    pub const fn device(&self) -> Option<&OpenDevice> {
        self.connection.device()
    }

    /// Returns `true` while the browser holds the sound back until the user clicks on the page or
    /// presses a key, so that the app can ask for it.
    ///
    /// Each [`poll`](Self::poll) asks the browser again. Some browsers agree only while they handle
    /// the click itself, so poll from there too. On the other systems it is always `false`.
    #[must_use]
    pub fn is_waiting_for_user(&self) -> bool {
        self.connection.is_waiting_for_user()
    }

    /// Returns a clock that says which frame is heard when. It goes on when the device changes.
    #[must_use]
    pub fn clock(&self) -> OutputClock
    where
        F: 'static,
    {
        OutputClock(Arc::clone(self.connection.shared_stream()) as Arc<dyn ReadOutput>)
    }

    /// Changes the configuration, and opens the device again with it if it has to.
    ///
    /// Another [delay offset](ConnectionConfig::latency_offset) holds at once. For anything else it
    /// does what [`reopen`](Self::reopen) does.
    pub fn set_config(&mut self, config: ConnectionConfig, now: Instant) {
        self.connection.set_config(config, now);
    }

    /// Opens the best device again, also if it is the one that plays or one that did not open.
    ///
    /// Call it when the user asks for it, or chose another device: the function that finds the
    /// devices is then asked at once. The sound fades out from `now` on, and the calls of
    /// [`poll`](Self::poll) that come next do the rest. A device that was opened and does not play
    /// yet is closed in this call.
    pub fn reopen(&mut self, now: Instant) {
        self.connection.reopen(now);
    }

    /// Fades the sound out, closes the device and returns the renderer.
    ///
    /// It blocks until the last of the sound was heard, for up to half a second, and while the
    /// device closes. Dropping the connection does not fade.
    ///
    /// # Errors
    ///
    /// Those of [`Output::stop`]. After [`ConnectionEvent::Ended`], the reason it ended.
    pub fn stop(self) -> Result<Renderer<F>, StopError> {
        self.connection.stop()
    }
}

impl<F: Float> fmt::Debug for OutputConnection<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputConnection")
            .field("device", &self.device())
            .finish_non_exhaustive()
    }
}

/// Opens `device` for the first of `graph_outputs` that it can play.
fn open_output<F: Float + rubato::Sample>(
    device: &impl OutputDevice,
    renderer: Renderer<F>,
    graph_outputs: &[GraphOutput],
    config: &ConnectionConfig,
) -> OpenResult<Output<F>> {
    let graph_rate = renderer.config().sample_rate();
    let settings = device
        .output_config(Some(graph_rate))
        .map_err(ConnectionError::from)
        .and_then(|mut stream_config| {
            config.check_sample_rate(&stream_config, graph_rate)?;
            config.set_buffer_size(&mut stream_config, graph_rate);
            let routing = choose_routing(graph_outputs, config, &mut stream_config)?;
            Ok((stream_config, routing))
        });
    let (stream_config, routing) = match settings {
        Ok(settings) => settings,
        Err(error) => return Err(OpenFailure::new(error, renderer)),
    };
    match Output::open_resampled(device, stream_config, routing, renderer) {
        Ok(output) => {
            let opened_config = output.config();
            Ok((output, opened_config))
        }
        Err(refused) => {
            let error = connection::to_connection_error(refused.kind());
            Err(OpenFailure::new(error, refused.into_inner()))
        }
    }
}

/// Returns what plays where. A stream gets more channels if ones that it does not have are chosen.
fn choose_routing(
    graph_outputs: &[GraphOutput],
    config: &ConnectionConfig,
    stream_config: &mut StreamConfig,
) -> Result<Routing, ConnectionError> {
    let routing = if let Some(chosen) = &config.channels {
        connection::ensure_channels(stream_config, chosen);
        let output = graph_outputs
            .iter()
            .find(|output| output.channels.channels().count() == chosen.len());
        output.map(|output| Routing::with_channels(output.key, chosen))
    } else {
        let mut routings = graph_outputs.iter().filter_map(|output| {
            Routing::by_speaker(output.key, output.channels, stream_config.channels)
        });
        routings.next()
    };
    routing.ok_or_else(|| {
        let chosen = config.channels.as_ref();
        ConnectionError::ChannelMismatch {
            device: chosen.map_or(stream_config.channels.channels(), |chosen| {
                connection::to_channel_count(chosen)
            }),
            graph: graph_outputs
                .first()
                .map_or(ChannelCount::from_count(0), |output| {
                    output.channels.channels()
                }),
        }
    })
}

impl<F: Float> DeviceStream for Output<F> {
    type GraphEnd = Renderer<F>;

    fn play(&self) -> Result<(), DeviceError> {
        Self::play(self)
    }

    fn stop(self) -> Result<Renderer<F>, StopError> {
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
        Self::ask_again(self)
    }

    fn fade_out(&self) {
        Self::fade_out(self);
    }

    fn is_silent(&self) -> bool {
        Self::is_silent(self)
    }

    fn set_latency_offset(&mut self, offset: Seconds) {
        Self::set_latency_offset(self, offset);
    }

    fn resume_frame(renderer: &Renderer<F>) -> u64 {
        renderer.frames_rendered()
    }

    fn next_frame(&self) -> u64 {
        // Not `next_frame`: a graph that has nothing to play yet can go on from an earlier one.
        self.status().rendered.get()
    }
}

/// What a clock reads, whatever the float of the graph.
trait ReadOutput: Send + Sync {
    /// The status of the device that is open, or the frame to go on with if there is none.
    fn read_status(&self) -> Result<OutputStatus, u64>;
}

impl<F: Float> ReadOutput for Mutex<SharedStream<Output<F>>> {
    fn read_status(&self) -> Result<OutputStatus, u64> {
        let shared_stream = lock_stream(self);
        shared_stream
            .stream
            .as_ref()
            .map(Output::status)
            .ok_or(shared_stream.next_frame)
    }
}

/// Says which frame of a graph is heard when, whichever device an [`OutputConnection`] plays on.
///
/// It comes from [`OutputConnection::clock`]. All clones are one clock. A clock can be read on any
/// thread but the audio thread, and does not keep the device open.
///
/// The frames are the graph's, and the numbers go on from one device to the next. What they mean in
/// a song, such as beats, is not its business.
///
/// # Examples
///
/// A lamp that goes on when a frame is heard, not when it is rendered:
///
/// ```no_run
/// use tutti_audio_device::OutputClock;
/// use tutti_audio_device::tutti_graph::Frame;
///
/// fn is_lamp_on(clock: &OutputClock, frame: Frame) -> bool {
///     clock.heard() >= frame
/// }
/// ```
#[derive(Clone)]
pub struct OutputClock(Arc<dyn ReadOutput>);

impl OutputClock {
    /// Returns the counts and timings of the device that is open, or `None` if none is.
    ///
    /// The counts begin again with each device.
    #[must_use]
    pub fn status(&self) -> Option<OutputStatus> {
        self.0.read_status().ok()
    }

    /// Returns the first frame that is not rendered yet.
    #[must_use]
    pub fn rendered(&self) -> Frame {
        self.0
            .read_status()
            .map_or_else(Frame::new, |status| status.rendered)
    }

    /// Returns the frame that is heard now, for a cursor on the screen.
    ///
    /// It is never past [`rendered`](Self::rendered). It is that frame if no device is open, since
    /// the sound goes on from there, and if the device does not say when frames are heard. Until
    /// the first frame of a device is heard, it stays at that frame.
    ///
    /// It can go back. The clock of a device is not perfectly even, which makes a few frames. After
    /// a pause in which the device asked for no sound, or a change of the latency offset, it can be
    /// as much as the latency. For a cursor that never goes back, keep the highest reading.
    #[must_use]
    pub fn heard(&self) -> Frame {
        let status = match self.0.read_status() {
            Ok(status) => status,
            Err(next_frame) => return Frame::new(next_frame),
        };
        if status.heard_at(status.rendered).is_none() {
            return status.rendered;
        }
        // The first frame may still be on its way.
        let heard = status.frame_at(Instant::now()).unwrap_or(Frame::ZERO);
        heard.min(status.rendered)
    }

    /// Returns the first frame at which a change sent now can still take effect. See
    /// [`OutputStatus::earliest_frame`].
    ///
    /// Without a device nothing is rendered in the meantime, so only `graph_latency` is added. The
    /// frame is therefore a little earlier after a device was closed than before.
    #[must_use]
    pub fn earliest_frame(&self, graph_latency: Samples) -> Frame {
        match self.0.read_status() {
            Ok(status) => status.earliest_frame(graph_latency),
            Err(frames) => Frame::new(frames.saturating_add(graph_latency.get() as u64)),
        }
    }

    /// Returns when `frame` is heard, or `None` if no device says so. See
    /// [`OutputStatus::heard_at`].
    #[must_use]
    pub fn heard_at(&self, frame: Frame) -> Option<Instant> {
        self.status()?.heard_at(frame)
    }

    /// Returns the frame that is heard at `at`, or `None` if no device says so. See
    /// [`OutputStatus::frame_at`].
    #[must_use]
    pub fn frame_at(&self, at: Instant) -> Option<Frame> {
        self.status()?.frame_at(at)
    }
}

impl fmt::Debug for OutputClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputClock")
            .field("rendered", &self.rendered())
            .finish_non_exhaustive()
    }
}

const _: () = {
    const fn is_send<T: Send>() {}
    const fn is_sync<T: Sync>() {}
    is_send::<OutputConnection<f32>>();
    is_send::<OutputClock>();
    is_sync::<OutputClock>();
};
