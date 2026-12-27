//! A device of cpal as one that `tutti-audio-device` plays on and records from.

use crate::error::to_device_error;
use crate::format::{self, DeviceSample, FormatVisitor, visit_format};
use crate::list;
use crate::speakers::channel_map;
use core::fmt;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{HostId, SupportedBufferSize, SupportedStreamConfig, SupportedStreamConfigRange};
use std::hash::{Hash, Hasher};
use std::time::Duration;
use tutti_audio_device::{
    DeviceError, DeviceErrorKind, DeviceId, InputCallback, InputDevice, InputTime, OutputCallback,
    OutputDevice, OutputTime, Reporter, StreamConfig,
};
use tutti_graph::{Float, SampleRate, Samples};

/// A sound card, or another device that the system plays on or records from.
///
/// Give it to [`Output::open`](tutti_audio_device::Output::open) or
/// [`Input::open`](tutti_audio_device::Input::open). To let the user choose, list
/// the [`outputs`](Self::outputs) or the [`inputs`](Self::inputs).
///
/// # Examples
///
/// ```no_run
/// use tutti_cpal::Device;
/// use tutti_cpal::tutti_audio_device::OutputDevice;
///
/// fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let speakers = Device::default_output().ok_or("no output device")?;
///     let config = speakers.output_config(None)?;
///     println!("{speakers} plays {} frames per second", config.sample_rate.get());
///     Ok(())
/// }
/// ```
#[derive(Clone, Debug)]
pub struct Device {
    device: cpal::Device,
    /// Read when the device is made, because the answer of some devices changes later.
    id: Option<DeviceId>,
    /// The same device with ALSA's conversion of formats, for when `device` has none to use.
    converting_device: Option<cpal::Device>,
}

impl Device {
    /// Creates a device from one of cpal's.
    ///
    /// # Examples
    ///
    /// A name of ALSA that [`outputs`](Self::outputs) does not list:
    ///
    /// ```no_run
    /// use tutti_cpal::cpal::traits::{DeviceTrait, HostTrait};
    /// use tutti_cpal::{Device, cpal};
    ///
    /// fn surround() -> Result<Option<Device>, cpal::Error> {
    ///     let mut devices = cpal::default_host().output_devices()?;
    ///     let is_surround = |device: &cpal::Device| {
    ///         let id = device.id();
    ///         id.is_ok_and(|id| id.id().starts_with("surround51:"))
    ///     };
    ///     Ok(devices.find(is_surround).map(Device::new))
    /// }
    /// ```
    #[must_use]
    pub fn new(device: cpal::Device) -> Self {
        let id = list::device_id(&device);
        Self {
            device,
            id,
            converting_device: None,
        }
    }

    /// Creates a device that is opened as `converting_device` where cpal has no name for its
    /// formats.
    pub(crate) fn with_conversion(
        device: cpal::Device,
        converting_device: Option<cpal::Device>,
    ) -> Self {
        Self {
            converting_device,
            ..Self::new(device)
        }
    }

    /// Returns the device that the system plays on by default, or `None` if there is none.
    ///
    /// Some systems move the sound along when the user chooses another default. On the others it
    /// stays on this device.
    #[must_use]
    pub fn default_output() -> Option<Self> {
        cpal::default_host().default_output_device().map(Self::new)
    }

    /// Returns the device that the system records from by default, or `None` if there is none.
    #[must_use]
    pub fn default_input() -> Option<Self> {
        cpal::default_host().default_input_device().map(Self::new)
    }

    /// Returns cpal's device.
    #[must_use]
    pub const fn as_cpal(&self) -> &cpal::Device {
        &self.device
    }

    /// Returns the id of the device, to save it, or `None` if the device was gone when this was
    /// made.
    ///
    /// It never changes, also when this is the default device and the user chooses another default.
    ///
    /// The id of an ALSA card has the name of the card, and not its number, which can be another
    /// one after a restart. Of two cards of the same kind, which one is which can still change.
    ///
    /// [`output`](Self::output) has an example.
    #[must_use]
    pub const fn id(&self) -> Option<&DeviceId> {
        self.id.as_ref()
    }

    /// Returns the device of cpal to play on.
    pub(crate) fn cpal_output_device(&self) -> &cpal::Device {
        self.device_or_converting(|| self.device.supported_output_configs())
    }

    /// Returns the device of cpal to record from.
    pub(crate) fn cpal_input_device(&self) -> &cpal::Device {
        self.device_or_converting(|| self.device.supported_input_configs())
    }

    fn device_or_converting<C: Iterator<Item = SupportedStreamConfigRange>>(
        &self,
        configs: impl FnOnce() -> Result<C, cpal::Error>,
    ) -> &cpal::Device {
        let converting_device = self.converting_device.as_ref();
        let converting_device = converting_device.filter(|_| has_no_format(configs()));
        converting_device.unwrap_or(&self.device)
    }

    /// Returns the settings that stand for one of the device's configurations of cpal, with a
    /// buffer size of the device's choice.
    ///
    /// Use it where [`OutputDevice::output_config`] does not choose what you need, such as all
    /// channels of an audio interface.
    ///
    /// The speakers of the channels are the usual ones of the audio system: see
    /// [the table](crate#which-speaker-is-which-channel).
    ///
    /// # Errors
    ///
    /// Returns an error if the sample format is one that cannot be converted, such as DSD.
    ///
    /// # Examples
    ///
    /// The settings with the most channels:
    ///
    /// ```no_run
    /// use tutti_cpal::Device;
    /// use tutti_cpal::cpal::traits::DeviceTrait;
    /// use tutti_cpal::tutti_audio_device::StreamConfig;
    ///
    /// fn widest(device: &Device) -> Result<Option<StreamConfig>, Box<dyn std::error::Error>> {
    ///     let configs = device.as_cpal().supported_output_configs()?;
    ///     let configs = configs.map(|range| range.with_max_sample_rate());
    ///     let configs = configs.filter_map(|config| device.stream_config(&config).ok());
    ///     Ok(configs.max_by_key(|config| config.channels.channels()))
    /// }
    /// ```
    pub fn stream_config(
        &self,
        supported: &SupportedStreamConfig,
    ) -> Result<StreamConfig, DeviceError> {
        stream_config(self.host(), supported)
    }

    /// Returns the audio system of the device, or `None` if the device is gone.
    pub(crate) fn host(&self) -> Option<HostId> {
        self.device.id().ok().map(|id| id.host())
    }
}

impl From<cpal::Device> for Device {
    fn from(device: cpal::Device) -> Self {
        Self::new(device)
    }
}

impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // cpal's own `Display` returns an error for a device that is gone, and `to_string` panics on one.
        match self.device.description() {
            Ok(description) => description.fmt(f),
            Err(_) => f.write_str("unknown device"),
        }
    }
}

impl OutputDevice for Device {
    fn output_id(&self) -> Option<DeviceId> {
        self.id().cloned()
    }

    fn output_config(&self, sample_rate: Option<SampleRate>) -> Result<StreamConfig, DeviceError> {
        let device = self.cpal_output_device();
        let default = device.default_output_config().map_err(to_device_error)?;
        choose_config(self.host(), default, sample_rate, || {
            let configs = device.supported_output_configs().map_err(to_device_error)?;
            Ok(configs.collect())
        })
    }

    fn open_output<F: Float>(
        &self,
        config: StreamConfig,
        callback: OutputCallback<F>,
        reporter: Reporter,
    ) -> Result<Box<dyn tutti_audio_device::Stream>, DeviceError> {
        let device = self.cpal_output_device();
        let configs = || device.supported_output_configs().map(Iterator::collect);
        let build = BuildOutput {
            device,
            config: to_cpal_config(&config, configs)?,
            callback,
            reporter,
        };
        open_stream(config, build)
    }
}

impl InputDevice for Device {
    fn input_id(&self) -> Option<DeviceId> {
        self.id().cloned()
    }

    fn input_config(&self, sample_rate: Option<SampleRate>) -> Result<StreamConfig, DeviceError> {
        let device = self.cpal_input_device();
        let default = device.default_input_config().map_err(to_device_error)?;
        choose_config(self.host(), default, sample_rate, || {
            let configs = device.supported_input_configs().map_err(to_device_error)?;
            Ok(configs.collect())
        })
    }

    fn open_input<F: Float>(
        &self,
        config: StreamConfig,
        callback: InputCallback<F>,
        reporter: Reporter,
    ) -> Result<Box<dyn tutti_audio_device::Stream>, DeviceError> {
        let device = self.cpal_input_device();
        let configs = || device.supported_input_configs().map(Iterator::collect);
        let build = BuildInput {
            device,
            config: to_cpal_config(&config, configs)?,
            callback,
            reporter,
        };
        open_stream(config, build)
    }
}

/// Two are equal if they are the same device of the system.
impl PartialEq for Device {
    fn eq(&self, other: &Self) -> bool {
        (&self.device, &self.id) == (&other.device, &other.id)
    }
}

impl Eq for Device {}

impl Hash for Device {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (&self.device, &self.id).hash(state);
    }
}

/// Returns whether a device can be opened, but in no format that cpal knows. That is so for the
/// interfaces that take only packed 24 bits. One that is in use says nothing.
fn has_no_format(
    configs: Result<impl Iterator<Item = SupportedStreamConfigRange>, cpal::Error>,
) -> bool {
    configs.is_ok_and(|mut configs| {
        !configs.any(|range| format::from_cpal(range.sample_format()).is_some())
    })
}

/// Returns the configuration closest to `default`, at `sample_rate` if there is one.
fn choose_config(
    host: Option<HostId>,
    default: SupportedStreamConfig,
    sample_rate: Option<SampleRate>,
    configs: impl FnOnce() -> Result<Vec<SupportedStreamConfigRange>, DeviceError>,
) -> Result<StreamConfig, DeviceError> {
    let is_requested_rate =
        |hertz: u32| sample_rate.is_none_or(|rate| f64::from(hertz) == rate.get());
    let is_supported = |format| format::from_cpal(format).is_some();
    if is_requested_rate(default.sample_rate()) && is_supported(default.sample_format()) {
        return stream_config(host, &default);
    }
    let is_default = |range: &SupportedStreamConfigRange| {
        let channels = range.channels() == default.channels();
        (channels, range.sample_format() == default.sample_format())
    };
    let mut configs = configs()?;
    configs.retain(|range| is_supported(range.sample_format()));
    // The best is the last one.
    configs.sort_by(|a, b| {
        let order = is_default(a).cmp(&is_default(b));
        order.then_with(|| a.cmp_default_heuristics(b))
    });
    // A rate that is not a whole number is none of a device, and becomes another one here.
    let whole = sample_rate.map(|rate| rate.get() as u32);
    let whole = whole.filter(|&hertz| is_requested_rate(hertz));
    let at_rate = whole.and_then(|hertz| {
        // Converting the rate loses less than leaving out a channel.
        let has_all =
            |range: &&_| SupportedStreamConfigRange::channels(range) >= default.channels();
        let mut best_first = configs.iter().rev().filter(has_all);
        best_first.find_map(|range| range.try_with_sample_rate(hertz))
    });
    if let Some(chosen) = at_rate {
        return stream_config(host, &chosen);
    }
    if is_supported(default.sample_format()) {
        return stream_config(host, &default);
    }
    let best = configs.last().ok_or_else(|| {
        let format = default.sample_format();
        DeviceError::new(DeviceErrorKind::UnsupportedConfig)
            .with_message(format!("the sample format {format} is not supported"))
    })?;
    let standard = best.try_with_standard_sample_rate();
    stream_config(
        host,
        &standard.unwrap_or_else(|| best.with_max_sample_rate()),
    )
}

/// Returns the settings that stand for `supported` on a device of `host`.
fn stream_config(
    host: Option<HostId>,
    supported: &SupportedStreamConfig,
) -> Result<StreamConfig, DeviceError> {
    let unsupported = || DeviceError::new(DeviceErrorKind::UnsupportedConfig);
    Ok(StreamConfig {
        channels: channel_map(host, supported.channels()),
        sample_rate: SampleRate::new(f64::from(supported.sample_rate())).ok_or_else(unsupported)?,
        format: format::from_cpal(supported.sample_format()).ok_or_else(unsupported)?,
        buffer_size: None,
    })
}

/// Returns `config` for cpal, with the closest buffer size among `configs`.
fn to_cpal_config(
    config: &StreamConfig,
    configs: impl FnOnce() -> Result<Vec<SupportedStreamConfigRange>, cpal::Error>,
) -> Result<cpal::StreamConfig, DeviceError> {
    let unsupported = || DeviceError::new(DeviceErrorKind::UnsupportedConfig);
    let channels = u16::from(config.channels.channels());
    let hertz = config.sample_rate.get();
    // A rate that is not a whole number, or is too large, is not equal to what it becomes.
    let sample_rate = hertz as u32;
    if f64::from(sample_rate) != hertz {
        return Err(unsupported());
    }
    let buffer_size = match config.buffer_size {
        None if cfg!(target_arch = "wasm32") => {
            cpal::BufferSize::Fixed(min_buffer_size(sample_rate))
        }
        None => cpal::BufferSize::Default,
        Some(frames) => {
            let frames = u32::try_from(frames.get())
                .unwrap_or(u32::MAX)
                .max(min_buffer_size(sample_rate));
            // One that lists nothing gets the size as it is, and may still take it.
            let configs = configs().unwrap_or_default();
            let range = configs.iter().find(|range| {
                range.channels() == channels
                    && format::from_cpal(range.sample_format()) == Some(config.format)
                    && (range.min_sample_rate()..=range.max_sample_rate()).contains(&sample_rate)
            });
            cpal::BufferSize::Fixed(match range.map(SupportedStreamConfigRange::buffer_size) {
                Some(&SupportedBufferSize::Range { min, max }) => frames.max(min).min(max),
                _ => frames,
            })
        }
    };
    Ok(cpal::StreamConfig {
        channels,
        sample_rate,
        buffer_size,
    })
}

/// Returns the fewest frames that a device is asked to take at once.
///
/// cpal has two buffers on their way to the browser, and fills one again when the browser says that
/// it was played. That takes too long for short ones: Chrome played half of the sound with 11 ms
/// and all of it from 21 ms on. cpal's own default for the web is 2048 frames, and this is as long
/// as they are at 48 kHz.
fn min_buffer_size(sample_rate: u32) -> u32 {
    if cfg!(target_arch = "wasm32") {
        let frames = (u64::from(sample_rate) * 2048).div_ceil(48_000);
        u32::try_from(frames).unwrap_or(u32::MAX)
    } else {
        1
    }
}

/// Opens the stream that `build` makes for the format of `config`.
fn open_stream<B>(
    config: StreamConfig,
    build: B,
) -> Result<Box<dyn tutti_audio_device::Stream>, DeviceError>
where
    B: FormatVisitor<Output = Result<cpal::Stream, cpal::Error>>,
{
    let stream = visit_format(config.format, build)
        .ok_or_else(|| DeviceError::new(DeviceErrorKind::UnsupportedConfig))?;
    let stream = stream.map_err(to_device_error)?;
    #[cfg(target_arch = "wasm32")]
    let stream = crate::web::WebStream::new(CpalStream(stream));
    #[cfg(not(target_arch = "wasm32"))]
    let stream = CpalStream(stream);
    Ok(Box::new(stream))
}

/// An open stream of cpal.
pub(crate) struct CpalStream(cpal::Stream);

impl tutti_audio_device::Stream for CpalStream {
    fn play(&self) -> Result<(), DeviceError> {
        self.0.play().map_err(to_device_error)
    }

    fn pause(&self) -> Result<(), DeviceError> {
        self.0.pause().map_err(to_device_error)
    }

    fn now(&self) -> Duration {
        to_duration(self.0.now())
    }

    fn buffer_size(&self) -> Option<Samples> {
        let frames = self.0.buffer_size().ok()?;
        Some(Samples::new(frames as usize))
    }
}

/// Returns a time of a stream's clock as the time since the clock's start.
fn to_duration(instant: cpal::StreamInstant) -> Duration {
    Duration::from_nanos(u64::try_from(instant.as_nanos()).unwrap_or(u64::MAX))
}

/// Gives what cpal reports to `reporter`.
fn error_callback(reporter: Reporter) -> impl FnMut(cpal::Error) + Send + 'static {
    move |error| match error.kind() {
        cpal::ErrorKind::Xrun => reporter.report_dropout(),
        _ => reporter.report_error(to_device_error(error)),
    }
}

/// Builds an output stream with the callback for one device format.
struct BuildOutput<'a, F: Float> {
    device: &'a cpal::Device,
    config: cpal::StreamConfig,
    callback: OutputCallback<F>,
    reporter: Reporter,
}

impl<F: Float> FormatVisitor for BuildOutput<'_, F> {
    type Output = Result<cpal::Stream, cpal::Error>;

    fn visit<D: DeviceSample>(self) -> Self::Output {
        let mut callback = self.callback;
        self.device.build_output_stream::<D, _, _>(
            self.config,
            move |data: &mut [D], info: &cpal::OutputCallbackInfo| {
                let at = info.timestamp();
                let time = OutputTime {
                    called_at: to_duration(at.callback),
                    heard_at: to_duration(at.playback),
                };
                callback.render(data, time, D::from_value);
            },
            error_callback(self.reporter),
            None,
        )
    }
}

/// Builds an input stream with the callback for one device format.
struct BuildInput<'a, F: Float> {
    device: &'a cpal::Device,
    config: cpal::StreamConfig,
    callback: InputCallback<F>,
    reporter: Reporter,
}

impl<F: Float> FormatVisitor for BuildInput<'_, F> {
    type Output = Result<cpal::Stream, cpal::Error>;

    fn visit<D: DeviceSample>(self) -> Self::Output {
        let mut callback = self.callback;
        self.device.build_input_stream::<D, _, _>(
            self.config,
            move |data: &[D], info: &cpal::InputCallbackInfo| {
                let at = info.timestamp();
                let time = InputTime {
                    called_at: to_duration(at.callback),
                    recorded_at: to_duration(at.capture),
                };
                callback.capture(data, time, D::to_value);
            },
            error_callback(self.reporter),
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::{Error, ErrorKind, SampleFormat};

    #[test]
    fn a_device_is_converted_only_if_it_has_no_format() {
        let with = |format| {
            let any = SupportedBufferSize::Unknown;
            SupportedStreamConfigRange::new(2, 48_000, 48_000, any, format)
        };
        let has_none = |formats: &[SampleFormat]| {
            has_no_format(Ok(formats.iter().map(|&format| with(format))))
        };
        assert!(has_none(&[]));
        assert!(has_none(&[SampleFormat::DsdU8]));
        assert!(!has_none(&[SampleFormat::DsdU8, SampleFormat::I16]));
        let busy: Result<std::vec::IntoIter<_>, _> = Err(Error::new(ErrorKind::DeviceBusy));
        assert!(!has_no_format(busy));
    }
}
