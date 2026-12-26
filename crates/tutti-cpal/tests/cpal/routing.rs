//! What plays on which device channel, at any callback length.

use crate::setup::{Signal, play, ramp_signal, speaker_key};
use std::sync::Arc;
use tutti_cpal::tutti_audio_device::Routing;
use tutti_cpal::tutti_audio_device::tutti_buffers::ChannelCount;
use tutti_cpal::tutti_audio_device::tutti_buffers::SampleFormat;
use tutti_cpal::tutti_audio_device::tutti_graph::{ChannelMap, NodeKey};

#[test]
fn a_connection_names_both_channels_and_the_rest_of_the_device_is_silent() {
    // Graph channel 0 on device channel 2 and graph channel 1 on device channel 0.
    let routing = Routing::new()
        .connect(speaker_key(), 0, 2)
        .connect(speaker_key(), 1, 0);
    let playing = play(
        ChannelMap::STEREO,
        ramp_signal(),
        4,
        SampleFormat::F32,
        routing,
    );
    // Nothing of what was in the device's buffer before stays.
    let mut buffer = [9.0_f32; 3 * 4];
    playing.call_output(&mut buffer);
    let step = 1.0 / 1_048_576.0;
    #[rustfmt::skip]
    let expected = [
        0.125,            0.0, 0.0,        0.0,
        0.125 + step,     0.0, step,       0.0,
        0.125 + 2.0*step, 0.0, 2.0 * step, 0.0,
    ];
    assert_eq!(buffer, expected);
}

#[test]
fn a_one_to_one_routing_takes_each_channel_to_its_own() {
    let routing = Routing::one_to_one(speaker_key(), ChannelCount::STEREO);
    let playing = play(
        ChannelMap::STEREO,
        ramp_signal(),
        2,
        SampleFormat::F32,
        routing,
    );
    let mut buffer = [9.0_f32; 2 * 2];
    playing.call_output(&mut buffer);
    let step = 1.0 / 1_048_576.0;
    assert_eq!(buffer, [0.0, 0.125, step, 0.125 + step]);
}

#[test]
fn an_unused_unsigned_channel_is_at_mid_scale() {
    let signal: Signal = Arc::new(|_, _| 0.5);
    let routing = Routing::new().connect(speaker_key(), 0, 0);
    let playing = play(ChannelMap::MONO, signal, 2, SampleFormat::U8, routing);
    let mut buffer = [0_u8; 4];
    playing.call_output(&mut buffer);
    assert_eq!(buffer, [192, 128, 192, 128]);
}

#[test]
fn a_connection_to_an_output_or_channel_the_graph_lacks_plays_silence() {
    let routing = Routing::new()
        .connect(NodeKey::new(99), 0, 0)
        .connect(speaker_key(), 5, 1);
    let playing = play(
        ChannelMap::MONO,
        ramp_signal(),
        2,
        SampleFormat::F32,
        routing,
    );
    let mut buffer = [9.0_f32; 8];
    playing.call_output(&mut buffer);
    assert_eq!(buffer, [0.0; 8]);
}

#[test]
fn callbacks_of_any_length_play_the_graph_frame_by_frame() {
    let routing = Routing::one_to_one(speaker_key(), ChannelCount::STEREO);
    let playing = play(
        ChannelMap::STEREO,
        ramp_signal(),
        2,
        SampleFormat::F32,
        routing,
    );
    let signal = ramp_signal();
    let mut frame = 0;
    for length in [1, 511, 512, 8193, 1] {
        let mut buffer = vec![9.0_f32; length * 2];
        playing.call_output(&mut buffer);
        for (i, played) in buffer.as_chunks::<2>().0.iter().enumerate() {
            let at = frame + i as u64;
            assert_eq!(*played, [signal(at, 0), signal(at, 1)], "frame {at}");
        }
        frame += length as u64;
    }
}
