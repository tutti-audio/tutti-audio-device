//! `stop` gives the renderer back, to open the next stream with.

use crate::fake::FakeCard;
use crate::setup::{play, ramp_signal, speaker_key, stream_config};
use std::time::Duration;
use tutti_cpal::tutti_audio_device::tutti_buffers::SampleFormat;
use tutti_cpal::tutti_audio_device::tutti_graph::{ChannelMap, Frame};
use tutti_cpal::tutti_audio_device::{Output, Routing};

fn front_routing() -> Routing {
    Routing::new().connect(speaker_key(), 0, 0)
}

#[test]
fn the_renderer_that_comes_back_plays_on_from_its_frame() {
    let playing = play(
        ChannelMap::MONO,
        ramp_signal(),
        1,
        SampleFormat::F32,
        front_routing(),
    );
    playing.call_output(&mut [0.0_f32; 100]);
    let renderer = playing.output.stop().unwrap();
    assert_eq!(playing.card.opened_config(), None);
    assert_eq!(renderer.frames_rendered(), 100);

    let card = FakeCard::new();
    let output = Output::open(
        &card.to_device(),
        stream_config(1),
        front_routing(),
        renderer,
    )
    .unwrap();
    assert_eq!(output.status().next_frame, Frame::new(100));
    // Past the fade, which is 240 frames.
    let mut buffer = [0.0_f32; 242];
    card.call_output(&mut buffer, Duration::ZERO, Duration::ZERO);
    assert_eq!(buffer[240..], [340.0 / 1_048_576.0, 341.0 / 1_048_576.0]);
}

#[test]
fn a_stream_that_never_called_back_gives_the_renderer_back() {
    let playing = play(
        ChannelMap::MONO,
        ramp_signal(),
        1,
        SampleFormat::F32,
        front_routing(),
    );
    assert_eq!(playing.output.stop().unwrap().frames_rendered(), 0);
}

#[test]
fn stop_waits_for_a_backend_that_drops_the_callback_on_its_own_thread() {
    let playing = play(
        ChannelMap::MONO,
        ramp_signal(),
        1,
        SampleFormat::F32,
        front_routing(),
    );
    playing.card.keep_callbacks();
    playing.call_output(&mut [0.0_f32; 8]);
    let card = playing.card.clone();
    let backend = std::thread::spawn(move || {
        while card.opened_config().is_some() {
            std::thread::yield_now();
        }
        card.drop_callbacks();
    });
    let renderer = playing.output.stop().unwrap();
    assert_eq!(renderer.frames_rendered(), 8);
    backend.join().unwrap();
}
