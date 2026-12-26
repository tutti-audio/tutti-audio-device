//! Which speaker each channel of a device is for. cpal does not say it, so it is the convention of
//! the audio system.

use cpal::HostId;
use tutti_buffers::Speaker::{
    self, BackLeft, BackRight, FrontCenter, FrontLeft, FrontRight, LowFrequency, SideLeft,
    SideRight,
};
use tutti_buffers::{ChannelCount, ChannelMap, SpeakerArrangement};

/// The first four are those of a quad device, the first six those of a 5.1 device.
const ALSA: [Speaker; 8] = [
    FrontLeft,
    FrontRight,
    BackLeft,
    BackRight,
    FrontCenter,
    LowFrequency,
    SideLeft,
    SideRight,
];

/// The order of a wave file, which most others have too.
const WAVE: [Speaker; 8] = [
    FrontLeft,
    FrontRight,
    FrontCenter,
    LowFrequency,
    BackLeft,
    BackRight,
    SideLeft,
    SideRight,
];

/// Returns the channels of a device of `host` that has `count` of them.
pub(crate) fn channel_map(host: Option<HostId>, count: u16) -> ChannelMap {
    named(host.map_or("", |host| host.name()), count)
}

/// Does it by the name of the host, because each system has only its own variants of [`HostId`].
fn named(host: &str, count: u16) -> ChannelMap {
    let channels = ChannelCount::from_count(count);
    let speakers = match (host, count) {
        (_, 1 | 2) => return ChannelMap::default_for(channels),
        ("ALSA", 4 | 6 | 8) => &ALSA[..usize::from(count)],
        // cpal asks PulseAudio for this order. Windows gets the channels as the device has them,
        // which is this order unless the user has set up other speakers.
        ("WASAPI" | "PulseAudio" | "AAudio", 4) => &ALSA[..4],
        ("WASAPI" | "PulseAudio" | "AAudio", 6 | 8) => &WAVE[..usize::from(count)],
        // The Web Audio standard names these and no others.
        ("WebAudio" | "AudioWorklet" | "CoreAudio", 4 | 6) => {
            return ChannelMap::default_for(channels);
        }
        // JACK, ASIO and PipeWire number their channels.
        _ => return ChannelMap::Discrete(channels),
    };
    let speakers = SpeakerArrangement::new(speakers.iter().copied());
    ChannelMap::Speakers(speakers.expect("each speaker is there once"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index_of(host: &str, count: u16, speaker: Speaker) -> Option<usize> {
        match named(host, count) {
            ChannelMap::Speakers(speakers) => speakers.index_of(speaker).map(|index| index.get()),
            _ => None,
        }
    }

    #[test]
    fn each_system_has_the_centre_in_its_own_place() {
        assert_eq!(index_of("ALSA", 6, FrontCenter), Some(4));
        assert_eq!(index_of("WASAPI", 6, FrontCenter), Some(2));
        assert_eq!(index_of("PulseAudio", 8, FrontCenter), Some(2));
        assert_eq!(index_of("CoreAudio", 6, FrontCenter), Some(2));
        assert_eq!(index_of("JACK", 6, FrontCenter), None);
    }

    #[test]
    fn a_map_has_the_channels_of_the_device() {
        for host in [
            "ALSA",
            "WASAPI",
            "PulseAudio",
            "AAudio",
            "WebAudio",
            "JACK",
            "",
        ] {
            for count in 1..=32 {
                assert_eq!(named(host, count).channels().count(), usize::from(count));
            }
        }
    }

    /// A match on a name that is not one of cpal's would never be found.
    #[test]
    fn the_names_are_those_of_cpal() {
        let known = [
            "ALSA",
            "WASAPI",
            "PulseAudio",
            "AAudio",
            "WebAudio",
            "AudioWorklet",
        ];
        let numbered = ["JACK", "ASIO", "PipeWire", "Custom", "Null"];
        for host in cpal::ALL_HOSTS {
            let name = host.name();
            let is_known = known.contains(&name) || name == "CoreAudio" || numbered.contains(&name);
            assert!(is_known, "{name}");
        }
    }
}
