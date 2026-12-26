//! The sound of a stream begins and ends without a click, and a delay can be corrected.

use crate::fake::FakeCard;
use crate::input::build_inlet;
use crate::setup::{
    Signal, TestOutput, build_graph, build_graph_in_blocks, play, ramp_signal, speaker_key,
    stream_config,
};
use std::sync::Arc;
use std::time::Duration;
use tutti_cpal::tutti_audio_device::tutti_buffers::SampleFormat;
use tutti_cpal::tutti_audio_device::tutti_graph::{
    ChannelMap, Frame, RenderMode, Renderer, SampleRate, Seconds,
};
use tutti_cpal::tutti_audio_device::web_time::Instant;
use tutti_cpal::tutti_audio_device::{Input, Output, Routing, StreamConfig};

/// The frames of a fade at 48 kHz: 5 ms.
const FADE_FRAMES: usize = 240;

fn ones_signal() -> Signal {
    Arc::new(|_, _| 1.0)
}

fn front_routing() -> Routing {
    Routing::new().connect(speaker_key(), 0, 0)
}

fn play_mono(signal: Signal) -> TestOutput {
    play(
        ChannelMap::MONO,
        signal,
        1,
        SampleFormat::F32,
        front_routing(),
    )
}

/// The next `frames` frames, in callbacks of `period`.
fn listen(card: &FakeCard, frames: usize, period: usize) -> Vec<f32> {
    let mut heard = vec![9.0; frames];
    for buffer in heard.chunks_mut(period) {
        card.call_output(buffer, Duration::ZERO, Duration::ZERO);
    }
    heard
}

/// No step between two frames is larger than that of a fade.
fn has_no_click(heard: &[f32]) -> bool {
    heard
        .windows(2)
        .all(|pair| (pair[1] - pair[0]).abs() < 0.007)
}

#[test]
fn a_graph_that_starts_is_not_faded() {
    assert_eq!(listen(&play_mono(ones_signal()).card, 4, 4), [1.0; 4]);
}

#[test]
fn a_fade_out_ends_in_silence_and_the_graph_stops_there() {
    for period in [1, 7, 100, 240, 1_000] {
        let playing = play_mono(ones_signal());
        listen(&playing.card, 100, period);
        playing.output.fade_out();
        let heard = listen(&playing.card, 1_000, period);
        assert!(has_no_click(&heard) && heard[0] > 0.99, "{period}");
        assert!(heard[FADE_FRAMES - 2] > 0.0);
        assert_eq!(heard[FADE_FRAMES - 1..], [0.0; 1_000 - FADE_FRAMES + 1]);
        let status = playing.output.status();
        assert_eq!(status.next_frame, Frame::new(100 + FADE_FRAMES as u64));
        assert_eq!(status.frames, 100 + FADE_FRAMES as u64);
        // The cut callback is not the device's length.
        let shortest = [period, 100 % period]
            .into_iter()
            .filter(|&frames| frames > 0)
            .min();
        let first = listen(&playing.card, 1, 1);
        assert_eq!(first, [0.0]);
        assert!(status.min_callback.get() >= shortest.unwrap().min(100));
        let renderer = playing.output.stop().unwrap();
        assert_eq!(renderer.frames_rendered(), 100 + FADE_FRAMES as u64);
    }
}

#[test]
fn a_moved_graph_fades_in_and_loses_nothing() {
    let playing = play_mono(ramp_signal());
    listen(&playing.card, 100, 64);
    playing.output.fade_out();
    listen(&playing.card, 500, 64);
    let renderer = playing.output.stop().unwrap();

    let card = FakeCard::new();
    let output = Output::open(
        &card.to_device(),
        stream_config(1),
        front_routing(),
        renderer,
    )
    .unwrap();
    output.play().unwrap();
    let heard = listen(&card, 1_000, 64);
    let value = |frame: usize| (100 + FADE_FRAMES + frame) as f32 / 1_048_576.0;
    assert_eq!(heard[0], 0.0);
    let half = heard[FADE_FRAMES / 2] / value(FADE_FRAMES / 2);
    assert!((half - 0.5).abs() < 1e-3, "{half}");
    // Level at the start.
    let quarter = heard[FADE_FRAMES / 4] / value(FADE_FRAMES / 4);
    assert!((quarter - 0.156).abs() < 1e-3, "{quarter}");
    for (frame, &heard) in heard.iter().enumerate().skip(FADE_FRAMES) {
        assert_eq!(heard, value(frame));
    }
}

#[test]
fn playing_again_fades_in_from_where_the_sound_is() {
    let playing = play_mono(ones_signal());
    let mut heard = listen(&playing.card, 100, 50);
    for frames in [100, 60, 1_000, 30, 90, 700] {
        playing.output.fade_out();
        heard.extend(listen(&playing.card, frames, 50));
        playing.output.play().unwrap();
        assert!(!playing.output.is_silent() || heard.last() == Some(&0.0));
        heard.extend(listen(&playing.card, frames, 50));
    }
    assert!(has_no_click(&heard));
    assert_eq!(heard.last(), Some(&1.0));
    assert!(!playing.output.is_silent());
}

#[test]
fn a_fade_out_before_the_first_callback_plays_nothing() {
    let playing = play_mono(ones_signal());
    playing.output.fade_out();
    assert!(!playing.output.is_silent());
    assert_eq!(listen(&playing.card, 1_000, 1_000), [0.0; 1_000]);
    let status = playing.output.status();
    // The expected size is no size that the device asked for.
    playing.output.play().unwrap();
    listen(&playing.card, 2_000, 1_000);
    assert_eq!(playing.output.status().min_callback.get(), 1_000);
    assert_eq!(status.next_frame, Frame::new(0));
}

#[test]
fn a_stream_that_cannot_go_on_stays_silent() {
    let playing = play_mono(ones_signal());
    listen(&playing.card, 100, 100);
    playing.output.fade_out();
    listen(&playing.card, 500, 100);
    playing.card.set_now(Duration::from_millis(10));
    assert!(playing.output.is_silent());
    playing.card.refuse_to_play(true);
    assert!(playing.output.play().is_err());
    assert!(playing.output.is_silent());
    assert_eq!(listen(&playing.card, 100, 100), [0.0; 100]);
    playing.card.refuse_to_play(false);
    playing.output.play().unwrap();
    // At once, and not only at the next callback.
    assert!(!playing.output.is_silent());
}

/// A cursor on the screen stops at the end of the sound, and not before or after it.
#[test]
fn the_frame_that_is_heard_stops_with_the_sound() {
    let ms = Duration::from_millis;
    let playing = play_mono(ones_signal());
    let call = |at: u64| {
        playing
            .card
            .call_output(&mut [0.0_f32; 480], ms(at), ms(at + 100));
        playing.card.set_now(ms(at));
    };
    call(1_000);
    call(1_010);
    playing.output.fade_out();
    for at in 102..150 {
        call(at * 10);
    }
    let status = playing.output.status();
    let end = Frame::new(960 + FADE_FRAMES as u64);
    assert_eq!(status.next_frame, end);
    // Heard from 1,120 ms on, so 375 ms before now, which is 1,490 ms.
    let now = Instant::now();
    assert_eq!(status.frame_at(now), Some(end));
    assert_eq!(status.frame_at(now + ms(500)), Some(end));
    let ended = status.heard_at(end).unwrap();
    assert!(now - ended >= ms(360) && now - ended < ms(500));
    assert_eq!(status.heard_at(Frame::new(end.get() + 1)), None);

    // It does not go back when the sound goes on, though the next frame is heard in 100 ms.
    playing.output.play().unwrap();
    call(1_500);
    let status = playing.output.status();
    assert_eq!(status.frame_at(Instant::now()), Some(end));
    let later = status.frame_at(Instant::now() + ms(105)).unwrap();
    assert!(later > end && later < Frame::new(end.get() + 2_400));
    // Nor in the next stream.
    let renderer = playing.output.stop().unwrap();
    let card = FakeCard::new();
    let output = Output::open(
        &card.to_device(),
        stream_config(1),
        front_routing(),
        renderer,
    )
    .unwrap();
    card.call_output(&mut [0.0_f32; 480], ms(1_000), ms(1_100));
    card.set_now(ms(1_000));
    let end = Frame::new(end.get() + 480);
    assert_eq!(output.status().frame_at(Instant::now()), Some(end));
}

#[test]
fn it_is_silent_once_the_last_frame_was_heard() {
    let ms = Duration::from_millis;
    let mut playing = play_mono(ones_signal());
    listen(&playing.card, 480, 480);
    playing.output.fade_out();
    // The fade ends 5 ms into a callback that is heard from 1,030 ms on.
    playing
        .card
        .call_output(&mut [0.0_f32; 480], ms(1_000), ms(1_030));
    playing
        .card
        .call_output(&mut [0.0_f32; 480], ms(1_010), ms(1_040));
    playing.card.set_now(ms(1_034));
    assert!(!playing.output.is_silent());
    playing.card.set_now(ms(1_035));
    assert!(playing.output.is_silent());
    playing.output.set_latency_offset(Seconds::new(0.010));
    assert!(!playing.output.is_silent());
    playing.card.set_now(ms(1_045));
    assert!(playing.output.is_silent());
    playing.output.play().unwrap();
    playing
        .card
        .call_output(&mut [0.0_f32; 480], ms(1_050), ms(1_080));
    assert!(!playing.output.is_silent());
}

#[test]
fn an_unknown_delay_counts_as_none() {
    let ms = Duration::from_millis;
    let playing = play_mono(ones_signal());
    playing.output.fade_out();
    playing
        .card
        .call_output(&mut [0.0_f32; 480], ms(1_000), ms(0));
    playing.card.set_now(ms(999));
    assert!(!playing.output.is_silent());
    playing.card.set_now(ms(1_000));
    assert!(playing.output.is_silent());
}

/// The graph stops where its sound does, and all of it is heard, also what the filter still has.
#[test]
fn a_converted_stream_fades_without_a_click_and_loses_nothing() {
    let (renderer, _graph) = build_graph(ChannelMap::MONO, ones_signal(), RenderMode::Realtime);
    let open = |renderer: Renderer<f32>, rate| {
        let card = FakeCard::new();
        let config = StreamConfig {
            sample_rate: SampleRate::new(rate).unwrap(),
            ..stream_config(1)
        };
        let output =
            Output::open_resampled(&card.to_device(), config, front_routing(), renderer).unwrap();
        output.play().unwrap();
        (card, output)
    };
    let ms = Duration::from_millis;
    for period in [100, 1_500] {
        let (renderer, _graph) = build_graph(ChannelMap::MONO, ones_signal(), RenderMode::Realtime);
        let (card, output) = open(renderer, 44_100.0);
        let mut heard = listen(&card, 1_500, period);
        let before = output.status().next_frame.get();
        output.fade_out();
        heard.extend(listen(&card, 3_000, period));
        assert!(has_no_click(&heard[300..]), "{period}");
        assert_eq!(heard.last(), Some(&0.0));
        let renderer = output.stop().unwrap();
        assert_eq!(renderer.frames_rendered(), before + FADE_FRAMES as u64);
        // A sound of ones is as long as its sum. The fade is half as much as its frames.
        let sum: f64 = heard.iter().map(|&value| f64::from(value)).sum();
        let sum = sum * 48_000.0 / 44_100.0;
        let expected = before as f64 + FADE_FRAMES as f64 / 2.0 - 0.5;
        assert!((sum - expected).abs() < 1.0, "{sum} is not {expected}");

        let (card, _output) = open(renderer, 96_000.0);
        let heard = listen(&card, 3_000, period);
        assert!(has_no_click(&heard) && heard[0] == 0.0);
        assert!((heard[2_999] - 1.0).abs() < 1e-4);
    }

    // It is silent once the filter has given the last of it, 142 frames after the fade.
    let (card, output) = open(renderer, 44_100.0);
    card.call_output(&mut [0.0_f32; 441], ms(1_000), ms(1_000));
    output.fade_out();
    card.call_output(&mut [0.0_f32; 441], ms(1_010), ms(1_010));
    card.set_now(Duration::from_micros(1_017_900));
    assert!(!output.is_silent());
    card.set_now(Duration::from_micros(1_018_000));
    assert!(output.is_silent());
}

#[test]
fn a_fade_goes_on_from_block_to_block() {
    let (renderer, _graph) =
        build_graph_in_blocks(ChannelMap::MONO, ones_signal(), RenderMode::Realtime, 32);
    let card = FakeCard::new();
    let output = Output::open(
        &card.to_device(),
        stream_config(1),
        front_routing(),
        renderer,
    )
    .unwrap();
    let mut heard = listen(&card, 100, 100);
    output.fade_out();
    heard.extend(listen(&card, 500, 500));
    output.play().unwrap();
    heard.extend(listen(&card, 500, 500));
    assert!(has_no_click(&heard));
    assert_eq!((heard[400], heard[900]), (0.0, 1.0));
}

#[test]
fn a_fade_does_not_allocate() {
    let playing = play_mono(ones_signal());
    let mut buffer = [0.0_f32; 512];
    assert_no_alloc::assert_no_alloc(|| playing.call_output(&mut buffer));
    playing.output.fade_out();
    assert_no_alloc::assert_no_alloc(|| playing.call_output(&mut buffer));
    playing.output.play().unwrap();
    assert_no_alloc::assert_no_alloc(|| playing.call_output(&mut buffer));
}

#[test]
fn a_stated_delay_can_be_corrected() {
    let ms = Duration::from_millis;
    let mut playing = play_mono(ones_signal());
    playing
        .card
        .call_output(&mut [0.0_f32; 480], ms(1_000), ms(1_030));
    playing.card.set_now(ms(1_000));
    let (_mic, writer) = build_inlet(ChannelMap::MONO, 1_024);
    let card = FakeCard::new();
    let mut input = Input::open(&card.to_device(), stream_config(1), &[0], writer).unwrap();
    card.call_input(&[0.0_f32; 480], ms(1_000), ms(970));
    card.set_now(ms(1_000));

    // The latency, and how far from now frame 0 is heard and recorded, in milliseconds.
    for (offset, latency) in [(0, 30), (12, 42), (-12, 18), (-40, 0)] {
        let seconds = Seconds::new(f64::from(offset) / 1_000.0);
        playing.output.set_latency_offset(seconds);
        input.set_latency_offset(seconds);
        let now = Instant::now();
        let (output, input) = (playing.output.status(), input.status());
        assert_eq!(
            (output.latency, input.latency),
            (Some(ms(latency)), Some(ms(latency)))
        );
        // Of 48 frames in a millisecond, within 5 ms: the clock of the test goes on.
        let is_near = |frame: Frame, ms: i64| (frame.get() as i64 - ms * 48).abs() < 240;
        let offset = i64::from(offset);
        let heard = output.frame_at(now + ms(100)).unwrap();
        assert!(is_near(heard, 100 - 30 - offset), "{offset}: {heard:?}");
        let recorded = input.frame_at(now + ms(100)).unwrap();
        assert!(
            is_near(recorded, 100 + 30 + offset),
            "{offset}: {recorded:?}"
        );
    }
}

#[test]
fn a_graph_plays_on_the_channels_that_were_chosen() {
    let map = ChannelMap::STEREO;
    let signal: Signal = Arc::new(|_, channel| if channel == 0 { 0.25 } else { 0.5 });
    let routing = Routing::with_channels(speaker_key(), &[3, 2]);
    let playing = play(map, signal, 4, SampleFormat::F32, routing);
    let mut buffer = [9.0_f32; 8];
    playing.call_output(&mut buffer);
    assert_eq!(buffer, [0.0, 0.0, 0.5, 0.25, 0.0, 0.0, 0.5, 0.25]);
}
