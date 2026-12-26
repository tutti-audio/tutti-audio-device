use crate::Device;
use crate::error::to_device_error;
use crate::format;
use cpal::traits::DeviceTrait;
use cpal::{SupportedBufferSize, SupportedStreamConfigRange};
use std::ops::RangeInclusive;
use tutti_audio_device::{DeviceError, DeviceErrorKind};
use tutti_buffers::ChannelCount;
use tutti_graph::{SampleRate, Samples};

/// The rates that sound is made for. A device that can play at any rate is said to have these.
const COMMON_RATES: [u32; 13] = [
    8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000,
    352_800, 384_000,
];

/// What a device can be opened with, for the choices in a settings window.
///
/// Not every rate goes with every number of channels. What the device cannot do together is
/// refused when it is opened.
///
/// # Examples
///
/// ```no_run
/// use tutti_cpal::Device;
///
/// fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let device = Device::default_output().ok_or("no output device")?;
///     for rate in device.output_capabilities()?.sample_rates {
///         println!("{} Hz", rate.get());
///     }
///     Ok(())
/// }
/// ```
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Capabilities {
    /// The numbers of channels, the smallest first.
    pub channels: Vec<ChannelCount>,
    /// The sample rates, the lowest first: the common ones that the device has, and any that it
    /// names on its own. Where it takes a range without a common one, the lowest of the range.
    pub sample_rates: Vec<SampleRate>,
    /// The smallest and the largest buffer with any of the rates and channels, or `None` if the
    /// device does not say. A sound server can name a range far beyond what is of use.
    pub buffer_sizes: Option<RangeInclusive<Samples>>,
}

impl Device {
    /// Returns what the device can play with.
    ///
    /// Some systems open the device to find out, which can block, and fails while another program
    /// has it.
    ///
    /// # Errors
    ///
    /// Returns an error if the device is gone, is in use, or cannot play.
    pub fn output_capabilities(&self) -> Result<Capabilities, DeviceError> {
        let configs = self.cpal_output_device().supported_output_configs();
        Capabilities::new(&configs.map_err(to_device_error)?.collect::<Vec<_>>())
    }

    /// Returns what the device can record with.
    ///
    /// The rest is as for [`output_capabilities`](Self::output_capabilities).
    ///
    /// # Errors
    ///
    /// Returns an error if the device is gone, is in use, or cannot record.
    pub fn input_capabilities(&self) -> Result<Capabilities, DeviceError> {
        let configs = self.cpal_input_device().supported_input_configs();
        Capabilities::new(&configs.map_err(to_device_error)?.collect::<Vec<_>>())
    }
}

impl Capabilities {
    /// Returns an error if there is nothing among `configs` that can be opened.
    fn new(configs: &[SupportedStreamConfigRange]) -> Result<Self, DeviceError> {
        let is_usable = |range: &&SupportedStreamConfigRange| {
            range.channels() > 0 && format::from_cpal(range.sample_format()).is_some()
        };
        let configs: Vec<_> = configs.iter().filter(is_usable).collect();
        if configs.is_empty() {
            return Err(DeviceError::new(DeviceErrorKind::UnsupportedConfig));
        }

        let mut channels: Vec<_> = configs.iter().map(|range| range.channels()).collect();
        channels.sort_unstable();
        channels.dedup();

        let rates = configs.iter().flat_map(|range| {
            let (min, max) = (range.min_sample_rate(), range.max_sample_rate());
            let common = COMMON_RATES.into_iter();
            let common = common.filter(move |rate| (min..=max).contains(rate));
            let mut common = common.peekable();
            let has_none = common.peek().is_none();
            common.chain(has_none.then_some(min))
        });
        let mut rates: Vec<_> = rates.collect();
        rates.sort_unstable();
        rates.dedup();

        let sizes = configs
            .iter()
            .filter_map(|range| match *range.buffer_size() {
                SupportedBufferSize::Range { min, max } => Some((min, max)),
                SupportedBufferSize::Unknown => None,
            });
        let sizes = sizes.reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)));

        Ok(Self {
            channels: channels.into_iter().map(ChannelCount::from_count).collect(),
            sample_rates: rates
                .into_iter()
                .filter_map(|rate| SampleRate::new(f64::from(rate)))
                .collect(),
            buffer_sizes: sizes
                .map(|(min, max)| Samples::new(min as usize)..=Samples::new(max as usize)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::SampleFormat;

    fn range(
        channels: u16,
        rates: (u32, u32),
        buffer: Option<(u32, u32)>,
        format: SampleFormat,
    ) -> SupportedStreamConfigRange {
        let buffer = buffer.map_or(SupportedBufferSize::Unknown, |(min, max)| {
            SupportedBufferSize::Range { min, max }
        });
        SupportedStreamConfigRange::new(channels, rates.0, rates.1, buffer, format)
    }

    fn hertz(capabilities: &Capabilities) -> Vec<f64> {
        let rates = capabilities.sample_rates.iter();
        rates.map(|rate| rate.get()).collect()
    }

    #[test]
    fn each_choice_is_there_once() {
        let found = Capabilities::new(&[
            range(8, (96_000, 96_000), Some((64, 1_024)), SampleFormat::I32),
            range(2, (44_100, 48_000), Some((32, 512)), SampleFormat::F32),
            range(2, (48_000, 48_000), None, SampleFormat::I16),
            range(1, (30_000, 30_000), None, SampleFormat::I16),
            range(1, (33_000, 34_000), None, SampleFormat::I16),
            range(0, (22_050, 22_050), None, SampleFormat::I16),
        ])
        .unwrap();
        let counts = [1, 2, 8].map(ChannelCount::from_count);
        assert_eq!(found.channels, counts);
        let rates = [30_000.0, 33_000.0, 44_100.0, 48_000.0, 96_000.0];
        assert_eq!(hertz(&found), rates);
        assert_eq!(
            found.buffer_sizes,
            Some(Samples::new(32)..=Samples::new(1_024))
        );
    }

    #[test]
    fn a_format_that_cannot_be_converted_is_an_error() {
        let dsd = range(2, (48_000, 48_000), Some((64, 64)), SampleFormat::DsdU8);
        for configs in [&[][..], &[dsd]] {
            let error = Capabilities::new(configs).unwrap_err();
            assert_eq!(error.kind(), DeviceErrorKind::UnsupportedConfig);
        }
    }
}
