//! Which graph output channel plays on which device channel.

use crate::OpenErrorKind;
use tutti_buffers::{ChannelCount, ChannelMap, Speaker};
use tutti_graph::NodeKey;

/// A list of which graph outputs play on which channels of the device.
///
/// A graph has named outputs, each found by its [`NodeKey`] and each with one or more channels. A
/// device has numbered channels: on a stereo device, 0 is usually left and 1 right. All channels
/// are counted from 0, and a device channel that nothing is connected to is silent.
///
/// Nothing is mixed here. To play two sounds on one channel, or to fold 5.1 down to stereo, add
/// them together with nodes in the graph: a `Routing` that names one device channel twice is
/// refused when the stream opens.
///
/// # Examples
///
/// A one-channel output in both the left and the right channel:
///
/// ```
/// use tutti_audio_device::Routing;
/// use tutti_audio_device::tutti_graph::NodeKey;
///
/// let speaker = NodeKey::new(1);
/// let routing = Routing::new().connect(speaker, 0, 0).connect(speaker, 0, 1);
/// ```
#[derive(Clone, Debug, Default)]
pub struct Routing {
    connections: Vec<Connection>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Connection {
    pub(crate) key: NodeKey,
    pub(crate) from: usize,
    pub(crate) to: u16,
}

impl Routing {
    /// Creates a routing with no connections, under which every device channel is silent.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a routing that plays graph output `key` channel for channel: its channel 0 on device
    /// channel 0, its channel 1 on device channel 1, and so on for `channels` channels.
    ///
    /// # Examples
    ///
    /// A stereo output on a stereo device:
    ///
    /// ```
    /// use tutti_audio_device::Routing;
    /// use tutti_audio_device::tutti_buffers::ChannelCount;
    /// use tutti_audio_device::tutti_graph::NodeKey;
    ///
    /// let routing = Routing::straight(NodeKey::new(1), ChannelCount::STEREO);
    /// ```
    #[must_use]
    pub fn straight(key: NodeKey, channels: ChannelCount) -> Self {
        // A `ChannelCount` is at most `u16::MAX`.
        (0..=u16::MAX)
            .take(channels.count())
            .fold(Self::new(), |routing, channel| {
                routing.connect(key, channel, channel)
            })
    }

    /// Creates a routing that plays graph output `key` on the device channels `to`: its channel 0
    /// on the first of them, its channel 1 on the second, and so on.
    ///
    /// Use it for an audio interface with many outputs, whose user says where the speakers are.
    ///
    /// # Examples
    ///
    /// A stereo output on the outputs that an interface labels 3 and 4:
    ///
    /// ```
    /// use tutti_audio_device::Routing;
    /// use tutti_audio_device::tutti_graph::NodeKey;
    ///
    /// let routing = Routing::with_channels(NodeKey::new(1), &[2, 3]);
    /// ```
    #[must_use]
    pub fn with_channels(key: NodeKey, to: &[u16]) -> Self {
        // A device has at most `u16::MAX` channels, so `resolve` refuses a longer list.
        let channels = (0..=u16::MAX).zip(to);
        channels.fold(Self::new(), |routing, (from, &to)| {
            routing.connect(key, from, to)
        })
    }

    /// Creates a routing that plays graph output `key` with `channels` on a device with the
    /// channels `device`, each on the speaker of its name. Returns `None` if the device has no
    /// place for one.
    ///
    /// Use [`StreamConfig::channels`](crate::StreamConfig::channels) for the device. To play the
    /// sound on a device that has no place for all of it, mix it in the graph first.
    ///
    /// A pair at the sides plays at the back if the device has only that one, and the other way
    /// round. Mono plays on both front speakers. If one of the two has channels that are not
    /// speakers, such as the outputs of an audio interface, they play in order.
    ///
    /// # Examples
    ///
    /// Left, right and two at the back, on a 5.1 device:
    ///
    /// ```
    /// use tutti_audio_device::Routing;
    /// use tutti_audio_device::tutti_buffers::{ChannelMap, SoundSystem};
    /// use tutti_audio_device::tutti_graph::NodeKey;
    ///
    /// let music = NodeKey::new(1);
    /// let quad = ChannelMap::from(SoundSystem::Quad);
    /// let device = ChannelMap::from(SoundSystem::Surround51);
    /// assert!(Routing::by_speaker(music, quad, device).is_some());
    ///
    /// // A stereo device has no speakers at the back.
    /// assert!(Routing::by_speaker(music, quad, ChannelMap::STEREO).is_none());
    /// ```
    #[must_use]
    pub fn by_speaker(key: NodeKey, channels: ChannelMap, device: ChannelMap) -> Option<Self> {
        let places = match_channels(channels, device)?;
        let connect = |routing: Self, (from, to)| routing.connect(key, from, to);
        Some(places.into_iter().fold(Self::new(), connect))
    }

    /// Also plays channel `from` of graph output `key` on device channel `to`.
    ///
    /// The device channel is checked when the stream opens. The graph's side is not: while the
    /// graph has no output `key`, or that output has no channel `from`, the device channel is
    /// silent and [`Status::unrouted`](crate::Status::unrouted) counts it.
    ///
    /// # Examples
    ///
    /// A stereo output with left and right swapped:
    ///
    /// ```
    /// use tutti_audio_device::Routing;
    /// use tutti_audio_device::tutti_graph::NodeKey;
    ///
    /// let music = NodeKey::new(1);
    /// let swapped = Routing::new().connect(music, 0, 1).connect(music, 1, 0);
    /// ```
    #[must_use]
    pub fn connect(mut self, key: NodeKey, from: u16, to: u16) -> Self {
        self.connections.push(Connection {
            key,
            from: usize::from(from),
            to,
        });
        self
    }

    /// The connections, once each names a device channel of a stream of `channels` and no
    /// two name one.
    pub(crate) fn resolve(&self, channels: ChannelCount) -> Result<Vec<Connection>, OpenErrorKind> {
        let mut taken = vec![false; channels.count()];
        for connection in &self.connections {
            let channel = connection.to;
            let Some(taken) = taken.get_mut(usize::from(channel)) else {
                return Err(OpenErrorKind::Channel { channel, channels });
            };
            if std::mem::replace(taken, true) {
                return Err(OpenErrorKind::Twice(channel));
            }
        }
        Ok(self.connections.clone())
    }
}

/// Returns the channel of `device` for each of `channels`, or `None` if it has no place for one.
fn match_channels(channels: ChannelMap, device: ChannelMap) -> Option<Vec<(u16, u16)>> {
    let count = u16::from(channels.channels());
    let width = u16::from(device.channels());
    let (Some(from), Some(to)) = (speaker_names(&channels), speaker_names(&device)) else {
        if channels == ChannelMap::MONO {
            return (width > 0).then(|| (0..width.min(2)).map(|to| (0, to)).collect());
        }
        return (count <= width).then(|| (0..count).map(|channel| (channel, channel)).collect());
    };
    let find_index = |speaker| Some(to.iter().position(|&other| other == speaker)? as u16);
    if channels == ChannelMap::MONO {
        let front = [Speaker::FrontLeft, Speaker::FrontRight].map(find_index);
        if let [Some(left), Some(right)] = front {
            return Some(vec![(0, left), (0, right)]);
        }
        return Some(vec![(0, find_index(Speaker::FrontCenter)?)]);
    }
    let place = |&speaker: &Speaker| {
        let other = speaker.counterpart();
        let other = other.filter(|other| !from.contains(other));
        find_index(speaker).or_else(|| find_index(other?))
    };
    let places: Option<Vec<_>> = from.iter().map(place).collect();
    Some((0..).zip(places?).collect())
}

/// Returns the speakers of `channels`, or `None` if one is not a speaker with a name. Several can
/// be unassigned, so that is no name to find a channel by.
fn speaker_names(channels: &ChannelMap) -> Option<&[Speaker]> {
    match channels {
        ChannelMap::Speakers(speakers) if speakers.is_fully_named() => {
            let speakers = speakers.as_slice();
            (!speakers.contains(&Speaker::Unassigned)).then_some(speakers)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tutti_buffers::Speaker::{
        BackCenter, BackLeft, BackRight, FrontCenter, FrontLeft, FrontRight, LowFrequency,
        SideLeft, SideRight, Unassigned,
    };
    use tutti_buffers::{SoundSystem, SpeakerArrangement};

    fn speakers<const N: usize>(list: [Speaker; N]) -> ChannelMap {
        ChannelMap::Speakers(SpeakerArrangement::new(list).unwrap())
    }

    const fn numbered(count: u16) -> ChannelMap {
        ChannelMap::Discrete(ChannelCount::from_count(count))
    }

    /// The device channel of each channel.
    fn found(channels: ChannelMap, device: ChannelMap) -> Option<Vec<u16>> {
        Some(
            match_channels(channels, device)?
                .into_iter()
                .map(|(_, to)| to)
                .collect(),
        )
    }

    #[test]
    fn each_channel_finds_its_speaker_in_any_order() {
        let quad = SoundSystem::Quad.into();
        let surround = SoundSystem::Surround51.into();
        let alsa = speakers([
            FrontLeft,
            FrontRight,
            BackLeft,
            BackRight,
            FrontCenter,
            LowFrequency,
        ]);
        assert_eq!(found(surround, surround), Some(vec![0, 1, 2, 3, 4, 5]));
        assert_eq!(found(surround, alsa), Some(vec![0, 1, 4, 5, 2, 3]));
        assert_eq!(found(quad, surround), Some(vec![0, 1, 4, 5]));
        assert_eq!(found(quad, alsa), Some(vec![0, 1, 2, 3]));
        let swapped = speakers([FrontRight, FrontLeft]);
        assert_eq!(found(swapped, ChannelMap::STEREO), Some(vec![1, 0]));
    }

    #[test]
    fn two_pairs_do_not_share_a_speaker() {
        let eight = SoundSystem::Surround71.into();
        assert_eq!(found(eight, SoundSystem::Surround51.into()), None);
        let windows = speakers([
            FrontLeft,
            FrontRight,
            FrontCenter,
            LowFrequency,
            BackLeft,
            BackRight,
            SideLeft,
            SideRight,
        ]);
        assert_eq!(found(eight, windows), Some(vec![0, 1, 2, 3, 6, 7, 4, 5]));
    }

    #[test]
    fn a_missing_speaker_gives_nothing_even_with_enough_channels() {
        let quad = SoundSystem::Quad.into();
        let around = speakers([FrontLeft, FrontRight, FrontCenter, BackCenter]);
        assert_eq!(found(around, quad), None);
        assert_eq!(found(ChannelMap::STEREO, ChannelMap::MONO), None);
    }

    #[test]
    fn mono_plays_on_both_front_speakers() {
        let centre_first = speakers([FrontCenter, FrontLeft, FrontRight]);
        assert_eq!(found(ChannelMap::MONO, centre_first), Some(vec![1, 2]));
        assert_eq!(found(ChannelMap::MONO, ChannelMap::MONO), Some(vec![0]));
        assert_eq!(found(ChannelMap::MONO, numbered(1)), Some(vec![0]));
        assert_eq!(found(ChannelMap::MONO, numbered(8)), Some(vec![0, 1]));
        assert_eq!(found(ChannelMap::MONO, numbered(0)), None);
    }

    #[test]
    fn numbered_channels_play_in_order() {
        let surround = SoundSystem::Surround51.into();
        assert_eq!(found(numbered(3), surround), Some(vec![0, 1, 2]));
        assert_eq!(found(surround, numbered(8)), Some(vec![0, 1, 2, 3, 4, 5]));
        assert_eq!(found(surround, numbered(4)), None);
        assert_eq!(found(numbered(4), numbered(4)), Some(vec![0, 1, 2, 3]));
    }

    #[test]
    fn channels_without_a_speaker_play_in_order() {
        let unassigned = ChannelMap::Speakers(
            SpeakerArrangement::new([FrontRight, FrontLeft, Unassigned, Unassigned]).unwrap(),
        );
        let unknown = speakers([FrontRight, Speaker::Unknown(40)]);
        let surround = SoundSystem::Surround51.into();
        assert_eq!(found(unassigned, unassigned), Some(vec![0, 1, 2, 3]));
        assert_eq!(found(unassigned, surround), Some(vec![0, 1, 2, 3]));
        assert_eq!(found(ChannelMap::STEREO, unassigned), Some(vec![0, 1]));
        assert_eq!(found(ChannelMap::MONO, unassigned), Some(vec![0, 1]));
        assert_eq!(found(unknown, surround), Some(vec![0, 1]));
        assert_eq!(found(ChannelMap::STEREO, unknown), Some(vec![0, 1]));
    }
}
