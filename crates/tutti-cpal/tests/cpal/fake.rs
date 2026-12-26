//! A sound card for tests, over cpal's `custom` host: an ordinary [`cpal::Device`] whose stream
//! the test drives. The test calls the data and error callbacks with the buffers, times and
//! errors it chooses, on the thread it chooses.
//!
//! A [`FakeCard`] is the device and its one stream. Its clones are the same device.

#![expect(
    clippy::disallowed_types,
    reason = "a backend reports errors inside a data callback, where the shared lock panics"
)]

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{
    BufferSize, Data, DeviceDescription, DeviceDescriptionBuilder, DeviceId, Error, ErrorKind,
    InputCallbackInfo, InputStreamTimestamp, OutputCallbackInfo, OutputStreamTimestamp,
    SampleFormat, SizedSample, StreamConfig, StreamInstant, SupportedStreamConfig,
    SupportedStreamConfigRange,
};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tutti_cpal::Device;

type OutputCallback = Box<dyn FnMut(&mut Data, &OutputCallbackInfo) + Send>;
type InputCallback = Box<dyn FnMut(&Data, &InputCallbackInfo) + Send>;
type ErrorCallback = Box<dyn FnMut(Error) + Send>;

/// The callbacks are apart from the rest and from each other, so that the error callback can be
/// called from inside a data callback, as a backend does.
#[derive(Default)]
struct SharedCard {
    state: Mutex<CardState>,
    output_callback: Mutex<Option<OutputCallback>>,
    input_callback: Mutex<Option<InputCallback>>,
    error_callback: Mutex<Option<ErrorCallback>>,
}

#[derive(Default)]
struct CardState {
    is_keeping_callbacks: bool,
    opened_config: Option<(StreamConfig, SampleFormat)>,
    is_playing: bool,
    open_error: Option<ErrorKind>,
    is_refusing_to_play: bool,
    has_no_name: bool,
    id: Option<String>,
    is_record_only: bool,
    is_refusing_fixed_buffer: bool,
    /// The configurations it was asked to open with.
    asked_configs: Vec<StreamConfig>,
    default_stream_config: Option<SupportedStreamConfig>,
    supported_configs: Vec<SupportedStreamConfigRange>,
    now: Duration,
    /// Where the clock's time passes from, while it is running.
    clock_started_at: Option<Instant>,
    buffer_size: Option<u32>,
}

/// A sound card for tests. See the [module docs](self).
#[derive(Clone, Default)]
pub(crate) struct FakeCard(Arc<SharedCard>);

impl core::fmt::Debug for FakeCard {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Fake").finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn to_stream_instant(since_origin: Duration) -> StreamInstant {
    StreamInstant::new(since_origin.as_secs(), since_origin.subsec_nanos())
}

impl FakeCard {
    /// A device with no stream.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn lock_state(&self) -> MutexGuard<'_, CardState> {
        lock(&self.0.state)
    }

    /// The device, as an app makes one from cpal's.
    #[must_use]
    pub(crate) fn to_device(&self) -> Device {
        Device::new(cpal::platform::CustomDevice::from_device(self.clone()).into())
    }

    /// Makes every stream built from now on fail with `kind`.
    pub(crate) fn refuse_to_open(&self, kind: ErrorKind) {
        self.lock_state().open_error = Some(kind);
    }

    /// Refuses to play from now on, or no longer.
    pub(crate) fn refuse_to_play(&self, refuses: bool) {
        self.lock_state().is_refusing_to_play = refuses;
    }

    /// Has no description from now on, as a device that is gone.
    pub(crate) fn forget_name(&self) {
        self.lock_state().has_no_name = true;
    }

    /// Sets the id that the device states from now on; it states none until then.
    pub(crate) fn set_id(&self, id: &str) {
        self.lock_state().id = Some(id.to_owned());
    }

    /// States no configurations to play with.
    pub(crate) fn only_record(&self) {
        self.lock_state().is_record_only = true;
    }

    /// Refuses every buffer size but its own.
    pub(crate) fn refuse_fixed_buffer(&self) {
        self.lock_state().is_refusing_fixed_buffer = true;
    }

    /// The configurations it was asked to open with, the refused ones too.
    pub(crate) fn asked_configs(&self) -> Vec<StreamConfig> {
        self.lock_state().asked_configs.clone()
    }

    /// Sets the configurations that the device states; it states none until then.
    pub(crate) fn set_configs(
        &self,
        default: SupportedStreamConfig,
        supported: Vec<SupportedStreamConfigRange>,
    ) {
        let mut state = self.lock_state();
        state.default_stream_config = Some(default);
        state.supported_configs = supported;
    }

    fn default_config(&self) -> Result<SupportedStreamConfig, Error> {
        let default = self.lock_state().default_stream_config;
        default.ok_or_else(|| Error::new(ErrorKind::DeviceNotAvailable))
    }

    /// Sets what the stream's clock reads, and leaves it there.
    pub(crate) fn set_now(&self, since_origin: Duration) {
        let mut state = self.lock_state();
        state.now = since_origin;
        state.clock_started_at = None;
    }

    /// Makes the stream's clock go on from `since_origin` as time passes from `start`, as a
    /// device's does. Two fakes given one `start` keep one time between them.
    pub(crate) fn run_clock(&self, start: Instant, since_origin: Duration) {
        let mut state = self.lock_state();
        state.now = since_origin;
        state.clock_started_at = Some(start);
    }

    /// Sets the buffer size the stream states; it states none until then.
    pub(crate) fn set_buffer_size(&self, frames: u32) {
        self.lock_state().buffer_size = Some(frames);
    }

    /// The configuration and format of the stream that is open.
    #[must_use]
    pub(crate) fn opened_config(&self) -> Option<(StreamConfig, SampleFormat)> {
        self.lock_state().opened_config
    }

    /// Whether the stream is open and playing.
    #[must_use]
    pub(crate) fn is_playing(&self) -> bool {
        self.lock_state().is_playing
    }

    /// Calls the output callback with `buffer`, stamped as called at `callback` and played at
    /// `playback` on the stream's clock. Does nothing with no output stream open.
    pub(crate) fn call_output<T: SizedSample>(
        &self,
        buffer: &mut [T],
        callback: Duration,
        playback: Duration,
    ) {
        let info = OutputCallbackInfo::new(OutputStreamTimestamp {
            callback: to_stream_instant(callback),
            playback: to_stream_instant(playback),
        });
        let len = buffer.len();
        // SAFETY: the pointer and the length are those of `buffer`, whose values have the type
        // `T::FORMAT` names, and `data` lives no longer than the borrow of `buffer`.
        let mut data =
            unsafe { Data::from_parts(buffer.as_mut_ptr().cast::<()>(), len, T::FORMAT) };
        if let Some(call) = &mut *lock(&self.0.output_callback) {
            call(&mut data, &info);
        }
    }

    /// Calls the input callback with `buffer`, stamped as called at `callback` and captured at
    /// `capture` on the stream's clock. Does nothing with no input stream open.
    pub(crate) fn call_input<T: SizedSample>(
        &self,
        buffer: &[T],
        callback: Duration,
        capture: Duration,
    ) {
        let info = InputCallbackInfo::new(InputStreamTimestamp {
            callback: to_stream_instant(callback),
            capture: to_stream_instant(capture),
        });
        // SAFETY: the pointer and the length are those of `buffer`, whose values have the type
        // `T::FORMAT` names; an input callback takes `&Data`, so nothing is written through the
        // pointer, and `data` lives no longer than the borrow of `buffer`.
        let data = unsafe {
            Data::from_parts(
                buffer.as_ptr().cast_mut().cast::<()>(),
                buffer.len(),
                T::FORMAT,
            )
        };
        if let Some(call) = &mut *lock(&self.0.input_callback) {
            call(&data, &info);
        }
    }

    /// Calls the error callback with `error`. It may be called from inside a data callback.
    pub(crate) fn call_error(&self, error: Error) {
        if let Some(call) = &mut *lock(&self.0.error_callback) {
            call(error);
        }
    }

    /// Makes a drop of the stream leave its callbacks in place, for
    /// [`drop_callbacks`](Self::drop_callbacks), as a backend does that drops them on a thread
    /// of its own.
    pub(crate) fn keep_callbacks(&self) {
        self.lock_state().is_keeping_callbacks = true;
    }

    /// Drops the callbacks, on this thread.
    pub(crate) fn drop_callbacks(&self) {
        let output = lock(&self.0.output_callback).take();
        let input = lock(&self.0.input_callback).take();
        let error = lock(&self.0.error_callback).take();
        // Outside the locks: a callback's drop is the caller's code.
        drop((output, input, error));
    }
}

impl DeviceTrait for FakeCard {
    type SupportedInputConfigs = std::vec::IntoIter<SupportedStreamConfigRange>;
    type SupportedOutputConfigs = std::vec::IntoIter<SupportedStreamConfigRange>;
    type Stream = FakeStream;

    fn description(&self) -> Result<DeviceDescription, Error> {
        if self.lock_state().has_no_name {
            return Err(Error::new(ErrorKind::DeviceNotAvailable));
        }
        Ok(DeviceDescriptionBuilder::new("Fake").build())
    }

    fn id(&self) -> Result<DeviceId, Error> {
        let id = self.lock_state().id.clone();
        let id = id.ok_or_else(|| Error::new(ErrorKind::DeviceNotAvailable))?;
        Ok(DeviceId::new(cpal::HostId::Custom, id))
    }

    fn supported_input_configs(&self) -> Result<Self::SupportedInputConfigs, Error> {
        Ok(self.lock_state().supported_configs.clone().into_iter())
    }

    fn supported_output_configs(&self) -> Result<Self::SupportedOutputConfigs, Error> {
        if self.lock_state().is_record_only {
            return Ok(Vec::new().into_iter());
        }
        Ok(self.lock_state().supported_configs.clone().into_iter())
    }

    fn default_input_config(&self) -> Result<SupportedStreamConfig, Error> {
        self.default_config()
    }

    fn default_output_config(&self) -> Result<SupportedStreamConfig, Error> {
        self.default_config()
    }

    fn build_input_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        format: SampleFormat,
        data: D,
        error: E,
        _: Option<Duration>,
    ) -> Result<FakeStream, Error>
    where
        D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        let mut state = self.lock_state();
        state.asked_configs.push(config);
        if let Some(kind) = state.open_error {
            return Err(Error::new(kind));
        }
        if state.is_refusing_fixed_buffer && config.buffer_size != BufferSize::Default {
            return Err(Error::new(ErrorKind::UnsupportedConfig));
        }
        *lock(&self.0.input_callback) = Some(Box::new(data));
        *lock(&self.0.error_callback) = Some(Box::new(error));
        state.opened_config = Some((config, format));
        Ok(FakeStream(self.clone()))
    }

    fn build_output_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        format: SampleFormat,
        data: D,
        error: E,
        _: Option<Duration>,
    ) -> Result<FakeStream, Error>
    where
        D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        let mut state = self.lock_state();
        state.asked_configs.push(config);
        if let Some(kind) = state.open_error {
            return Err(Error::new(kind));
        }
        if state.is_refusing_fixed_buffer && config.buffer_size != BufferSize::Default {
            return Err(Error::new(ErrorKind::UnsupportedConfig));
        }
        *lock(&self.0.output_callback) = Some(Box::new(data));
        *lock(&self.0.error_callback) = Some(Box::new(error));
        state.opened_config = Some((config, format));
        Ok(FakeStream(self.clone()))
    }
}

/// The stream of a [`FakeCard`]. Dropping it drops the callbacks, as a backend does, unless
/// [`keep_callbacks`](FakeCard::keep_callbacks) was called.
#[derive(Debug)]
pub(crate) struct FakeStream(FakeCard);

impl StreamTrait for FakeStream {
    fn play(&self) -> Result<(), Error> {
        let mut state = self.0.lock_state();
        if state.is_refusing_to_play {
            return Err(Error::new(ErrorKind::DeviceBusy));
        }
        state.is_playing = true;
        Ok(())
    }

    fn pause(&self) -> Result<(), Error> {
        self.0.lock_state().is_playing = false;
        Ok(())
    }

    fn now(&self) -> StreamInstant {
        let state = self.0.lock_state();
        let passed = state
            .clock_started_at
            .map_or(Duration::ZERO, |start| start.elapsed());
        to_stream_instant(state.now + passed)
    }

    fn buffer_size(&self) -> Result<cpal::FrameCount, Error> {
        self.0
            .lock_state()
            .buffer_size
            .ok_or_else(|| Error::new(ErrorKind::UnsupportedOperation))
    }
}

impl Drop for FakeStream {
    fn drop(&mut self) {
        let is_keeping = {
            let mut state = self.0.lock_state();
            state.opened_config = None;
            state.is_playing = false;
            state.is_keeping_callbacks
        };
        if !is_keeping {
            self.0.drop_callbacks();
        }
    }
}

// `FakeCard` is a `DeviceTrait`, which asks for these.
impl PartialEq for FakeCard {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for FakeCard {}

impl core::hash::Hash for FakeCard {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

impl core::fmt::Display for FakeCard {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Fake")
    }
}
