//! A device at another rate than the inlet's records the same sound.

use crate::fake::FakeCard;
use crate::input::{InletGraph, build_inlet};
use crate::resampled::sine_and_rest;
use crate::setup::stream_config;
use std::f64::consts::TAU;
use std::time::Duration;
use tutti_cpal::tutti_audio_device::tutti_buffers::SampleFormat;
use tutti_cpal::tutti_audio_device::tutti_graph::{ChannelMap, Frame, SampleRate};
use tutti_cpal::tutti_audio_device::tutti_nodes_inlet::InletWriter;
use tutti_cpal::tutti_audio_device::web_time::Instant;
use tutti_cpal::tutti_audio_device::{Input, OpenErrorKind, StreamConfig};

/// Rates below, above and far from the inlet's 48 kHz.
const RATES: [u32; 8] = [
    8_000, 16_000, 44_100, 47_999, 48_001, 96_000, 192_000, 768_000,
];
const PERIODS: [usize; 6] = [1, 480, 7, 1_000, 512, 64];

fn config_at(rate: u32, channels: u16, format: SampleFormat) -> StreamConfig {
    StreamConfig {
        sample_rate: SampleRate::new(f64::from(rate)).unwrap(),
        format,
        ..stream_config(channels)
    }
}

fn open(
    card: &FakeCard,
    config: StreamConfig,
    channels: &[u16],
    writer: InletWriter<f32>,
) -> Input<f32> {
    let input = Input::open_resampled(&card.to_device(), config, channels, writer).unwrap();
    input.play().unwrap();
    input
}

fn open_mono(rate: u32) -> (InletGraph, FakeCard, Input<f32>) {
    let (inlet_graph, writer) = build_inlet(ChannelMap::MONO, 16_384);
    let card = FakeCard::new();
    let input = open(&card, config_at(rate, 1, SampleFormat::F32), &[0], writer);
    (inlet_graph, card, input)
}

/// The time of `frames` frames at `rate`.
fn duration_of(frames: usize, rate: u32) -> Duration {
    Duration::from_secs_f64(frames as f64 / f64::from(rate))
}

/// Each frame of the inlet is the sound of the moment that the status has for it.
#[test]
fn each_frame_is_the_sound_of_its_time() {
    for rate in RATES {
        let (mut inlet_graph, card, input) = open_mono(rate);
        // The sound rises by one in a second.
        let sound = |frame: usize| (frame as f64 / f64::from(rate)) as f32;
        let mut frames = 0;
        for period in PERIODS.into_iter().cycle().take(60) {
            let buffer: Vec<f32> = (frames..frames + period).map(sound).collect();
            let recorded = Duration::from_secs(1) + duration_of(frames, rate);
            let called = recorded + Duration::from_millis(30);
            let first = input.status().frames as usize;
            card.call_input(&buffer, called, recorded);
            card.set_now(called);
            frames += period;
            let before = Instant::now();
            let status = input.status();
            let after = Instant::now();
            let count = status.frames as usize - first;
            let latency = status.latency.unwrap();
            assert!(latency >= Duration::from_millis(30));
            // The time of the first frame is as long ago as the latency.
            let captured = status.captured_at(Frame::new(first as u64)).unwrap();
            assert!(before - latency <= captured && captured <= after - latency);
            // One frame of the device can be too few for one of the inlet.
            if count == 0 {
                continue;
            }
            let heard = inlet_graph.render(count).remove(0);
            // When the first of them was recorded, after the filter has begun.
            let start = (called - latency).as_secs_f64() - 1.0;
            if start < 300.0 / f64::from(rate.min(48_000)) {
                continue;
            }
            for (index, value) in heard.into_iter().enumerate() {
                let expected = start + index as f64 / 48_000.0;
                let error = f64::from(value) - expected;
                // The filter's gain is off by up to two millionths, 114 dB below the sound.
                let limit = 3e-6 + 2e-6 * expected;
                assert!(
                    error.abs() < limit,
                    "{value} is not {expected} at {rate} Hz"
                );
            }
        }
        assert_eq!(input.status().dropped_frames, 0);
    }
}

#[test]
fn a_second_of_the_device_is_a_second_of_the_inlet() {
    for rate in RATES {
        let (mut inlet_graph, card, input) = open_mono(rate);
        let mut left = rate as usize;
        for period in PERIODS.into_iter().cycle() {
            let period = period.min(left);
            card.call_input(&vec![0.0_f32; period], Duration::ZERO, Duration::ZERO);
            let status = input.status();
            if let Some(last) = status.frames.checked_sub(1) {
                assert_eq!(status.inlet_frame(Frame::new(last)), Some(last));
            }
            inlet_graph.render(8_192);
            left -= period;
            if left == 0 {
                break;
            }
        }
        // And those that lie between the last frame of the device and its next one.
        let more = input.status().frames.checked_sub(48_000).unwrap();
        assert!(more * u64::from(rate) < 48_000, "{more} at {rate} Hz");
    }
}

#[test]
fn a_tone_stays_clean() {
    for rate in RATES {
        let (mut inlet_graph, card, _input) = open_mono(rate);
        let tone = |frame: usize| (TAU * 1_000.0 * frame as f64 / f64::from(rate)).sin() as f32;
        let buffer: Vec<f32> = (0..rate as usize / 4).map(tone).collect();
        card.call_input(&buffer, Duration::ZERO, Duration::ZERO);
        let heard = inlet_graph.render(12_000).remove(0);
        // Whole periods of the tone.
        let (level, rest) = sine_and_rest(&heard[2_400..], 1_000.0, 48_000);
        assert!((level - 1.0).abs() < 1e-3, "{level} at {rate} Hz");
        assert!(rest < 1e-4, "{rest} at {rate} Hz");
    }
}

#[test]
fn each_channel_is_the_one_that_was_picked() {
    let (mut inlet_graph, writer) = build_inlet(ChannelMap::STEREO, 4_096);
    let card = FakeCard::new();
    let _input = open(
        &card,
        config_at(44_100, 3, SampleFormat::I16),
        &[2, 0],
        writer,
    );
    let buffer = [8_192_i16, 0, -16_384].repeat(1_500);
    card.call_input(&buffer, Duration::ZERO, Duration::ZERO);
    let heard = inlet_graph.render(1_600);
    for (channel, expected) in [(0, -0.5), (1, 0.25)] {
        let value = heard[channel][1_200];
        assert!((value - expected).abs() < 1e-4, "{value} is not {expected}");
    }
}

#[test]
fn a_callback_does_not_allocate_and_counts_what_does_not_fit() {
    for rate in RATES {
        let (_inlet_graph, writer) = build_inlet(ChannelMap::STEREO, 100);
        let card = FakeCard::new();
        let input = open(
            &card,
            config_at(rate, 2, SampleFormat::I16),
            &[0, 1],
            writer,
        );
        let buffer = vec![0_i16; 6_000];
        assert_no_alloc::assert_no_alloc(|| {
            card.call_input(&buffer, Duration::ZERO, Duration::ZERO);
        });
        let status = input.status();
        assert_eq!(status.dropped_frames, status.frames - 100);
    }
}

#[test]
fn a_device_with_the_rate_of_the_inlet_is_not_converted() {
    let (mut inlet_graph, card, _input) = open_mono(48_000);
    let buffer = [0.25_f32, -0.5, 0.125];
    card.call_input(&buffer, Duration::ZERO, Duration::ZERO);
    assert_eq!(inlet_graph.render(3), [buffer.to_vec()]);
}

#[test]
fn a_rate_that_cannot_be_converted_gives_the_writer_back() {
    let (_inlet_graph, mut writer) = build_inlet(ChannelMap::MONO, 64);
    let card = FakeCard::new();
    for rate in [44_100.5, 700.0, 3_100_000.0] {
        let config = StreamConfig {
            sample_rate: SampleRate::new(rate).unwrap(),
            ..stream_config(1)
        };
        let error = Input::open_resampled(&card.to_device(), config, &[0], writer).unwrap_err();
        assert!(
            matches!(error.kind(), OpenErrorKind::SampleRateMismatch { .. }),
            "{rate}"
        );
        writer = error.into_inner();
    }
    open(&card, config_at(44_100, 1, SampleFormat::F32), &[0], writer);
}

#[test]
fn an_empty_callback_counts_nothing() {
    for rate in RATES {
        let (_inlet_graph, card, input) = open_mono(rate);
        for frames in [0, 0, 0, 100, 0, 1, 0, 300] {
            card.call_input(&vec![0.0_f32; frames], Duration::ZERO, Duration::ZERO);
        }
        let status = input.status();
        let writer = input.stop().unwrap();
        assert_eq!(status.frames, writer.accepted(), "at {rate} Hz");
    }
}

/// The filter's delay reaches back to before the clock began, but the latency is known.
#[test]
fn a_clock_that_just_started_has_a_latency() {
    let (_inlet_graph, card, input) = open_mono(16_000);
    let ms = Duration::from_millis;
    card.call_input(&[0.0_f32; 96], ms(7), ms(1));
    let status = input.status();
    assert!(status.latency.unwrap() > ms(13));
    assert_eq!(status.captured_at(Frame::new(0)), None);
}

#[test]
fn an_inlet_without_channels_records_nothing() {
    for rate in [16_000, 48_000] {
        let (_inlet_graph, writer) = build_inlet(ChannelMap::EMPTY, 64);
        let card = FakeCard::new();
        let input = open(&card, config_at(rate, 1, SampleFormat::F32), &[], writer);
        card.call_input(&[0.5_f32; 10], Duration::ZERO, Duration::ZERO);
        assert!(input.next_event().is_none());
        assert_eq!(input.status().callbacks, 1);
    }
}
