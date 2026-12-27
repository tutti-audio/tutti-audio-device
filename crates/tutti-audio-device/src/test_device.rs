//! A device for tests.

#![expect(
    clippy::disallowed_types,
    reason = "a test can use the device in its callback, where the shared lock panics"
)]

use crate::{
    DeviceError, DeviceErrorKind, DeviceId, InputCallback, InputDevice, InputTime, OutputCallback,
    OutputDevice, OutputTime, Reporter, Stream, StreamConfig,
};
use core::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tutti_buffers::{ChannelMap, SampleFormat};
use tutti_graph::{Float, SampleRate, Samples};

/// What the clock reads at first. A device's clock does not begin with its stream, and a time of
/// recording can be before it.
const CLOCK_START: Duration = Duration::from_secs(1);

type RenderFn = Box<dyn FnMut(&mut [f32], OutputTime) + Send>;
type CaptureFn = Box<dyn FnMut(&[f32], InputTime) + Send>;

/// A device for tests, which plays, records and fails when the test says so.
///
/// Give it to the code under test like any other device, and keep a clone: all clones are one
/// device. It needs the `test-device` feature, for `[dev-dependencies]`.
///
/// Nothing happens by itself. [`render`](Self::render) asks for sound and returns it, and
/// [`record`](Self::record) hands sound over, both on the thread that calls. Its clock goes on by
/// the time that this sound lasts, and by [`advance`](Self::advance).
///
/// It has one stream for output and one for input. A second one takes the place of the first.
///
/// # Examples
///
/// Testing that a program goes on when the device is unplugged:
///
/// ```
/// use tutti_audio_device::tutti_graph::Graph;
/// use tutti_audio_device::{Event, Output, OutputDevice, Routing, TestDevice};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let headphones = TestDevice::new("Headphones");
/// let config = headphones.output_config(None)?;
/// let parts = Graph::<f32>::builder().sample_rate(config.sample_rate).build()?;
/// let output = Output::open(&headphones, config, Routing::new(), parts.renderer)?;
/// output.play()?;
/// // Four frames of two channels.
/// assert_eq!(headphones.render(4), Some(vec![0.0; 8]));
///
/// headphones.unplug();
/// assert!(matches!(output.next_event(), Some(Event::Lost(_))));
/// assert_eq!(headphones.render(4), None);
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct TestDevice(Arc<SharedTestDevice>);

struct SharedTestDevice {
    name: String,
    state: Mutex<DeviceState>,
    // Nothing here is locked while a callback runs but the callback, so that it can use the device.
    output_callback: Mutex<Option<StreamCallback<RenderFn>>>,
    input_callback: Mutex<Option<StreamCallback<CaptureFn>>>,
}

struct DeviceState {
    channels: ChannelMap,
    /// The first is the default.
    sample_rates: Vec<SampleRate>,
    latency: Duration,
    clock_time: Duration,
    is_unplugged: bool,
    open_error: Option<DeviceErrorKind>,
    play_error: Option<DeviceErrorKind>,
    is_waiting_for_user: bool,
    is_keeping_callbacks: bool,
    open_count: usize,
    output_stream: Option<OpenStream>,
    input_stream: Option<OpenStream>,
}

#[derive(Clone, Copy)]
struct OpenStream {
    /// Which stream it is, so that the end of an old one does not close a newer.
    stream_number: usize,
    config: StreamConfig,
    is_playing: bool,
    /// Whether it was to play and may not yet.
    is_waiting_to_play: bool,
    /// Whether it reported an error after which it does not go on.
    is_lost: bool,
}

/// What a backend was given for a stream.
struct StreamCallback<C> {
    callback: Arc<Mutex<C>>,
    reporter: Reporter,
}

#[derive(Clone, Copy)]
enum Direction {
    Output,
    Input,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl TestDevice {
    /// Creates a device with two channels at 48 kHz, which is plugged in.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self(Arc::new(SharedTestDevice {
            name: name.into(),
            state: Mutex::new(DeviceState {
                channels: ChannelMap::STEREO,
                sample_rates: vec![SampleRate::HZ_48000],
                latency: Duration::ZERO,
                clock_time: CLOCK_START,
                is_unplugged: false,
                open_error: None,
                play_error: None,
                is_waiting_for_user: false,
                is_keeping_callbacks: false,
                open_count: 0,
                output_stream: None,
                input_stream: None,
            }),
            output_callback: Mutex::new(None),
            input_callback: Mutex::new(None),
        }))
    }

    /// Returns its id, which is its name.
    #[must_use]
    pub fn id(&self) -> DeviceId {
        DeviceId::new(self.0.name.clone())
    }

    /// Sets the channels that the device has.
    #[must_use]
    pub fn with_channels(self, channels: ChannelMap) -> Self {
        self.lock_state().channels = channels;
        self
    }

    /// Sets the only sample rates that the device has. It prefers the first.
    ///
    /// # Panics
    ///
    /// Panics if there are none.
    #[must_use]
    pub fn with_sample_rates(self, rates: impl IntoIterator<Item = SampleRate>) -> Self {
        let rates: Vec<_> = rates.into_iter().collect();
        assert!(!rates.is_empty(), "a device has a sample rate");
        self.lock_state().sample_rates = rates;
        self
    }

    /// Sets how long sound takes from the program to the ear, or from the microphone to the
    /// program.
    ///
    /// It is zero at first.
    #[must_use]
    pub fn with_latency(self, latency: Duration) -> Self {
        self.lock_state().latency = latency;
        self
    }

    /// Asks for the next `frames` frames and returns them, with one value for each channel, frame
    /// after frame.
    ///
    /// Returns `None` if no output is playing, and while its callback runs already.
    pub fn render(&self, frames: usize) -> Option<Vec<f32>> {
        let (stream, called_at, latency) = self.begin_callback(Direction::Output)?;
        let callback = lock(&self.0.output_callback)
            .as_ref()
            .map(|stream_callback| Arc::clone(&stream_callback.callback))?;
        let mut callback = callback.try_lock().ok()?;
        let mut buffer = vec![0.0; frames * stream.config.channels.channels().count()];
        let heard_at = called_at + latency;
        callback(
            &mut buffer,
            OutputTime {
                called_at,
                heard_at,
            },
        );
        self.advance_clock_by_frames(frames, stream.config.sample_rate);
        Some(buffer)
    }

    /// Hands over what the microphone recorded, with one value for each channel, frame after frame.
    ///
    /// Returns `false` if no input is recording, and while its callback runs already.
    ///
    /// # Panics
    ///
    /// Panics if `samples` are not whole frames.
    pub fn record(&self, samples: &[f32]) -> bool {
        let Some((stream, now, latency)) = self.begin_callback(Direction::Input) else {
            return false;
        };
        let channels = stream.config.channels.channels().count();
        assert!(samples.len().is_multiple_of(channels), "whole frames");
        let callback = lock(&self.0.input_callback)
            .as_ref()
            .map(|stream_callback| Arc::clone(&stream_callback.callback));
        let Some(callback) = callback else {
            return false;
        };
        let Ok(mut callback) = callback.try_lock() else {
            return false;
        };
        // A buffer is handed over once its last frame is there.
        self.advance_clock_by_frames(samples.len() / channels, stream.config.sample_rate);
        let called_at = self.lock_state().clock_time;
        // Before the clock's start there is no time.
        let recorded_at = now.checked_sub(latency).unwrap_or(Duration::MAX);
        callback(
            samples,
            InputTime {
                called_at,
                recorded_at,
            },
        );
        true
    }

    /// Lets `time` pass on the clock of the device, in which it asks for nothing.
    pub fn advance(&self, time: Duration) {
        self.lock_state().clock_time += time;
    }

    /// Takes the device away: its streams are lost and none opens, until it is
    /// [plugged in](Self::plug_in) again.
    pub fn unplug(&self) {
        self.lock_state().is_unplugged = true;
        self.report_error(DeviceErrorKind::NotAvailable);
    }

    /// Brings an [unplugged](Self::unplug) device back. Streams that were open stay lost.
    pub fn plug_in(&self) {
        self.lock_state().is_unplugged = false;
    }

    /// Refuses to open with an error of this kind from now on, or no longer with `None`.
    pub fn refuse_to_open(&self, error: impl Into<Option<DeviceErrorKind>>) {
        self.lock_state().open_error = error.into();
    }

    /// Refuses to play or to record with an error of this kind from now on, or no longer with
    /// `None`.
    pub fn refuse_to_play(&self, error: impl Into<Option<DeviceErrorKind>>) {
        self.lock_state().play_error = error.into();
    }

    /// Lets no stream start from now on, as a browser does before the first click, or again with
    /// `false`.
    ///
    /// A stream that was to play then starts with the next call of `play`, and one that plays goes
    /// on. A browser also asks for its first buffers before the click, which this device does not.
    pub fn set_waiting_for_user(&self, is_waiting: bool) {
        self.lock_state().is_waiting_for_user = is_waiting;
    }

    /// Reports an error to the streams that are open, as the system does.
    ///
    /// After a [loss](DeviceErrorKind::is_loss) they do not go on.
    pub fn report_error(&self, kind: DeviceErrorKind) {
        if kind.is_loss() {
            let mut state = self.lock_state();
            for direction in [Direction::Output, Direction::Input] {
                if let Some(stream) = state.find_stream(direction) {
                    stream.is_lost = true;
                }
            }
        }
        let output = lock(&self.0.output_callback)
            .as_ref()
            .map(|stream_callback| stream_callback.reporter.clone());
        let input = lock(&self.0.input_callback)
            .as_ref()
            .map(|stream_callback| stream_callback.reporter.clone());
        for reporter in [output, input].into_iter().flatten() {
            reporter.report_error(DeviceError::new(kind));
        }
    }

    /// Keeps the callbacks when a stream is closed from now on, as a backend that hangs, until
    /// [`drop_callbacks`](Self::drop_callbacks).
    ///
    /// Closing a stream then waits for up to five seconds.
    pub fn keep_callbacks(&self) {
        self.lock_state().is_keeping_callbacks = true;
    }

    /// Drops the callbacks, also those of streams that are open, as a system that ends without a
    /// word.
    ///
    /// It ends [`keep_callbacks`](Self::keep_callbacks).
    pub fn drop_callbacks(&self) {
        self.lock_state().is_keeping_callbacks = false;
        let output = lock(&self.0.output_callback).take();
        let input = lock(&self.0.input_callback).take();
        drop((output, input));
    }

    /// Returns the configuration of the output that is open.
    #[must_use]
    pub fn opened_output_config(&self) -> Option<StreamConfig> {
        self.lock_state().output_stream.map(|stream| stream.config)
    }

    /// Returns the configuration of the input that is open.
    #[must_use]
    pub fn opened_input_config(&self) -> Option<StreamConfig> {
        self.lock_state().input_stream.map(|stream| stream.config)
    }

    /// Returns how many streams were opened, of both kinds.
    #[must_use]
    pub fn open_count(&self) -> usize {
        self.lock_state().open_count
    }

    fn lock_state(&self) -> MutexGuard<'_, DeviceState> {
        lock(&self.0.state)
    }

    /// The stream that plays or records, the time and the latency.
    fn begin_callback(&self, direction: Direction) -> Option<(OpenStream, Duration, Duration)> {
        let mut state = self.lock_state();
        let (now, latency) = (state.clock_time, state.latency);
        let stream = state.find_stream(direction);
        let stream = stream.filter(|stream| stream.is_playing && !stream.is_lost)?;
        Some((*stream, now, latency))
    }

    fn advance_clock_by_frames(&self, frames: usize, rate: SampleRate) {
        self.advance(Duration::from_secs_f64(frames as f64 / rate.get()));
    }

    fn choose_config(
        &self,
        requested_rate: Option<SampleRate>,
    ) -> Result<StreamConfig, DeviceError> {
        let state = self.lock_state();
        if state.is_unplugged {
            return Err(DeviceError::new(DeviceErrorKind::NotAvailable));
        }
        let mut rates = state.sample_rates.iter();
        let rate = rates.find(|rate| Some(**rate) == requested_rate);
        Ok(StreamConfig {
            channels: state.channels,
            sample_rate: *rate.unwrap_or(&state.sample_rates[0]),
            format: SampleFormat::F32,
            buffer_size: None,
        })
    }

    /// Notes a new stream, if the device opens with `config`.
    fn open_stream(
        &self,
        direction: Direction,
        config: StreamConfig,
    ) -> Result<TestStream, DeviceError> {
        let mut state = self.lock_state();
        let error = if state.is_unplugged {
            Some(DeviceErrorKind::NotAvailable)
        } else if !state.sample_rates.contains(&config.sample_rate)
            || config.channels.channels() != state.channels.channels()
        {
            Some(DeviceErrorKind::UnsupportedConfig)
        } else {
            state.open_error
        };
        if let Some(kind) = error {
            return Err(DeviceError::new(kind));
        }
        state.open_count += 1;
        let stream_number = state.open_count;
        *state.stream_entry(direction) = Some(OpenStream {
            stream_number,
            config,
            is_playing: false,
            is_waiting_to_play: false,
            is_lost: false,
        });
        Ok(TestStream {
            device: self.clone(),
            direction,
            stream_number,
        })
    }
}

impl DeviceState {
    fn stream_entry(&mut self, direction: Direction) -> &mut Option<OpenStream> {
        match direction {
            Direction::Output => &mut self.output_stream,
            Direction::Input => &mut self.input_stream,
        }
    }

    fn find_stream(&mut self, direction: Direction) -> Option<&mut OpenStream> {
        self.stream_entry(direction).as_mut()
    }
}

impl fmt::Debug for TestDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("TestDevice").field(&self.0.name).finish()
    }
}

impl fmt::Display for TestDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.name)
    }
}

impl OutputDevice for TestDevice {
    fn output_id(&self) -> Option<DeviceId> {
        Some(self.id())
    }

    fn output_config(&self, sample_rate: Option<SampleRate>) -> Result<StreamConfig, DeviceError> {
        self.choose_config(sample_rate)
    }

    fn open_output<F: Float>(
        &self,
        config: StreamConfig,
        mut callback: OutputCallback<F>,
        reporter: Reporter,
    ) -> Result<Box<dyn Stream>, DeviceError> {
        let stream = self.open_stream(Direction::Output, config)?;
        let stream_callback = StreamCallback {
            callback: Arc::new(Mutex::new(Box::new(move |buffer: &mut [f32], time| {
                callback.render(buffer, time, |value: f32| value);
            }) as RenderFn)),
            reporter,
        };
        let old_callback = lock(&self.0.output_callback).replace(stream_callback);
        // Outside the lock: it sends the graph back.
        drop(old_callback);
        Ok(Box::new(stream))
    }
}

impl InputDevice for TestDevice {
    fn input_id(&self) -> Option<DeviceId> {
        Some(self.id())
    }

    fn input_config(&self, sample_rate: Option<SampleRate>) -> Result<StreamConfig, DeviceError> {
        self.choose_config(sample_rate)
    }

    fn open_input<F: Float>(
        &self,
        config: StreamConfig,
        mut callback: InputCallback<F>,
        reporter: Reporter,
    ) -> Result<Box<dyn Stream>, DeviceError> {
        let stream = self.open_stream(Direction::Input, config)?;
        let stream_callback = StreamCallback {
            callback: Arc::new(Mutex::new(Box::new(move |buffer: &[f32], time| {
                callback.capture(buffer, time, |value: f32| value);
            }) as CaptureFn)),
            reporter,
        };
        let old_callback = lock(&self.0.input_callback).replace(stream_callback);
        drop(old_callback);
        Ok(Box::new(stream))
    }
}

struct TestStream {
    device: TestDevice,
    direction: Direction,
    stream_number: usize,
}

impl TestStream {
    fn set_playing(&self, is_playing: bool) -> Result<(), DeviceError> {
        let mut state = self.device.lock_state();
        let error = state.play_error.filter(|_| is_playing);
        let is_waiting_for_user = state.is_waiting_for_user;
        let stream = state.find_stream(self.direction);
        // A newer stream took the place of this one, or it is lost.
        let stream =
            stream.filter(|stream| stream.stream_number == self.stream_number && !stream.is_lost);
        let Some(stream) = stream else {
            return Err(DeviceError::new(DeviceErrorKind::NotAvailable));
        };
        if let Some(kind) = error {
            return Err(DeviceError::new(kind));
        }
        let can_play = stream.is_playing || !is_waiting_for_user;
        stream.is_waiting_to_play = is_playing && !can_play;
        stream.is_playing = is_playing && can_play;
        Ok(())
    }
}

impl Stream for TestStream {
    fn play(&self) -> Result<(), DeviceError> {
        self.set_playing(true)
    }

    fn pause(&self) -> Result<(), DeviceError> {
        self.set_playing(false)
    }

    fn now(&self) -> Duration {
        self.device.lock_state().clock_time
    }

    fn is_waiting_for_user(&self) -> bool {
        let mut state = self.device.lock_state();
        let stream = state.find_stream(self.direction);
        stream.is_some_and(|stream| {
            stream.stream_number == self.stream_number && stream.is_waiting_to_play
        })
    }

    fn buffer_size(&self) -> Option<Samples> {
        let mut state = self.device.lock_state();
        state.find_stream(self.direction)?.config.buffer_size
    }
}

impl Drop for TestStream {
    fn drop(&mut self) {
        let mut state = self.device.lock_state();
        let entry = state.stream_entry(self.direction);
        if entry.is_none_or(|stream| stream.stream_number != self.stream_number) {
            return;
        }
        *entry = None;
        let is_keeping_callbacks = state.is_keeping_callbacks;
        drop(state);
        if is_keeping_callbacks {
            return;
        }
        // Dropped outside the locks: it sends the graph back.
        match self.direction {
            Direction::Output => {
                let callback = lock(&self.device.0.output_callback).take();
                drop(callback);
            }
            Direction::Input => {
                let callback = lock(&self.device.0.input_callback).take();
                drop(callback);
            }
        }
    }
}
