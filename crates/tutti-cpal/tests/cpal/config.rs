//! Which configuration a device is opened with.

use crate::fake::FakeCard;
use crate::setup::{build_graph, ramp_signal, speaker_key, stream_config};
use tutti_cpal::cpal::{
    BufferSize, Error, ErrorKind, SampleFormat as CpalFormat, SupportedBufferSize,
    SupportedStreamConfig, SupportedStreamConfigRange,
};
use tutti_cpal::tutti_audio_device::tutti_buffers::{ChannelCount, SampleFormat};
use tutti_cpal::tutti_audio_device::tutti_graph::{ChannelMap, RenderMode, SampleRate, Samples};
use tutti_cpal::tutti_audio_device::tutti_nodes_inlet::Inlet;
use tutti_cpal::tutti_audio_device::{
    DeviceErrorKind, DeviceId, Event, Input, InputDevice, OpenErrorKind, Output, OutputDevice,
    Routing, StreamConfig,
};

const BUFFER_SIZES: SupportedBufferSize = SupportedBufferSize::Range { min: 64, max: 1024 };

fn default_config(channels: u16, rate: u32, format: CpalFormat) -> SupportedStreamConfig {
    SupportedStreamConfig::new(channels, rate, BUFFER_SIZES, format)
}

fn range(channels: u16, min: u32, max: u32, format: CpalFormat) -> SupportedStreamConfigRange {
    SupportedStreamConfigRange::new(channels, min, max, BUFFER_SIZES, format)
}

/// What a device states for `sample_rate`: the channels, the rate and the format.
fn find_chosen_config(
    card: &FakeCard,
    sample_rate: Option<SampleRate>,
) -> (usize, f64, SampleFormat) {
    let output = card.to_device().output_config(sample_rate).unwrap();
    // The two directions choose alike.
    assert_eq!(card.to_device().input_config(sample_rate), Ok(output));
    assert_eq!(output.buffer_size, None);
    let StreamConfig {
        channels,
        sample_rate,
        format,
        ..
    } = output;
    (channels.channels().count(), sample_rate.get(), format)
}

#[test]
fn a_device_prefers_its_default() {
    let card = FakeCard::new();
    let supported = vec![range(6, 44_100, 96_000, CpalFormat::F32)];
    card.set_configs(default_config(2, 44_100, CpalFormat::I16), supported);
    assert_eq!(
        find_chosen_config(&card, None),
        (2, 44_100.0, SampleFormat::I16)
    );
}

#[test]
fn a_device_plays_at_the_requested_rate_with_the_channels_and_format_of_its_default() {
    let card = FakeCard::new();
    let supported = vec![
        range(2, 44_100, 48_000, CpalFormat::I16),
        range(2, 44_100, 48_000, CpalFormat::F32),
        range(6, 44_100, 48_000, CpalFormat::I16),
    ];
    card.set_configs(default_config(2, 44_100, CpalFormat::I16), supported);
    assert_eq!(
        find_chosen_config(&card, Some(SampleRate::HZ_48000)),
        (2, 48_000.0, SampleFormat::I16)
    );
}

#[test]
fn a_device_without_the_requested_rate_prefers_its_default() {
    let card = FakeCard::new();
    let supported = vec![range(2, 44_100, 44_100, CpalFormat::F32)];
    card.set_configs(default_config(2, 44_100, CpalFormat::F32), supported);
    // The second is not a whole number, and must not count as the 44100 it is cut to.
    for requested_rate in [48_000.0, 44_100.5] {
        let requested_rate = SampleRate::new(requested_rate).unwrap();
        assert_eq!(
            find_chosen_config(&card, Some(requested_rate)),
            (2, 44_100.0, SampleFormat::F32)
        );
    }
}

#[test]
fn a_format_without_a_conversion_is_not_chosen() {
    for format in [
        CpalFormat::U24,
        CpalFormat::I64,
        CpalFormat::U64,
        CpalFormat::DsdU8,
    ] {
        let card = FakeCard::new();
        let other = range(2, 48_000, 48_000, format);
        card.set_configs(default_config(2, 48_000, format), vec![other]);
        let error = card.to_device().output_config(None).unwrap_err();
        assert_eq!(error.kind(), DeviceErrorKind::UnsupportedConfig);
        assert!(error.to_string().contains(&format.to_string()), "{error}");

        let supported = vec![other, range(2, 48_000, 48_000, CpalFormat::I32)];
        card.set_configs(default_config(2, 48_000, format), supported);
        assert_eq!(
            find_chosen_config(&card, None),
            (2, 48_000.0, SampleFormat::I32)
        );
    }
}

#[test]
fn without_a_conversion_for_its_default_a_device_plays_at_a_usual_rate() {
    let rate_of = |min, max| {
        let card = FakeCard::new();
        let supported = vec![range(2, min, max, CpalFormat::F32)];
        card.set_configs(default_config(2, 48_000, CpalFormat::DsdU8), supported);
        find_chosen_config(&card, None).1
    };
    assert_eq!(rate_of(8_000, 192_000), 48_000.0);
    assert_eq!(rate_of(8_000, 44_100), 44_100.0);
    // None of the usual ones, so the highest.
    assert_eq!(rate_of(8_000, 32_000), 32_000.0);
}

#[test]
fn the_requested_rate_matters_more_than_the_format_of_the_default() {
    let card = FakeCard::new();
    let default = default_config(2, 44_100, CpalFormat::F32);
    let mut supported = vec![
        range(2, 44_100, 44_100, CpalFormat::F32),
        range(2, 48_000, 48_000, CpalFormat::U8),
    ];
    card.set_configs(default, supported.clone());
    let requested_rate = Some(SampleRate::HZ_48000);
    assert_eq!(
        find_chosen_config(&card, requested_rate),
        (2, 48_000.0, SampleFormat::U8)
    );
    // Among the formats at that rate, the one that loses the least and can be converted.
    supported.extend(
        [CpalFormat::I32, CpalFormat::I16, CpalFormat::DsdU8]
            .map(|format| range(2, 48_000, 48_000, format)),
    );
    card.set_configs(default, supported);
    assert_eq!(
        find_chosen_config(&card, requested_rate),
        (2, 48_000.0, SampleFormat::I32)
    );
}

#[test]
fn a_device_that_is_gone_has_no_configuration() {
    let error = FakeCard::new().to_device().output_config(None).unwrap_err();
    assert_eq!(error.kind(), DeviceErrorKind::NotAvailable);
}

/// Opens an output that wants `frames` at once.
fn open(card: &FakeCard, frames: usize) -> Output<f32> {
    let (renderer, _graph) = build_graph(ChannelMap::MONO, ramp_signal(), RenderMode::Realtime);
    let config = StreamConfig {
        buffer_size: Some(Samples::new(frames)),
        ..stream_config(2)
    };
    let routing = Routing::one_to_one(speaker_key(), ChannelCount::MONO);
    Output::open(&card.to_device(), config, routing, renderer).unwrap()
}

#[test]
fn a_device_gets_the_closest_buffer_size_it_has() {
    let card = FakeCard::new();
    let supported = vec![range(2, 48_000, 48_000, CpalFormat::F32)];
    card.set_configs(default_config(2, 48_000, CpalFormat::F32), supported);
    for (requested_frames, size) in [(1, 64), (512, 512), (4_096, 1_024)] {
        let output = open(&card, requested_frames);
        let (opened, _) = card.opened_config().unwrap();
        assert_eq!(opened.buffer_size, BufferSize::Fixed(size));
        drop(output);
    }
}

#[test]
fn a_device_that_refuses_a_buffer_size_opens_with_its_own() {
    let card = FakeCard::new();
    card.refuse_fixed_buffer();
    let output = open(&card, 128);
    let asked: Vec<_> = card
        .asked_configs()
        .iter()
        .map(|config| config.buffer_size)
        .collect();
    assert_eq!(asked, [BufferSize::Fixed(128), BufferSize::Default]);
    // The callback of the second try is the one that plays.
    let mut buffer = [9.0_f32; 4];
    card.call_output(&mut buffer, Default::default(), Default::default());
    assert_eq!(buffer, [0.0, 0.0, 1.0 / 1_048_576.0, 0.0]);
    assert!(!output.is_closed());
}

/// The app asks for a rate, and must not lose a channel for it.
#[test]
fn a_rate_with_fewer_channels_is_not_chosen() {
    let card = FakeCard::new();
    let mono = range(1, 44_100, 44_100, CpalFormat::F32);
    let stereo = range(2, 48_000, 48_000, CpalFormat::F32);
    let six = range(6, 44_100, 44_100, CpalFormat::F32);
    let requested_rate = SampleRate::new(44_100.0);
    card.set_configs(
        default_config(2, 48_000, CpalFormat::F32),
        vec![mono, stereo],
    );
    assert_eq!(
        find_chosen_config(&card, requested_rate),
        (2, 48_000.0, SampleFormat::F32)
    );
    card.set_configs(
        default_config(2, 48_000, CpalFormat::F32),
        vec![mono, stereo, six],
    );
    assert_eq!(
        find_chosen_config(&card, requested_rate),
        (6, 44_100.0, SampleFormat::F32)
    );
}

#[test]
fn a_configuration_of_cpal_can_be_opened() {
    let device = FakeCard::new().to_device();
    let config = device
        .stream_config(&default_config(8, 96_000, CpalFormat::I32))
        .unwrap();
    // The fake is of no audio system, so nothing says which speakers it has.
    let eight = ChannelMap::Discrete(ChannelCount::from_count(8));
    assert_eq!(config.channels, eight);
    assert_eq!(config.sample_rate.get(), 96_000.0);
    assert_eq!(config.format, SampleFormat::I32);
    let unknown = device.stream_config(&default_config(2, 48_000, CpalFormat::DsdU8));
    assert_eq!(
        unknown.unwrap_err().kind(),
        DeviceErrorKind::UnsupportedConfig
    );
}

#[test]
fn an_input_gets_the_closest_buffer_size_or_its_own() {
    let card = FakeCard::new();
    let supported = vec![range(2, 48_000, 48_000, CpalFormat::F32)];
    card.set_configs(default_config(2, 48_000, CpalFormat::F32), supported);
    card.refuse_fixed_buffer();
    let (_inlet, writer) =
        Inlet::<f32>::new(ChannelMap::MONO, Samples::new(64), SampleRate::HZ_48000);
    let config = StreamConfig {
        buffer_size: Some(Samples::new(8)),
        ..stream_config(2)
    };
    let input = Input::<f32>::open(&card.to_device(), config, &[0], writer).unwrap();
    let asked: Vec<_> = card
        .asked_configs()
        .iter()
        .map(|config| config.buffer_size)
        .collect();
    assert_eq!(asked, [BufferSize::Fixed(64), BufferSize::Default]);
    assert!(!input.is_closed());
}

#[test]
fn a_device_that_refuses_twice_gives_its_reason() {
    let card = FakeCard::new();
    card.refuse_to_open(ErrorKind::PermissionDenied);
    let (renderer, _graph) = build_graph(ChannelMap::MONO, ramp_signal(), RenderMode::Realtime);
    let config = StreamConfig {
        buffer_size: Some(Samples::new(64)),
        ..stream_config(2)
    };
    let routing = Routing::one_to_one(speaker_key(), ChannelCount::MONO);
    let refused = Output::open(&card.to_device(), config, routing, renderer).unwrap_err();
    let OpenErrorKind::Device(error) = refused.kind() else {
        panic!("{refused:?}");
    };
    assert_eq!(error.kind(), DeviceErrorKind::PermissionDenied);
    assert_eq!(card.asked_configs().len(), 2);
}

#[test]
fn an_error_says_what_cpal_says() {
    let card = FakeCard::new();
    let output = open(&card, 64);
    let reported = |error| {
        card.call_error(error);
        match output.next_event() {
            Some(Event::Lost(error) | Event::Notice(error)) => error,
            other => panic!("{other:?}"),
        }
    };
    let error = reported(Error::with_message(ErrorKind::BackendError, "code 7"));
    assert_eq!(error.kind(), DeviceErrorKind::Other);
    assert_eq!(error.message(), Some("code 7"));
    let error = reported(Error::new(ErrorKind::ResourceExhausted));
    assert!(error.to_string().contains("memory"), "{error}");
}

#[test]
fn a_device_that_is_gone_can_still_be_printed() {
    let card = FakeCard::new();
    assert_eq!(card.to_device().to_string(), "Fake");
    card.forget_name();
    assert_eq!(card.to_device().to_string(), "unknown device");
}

#[test]
fn a_device_keeps_the_id_it_was_found_with() {
    let card = FakeCard::new();
    assert_eq!(card.to_device().id(), None);
    card.set_id("speakers");
    let device = card.to_device();
    card.set_id("headphones");
    // As the default device of Windows does, once the user has chosen another default.
    assert_eq!(device.id(), Some(&DeviceId::new("custom:speakers")));
    assert_ne!(device, card.to_device());
}

#[test]
fn the_capabilities_are_those_of_the_direction() {
    let card = FakeCard::new();
    let supported = vec![range(1, 44_100, 48_000, CpalFormat::I16)];
    card.set_configs(default_config(1, 48_000, CpalFormat::I16), supported);
    card.only_record();
    let input = card.to_device().input_capabilities().unwrap();
    assert_eq!(input.channels, [ChannelCount::MONO]);
    assert_eq!(input.sample_rates.len(), 2);
    let error = card.to_device().output_capabilities().unwrap_err();
    assert_eq!(error.kind(), DeviceErrorKind::UnsupportedConfig);
}
