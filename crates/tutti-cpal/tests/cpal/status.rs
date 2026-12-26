//! What `OutputStatus` counts.

use crate::fake::FakeCard;
use crate::setup::{
    BLOCK, Signal, TestOutput, build_graph, play, ramp_signal, speaker_key, stream_config,
};
use std::sync::Arc;
use std::time::Duration;
use tutti_cpal::tutti_audio_device::StreamConfig;
use tutti_cpal::tutti_audio_device::tutti_buffers::SampleFormat;
use tutti_cpal::tutti_audio_device::tutti_graph::{
    ChannelMap, Frame, NodeKey, RenderMode, Samples,
};
use tutti_cpal::tutti_audio_device::web_time::Instant;
use tutti_cpal::tutti_audio_device::{Output, Routing};

fn play_mono(signal: Signal, format: SampleFormat, routing: Routing) -> TestOutput {
    play(ChannelMap::MONO, signal, 1, format, routing)
}

fn front_routing() -> Routing {
    Routing::new().connect(speaker_key(), 0, 0)
}

#[test]
fn a_status_counts_callbacks_frames_and_their_sizes() {
    let playing = play_mono(ramp_signal(), SampleFormat::F32, front_routing());
    for length in [300, 0, 700, 100] {
        playing.call_output(&mut vec![0.0_f32; length]);
    }
    let status = playing.output.status();
    assert_eq!(status.callbacks, 4);
    assert_eq!(status.frames, 1100);
    assert_eq!(status.next_frame, Frame::new(1100));
    // The empty callback asked for nothing.
    assert_eq!(status.min_callback, Samples::new(100));
    assert_eq!(status.max_callback, Samples::new(700));
}

#[test]
fn before_the_first_callback_the_sizes_are_the_streams_buffer() {
    let first_sizes = |stated: Option<u32>, asked: Option<usize>| {
        let card = FakeCard::new();
        if let Some(frames) = stated {
            card.set_buffer_size(frames);
        }
        let (renderer, _graph) = build_graph(ChannelMap::MONO, ramp_signal(), RenderMode::Realtime);
        let config = StreamConfig {
            buffer_size: asked.map(Samples::new),
            ..stream_config(1)
        };
        let output = Output::open(&card.to_device(), config, front_routing(), renderer).unwrap();
        let status = output.status();
        assert_eq!(status.callbacks, 0);
        assert_eq!(status.min_callback, status.max_callback);
        status.max_callback.get()
    };
    assert_eq!(first_sizes(Some(256), Some(128)), 256);
    assert_eq!(first_sizes(None, Some(128)), 128);
    assert_eq!(first_sizes(None, None), BLOCK);
}

#[test]
fn the_earliest_frame_is_past_a_callback_that_starts_after_the_reading() {
    let playing = play_mono(ramp_signal(), SampleFormat::F32, front_routing());
    let mut buffer = vec![0.0_f32; 480];
    playing.call_output(&mut buffer);
    let status = playing.output.status();
    assert_eq!(
        status.earliest_frame(Samples::new(64)),
        Frame::new(480 + 64 + 480)
    );
    playing.call_output(&mut buffer);
    let rendered = Frame::new(playing.graph.metrics().frames_rendered());
    assert!(status.earliest_frame(Samples::ZERO) >= rendered);
}

#[test]
fn samples_clipped_on_the_way_to_an_integer_device_are_counted() {
    let signal: Signal = Arc::new(|frame, _| [0.5, 1.0, -1.0, -1.5][frame as usize % 4]);
    let playing = play_mono(signal, SampleFormat::I16, front_routing());
    playing.call_output(&mut [0_i16; 8]);
    assert_eq!(playing.output.status().clipped, 4);
}

#[test]
fn blocks_with_a_connection_the_graph_lacks_are_counted() {
    let routing = front_routing().connect(NodeKey::new(99), 0, 1);
    let playing = play(
        ChannelMap::MONO,
        ramp_signal(),
        2,
        SampleFormat::F32,
        routing,
    );
    // Three blocks.
    playing.call_output(&mut vec![0.0_f32; (2 * BLOCK + 1) * 2]);
    assert_eq!(playing.output.status().unrouted, 3);

    let playing = play_mono(ramp_signal(), SampleFormat::F32, front_routing());
    playing.call_output(&mut vec![0.0_f32; 2 * BLOCK + 1]);
    assert_eq!(playing.output.status().unrouted, 0);
}

#[test]
fn a_status_states_latency_and_when_a_frame_is_heard() {
    let playing = play_mono(ramp_signal(), SampleFormat::F32, front_routing());
    let ms = Duration::from_millis;
    let mut buffer = vec![0.0_f32; 480];
    // Frame 0 is heard at 1,030 ms on the stream's clock, which reads 1,000 ms.
    playing.card.call_output(&mut buffer, ms(1000), ms(1030));
    playing.card.set_now(ms(1000));
    let before = Instant::now();
    let status = playing.output.status();
    let after = Instant::now();
    assert_eq!(status.latency, Some(ms(30)));
    let heard = status.heard_at(Frame::new(0)).unwrap();
    assert!(before + ms(30) <= heard && heard <= after + ms(30));
    assert_eq!(status.heard_at(Frame::new(48_000)), Some(heard + ms(1000)));
    assert_eq!(status.frame_at(heard + ms(10)), Some(Frame::new(480)));

    // A playback time before the callback's is no time.
    playing.card.call_output(&mut buffer, ms(2000), ms(1999));
    let status = playing.output.status();
    assert_eq!(status.latency, None);
    assert!(status.heard_at(Frame::new(0)).is_some());
}
