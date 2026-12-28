//! A device feeding an inlet of the graph.

use crate::callback_state::{self, CallbackStateReceiver, CallbackStateSender};
use crate::events::{self, EventReceiver, Reporter};
use crate::output::open_with_buffer_size;
use crate::panic_catcher::PanicCatcher;
use crate::resampler::{InputResampler, MAX_INPUT_FRAMES};
use crate::status::{self, InputCounts, InputStatus, InputStatusWriter, StatusReader};
use crate::{
    DeviceError, DeviceErrorKind, Event, InputDevice, OpenError, OpenErrorKind, StopError, Stream,
    StreamConfig,
};
use std::time::Duration;
use tutti_buffers::{Interleaved, Sample};
use tutti_graph::{Float, SampleRate, Seconds};
use tutti_nodes_inlet::InletWriter;
use tutti_rt_notify::Notifier;
use tutti_rt_scope::RealtimeScope;
use web_time::Instant;

/// Makes the conversion from the rate of the device to that of the inlet, for its channels.
type ResamplerConstructor<F> = fn(SampleRate, SampleRate, usize) -> Option<InputResampler<F>>;

/// A device, such as a microphone or a line input, feeding sound into an audio graph.
///
/// Sound enters a graph through an *inlet*, a node from [`tutti_nodes_inlet`]. Creating an inlet
/// also gives an [`InletWriter`], and an `Input` takes that writer and pushes what the device
/// records into it, converted to the graph's number type. To play a graph, use
/// [`Output`](crate::Output).
///
/// Two kinds of inlet suit two cases:
///
/// * A [`FollowingInlet`](tutti_nodes_inlet::FollowingInlet) for a device with a clock of its
///   own, such as a USB microphone next to the built-in speakers. Two devices set to one rate
///   still run at slightly different speeds, and this inlet adjusts to the difference.
/// * An [`Inlet`](tutti_nodes_inlet::Inlet) for a device that shares the output's clock.
///
/// # Examples
///
/// Recording the first channel of a microphone:
///
/// ```no_run
/// use tutti_audio_device::tutti_graph::{ChannelMap, Samples};
/// use tutti_audio_device::tutti_nodes_inlet::FollowingInlet;
/// use tutti_audio_device::{Input, InputDevice};
///
/// fn record(microphone: &impl InputDevice) -> Result<Input<f32>, Box<dyn std::error::Error>> {
///     let config = microphone.input_config(None)?;
///
///     // `inlet` is the node to add to a graph built for this rate. It takes one channel,
///     // buffers up to 8192 frames and aims to keep 2048 waiting.
///     let (inlet, writer, _readings) = FollowingInlet::<f32>::new(
///         ChannelMap::MONO,
///         Samples::new(8192),
///         config.sample_rate,
///         Samples::new(2048),
///     );
///     let input = Input::open(microphone, config, &[0], writer)?;
///     input.play()?;
///     Ok(input)
/// }
/// ```
///
/// # Frames that do not fit
///
/// The inlet buffers what has arrived and the graph has not yet read. A *frame* is one value for
/// every channel at one instant. Frames with no room in that buffer are dropped and counted in
/// [`InputStatus::dropped_frames`]. Once the inlet's node is gone the writer refuses every frame,
/// and all of them are counted there.
///
/// # Delay from microphone to speaker
///
/// Add up three readings and the graph's own latency (the delay its nodes add):
///
/// * [`InputStatus::latency`], from the device to this crate;
/// * the inlet's delay, which a following inlet reports as
///   [`lead`](tutti_nodes_inlet::FollowReadings::lead);
/// * [`OutputStatus::latency`](crate::OutputStatus::latency), from the graph to the speaker.
///
/// # Dropping it
///
/// Dropping an `Input` stops the stream and drops the writer on the dropping thread. It waits for
/// the backend as [dropping an `Output`](crate::Output#dropping-it) does, and past that the writer
/// stays with the backend. In a web page it does not wait.
pub struct Input<F: Float> {
    // First: the stream's callback goes before the channels it sends through.
    stream: Box<dyn Stream>,
    state_sender: CallbackStateSender<CaptureState<F>>,
    status_reader: StatusReader<InputCounts>,
    event_receiver: EventReceiver,
    /// The frames the writer had accepted when the stream took it.
    accepted_before: u64,
    latency_offset: Seconds,
    config: StreamConfig,
}

impl<F: Float> core::fmt::Debug for Input<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Input").finish_non_exhaustive()
    }
}

impl<F: Float> Input<F> {
    /// Creates a stream, not yet recording, that pushes what `device` records into `writer`.
    ///
    /// [`InputDevice::input_config`] gives a `config` that works. `channels` picks the device
    /// channels to record, counted from 0: `channels[0]` feeds the inlet's channel 0, and so on.
    /// One device channel may be picked more than once, so `&[0, 0]` feeds a mono microphone into
    /// both channels of a stereo inlet. Call [`play`](Self::play) to start.
    ///
    /// The stream's sample rate (frames per second) must be the rate the inlet was made for. For a
    /// device that does not have that rate, use [`open_resampled`](Self::open_resampled). Some
    /// backends resample internally, such as ALSA's `plug` devices, so a rate that a device lists
    /// does not show that its converter runs at that rate.
    ///
    /// The [type's example](Self#examples) shows a call.
    ///
    /// # Errors
    ///
    /// Every error gives the writer back, through [`OpenError::into_inner`]. Its
    /// [`kind`](OpenError::kind) is:
    ///
    /// * [`OpenErrorKind::SampleRateMismatch`] if `config.sample_rate` is not the inlet's rate.
    /// * [`OpenErrorKind::ChannelCountMismatch`] if `channels` does not have one entry for each
    ///   inlet channel.
    /// * [`OpenErrorKind::ChannelNotFound`] if `channels` names a channel the stream does not have.
    /// * [`OpenErrorKind::Device`] if the device did not open.
    pub fn open<D: InputDevice + ?Sized>(
        device: &D,
        config: StreamConfig,
        channels: &[u16],
        writer: InletWriter<F>,
    ) -> Result<Self, OpenError<InletWriter<F>>> {
        Self::open_with_resampler(device, config, channels, writer, None)
    }

    /// Creates a stream, not yet recording, that pushes what `device` records into `writer`, at
    /// another sample rate than the inlet's.
    ///
    /// It is [`open`](Self::open), but `config.sample_rate` can be any that the device has. If it
    /// is the inlet's rate, nothing is resampled and the two do the same.
    ///
    /// Use it for a microphone that does not have the graph's rate, such as many headsets. The
    /// conversion delays the sound by about 130 frames of the lower rate (8 ms at 16 kHz), and
    /// removes what is close to half of that rate or above it.
    ///
    /// The frames of an [`InputStatus`] are the inlet's, as in every stream, and its times include
    /// the delay.
    ///
    /// # Errors
    ///
    /// Those of [`open`](Self::open), except that [`OpenErrorKind::SampleRateMismatch`] means that
    /// one of the rates is not a whole number of hertz, or more than 64 times the other.
    ///
    /// # Examples
    ///
    /// Recording a microphone into a graph of any rate:
    ///
    /// ```no_run
    /// use tutti_audio_device::tutti_nodes_inlet::InletWriter;
    /// use tutti_audio_device::{Input, InputDevice};
    ///
    /// fn record(
    ///     microphone: &impl InputDevice,
    ///     writer: InletWriter<f32>,
    /// ) -> Result<Input<f32>, Box<dyn std::error::Error>> {
    ///     // At the inlet's rate if the microphone has it.
    ///     let config = microphone.input_config(Some(writer.sample_rate()))?;
    ///     let input = Input::open_resampled(microphone, config, &[0], writer)?;
    ///     input.play()?;
    ///     Ok(input)
    /// }
    /// ```
    pub fn open_resampled<D: InputDevice + ?Sized>(
        device: &D,
        config: StreamConfig,
        channels: &[u16],
        writer: InletWriter<F>,
    ) -> Result<Self, OpenError<InletWriter<F>>>
    where
        F: rubato::Sample,
    {
        Self::open_with_resampler(device, config, channels, writer, Some(InputResampler::new))
    }

    fn open_with_resampler<D: InputDevice + ?Sized>(
        device: &D,
        config: StreamConfig,
        channels: &[u16],
        writer: InletWriter<F>,
        resampler: Option<ResamplerConstructor<F>>,
    ) -> Result<Self, OpenError<InletWriter<F>>> {
        let inlet_rate = writer.sample_rate();
        let inlet_channel_count = writer.map().channels().count();
        let is_same_rate = config.sample_rate == inlet_rate;
        let resampler = resampler.filter(|_| !is_same_rate);
        let resampler =
            resampler.and_then(|new| new(config.sample_rate, inlet_rate, inlet_channel_count));
        let refusal = if !is_same_rate && resampler.is_none() {
            Some(OpenErrorKind::SampleRateMismatch {
                device: config.sample_rate,
                graph: inlet_rate,
            })
        } else if channels.len() != inlet_channel_count {
            Some(OpenErrorKind::ChannelCountMismatch {
                given: channels.len(),
                inlet: inlet_channel_count,
            })
        } else {
            channels
                .iter()
                .find(|&&channel| usize::from(channel) >= config.channels.channels().count())
                .map(|&channel| OpenErrorKind::ChannelNotFound {
                    channel,
                    channels: config.channels.channels(),
                })
        };
        if let Some(kind) = refusal {
            return Err(OpenError::new(kind, writer));
        }
        let opened = open_with_buffer_size(config, |config| {
            let (state_sender, state_receiver) = callback_state::callback_state_channel();
            let (reporter, event_receiver) = events::event_channel();
            let callback = InputCallback {
                state_receiver,
                reporter: reporter.clone(),
            };
            let stream = device.open_input(config, callback, reporter)?;
            Ok((stream, state_sender, event_receiver))
        });
        let (config, (stream, mut state_sender, event_receiver)) = match opened {
            Ok(opened) => opened,
            Err(error) => return Err(OpenError::new(OpenErrorKind::Device(error), writer)),
        };
        let (status_writer, status_reader) = status::input_status_channel(inlet_rate);
        let accepted_before = writer.accepted();
        let capture_state = CaptureState {
            writer,
            device_channels: channels.to_vec(),
            device_channel_count: config.channels.channels().count(),
            chunk: vec![F::SILENCE; MAX_INPUT_FRAMES * inlet_channel_count],
            resampler,
            status_writer,
            panic_catcher: PanicCatcher::new(),
        };
        if let Err(capture_state) = state_sender.send(capture_state) {
            let error = DeviceError::new(DeviceErrorKind::Invalidated);
            return Err(OpenError::new(
                OpenErrorKind::Device(error),
                capture_state.writer,
            ));
        }
        Ok(Self {
            stream,
            state_sender,
            status_reader,
            event_receiver,
            accepted_before,
            latency_offset: Seconds::new(0.0),
            config,
        })
    }

    /// Starts or resumes recording.
    ///
    /// See [`pause`](Self::pause) for an example.
    ///
    /// # Errors
    ///
    /// Returns the backend's error if it cannot start the stream.
    pub fn play(&self) -> Result<(), DeviceError> {
        self.stream.play()
    }

    /// Returns `true` while the system holds the stream back until the user does something.
    ///
    /// It is as for [`Output::is_waiting_for_user`](crate::Output::is_waiting_for_user).
    #[must_use]
    pub fn is_waiting_for_user(&self) -> bool {
        self.stream.is_waiting_for_user()
    }

    /// Pauses recording; [`play`](Self::play) resumes it.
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
    /// use tutti_audio_device::{DeviceError, Input};
    ///
    /// fn take_a_break(input: &Input<f32>) -> Result<(), DeviceError> {
    ///     input.pause()?;
    ///     thread::sleep(Duration::from_secs(1));
    ///     input.play()
    /// }
    /// ```
    pub fn pause(&self) -> Result<(), DeviceError> {
        self.stream.pause()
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
    /// [`InputStatus`] has an example.
    #[must_use]
    pub fn status(&self) -> InputStatus {
        let mut status = self.status_reader.read(self.stream.now(), Instant::now());
        status.add_latency(self.latency_offset);
        status.dropouts = self.event_receiver.dropouts();
        status.events_lost = self.event_receiver.events_lost();
        status.accepted_before = self.accepted_before;
        status
    }

    /// Returns the next thing the stream reported, or `None` when there is nothing to read.
    ///
    /// The order and the kinds of event are those of
    /// [`Output::next_event`](crate::Output::next_event).
    #[must_use]
    pub fn next_event(&self) -> Option<Event> {
        self.event_receiver.next_event()
    }

    /// Returns `true` once the stream can report nothing more, as
    /// [`Output::is_closed`](crate::Output::is_closed) does.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.event_receiver.is_closed()
    }

    /// Returns the stream set to notify `notifier` when there is something to read.
    ///
    /// It works as [`Output::with_notifier`](crate::Output::with_notifier) does, which has an
    /// example: the notifier is notified when the stream reports an event, when it
    /// [closes](Self::is_closed), and once during this call, for anything reported earlier. Several
    /// reports can arrive as one wake-up, so read until [`next_event`](Self::next_event) returns
    /// `None` each time. A [dropout](crate::InputStatus::dropouts) is only counted and does not
    /// notify.
    ///
    /// # Panics
    ///
    /// Panics if the stream already has a notifier.
    #[must_use]
    pub fn with_notifier(self, notifier: Notifier) -> Self {
        self.event_receiver.set_notifier(notifier);
        self
    }

    /// Corrects the delay that the device states, by adding `offset` to it.
    ///
    /// Devices often state a delay that is too short, because they leave out a part of their own. A
    /// recording that is placed by it then lands late. Let the user set this if they notice it. It
    /// can be negative, for a device that states too much.
    ///
    /// It changes [`InputStatus::latency`] and the times of an [`InputStatus`], from the next one
    /// on, and no sound. It is zero at first.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::Input;
    /// use tutti_audio_device::tutti_graph::Seconds;
    ///
    /// fn correct(input: &mut Input<f32>, milliseconds: f64) {
    ///     input.set_latency_offset(Seconds::new(milliseconds / 1000.0));
    /// }
    /// ```
    pub fn set_latency_offset(&mut self, offset: Seconds) {
        self.latency_offset = offset;
    }

    /// Stops the stream and returns the writer, so that another stream can be opened with it.
    ///
    /// It waits for the backend as [dropping an `Output`](crate::Output#dropping-it) does.
    ///
    /// # Errors
    ///
    /// * [`StopError::Panicked`] if the callback panicked. The writer is dropped here.
    /// * [`StopError::NotReturned`] if the backend still has the callback when the wait ends. The
    ///   writer stays with the backend. In a web page
    ///   it means that the callback panicked.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::{Input, StopError};
    /// use tutti_audio_device::tutti_nodes_inlet::InletWriter;
    ///
    /// fn close(input: Input<f32>) -> Result<InletWriter<f32>, StopError> {
    ///     input.stop()
    /// }
    /// ```
    pub fn stop(self) -> Result<InletWriter<F>, StopError> {
        self.stop_and_count().0
    }

    /// Stops as [`stop`](Self::stop) does. Returns also how many frames were dropped in all, with
    /// those of the callbacks that ran until the end.
    pub(crate) fn stop_and_count(self) -> (Result<InletWriter<F>, StopError>, u64) {
        let Self {
            stream,
            mut state_sender,
            status_reader,
            ..
        } = self;
        drop(stream);
        let stopped = match state_sender.take_back() {
            None => Err(StopError::NotReturned),
            Some(state) if state.panic_catcher.has_panicked() => Err(StopError::Panicked),
            Some(state) => Ok(state.writer),
        };
        (stopped, status_reader.dropped_frames())
    }
}

/// What the callback captures with.
struct CaptureState<F: Float> {
    writer: InletWriter<F>,
    /// The device channel of each inlet channel.
    device_channels: Vec<u16>,
    /// Device channels in a frame.
    device_channel_count: usize,
    /// [`MAX_INPUT_FRAMES`] frames of the inlet's width, interleaved.
    chunk: Vec<F>,
    /// If the device has another sample rate than the inlet.
    resampler: Option<InputResampler<F>>,
    status_writer: InputStatusWriter,
    panic_catcher: PanicCatcher,
}

impl<F: Float> CaptureState<F> {
    fn capture<T: Sample, D: Copy>(
        &mut self,
        data: &[D],
        time: InputTime,
        from_device: impl Fn(D) -> T,
        reporter: &Reporter,
    ) {
        let started_at = Instant::now();
        let Self {
            writer,
            device_channels,
            device_channel_count,
            chunk,
            resampler,
            status_writer,
            panic_catcher,
        } = self;
        let width = (*device_channel_count).max(1);
        let device_frames = data.len() / width;
        // The frames of the inlet, and how much earlier than the device's the first was recorded.
        let (frames, delay) = match resampler {
            Some(resampler) => (resampler.inlet_frames(device_frames), resampler.delay()),
            None => (device_frames, Duration::ZERO),
        };
        // A time of recording after the callback's own is no time.
        let latency = time.called_at.checked_sub(time.recorded_at);
        // Nor is one before the clock's start, which the first frames of a converted stream can
        // have.
        let recorded = latency.and_then(|_| time.recorded_at.checked_sub(delay));
        status_writer.start(frames, latency.map(|latency| latency + delay), recorded);

        let mut dropped_frames = 0;
        panic_catcher.run_unless_panicked(chunk, F::SILENCE, reporter, |chunk| {
            let inlet = writer.map().channels();
            if inlet.count() == 0 {
                return;
            }
            let mut push = |chunk: &[F]| {
                let count = chunk.len() / inlet.count();
                // What fits, the oldest first; the ring takes whole pushes only.
                let fit_count = count.min(writer.remaining_capacity().get());
                dropped_frames += (count - fit_count) as u64;
                if let Ok(view) = Interleaved::new(&chunk[..fit_count * inlet.count()], inlet) {
                    // There is room for the view, so it is refused only once the node is gone,
                    // and then its frames are dropped too.
                    if writer.push(view).is_err() {
                        dropped_frames += fit_count as u64;
                    }
                }
            };
            for frames in data.chunks(MAX_INPUT_FRAMES * width) {
                if let Some(resampler) = resampler {
                    let count = frames.len() / width;
                    let (planes, count) = resampler.process(count, |index, plane| {
                        let channel = usize::from(device_channels[index]);
                        let values = frames.iter().skip(channel).step_by(width);
                        for (sample, &value) in plane.iter_mut().zip(values) {
                            *sample = from_device(value).convert_to::<F>();
                        }
                    });
                    for start in (0..count).step_by(MAX_INPUT_FRAMES) {
                        let end = count.min(start + MAX_INPUT_FRAMES);
                        for (index, plane) in planes.iter().enumerate() {
                            let samples = chunk.iter_mut().skip(index).step_by(inlet.count());
                            for (sample, &value) in samples.zip(&plane[start..end]) {
                                *sample = value;
                            }
                        }
                        push(&chunk[..(end - start) * inlet.count()]);
                    }
                    continue;
                }
                let mut count = 0;
                for (to, from) in chunk
                    .chunks_mut(inlet.count())
                    .zip(frames.chunks_exact(width))
                {
                    for (sample, &channel) in to.iter_mut().zip(device_channels.iter()) {
                        *sample = from_device(from[usize::from(channel)]).convert_to::<F>();
                    }
                    count += 1;
                }
                push(&chunk[..count * inlet.count()]);
            }
        });
        status_writer.finish(started_at.elapsed(), dropped_frames);
    }
}

/// The times of one buffer that a device recorded, on the clock of [`Stream::now`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputTime {
    /// When the device handed the buffer over.
    pub called_at: Duration,
    /// When the buffer's first frame was recorded.
    ///
    /// A backend that does not know gives [`Duration::MAX`]. A time after `called_at` counts as
    /// unknown.
    pub recorded_at: Duration,
}

/// Takes the buffers that a device records into a graph.
///
/// A backend gets one in [`InputDevice::open_input`], and calls [`capture`](Self::capture) with
/// each buffer that the device recorded. Dropping it gives the writer back to the [`Input`].
pub struct InputCallback<F: Float> {
    state_receiver: CallbackStateReceiver<CaptureState<F>>,
    reporter: Reporter,
}

impl<F: Float> core::fmt::Debug for InputCallback<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("InputCallback").finish_non_exhaustive()
    }
}

impl<F: Float> InputCallback<F> {
    /// Takes `data`, which holds one value for each channel, frame after frame.
    ///
    /// It has to hold whole frames, with the channels of the configuration that was opened.
    ///
    /// `T` is the sample format to convert from, and `from_device` makes it of the device's own
    /// type. It is `|value| value` where they are the same.
    ///
    /// It neither allocates nor waits, and a panic does not leave it.
    pub fn capture<T: Sample, D: Copy>(
        &mut self,
        data: &[D],
        time: InputTime,
        from_device: impl Fn(D) -> T,
    ) {
        let _scope = RealtimeScope::enter();
        self.state_receiver.with_state(|capture_state| {
            capture_state.capture(data, time, from_device, &self.reporter);
        });
    }
}
