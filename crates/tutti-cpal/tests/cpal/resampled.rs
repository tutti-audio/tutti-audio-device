//! A device at another rate than the graph's plays the same sound.

use crate::fake::FakeCard;
use crate::setup::{
    Signal, TestOutput, add_mono_source, build_graph, play, ramp_signal, speaker_key, stream_config,
};
use std::f64::consts::TAU;
use std::sync::Arc;
use std::time::Duration;
use tutti_cpal::tutti_audio_device::StreamConfig;
use tutti_cpal::tutti_audio_device::tutti_buffers::ChannelCount;
use tutti_cpal::tutti_audio_device::tutti_buffers::SampleFormat;
use tutti_cpal::tutti_audio_device::tutti_graph::{
    ChannelMap, Frame, Graph, NodeKey, RenderMode, SampleRate, Samples,
};
use tutti_cpal::tutti_audio_device::web_time::Instant;
use tutti_cpal::tutti_audio_device::{OpenErrorKind, Output, Routing};

const GRAPH_RATE: f64 = 48_000.0;

/// The delay in frames of the graph: half the filter, which has 256 frames of the lower rate in steps
/// of 8, and three frames, without one frame of the device.
fn filter_delay(rate: u32) -> f64 {
    let stretch = (GRAPH_RATE / f64::from(rate)).max(1.0);
    (256.0 * stretch / 8.0).ceil() * 4.0 + 3.0 - GRAPH_RATE / f64::from(rate)
}
/// Rates below, above and far from the graph's.
const RATES: [u32; 6] = [8_000, 22_050, 44_100, 47_999, 96_000, 192_000];
const PERIODS: [usize; 6] = [1, 480, 7, 3_000, 512, 64];

/// Opens and plays on `card` a graph at 48 kHz.
fn play_resampled(
    card: FakeCard,
    map: ChannelMap,
    signal: Signal,
    stream: StreamConfig,
    format: SampleFormat,
    routing: Routing,
) -> TestOutput {
    let (renderer, graph) = build_graph(map, signal, RenderMode::Realtime);
    let device = card.to_device();
    let stream = StreamConfig { format, ..stream };
    let output = Output::open_resampled(&device, stream, routing, renderer).unwrap();
    output.play().unwrap();
    TestOutput {
        card,
        output,
        graph,
    }
}

fn config_at(rate: u32, channels: u16) -> StreamConfig {
    StreamConfig {
        sample_rate: SampleRate::new(f64::from(rate)).unwrap(),
        ..stream_config(channels)
    }
}

fn play_mono(rate: u32, signal: Signal) -> TestOutput {
    let routing = Routing::new().connect(speaker_key(), 0, 0);
    let map = ChannelMap::MONO;
    play_resampled(
        FakeCard::new(),
        map,
        signal,
        config_at(rate, 1),
        SampleFormat::F32,
        routing,
    )
}

/// The next `frames` frames of an output with one channel, in callbacks of many lengths.
fn listen(playing: &TestOutput, frames: usize) -> Vec<f32> {
    let mut heard = vec![9.0; frames];
    let mut rest = &mut heard[..];
    for period in PERIODS.into_iter().cycle() {
        let (buffer, next) = rest.split_at_mut(period.min(rest.len()));
        playing.call_output(buffer);
        rest = next;
        if rest.is_empty() {
            break;
        }
    }
    heard
}

/// A straight line keeps its values, so each value says which moment of the graph is heard.
#[test]
fn each_device_frame_is_its_moment_of_the_graph() {
    for rate in RATES {
        let heard = listen(&play_mono(rate, ramp_signal()), 20_000);
        let step = GRAPH_RATE / f64::from(rate);
        // Until the filter is full, it still has the silence before the first frame.
        let full = (2.0 * filter_delay(rate) / step) as usize + 1;
        for (frame, &value) in heard.iter().enumerate().skip(full) {
            let moment = f64::from(value) * 1_048_576.0;
            let expected = frame as f64 * step - filter_delay(rate);
            // The filter's gain is 1 to an `f32`'s precision over its length.
            let tolerance = 0.02 + expected * 3e-5;
            assert!(
                (moment - expected).abs() < tolerance,
                "frame {frame} at {rate} Hz is {moment}, not {expected}"
            );
        }
    }
}

#[test]
fn a_second_of_the_device_is_a_second_of_the_graph() {
    for rate in RATES {
        let playing = play_mono(rate, ramp_signal());
        for second in 1..=2 {
            listen(&playing, rate as usize);
            let status = playing.output.status();
            assert_eq!(status.frames, second * 48_000, "at {rate} Hz");
            assert_eq!(status.next_frame, Frame::new(second * 48_000));
            assert_eq!(status.rendered, status.next_frame);
        }
    }
}

/// The part of `heard` that is a sine of `hertz`, and the rest, both as amplitudes.
pub(crate) fn sine_and_rest(heard: &[f32], hertz: f64, rate: u32) -> (f64, f64) {
    let phase = |frame: usize| TAU * hertz * frame as f64 / f64::from(rate);
    let sum = |wave: fn(f64) -> f64| -> f64 {
        let values = heard.iter().enumerate();
        let products = values.map(|(frame, &value)| f64::from(value) * wave(phase(frame)));
        products.sum::<f64>() * 2.0 / heard.len() as f64
    };
    let (sine, cosine) = (sum(f64::sin), sum(f64::cos));
    let rest = heard.iter().enumerate().map(|(frame, &value)| {
        let (s, c) = phase(frame).sin_cos();
        (f64::from(value) - sine * s - cosine * c).powi(2)
    });
    let rest = (2.0 * rest.sum::<f64>() / heard.len() as f64).sqrt();
    (sine.hypot(cosine), rest)
}

fn tone_signal(hertz: f64) -> Signal {
    Arc::new(move |frame, _| (TAU * hertz * frame as f64 / GRAPH_RATE).sin() as f32)
}

#[test]
fn a_tone_stays_clean() {
    for (rate, hertz) in [
        (44_100, 1_000.0),
        (44_100, 15_000.0),
        (44_100, 20_000.0),
        (96_000, 1_000.0),
        (96_000, 20_000.0),
        (22_050, 10_000.0),
    ] {
        let playing = play_mono(rate, tone_signal(hertz));
        listen(&playing, 1_000);
        // Whole periods of the tone.
        let one_second = rate as usize;
        let heard = listen(&playing, one_second);
        let (tone, rest) = sine_and_rest(&heard, hertz, rate);
        assert!(
            (tone - 1.0).abs() < 0.002,
            "{hertz} Hz at {rate} Hz: {tone}"
        );
        // 100 dB below the tone.
        assert!(rest < 1e-5, "{hertz} Hz at {rate} Hz: {rest}");
    }
}

/// Above half its rate the device has no such tone, and would play another one.
#[test]
fn what_the_device_cannot_play_is_silent() {
    for (rate, hertz) in [(44_100, 22_500.0), (44_100, 23_900.0), (22_050, 15_000.0)] {
        let playing = play_mono(rate, tone_signal(hertz));
        listen(&playing, 1_000);
        let peak = listen(&playing, 10_000).into_iter().fold(0.0, f32::max);
        assert!(peak < 1e-3, "{hertz} Hz at {rate} Hz: {peak}");
    }
}

#[test]
fn each_channel_is_routed() {
    let (left, right) = (0.25, 0.5);
    let signal: Signal = Arc::new(move |_, channel| [left, right][channel]);
    let missing = NodeKey::new(77);
    let routing = Routing::new()
        .connect(speaker_key(), 1, 0)
        .connect(speaker_key(), 0, 1)
        .connect(speaker_key(), 1, 3);
    let play = |routing| {
        let map = ChannelMap::STEREO;
        let playing = play_resampled(
            FakeCard::new(),
            map,
            Arc::clone(&signal),
            config_at(44_100, 4),
            SampleFormat::I16,
            routing,
        );
        playing.call_output(&mut [0_i16; 4 * 2_000]);
        let mut buffer = [9_i16; 4];
        playing.call_output(&mut buffer);
        (buffer, playing.output.status().unrouted)
    };
    assert_eq!(play(routing.clone()), ([16_384, 8_192, 0, 16_384], 0));
    let (buffer, unrouted) = play(routing.connect(missing, 0, 2));
    assert_eq!(buffer, [16_384, 8_192, 0, 16_384]);
    // 2,000 device frames are converted in two parts of 1,114 and 1,062 of the graph, which are three
    // blocks each, and the last frame is one more.
    assert_eq!(unrouted, 7);
    assert_eq!(play(Routing::new()), ([0; 4], 0));
}

/// The filter still has the last frames, and nothing after them.
#[test]
fn an_output_that_is_removed_fades_to_silence() {
    let mut playing = play_mono(44_100, Arc::new(|_, _| 0.5));
    listen(&playing, 1_000);
    playing.graph.remove(speaker_key()).unwrap();
    playing.graph.commit().unwrap();
    let heard = listen(&playing, 1_000);
    assert!((heard[0] - 0.5).abs() < 1e-4);
    assert_eq!(heard[300..], [0.0; 700]);
}

#[test]
fn values_that_do_not_fit_are_counted() {
    let routing = Routing::new().connect(speaker_key(), 0, 0);
    let playing = play_resampled(
        FakeCard::new(),
        ChannelMap::MONO,
        Arc::new(|_, _| 2.0),
        config_at(44_100, 1),
        SampleFormat::I16,
        routing,
    );
    playing.call_output(&mut [0_i16; 1_000]);
    let before = playing.output.status().clipped;
    // It is converted in three parts.
    let mut buffer = [0_i16; 3_000];
    playing.call_output(&mut buffer);
    assert_eq!(buffer, [i16::MAX; 3_000]);
    assert_eq!(playing.output.status().clipped, before + 3_000);
}

#[test]
fn a_device_with_the_graphs_rate_gets_the_graphs_frames() {
    let routing = Routing::one_to_one(speaker_key(), ChannelCount::STEREO);
    let plain = play(
        ChannelMap::STEREO,
        ramp_signal(),
        2,
        SampleFormat::F32,
        routing.clone(),
    );
    let map = ChannelMap::STEREO;
    let same = play_resampled(
        FakeCard::new(),
        map,
        ramp_signal(),
        stream_config(2),
        SampleFormat::F32,
        routing,
    );
    let (mut expected, mut heard) = ([0.0_f32; 2 * 700], [0.0_f32; 2 * 700]);
    plain.call_output(&mut expected);
    same.call_output(&mut heard);
    assert_eq!(heard, expected);
}

/// A callback of one length can take one frame more than the last one, so the longer is stated.
#[test]
fn the_longest_callback_is_the_longest_there_can_be() {
    let stream = StreamConfig {
        buffer_size: Some(Samples::new(100)),
        ..config_at(44_100, 1)
    };
    let routing = Routing::new().connect(speaker_key(), 0, 0);
    let map = ChannelMap::MONO;
    let playing = play_resampled(
        FakeCard::new(),
        map,
        ramp_signal(),
        stream,
        SampleFormat::F32,
        routing,
    );
    assert_eq!(playing.output.status().max_callback, Samples::new(109));
    playing.call_output(&mut [0.0_f32; 100]);
    let status = playing.output.status();
    assert_eq!(status.next_frame, Frame::new(108));
    assert_eq!(status.min_callback, Samples::new(108));
    assert_eq!(status.max_callback, Samples::new(109));
}

/// The times are those at which the graph's frames are heard, with the delay of the filter.
#[test]
fn the_times_include_the_delay() {
    let playing = play_mono(44_100, ramp_signal());
    let is_close = |time: Duration, seconds: f64| (time.as_secs_f64() - seconds).abs() < 1e-7;
    let ms = Duration::from_millis;
    playing
        .card
        .call_output(&mut [0.0_f32; 441], ms(100), ms(110));
    let before = Instant::now();
    let status = playing.output.status();
    let after = Instant::now();
    assert!(is_close(
        status.latency.unwrap(),
        0.010 + filter_delay(44_100) / GRAPH_RATE
    ));
    // The clock of the stream is at zero.
    let start = status.heard_at(Frame::new(0)).unwrap();
    let ahead = Duration::from_secs_f64(0.110 + filter_delay(44_100) / GRAPH_RATE);
    let margin = Duration::from_micros(1);
    assert!(before + ahead - margin <= start && start <= after + ahead + margin);
    // One frame of the device is 1.088 of the graph: the next one is heard 0.088 earlier.
    playing
        .card
        .call_output(&mut [0.0_f32; 1], ms(110), ms(120));
    playing
        .card
        .call_output(&mut [0.0_f32; 1], ms(110), ms(120));
    let latency = playing.output.status().latency.unwrap();
    let ahead = GRAPH_RATE / 44_100.0 - 1.0;
    assert!(is_close(
        latency,
        0.010 + (filter_delay(44_100) - ahead) / GRAPH_RATE
    ));
}

#[test]
fn a_callback_does_not_allocate_or_free() {
    let routing = Routing::one_to_one(speaker_key(), ChannelCount::STEREO);
    let map = ChannelMap::STEREO;
    let playing = play_resampled(
        FakeCard::new(),
        map,
        ramp_signal(),
        config_at(44_100, 2),
        SampleFormat::I16,
        routing,
    );
    let mut buffer = vec![0_i16; 2 * 5_000];
    assert_no_alloc::assert_no_alloc(|| {
        for frames in [1, 5_000, 0, 441, 1_024, 1_025] {
            playing.call_output(&mut buffer[..2 * frames]);
        }
    });
}

#[test]
fn a_stream_opened_with_the_renderer_goes_on() {
    let playing = play_mono(44_100, ramp_signal());
    listen(&playing, 441);
    let renderer = playing.output.stop().unwrap();
    assert_eq!(renderer.frames_rendered(), 480);
    let routing = Routing::new().connect(speaker_key(), 0, 0);
    let card = FakeCard::new();
    let output = Output::open(&card.to_device(), stream_config(1), routing, renderer).unwrap();
    // Past the fade, which is 240 frames.
    let mut buffer = [0.0_f32; 241];
    card.call_output(&mut buffer, Duration::ZERO, Duration::ZERO);
    assert_eq!(buffer[240], 720.0 / 1_048_576.0);
    drop(output);
}

#[test]
fn a_rate_that_cannot_be_converted_is_refused() {
    let try_open = |graph_rate, rate, routing| {
        let builder = Graph::<f32>::builder().sample_rate(SampleRate::new(graph_rate).unwrap());
        let parts = builder.build().unwrap();
        let card = FakeCard::new();
        let stream = config_at(rate, 1);
        let opened = Output::open_resampled(&card.to_device(), stream, routing, parts.renderer);
        assert_eq!(card.opened_config().is_some(), opened.is_ok());
        opened.map(drop).map_err(|error| error.to_string())
    };
    let message = |rate, graph| {
        Err(format!(
            "the device rate {rate} differs from the graph or inlet rate {graph}"
        ))
    };
    let none = Routing::new;
    assert_eq!(
        try_open(44_100.5, 48_000, none()),
        message(48_000, "44100.5")
    );
    assert_eq!(try_open(GRAPH_RATE, 749, none()), message(749, "48000"));
    assert_eq!(try_open(GRAPH_RATE, 750, none()), Ok(()));
}

/// Both are wrong here, and the rate comes first.
#[test]
fn open_refuses_the_rate_before_the_routing() {
    let (renderer, _graph) = build_graph(ChannelMap::MONO, ramp_signal(), RenderMode::Realtime);
    let card = FakeCard::new();
    let routing = Routing::new().connect(speaker_key(), 0, 5);
    let error = Output::open(&card.to_device(), config_at(44_100, 1), routing, renderer);
    let error = error.unwrap_err();
    assert!(matches!(
        error.kind(),
        OpenErrorKind::SampleRateMismatch { .. }
    ));
}

/// Two outputs of the graph whose channels have the same number.
#[test]
fn each_output_is_routed() {
    let (source, other) = (NodeKey::new(3), NodeKey::new(4));
    let routing = Routing::new()
        .connect(other, 0, 0)
        .connect(speaker_key(), 0, 1);
    let mut playing = play_resampled(
        FakeCard::new(),
        ChannelMap::MONO,
        Arc::new(|_, _| 0.25),
        config_at(44_100, 2),
        SampleFormat::I16,
        routing,
    );
    // It takes the first graph, which makes room for another.
    playing.call_output(&mut [0_i16; 2]);
    add_mono_source(&mut playing.graph, source, other, Arc::new(|_, _| 0.5));
    playing.call_output(&mut [0_i16; 2 * 1_000]);
    let mut buffer = [0_i16; 2];
    playing.call_output(&mut buffer);
    assert_eq!(buffer, [16_384, 8_192]);
}

/// The time that a callback has is that of the device's frames.
#[test]
fn the_load_is_of_the_devices_time() {
    let slow: Signal = Arc::new(|frame, _| {
        if frame == 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
        0.0
    });
    let playing = play_mono(192_000, slow);
    // Four frames of the device are one of the graph.
    playing.call_output(&mut [0.0_f32; 4]);
    let status = playing.output.status();
    let load = f64::from(status.peak_load);
    assert!(load >= 0.02 * GRAPH_RATE && load <= status.busy.as_secs_f64() * GRAPH_RATE * 1.001);
    assert_eq!(status.over_budget, 1);
}

/// A backend should not ask for a part of a frame, but it does no harm.
#[test]
fn a_part_of_a_frame_is_silent() {
    let routing = Routing::one_to_one(speaker_key(), ChannelCount::STEREO);
    let map = ChannelMap::STEREO;
    let playing = play_resampled(
        FakeCard::new(),
        map,
        ramp_signal(),
        config_at(44_100, 2),
        SampleFormat::F32,
        routing,
    );
    let mut buffer = [9.0_f32; 1];
    playing.call_output(&mut buffer);
    assert_eq!(buffer, [0.0]);
    assert!(playing.output.next_event().is_none());
}
