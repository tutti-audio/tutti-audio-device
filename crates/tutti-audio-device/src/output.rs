//! A graph playing on an output device.

use crate::callback_state::{self, CallbackState, CallbackStateSlot};
use crate::events::{self, Events, Reporter};
use crate::fade::{self, Fade, FadeControl, Ramp, apply_fade};
use crate::guard::Guard;
use crate::resampler::{MAX_FRAMES, Resampler};
use crate::routing::Connection;
use crate::status::{self, CallbackSize, Status, StatusReader, StatusWriter};
use crate::{
    DeviceError, DeviceErrorKind, Event, OpenError, OpenErrorKind, OutputDevice, Routing,
    StopError, Stream, StreamConfig,
};
use std::time::Duration;
use tutti_buffers::{Planes, Sample};
use tutti_graph::{Float, NodeKey, RenderMode, Renderer, SampleRate, Samples, Seconds};
use tutti_rt_notify::Notifier;
use tutti_rt_scope::RealtimeScope;
use web_time::Instant;

/// An audio graph playing through an output device, such as speakers or headphones.
///
/// An *audio graph* is a set of sound generators and effects wired together, built with
/// [`tutti_graph`]. Its [`Renderer`] is the part that computes the sound. An `Output` takes the
/// renderer and runs it in the device's *callback*, the function the sound driver calls each time
/// it needs the next stretch of sound.
///
/// Open one with [`open`](Self::open), then call [`play`](Self::play). Keep the
/// [`Graph`](tutti_graph::Graph) to change what is playing, and declare it before the `Output` so
/// that it is dropped after it. To record from a device, use [`Input`](crate::Input). To compute
/// sound without a device, for example into a file, call [`Renderer::render`] yourself.
///
/// # Examples
///
/// Playing a renderer on a device for five seconds, with the graph's one-channel output `speaker`
/// in the left ear and the right:
///
/// ```no_run
/// use std::{thread, time::Duration};
/// use tutti_audio_device::tutti_graph::{NodeKey, Renderer};
/// use tutti_audio_device::{Output, OutputDevice, Routing};
///
/// fn play(
///     device: &impl OutputDevice,
///     renderer: Renderer<f32>,
///     speaker: NodeKey,
/// ) -> Result<(), Box<dyn std::error::Error>> {
///     // The renderer's graph has to be built for the rate of this configuration.
///     let config = device.output_config(None)?;
///     let routing = Routing::new().connect(speaker, 0, 0).connect(speaker, 0, 1);
///     let output = Output::open(device, config, routing, renderer)?;
///     output.play()?;
///     thread::sleep(Duration::from_secs(5));
///     Ok(())
/// }
/// ```
///
/// # What reaches the device
///
/// Each callback first fills the whole buffer with silence, then writes the channels the
/// [`Routing`] connects. The buffer can be any length: the renderer cuts it into blocks no longer
/// than the graph's largest.
///
/// For a device that takes integers, each value is scaled to the integer range, rounded half to
/// even and clipped (limited to the largest or smallest value the format has), as
/// [`Sample`] describes. No dither (noise added to mask rounding) is
/// applied.
///
/// # Dropping it
///
/// Dropping an `Output` stops the stream and frees the renderer on the dropping thread. It first
/// closes the device, which some devices take seconds over. If the *backend* (the library between
/// this crate and the device) still has the callback after that, the drop waits up to five more
/// seconds for it.
///
/// Past that the renderer stays with the backend, which frees it on its own thread if it drops the
/// callback later. Until then, dropping a [`Graph`](tutti_graph::Graph) that renders on several
/// threads blocks. In a web page a drop does not wait.
///
/// Use [`stop`](Self::stop) to get the renderer back instead.
pub struct Output<F: Float> {
    // First: the stream's callback goes before the channels it sends through.
    stream: Box<dyn Stream>,
    // The renderer comes back here, and is freed with `Output`.
    callback_state: CallbackState<Render<F>>,
    status_reader: StatusReader,
    events: Events,
    fade: FadeControl,
    latency_offset: Seconds,
    config: StreamConfig,
}

impl<F: Float> core::fmt::Debug for Output<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Output").finish_non_exhaustive()
    }
}

impl<F: Float> Output<F> {
    /// Creates a stream, not yet playing, that sends the graph's sound to `device`.
    ///
    /// [`OutputDevice::output_config`] gives a `config` that works. `routing` says which of the
    /// graph's outputs plays on which device channel, and `renderer` computes the sound. Call
    /// [`play`](Self::play) to start.
    ///
    /// The stream's sample rate (frames per second, where a *frame* is one value for every channel)
    /// must be the rate the graph was built for. For a device that does not have that rate, use
    /// [`open_resampled`](Self::open_resampled).
    ///
    /// A short buffer gives a short delay between a change and hearing it, and a device's own
    /// choice can be very long. 512 frames are a good [`buffer_size`](StreamConfig::buffer_size).
    /// If the device does not open with the size, it is opened with its own.
    ///
    /// The [type's example](Self#examples) shows a call.
    ///
    /// # Errors
    ///
    /// Every error gives the renderer back, through [`OpenError::into_inner`]. Its
    /// [`kind`](OpenError::kind) is:
    ///
    /// * [`OpenErrorKind::Offline`] if the graph was built for offline rendering.
    /// * [`OpenErrorKind::Rate`] if `config.sample_rate` is not the graph's rate.
    /// * [`OpenErrorKind::Channel`] if `routing` names a device channel the stream does not have.
    /// * [`OpenErrorKind::Twice`] if `routing` names one device channel twice.
    /// * [`OpenErrorKind::Device`] if the device did not open.
    pub fn open<D: OutputDevice + ?Sized>(
        device: &D,
        config: StreamConfig,
        routing: Routing,
        renderer: Renderer<F>,
    ) -> Result<Self, OpenError<Renderer<F>>> {
        Self::open_with(device, config, routing, renderer, None)
    }

    /// Creates a stream, not yet playing, that sends the graph's sound to `device` at another
    /// sample rate than the graph's.
    ///
    /// It is [`open`](Self::open), but `config.sample_rate` can be any that the device has. If it
    /// is the graph's rate, nothing is resampled and the two do the same.
    ///
    /// Use it for a device that does not have the graph's rate. Where it has that rate, `open`
    /// sounds as good or better and takes less work: the conversion delays the sound by about 130
    /// frames of the lower rate (2.9 ms at 44.1 kHz), and removes what is close to half of that
    /// rate or above it.
    ///
    /// The frames of a [`Status`] are the graph's, as in every stream, and its times include the
    /// delay. So a device at 44.1 kHz that asks for 441 frames counts as 480 of a graph at 48 kHz.
    ///
    /// # Errors
    ///
    /// Those of [`open`](Self::open), except that [`OpenErrorKind::Rate`] means that one of the
    /// rates is not a whole number of hertz, or that the graph's is more than 64 times the
    /// device's.
    ///
    /// # Examples
    ///
    /// Playing at the rate that the device prefers:
    ///
    /// ```no_run
    /// use tutti_audio_device::tutti_graph::Renderer;
    /// use tutti_audio_device::{Output, OutputDevice, Routing};
    ///
    /// fn play(
    ///     device: &impl OutputDevice,
    ///     routing: Routing,
    ///     renderer: Renderer<f32>,
    /// ) -> Result<Output<f32>, Box<dyn std::error::Error>> {
    ///     let config = device.output_config(None)?;
    ///     let output = Output::open_resampled(device, config, routing, renderer)?;
    ///     output.play()?;
    ///     Ok(output)
    /// }
    /// ```
    pub fn open_resampled<D: OutputDevice + ?Sized>(
        device: &D,
        config: StreamConfig,
        routing: Routing,
        renderer: Renderer<F>,
    ) -> Result<Self, OpenError<Renderer<F>>>
    where
        F: rubato::Sample,
    {
        Self::open_with(device, config, routing, renderer, Some(Resampler::new))
    }

    /// Opens a stream, with a resampler from `resampler` if the rates are different.
    fn open_with<D: OutputDevice + ?Sized>(
        device: &D,
        config: StreamConfig,
        routing: Routing,
        renderer: Renderer<F>,
        resampler: Option<NewResampler<F>>,
    ) -> Result<Self, OpenError<Renderer<F>>> {
        let graph = renderer.config();
        if graph.mode() == RenderMode::Offline {
            return Err(OpenError::new(OpenErrorKind::Offline, renderer));
        }
        let rate = graph.sample_rate();
        let is_same = config.sample_rate == rate;
        let other_rate = OpenErrorKind::Rate {
            device: config.sample_rate,
            graph: rate,
        };
        if !is_same && resampler.is_none() {
            return Err(OpenError::new(other_rate, renderer));
        }
        let connections = match routing.resolve(config.channels.channels()) {
            Ok(connections) => connections,
            Err(kind) => return Err(OpenError::new(kind, renderer)),
        };
        let resampler = resampler
            .filter(|_| !is_same)
            .map(|new| new(rate, config.sample_rate, &connections));
        let resampler = match resampler {
            Some(None) => return Err(OpenError::new(other_rate, renderer)),
            resampler => resampler.flatten(),
        };
        let opened = with_buffer_size(config, |config| {
            let (callback_state, slot) = callback_state::channel();
            let (reporter, events) = events::channel();
            let callback = OutputCallback {
                slot,
                reporter: reporter.clone(),
            };
            let stream = device.open_output(config, callback, reporter)?;
            Ok((stream, callback_state, events))
        });
        let (config, (stream, mut callback_state, events)) = match opened {
            Ok(opened) => opened,
            Err(error) => return Err(OpenError::new(OpenErrorKind::Device(error), renderer)),
        };
        // What a callback is expected to ask for, until one has.
        let buffer = match stream.buffer_size().or(config.buffer_size) {
            Some(frames) => {
                let frames = frames.get();
                resampler
                    .as_ref()
                    .map_or(frames, |resampler| resampler.max_frames(frames))
            }
            None => graph.max_block().samples().get(),
        };
        let (status_writer, status_reader) =
            status::status_channel(rate, renderer.frames_rendered(), buffer);
        let is_faded_in = renderer.frames_rendered() > 0;
        let (fade_control, fade) = fade::channel(rate.get(), is_faded_in);
        let render = Render {
            renderer,
            connections,
            width: config.channels.channels().count(),
            rate: config.sample_rate.get(),
            graph_rate: rate.get(),
            resampler,
            fade,
            status_writer,
            guard: Guard::new(),
        };
        if let Err(render) = callback_state.send(render) {
            // A backend that took the callback and dropped it has no stream to speak of.
            let error = DeviceError::new(DeviceErrorKind::Invalidated);
            return Err(OpenError::new(
                OpenErrorKind::Device(error),
                render.renderer,
            ));
        }
        Ok(Self {
            stream,
            callback_state,
            status_reader,
            events,
            fade: fade_control,
            latency_offset: Seconds::new(0.0),
            config,
        })
    }

    /// Returns the settings that the device was opened with.
    ///
    /// They are those given to `open`, without the buffer size if the device refused it.
    #[must_use]
    pub const fn config(&self) -> StreamConfig {
        self.config
    }

    /// Returns the counts and timings of the stream so far.
    ///
    /// It never waits for the callback. If the callback is writing during every attempt to read,
    /// the call returns what the previous call read, so a reading is never older than that one.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::Output;
    ///
    /// fn report(output: &Output<f32>) {
    ///     let status = output.status();
    ///     println!("{} frames played, {} glitches", status.frames, status.dropouts);
    /// }
    /// ```
    #[must_use]
    pub fn status(&self) -> Status {
        let mut status = self.status_reader.read(self.stream.now(), Instant::now());
        status.add_latency(self.latency_offset);
        status.dropouts = self.events.dropouts();
        status.events_lost = self.events.events_lost();
        status
    }

    /// Returns the next thing the stream reported, or `None` when there is nothing to read.
    ///
    /// A panic of the callback comes first, then the loss of the stream, then the oldest notice.
    /// The call never waits. Call it regularly until it returns `None`, or use
    /// [`with_notifier`](Self::with_notifier) to be woken. [`Event`] has an example.
    #[must_use]
    pub fn next_event(&self) -> Option<Event> {
        self.events.next_event()
    }

    /// Returns `true` once the stream can report nothing more.
    ///
    /// That is when the backend has dropped the stream's callbacks. Events reported before are
    /// still there to read, so call this first and then read the events.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::Output;
    ///
    /// /// Reads what is waiting, and returns `false` once there will be nothing more.
    /// fn drain(output: &Output<f32>) -> bool {
    ///     let closed = output.is_closed();
    ///     while let Some(event) = output.next_event() {
    ///         println!("{event:?}");
    ///     }
    ///     !closed
    /// }
    /// ```
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.events.is_closed()
    }

    /// Returns the stream set to notify `notifier` when there is something to read.
    ///
    /// Use it in a program that would rather be woken than call [`next_event`](Self::next_event) on
    /// a timer. The notifier is notified when the stream reports an event, when it
    /// [closes](Self::is_closed), and once during this call, for anything reported earlier.
    ///
    /// Several reports can arrive as one wake-up, so read until `next_event` returns `None` each
    /// time. A [dropout](crate::Status::dropouts) is only counted and does not notify. See
    /// [`tutti_rt_notify`] for how to wait on a notifier.
    ///
    /// # Panics
    ///
    /// Panics if the stream already has a notifier.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::Output;
    /// use tutti_audio_device::tutti_rt_notify::Notifiers;
    ///
    /// async fn events(output: Output<f32>, notifiers: &Notifiers) {
    ///     let (notifier, mut listener) = notifiers.notifier();
    ///     let output = output.with_notifier(notifier);
    ///     loop {
    ///         listener.notified().await;
    ///         let closed = output.is_closed();
    ///         while let Some(event) = output.next_event() {
    ///             println!("{event:?}");
    ///         }
    ///         if closed {
    ///             break;
    ///         }
    ///     }
    /// }
    /// ```
    #[must_use]
    pub fn with_notifier(self, notifier: Notifier) -> Self {
        self.events.notify_with(notifier);
        self
    }

    /// Corrects the delay that the device states, by adding `offset` to it.
    ///
    /// Devices often state a delay that is too short, because they leave out a part of their own.
    /// What the app shows with the sound is then early, and a recording lands late. Let the user
    /// set this if they notice it. It can be negative, for a device that states too much.
    ///
    /// It changes [`Status::latency`] and the times of a [`Status`], from the next one on, and no
    /// sound. It is zero at first.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::Output;
    /// use tutti_audio_device::tutti_graph::Seconds;
    ///
    /// fn correct(output: &mut Output<f32>, milliseconds: f64) {
    ///     output.set_latency_offset(Seconds::new(milliseconds / 1000.0));
    /// }
    /// ```
    pub fn set_latency_offset(&mut self, offset: Seconds) {
        self.latency_offset = offset;
    }

    /// Fades the sound out over 5 ms, so that it does not click where it ends.
    ///
    /// Call it before [`stop`](Self::stop), [`pause`](Self::pause) or a drop, and wait until
    /// [`is_silent`](Self::is_silent) returns `true`. [`play`](Self::play) fades the sound in
    /// again.
    ///
    /// The graph stops where the sound does, even if the stream goes on, and changes to the graph
    /// wait too. The next stream, or `play`, continues from there.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::{thread, time::{Duration, Instant}};
    /// use tutti_audio_device::{Output, StopError};
    /// use tutti_audio_device::tutti_graph::Renderer;
    ///
    /// fn close(output: Output<f32>) -> Result<Renderer<f32>, StopError> {
    ///     output.fade_out();
    ///     // A device that is gone would never get there.
    ///     let end = Instant::now() + Duration::from_millis(500);
    ///     while !output.is_silent() && Instant::now() < end {
    ///         thread::sleep(Duration::from_millis(1));
    ///     }
    ///     output.stop()
    /// }
    /// ```
    pub fn fade_out(&self) {
        self.fade.request_silence();
    }

    /// Returns `true` once the sound has [faded out](Self::fade_out) and the last of it was heard.
    ///
    /// It goes by the delay that the device states and by the [offset](Self::set_latency_offset) to
    /// it. If the device states none, it counts as zero, and the end of the fade can still be on
    /// its way to the speaker. It stays `false` if the device does not ask for sound, because it is
    /// gone or was not started, so do not wait for it without an end.
    #[must_use]
    pub fn is_silent(&self) -> bool {
        let silent_at = self.fade.silent_at();
        silent_at
            .is_some_and(|time| self.stream.now() >= status::add_offset(time, self.latency_offset))
    }

    /// Stops the stream and returns the renderer, so that another stream can be opened with it.
    ///
    /// The sound ends at once, with a click if it is loud. To avoid that, [fade
    /// out](Self::fade_out) first. The next stream fades in by itself.
    ///
    /// Use this to move to another device, or to start again after [`Event::Lost`]. It waits for
    /// the backend as [dropping an `Output`](Self#dropping-it) does. The `unplug` example reopens a
    /// stream this way.
    ///
    /// # Errors
    ///
    /// * [`StopError::Panicked`] if the callback panicked. The renderer is dropped here.
    /// * [`StopError::NotReturned`] if the backend still has the callback when the wait ends. The
    ///   renderer stays with the backend, as when an `Output` is dropped.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::{Output, StopError};
    /// use tutti_audio_device::tutti_graph::Renderer;
    ///
    /// fn close(output: Output<f32>) -> Result<Renderer<f32>, StopError> {
    ///     output.stop()
    /// }
    /// ```
    pub fn stop(self) -> Result<Renderer<F>, StopError> {
        let Self {
            stream,
            mut callback_state,
            ..
        } = self;
        drop(stream);
        let render = callback_state.take().ok_or(StopError::NotReturned)?;
        if render.guard.has_panicked() {
            return Err(StopError::Panicked);
        }
        Ok(render.renderer)
    }

    /// Starts or resumes playing.
    ///
    /// The sound fades in over 5 ms if the graph has rendered frames before this stream, or was
    /// [faded out](Self::fade_out). A graph that starts at its first frame is not faded.
    ///
    /// See [`pause`](Self::pause) for an example.
    ///
    /// # Errors
    ///
    /// Returns the backend's error if it cannot start the stream.
    pub fn play(&self) -> Result<(), DeviceError> {
        self.fade.resume_sound(|| self.stream.play())
    }

    /// Pauses playing; [`play`](Self::play) resumes it.
    ///
    /// The sound ends at once, with a click if it is loud. To avoid that, [fade
    /// out](Self::fade_out) first.
    ///
    /// # Errors
    ///
    /// Returns the backend's error if it cannot pause the stream; some backends cannot pause.
    ///
    /// # Examples
    ///
    /// Stopping for a moment and going on, with the same stream:
    ///
    /// ```no_run
    /// use std::{thread, time::Duration};
    /// use tutti_audio_device::{DeviceError, Output};
    ///
    /// fn take_a_break(output: &Output<f32>) -> Result<(), DeviceError> {
    ///     output.pause()?;
    ///     thread::sleep(Duration::from_secs(1));
    ///     output.play()
    /// }
    /// ```
    pub fn pause(&self) -> Result<(), DeviceError> {
        self.stream.pause()
    }
}

/// Makes a resampler from the graph's rate to the device's, or `None` if it cannot.
type NewResampler<F> = fn(SampleRate, SampleRate, &[Connection]) -> Option<Resampler<F>>;

/// What the callback renders with.
struct Render<F: Float> {
    renderer: Renderer<F>,
    connections: Vec<Connection>,
    /// Device channels in a frame.
    width: usize,
    /// The device's sample rate.
    rate: f64,
    graph_rate: f64,
    /// If the device has another sample rate than the graph.
    resampler: Option<Resampler<F>>,
    fade: Fade,
    status_writer: StatusWriter,
    guard: Guard,
}

impl<F: Float> Render<F> {
    /// Renders into `data`, which is silent, unless an earlier call panicked.
    fn render<T: Sample, D: Copy>(
        &mut self,
        data: &mut [D],
        time: OutputTime,
        to_device: impl Fn(T) -> D + Copy,
        report: &Reporter,
    ) {
        let began = Instant::now();
        let Self {
            renderer,
            connections,
            width,
            rate,
            graph_rate,
            resampler,
            fade,
            status_writer,
            guard,
        } = self;
        let width = (*width).max(1);
        let device_frames = data.len() / width;
        // The frames of the graph, the most there can be in such a callback, and their delay.
        let (asked, max_frames, delay) = match resampler {
            Some(resampler) => (
                resampler.frames(device_frames),
                resampler.max_frames(device_frames),
                resampler.delay(),
            ),
            None => (device_frames, device_frames, Duration::ZERO),
        };
        // While the sound fades out, only the frames before its end are rendered.
        let (frames, ramp) = fade.next(asked, |frame| {
            let after = Duration::from_secs_f64(frame as f64 / *graph_rate);
            let start = time.heard.max(time.called);
            start.saturating_add(delay).saturating_add(after)
        });
        // A time of being heard before the callback's own is no time.
        let timing = time
            .heard
            .checked_sub(time.called)
            .map(|latency| (latency + delay, time.heard.saturating_add(delay)));
        let size = if frames == asked && !fade.has_ended() {
            CallbackSize::Whole { max: max_frames }
        } else {
            CallbackSize::Cut
        };
        // Before anything renders, so that a reading never names a frame already claimed.
        status_writer.start(renderer.frames_rendered(), frames, size, timing);
        let (mut clipped, mut unrouted) = (0, 0);
        guard.run(data, to_device(T::SILENCE), report, |data| {
            let mut routed = Routed::new(connections, renderer);
            let Some(resampler) = resampler else {
                renderer.render(Samples::new(frames), |offset, key, planes| {
                    let block = &mut data[offset.get() * width..];
                    let fade = ramp.map(|ramp| (ramp, offset.get()));
                    routed.block(offset, key, planes, |connection, plane| {
                        clipped += write(plane, fade, block, width, connection.to, to_device);
                    });
                });
                unrouted = routed.missing(frames);
                return;
            };
            let mut rendered = 0;
            for data in data.chunks_mut(MAX_FRAMES * width) {
                resampler.process(data.len() / width, |wanted, channels| {
                    // After the end the filter gets silence, until the last of the sound is through.
                    let count = wanted.min(frames - rendered);
                    let start = rendered;
                    renderer.render(Samples::new(count), |offset, key, planes| {
                        let offset_in_callback = start + offset.get();
                        let fade = ramp.map(|ramp| (ramp, offset_in_callback));
                        routed.block(offset, key, planes, |connection, plane| {
                            channels.write(key, connection.from, offset.get(), plane, fade);
                        });
                    });
                    unrouted += routed.missing(count);
                    rendered += count;
                });
                for connection in connections.iter() {
                    let values = resampler.output(connection);
                    clipped += write(values, None, data, width, connection.to, to_device);
                }
            }
        });
        let budget = device_frames as f64 / *rate;
        status_writer.finish(budget, began.elapsed(), clipped, unrouted);
    }
}

/// Which connections found their channel of the graph.
struct Routed<'a> {
    connections: &'a [Connection],
    /// The most frames in a block of the graph.
    max_block: usize,
    /// The block that is being rendered, and the connections that found their channel in it.
    block: (Option<Samples>, usize),
    /// The blocks in which every connection did.
    complete: u64,
}

impl<'a> Routed<'a> {
    fn new<F: Float>(connections: &'a [Connection], renderer: &Renderer<F>) -> Self {
        Self {
            connections,
            max_block: renderer.config().max_block().samples().get(),
            block: (None, 0),
            complete: 0,
        }
    }

    /// Gives `play` the channels of graph output `key` that are connected.
    fn block<F: Float>(
        &mut self,
        offset: Samples,
        key: NodeKey,
        planes: Planes<'_, F>,
        mut play: impl FnMut(&Connection, &[F]),
    ) {
        if self.block.0 != Some(offset) {
            self.block = (Some(offset), 0);
        }
        for connection in self
            .connections
            .iter()
            .filter(|connection| connection.key == key)
        {
            let Some(plane) = planes.get_plane(connection.from) else {
                continue;
            };
            self.block.1 += 1;
            if self.block.1 == self.connections.len() {
                self.complete += 1;
            }
            play(connection, plane);
        }
    }

    /// The blocks, of the `frames` frames rendered since the last call, in which a connection did
    /// not find its channel.
    fn missing(&mut self, frames: usize) -> u64 {
        let complete = std::mem::take(&mut self.complete);
        self.block = (None, 0);
        if self.connections.is_empty() {
            return 0;
        }
        frames.div_ceil(self.max_block) as u64 - complete
    }
}

/// Writes `values` to channel `channel` of `data`, which has `width` channels, and returns how many
/// were clipped.
///
/// If they are faded, `fade` is the fade of the callback and the frame of it that `values` start
/// at.
fn write<F: Float, T: Sample, D: Copy>(
    values: &[F],
    fade: Option<(Ramp, usize)>,
    data: &mut [D],
    width: usize,
    channel: u16,
    to_device: impl Fn(T) -> D,
) -> u64 {
    let mut slots = data.iter_mut().skip(usize::from(channel)).step_by(width);
    let mut clipped = 0;
    // A chunk at a time: converting one costs a fraction of converting it value by value, which
    // shows at many channels.
    for (chunk, values) in values.chunks(CHUNK).enumerate() {
        let mut buffer = [F::SILENCE; CHUNK];
        let values = match fade {
            Some((ramp, start)) => {
                let buffer = &mut buffer[..values.len()];
                apply_fade(values, buffer, ramp, start + chunk * CHUNK);
                &*buffer
            }
            None => values,
        };
        let mut converted = [T::SILENCE; CHUNK];
        let converted = &mut converted[..values.len()];
        // The two slices are as long as each other, so this does not fail.
        clipped += tutti_buffers::convert(values, converted).unwrap_or(0);
        for (&value, slot) in converted.iter().zip(&mut slots) {
            *slot = to_device(value);
        }
    }
    clipped
}

/// The values converted at once.
const CHUNK: usize = 64;

/// Opens a stream with `config`, or if that fails, with the buffer size of the device's choice.
///
/// Returns the settings that it opened with too, and the first error if neither does.
pub(crate) fn with_buffer_size<T>(
    config: StreamConfig,
    mut open: impl FnMut(StreamConfig) -> Result<T, DeviceError>,
) -> Result<(StreamConfig, T), DeviceError> {
    let error = match open(config) {
        Ok(opened) => return Ok((config, opened)),
        Err(error) => error,
    };
    let own = StreamConfig {
        buffer_size: None,
        ..config
    };
    if config == own {
        return Err(error);
    }
    open(own).map(|opened| (own, opened)).map_err(|_| error)
}

/// The times of one buffer that a device plays, on the clock of [`Stream::now`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputTime {
    /// When the device asked for the buffer.
    pub called: Duration,
    /// When the buffer's first frame is heard.
    ///
    /// A backend that does not know gives zero. A time before `called` counts as unknown.
    pub heard: Duration,
}

/// Fills a device's buffers with the sound of a graph.
///
/// A backend gets one in [`OutputDevice::open_output`], and calls [`render`](Self::render) for each
/// buffer that the device needs. Dropping it gives the renderer back to the [`Output`].
pub struct OutputCallback<F: Float> {
    slot: CallbackStateSlot<Render<F>>,
    reporter: Reporter,
}

impl<F: Float> core::fmt::Debug for OutputCallback<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OutputCallback").finish_non_exhaustive()
    }
}

impl<F: Float> OutputCallback<F> {
    /// Fills `data`, which holds one value for each channel, frame after frame.
    ///
    /// It has to hold whole frames, with the channels of the configuration that was opened.
    ///
    /// `T` is the sample format to convert to, and `to_device` makes the device's own type of it.
    /// It is `|value| value` where they are the same. The buffer is silent if there is nothing to
    /// play.
    ///
    /// It neither allocates nor waits, and a panic of the graph does not leave it.
    pub fn render<T: Sample, D: Copy>(
        &mut self,
        data: &mut [D],
        time: OutputTime,
        to_device: impl Fn(T) -> D + Copy,
    ) {
        let _scope = RealtimeScope::enter();
        data.fill(to_device(T::SILENCE));
        if let Some(render) = self.slot.get() {
            render.render(data, time, to_device, &self.reporter);
        }
    }
}
