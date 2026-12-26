//! The sound of a stream begins and ends without a click, and a delay can be corrected.

use crate::fake::Fake;
use crate::input::inlet;
use crate::rig::{Rig, Signal, config, graph, graph_in_blocks, play, ramp, speaker};
use std::sync::Arc;
use std::time::Duration;
use tutti_cpal::tutti_audio_device::tutti_buffers::SampleFormat;
use tutti_cpal::tutti_audio_device::tutti_graph::{
    ChannelMap, Frame, RenderMode, Renderer, SampleRate, Seconds,
};
use tutti_cpal::tutti_audio_device::web_time::Instant;
use tutti_cpal::tutti_audio_device::{Input, Output, Routing, StreamConfig};

/// The frames of a fade at 48 kHz: 5 ms.
const FADE: usize = 240;

fn ones() -> Signal {
    Arc::new(|_, _| 1.0)
}

fn front() -> Routing {
    Routing::new().connect(speaker(), 0, 0)
}

fn mono(signal: Signal) -> Rig {
    play(ChannelMap::MONO, signal, 1, SampleFormat::F32, front())
}

/// The next `frames` frames, in callbacks of `period`.
fn listen(fake: &Fake, frames: usize, period: usize) -> Vec<f32> {
    let mut heard = vec![9.0; frames];
    for buffer in heard.chunks_mut(period) {
        fake.output(buffer, Duration::ZERO, Duration::ZERO);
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
    assert_eq!(listen(&mono(ones()).fake, 4, 4), [1.0; 4]);
}

#[test]
fn a_fade_out_ends_in_silence_and_the_graph_stops_there() {
    for period in [1, 7, 100, 240, 1_000] {
        let rig = mono(ones());
        listen(&rig.fake, 100, period);
        rig.output.fade_out();
        let heard = listen(&rig.fake, 1_000, period);
        assert!(has_no_click(&heard) && heard[0] > 0.99, "{period}");
        assert!(heard[FADE - 2] > 0.0);
        assert_eq!(heard[FADE - 1..], [0.0; 1_000 - FADE + 1]);
        let status = rig.output.status();
        assert_eq!(status.next_frame, Frame::new(100 + FADE as u64));
        assert_eq!(status.frames, 100 + FADE as u64);
        // The cut callback is not the device's length.
        let shortest = [period, 100 % period]
            .into_iter()
            .filter(|&frames| frames > 0)
            .min();
        let first = listen(&rig.fake, 1, 1);
        assert_eq!(first, [0.0]);
        assert!(status.min_callback.get() >= shortest.unwrap().min(100));
        let renderer = rig.output.stop().unwrap();
        assert_eq!(renderer.frames_rendered(), 100 + FADE as u64);
    }
}

#[test]
fn a_moved_graph_fades_in_and_loses_nothing() {
    let rig = mono(ramp());
    listen(&rig.fake, 100, 64);
    rig.output.fade_out();
    listen(&rig.fake, 500, 64);
    let renderer = rig.output.stop().unwrap();

    let fake = Fake::new();
    let output = Output::open(&fake.device(), config(1), front(), renderer).unwrap();
    output.play().unwrap();
    let heard = listen(&fake, 1_000, 64);
    let value = |frame: usize| (100 + FADE + frame) as f32 / 1_048_576.0;
    assert_eq!(heard[0], 0.0);
    let half = heard[FADE / 2] / value(FADE / 2);
    assert!((half - 0.5).abs() < 1e-3, "{half}");
    // Level at the start.
    let quarter = heard[FADE / 4] / value(FADE / 4);
    assert!((quarter - 0.156).abs() < 1e-3, "{quarter}");
    for (frame, &heard) in heard.iter().enumerate().skip(FADE) {
        assert_eq!(heard, value(frame));
    }
}

#[test]
fn playing_again_fades_in_from_where_the_sound_is() {
    let rig = mono(ones());
    let mut heard = listen(&rig.fake, 100, 50);
    for frames in [100, 60, 1_000, 30, 90, 700] {
        rig.output.fade_out();
        heard.extend(listen(&rig.fake, frames, 50));
        rig.output.play().unwrap();
        assert!(!rig.output.is_silent() || heard.last() == Some(&0.0));
        heard.extend(listen(&rig.fake, frames, 50));
    }
    assert!(has_no_click(&heard));
    assert_eq!(heard.last(), Some(&1.0));
    assert!(!rig.output.is_silent());
}

#[test]
fn a_fade_out_before_the_first_callback_plays_nothing() {
    let rig = mono(ones());
    rig.output.fade_out();
    assert!(!rig.output.is_silent());
    assert_eq!(listen(&rig.fake, 1_000, 1_000), [0.0; 1_000]);
    let status = rig.output.status();
    // The expected size is no size that the device asked for.
    rig.output.play().unwrap();
    listen(&rig.fake, 2_000, 1_000);
    assert_eq!(rig.output.status().min_callback.get(), 1_000);
    assert_eq!(status.next_frame, Frame::new(0));
}

#[test]
fn a_stream_that_cannot_go_on_stays_silent() {
    let rig = mono(ones());
    listen(&rig.fake, 100, 100);
    rig.output.fade_out();
    listen(&rig.fake, 500, 100);
    rig.fake.set_now(Duration::from_millis(10));
    assert!(rig.output.is_silent());
    rig.fake.refuse_to_play(true);
    assert!(rig.output.play().is_err());
    assert!(rig.output.is_silent());
    assert_eq!(listen(&rig.fake, 100, 100), [0.0; 100]);
    rig.fake.refuse_to_play(false);
    rig.output.play().unwrap();
    // At once, and not only at the next callback.
    assert!(!rig.output.is_silent());
}

/// A cursor on the screen stops at the end of the sound, and not before or after it.
#[test]
fn the_frame_that_is_heard_stops_with_the_sound() {
    let ms = Duration::from_millis;
    let rig = mono(ones());
    let call = |at: u64| {
        rig.fake.output(&mut [0.0_f32; 480], ms(at), ms(at + 100));
        rig.fake.set_now(ms(at));
    };
    call(1_000);
    call(1_010);
    rig.output.fade_out();
    for at in 102..150 {
        call(at * 10);
    }
    let status = rig.output.status();
    let end = Frame::new(960 + FADE as u64);
    assert_eq!(status.next_frame, end);
    // Heard from 1,120 ms on, so 375 ms before now, which is 1,490 ms.
    let now = Instant::now();
    assert_eq!(status.frame_at(now), Some(end));
    assert_eq!(status.frame_at(now + ms(500)), Some(end));
    let ended = status.heard_at(end).unwrap();
    assert!(now - ended >= ms(360) && now - ended < ms(500));
    assert_eq!(status.heard_at(Frame::new(end.get() + 1)), None);

    // It does not go back when the sound goes on, though the next frame is heard in 100 ms.
    rig.output.play().unwrap();
    call(1_500);
    let status = rig.output.status();
    assert_eq!(status.frame_at(Instant::now()), Some(end));
    let later = status.frame_at(Instant::now() + ms(105)).unwrap();
    assert!(later > end && later < Frame::new(end.get() + 2_400));
    // Nor in the next stream.
    let renderer = rig.output.stop().unwrap();
    let fake = Fake::new();
    let output = Output::open(&fake.device(), config(1), front(), renderer).unwrap();
    fake.output(&mut [0.0_f32; 480], ms(1_000), ms(1_100));
    fake.set_now(ms(1_000));
    let end = Frame::new(end.get() + 480);
    assert_eq!(output.status().frame_at(Instant::now()), Some(end));
}

#[test]
fn it_is_silent_once_the_last_frame_was_heard() {
    let ms = Duration::from_millis;
    let mut rig = mono(ones());
    listen(&rig.fake, 480, 480);
    rig.output.fade_out();
    // The fade ends 5 ms into a callback that is heard from 1,030 ms on.
    rig.fake.output(&mut [0.0_f32; 480], ms(1_000), ms(1_030));
    rig.fake.output(&mut [0.0_f32; 480], ms(1_010), ms(1_040));
    rig.fake.set_now(ms(1_034));
    assert!(!rig.output.is_silent());
    rig.fake.set_now(ms(1_035));
    assert!(rig.output.is_silent());
    rig.output.set_latency_offset(Seconds::new(0.010));
    assert!(!rig.output.is_silent());
    rig.fake.set_now(ms(1_045));
    assert!(rig.output.is_silent());
    rig.output.play().unwrap();
    rig.fake.output(&mut [0.0_f32; 480], ms(1_050), ms(1_080));
    assert!(!rig.output.is_silent());
}

#[test]
fn an_unknown_delay_counts_as_none() {
    let ms = Duration::from_millis;
    let rig = mono(ones());
    rig.output.fade_out();
    rig.fake.output(&mut [0.0_f32; 480], ms(1_000), ms(0));
    rig.fake.set_now(ms(999));
    assert!(!rig.output.is_silent());
    rig.fake.set_now(ms(1_000));
    assert!(rig.output.is_silent());
}

/// The graph stops where its sound does, and all of it is heard, also what the filter still has.
#[test]
fn a_converted_stream_fades_without_a_click_and_loses_nothing() {
    let (renderer, _graph) = graph(ChannelMap::MONO, ones(), RenderMode::Realtime);
    let open = |renderer: Renderer<f32>, rate| {
        let fake = Fake::new();
        let config = StreamConfig {
            sample_rate: SampleRate::new(rate).unwrap(),
            ..config(1)
        };
        let output = Output::open_resampled(&fake.device(), config, front(), renderer).unwrap();
        output.play().unwrap();
        (fake, output)
    };
    let ms = Duration::from_millis;
    for period in [100, 1_500] {
        let (renderer, _graph) = graph(ChannelMap::MONO, ones(), RenderMode::Realtime);
        let (fake, output) = open(renderer, 44_100.0);
        let mut heard = listen(&fake, 1_500, period);
        let before = output.status().next_frame.get();
        output.fade_out();
        heard.extend(listen(&fake, 3_000, period));
        assert!(has_no_click(&heard[300..]), "{period}");
        assert_eq!(heard.last(), Some(&0.0));
        let renderer = output.stop().unwrap();
        assert_eq!(renderer.frames_rendered(), before + FADE as u64);
        // A sound of ones is as long as its sum. The fade is half as much as its frames.
        let sum: f64 = heard.iter().map(|&value| f64::from(value)).sum();
        let sum = sum * 48_000.0 / 44_100.0;
        let expected = before as f64 + FADE as f64 / 2.0 - 0.5;
        assert!((sum - expected).abs() < 1.0, "{sum} is not {expected}");

        let (fake, _output) = open(renderer, 96_000.0);
        let heard = listen(&fake, 3_000, period);
        assert!(has_no_click(&heard) && heard[0] == 0.0);
        assert!((heard[2_999] - 1.0).abs() < 1e-4);
    }

    // It is silent once the filter has given the last of it, 142 frames after the fade.
    let (fake, output) = open(renderer, 44_100.0);
    fake.output(&mut [0.0_f32; 441], ms(1_000), ms(1_000));
    output.fade_out();
    fake.output(&mut [0.0_f32; 441], ms(1_010), ms(1_010));
    fake.set_now(Duration::from_micros(1_017_900));
    assert!(!output.is_silent());
    fake.set_now(Duration::from_micros(1_018_000));
    assert!(output.is_silent());
}

#[test]
fn a_fade_goes_on_from_block_to_block() {
    let (renderer, _graph) = graph_in_blocks(ChannelMap::MONO, ones(), RenderMode::Realtime, 32);
    let fake = Fake::new();
    let output = Output::open(&fake.device(), config(1), front(), renderer).unwrap();
    let mut heard = listen(&fake, 100, 100);
    output.fade_out();
    heard.extend(listen(&fake, 500, 500));
    output.play().unwrap();
    heard.extend(listen(&fake, 500, 500));
    assert!(has_no_click(&heard));
    assert_eq!((heard[400], heard[900]), (0.0, 1.0));
}

#[test]
fn a_fade_does_not_allocate() {
    let rig = mono(ones());
    let mut buffer = [0.0_f32; 512];
    assert_no_alloc::assert_no_alloc(|| rig.call(&mut buffer));
    rig.output.fade_out();
    assert_no_alloc::assert_no_alloc(|| rig.call(&mut buffer));
    rig.output.play().unwrap();
    assert_no_alloc::assert_no_alloc(|| rig.call(&mut buffer));
}

#[test]
fn a_stated_delay_can_be_corrected() {
    let ms = Duration::from_millis;
    let mut rig = mono(ones());
    rig.fake.output(&mut [0.0_f32; 480], ms(1_000), ms(1_030));
    rig.fake.set_now(ms(1_000));
    let (_mic, writer) = inlet(ChannelMap::MONO, 1_024);
    let fake = Fake::new();
    let mut input = Input::open(&fake.device(), config(1), &[0], writer).unwrap();
    fake.input(&[0.0_f32; 480], ms(1_000), ms(970));
    fake.set_now(ms(1_000));

    // The latency, and how far from now frame 0 is heard and recorded, in milliseconds.
    for (offset, latency) in [(0, 30), (12, 42), (-12, 18), (-40, 0)] {
        let seconds = Seconds::new(f64::from(offset) / 1_000.0);
        rig.output.set_latency_offset(seconds);
        input.set_latency_offset(seconds);
        let now = Instant::now();
        let (output, input) = (rig.output.status(), input.status());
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
    let routing = Routing::with_channels(speaker(), &[3, 2]);
    let rig = play(map, signal, 4, SampleFormat::F32, routing);
    let mut buffer = [9.0_f32; 8];
    rig.call(&mut buffer);
    assert_eq!(buffer, [0.0, 0.0, 0.5, 0.25, 0.0, 0.0, 0.5, 0.25]);
}
