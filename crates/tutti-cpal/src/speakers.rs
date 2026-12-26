//! Which speaker each channel of a device is for. cpal does not say it, so it is the convention of
//! the audio system.

use cpal::HostId;
use tutti_buffers::Speaker::{
    self, BackCenter, BackLeft, BackRight, FrontCenter, FrontLeft, FrontRight, LowFrequency,
    SideLeft, SideRight, TopBackLeft, TopBackRight, TopFrontLeft, TopFrontRight,
};
use tutti_buffers::{ChannelCount, ChannelMap, SpeakerArrangement};

/// The first four are those of a quad device, the first six those of a 5.1 device.
const ALSA_ORDER: [Speaker; 8] = [
    FrontLeft,
    FrontRight,
    BackLeft,
    BackRight,
    FrontCenter,
    LowFrequency,
    SideLeft,
    SideRight,
];

/// The order of a wave file, which most others have too. The four at the top are PulseAudio's.
const WAVE_ORDER: [Speaker; 12] = [
    FrontLeft,
    FrontRight,
    FrontCenter,
    LowFrequency,
    BackLeft,
    BackRight,
    SideLeft,
    SideRight,
    TopFrontLeft,
    TopFrontRight,
    TopBackLeft,
    TopBackRight,
];

/// Returns the channels of a device of `host` that has `count` of them.
pub(crate) fn channel_map(host: Option<HostId>, count: u16) -> ChannelMap {
    channel_map_by_name(host.map_or("", |host| host.name()), count)
}

/// Does it by the name of the host, because each system has only its own variants of [`HostId`].
fn channel_map_by_name(host: &str, count: u16) -> ChannelMap {
    let channels = ChannelCount::from_count(count);
    let speakers = match (host, count) {
        (_, 1 | 2) => return ChannelMap::default_for(channels),
        ("ALSA", 4 | 6 | 8) => &ALSA_ORDER[..usize::from(count)],
        // cpal asks PulseAudio for this order. Windows gets the channels as the device has them,
        // which is this order unless the user has set up other speakers.
        ("WASAPI" | "PulseAudio", 4) => &ALSA_ORDER[..4],
        ("WASAPI" | "PulseAudio", 6 | 8) | ("PulseAudio", 3 | 10 | 12) => {
            &WAVE_ORDER[..usize::from(count)]
        }
        ("PulseAudio", 5) => &[FrontLeft, FrontRight, FrontCenter, BackLeft, BackRight],
        ("PulseAudio", 7) => &[
            FrontLeft,
            FrontRight,
            FrontCenter,
            LowFrequency,
            BackLeft,
            BackRight,
            BackCenter,
        ],
        // The Web Audio standard names these and no others.
        ("WebAudio" | "AudioWorklet", 4 | 6) => {
            return ChannelMap::default_for(channels);
        }
        // cpal asks the others for a number of channels and no speakers.
        _ => return ChannelMap::Discrete(channels),
    };
    let speakers = SpeakerArrangement::new(speakers.iter().copied());
    ChannelMap::Speakers(speakers.expect("each speaker is there once"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speakers<const N: usize>(list: [Speaker; N]) -> ChannelMap {
        ChannelMap::Speakers(SpeakerArrangement::new(list).unwrap())
    }

    const QUAD: [Speaker; 4] = [FrontLeft, FrontRight, BackLeft, BackRight];

    #[test]
    fn alsa_has_the_back_before_the_centre() {
        let six = [
            FrontLeft,
            FrontRight,
            BackLeft,
            BackRight,
            FrontCenter,
            LowFrequency,
        ];
        assert_eq!(channel_map_by_name("ALSA", 4), speakers(QUAD));
        assert_eq!(channel_map_by_name("ALSA", 6), speakers(six));
        let [a, b, c, d, e, f] = six;
        let eight = [a, b, c, d, e, f, SideLeft, SideRight];
        assert_eq!(channel_map_by_name("ALSA", 8), speakers(eight));
    }

    #[test]
    fn windows_and_pulseaudio_have_the_centre_before_the_back() {
        let six = [
            FrontLeft,
            FrontRight,
            FrontCenter,
            LowFrequency,
            BackLeft,
            BackRight,
        ];
        let [a, b, c, d, e, f] = six;
        let eight = [a, b, c, d, e, f, SideLeft, SideRight];
        for host in ["WASAPI", "PulseAudio"] {
            assert_eq!(channel_map_by_name(host, 4), speakers(QUAD));
            assert_eq!(channel_map_by_name(host, 6), speakers(six));
            assert_eq!(channel_map_by_name(host, 8), speakers(eight));
        }
    }

    #[test]
    fn pulseaudio_has_more_layouts() {
        let three = [FrontLeft, FrontRight, FrontCenter];
        let five = [FrontLeft, FrontRight, FrontCenter, BackLeft, BackRight];
        let twelve = [
            FrontLeft,
            FrontRight,
            FrontCenter,
            LowFrequency,
            BackLeft,
            BackRight,
            SideLeft,
            SideRight,
            TopFrontLeft,
            TopFrontRight,
            TopBackLeft,
            TopBackRight,
        ];
        let [a, b, c, d, e, f, g, h, i, j, ..] = twelve;
        let pulse_map = |count| channel_map_by_name("PulseAudio", count);
        assert_eq!(pulse_map(3), speakers(three));
        assert_eq!(pulse_map(5), speakers(five));
        assert_eq!(pulse_map(7), speakers([a, b, c, d, e, f, BackCenter]));
        assert_eq!(pulse_map(10), speakers([a, b, c, d, e, f, g, h, i, j]));
        assert_eq!(pulse_map(12), speakers(twelve));
    }

    #[test]
    fn unusual_counts_are_numbered() {
        let is_numbered = |host, count| {
            let channels = ChannelCount::from_count(count);
            channel_map_by_name(host, count) == ChannelMap::Discrete(channels)
        };
        for host in ["ALSA", "WASAPI"] {
            for count in [3, 5, 7].into_iter().chain(9..=32) {
                assert!(is_numbered(host, count), "{host} {count}");
            }
        }
        for count in [9, 11].into_iter().chain(13..=32) {
            assert!(is_numbered("PulseAudio", count), "{count}");
        }
    }

    #[test]
    fn browsers_have_the_sides_after_the_centre() {
        let six = [
            FrontLeft,
            FrontRight,
            FrontCenter,
            LowFrequency,
            SideLeft,
            SideRight,
        ];
        for host in ["WebAudio", "AudioWorklet"] {
            assert_eq!(
                channel_map_by_name(host, 4),
                ChannelMap::default_for(ChannelCount::from(4))
            );
            assert_eq!(channel_map_by_name(host, 6), speakers(six));
            assert_eq!(
                channel_map_by_name(host, 8),
                ChannelMap::Discrete(ChannelCount::from(8))
            );
        }
    }

    #[test]
    fn other_channels_are_numbered() {
        for host in [
            "CoreAudio",
            "AAudio",
            "JACK",
            "ASIO",
            "PipeWire",
            "Custom",
            "Null",
            "",
        ] {
            assert_eq!(channel_map_by_name(host, 1), ChannelMap::MONO);
            assert_eq!(channel_map_by_name(host, 2), ChannelMap::STEREO);
            for count in 3..=32 {
                let channels = ChannelCount::from_count(count);
                assert_eq!(
                    channel_map_by_name(host, count),
                    ChannelMap::Discrete(channels)
                );
            }
        }
    }

    /// A name that is not one of cpal's would never be found.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn the_host_of_this_system_is_found() {
        let is_found = |&host: &HostId| channel_map(Some(host), 6) != channel_map(None, 6);
        assert!(cpal::ALL_HOSTS.iter().any(is_found));
    }

    /// Only checks something on a computer whose audio system lists a device.
    #[test]
    fn a_device_knows_its_host() {
        use cpal::traits::{DeviceTrait, HostTrait};
        let host = cpal::default_host();
        for device in host.devices().into_iter().flatten().take(1) {
            if device.id().is_ok() {
                assert_eq!(crate::Device::from(device).host(), Some(host.id()));
            }
        }
    }
}
