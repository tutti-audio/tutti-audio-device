//! A stream that does not open says why and gives the renderer back.

use crate::fake::FakeCard;
use crate::setup::{build_graph, ramp_signal, speaker_key, stream_config};
use std::time::Duration;
use tutti_cpal::cpal::{self, ErrorKind};
use tutti_cpal::tutti_audio_device::tutti_buffers::ChannelCount;
use tutti_cpal::tutti_audio_device::tutti_graph::{ChannelMap, RenderMode, Renderer, SampleRate};
use tutti_cpal::tutti_audio_device::{
    DeviceErrorKind, OpenError, OpenErrorKind, Output, Routing, StreamConfig,
};

fn open(
    card: &FakeCard,
    config: StreamConfig,
    routing: Routing,
    renderer: Renderer<f32>,
) -> Result<Output<f32>, OpenError<Renderer<f32>>> {
    Output::open(&card.to_device(), config, routing, renderer)
}

/// Opens with one thing wrong: the reason, and the renderer that came back.
fn refused(
    card: &FakeCard,
    mode: RenderMode,
    config_of: StreamConfig,
    routing: Routing,
) -> (OpenErrorKind, Renderer<f32>) {
    let (renderer, _graph) = build_graph(ChannelMap::MONO, ramp_signal(), mode);
    let error = open(card, config_of, routing, renderer).unwrap_err();
    assert_eq!(card.opened_config(), None);
    let kind = match error.kind() {
        OpenErrorKind::OfflineGraph => OpenErrorKind::OfflineGraph,
        OpenErrorKind::ChannelUsedTwice(channel) => OpenErrorKind::ChannelUsedTwice(*channel),
        OpenErrorKind::ChannelNotFound { channel, channels } => OpenErrorKind::ChannelNotFound {
            channel: *channel,
            channels: *channels,
        },
        OpenErrorKind::SampleRateMismatch { device, graph } => OpenErrorKind::SampleRateMismatch {
            device: *device,
            graph: *graph,
        },
        OpenErrorKind::Device(error) => OpenErrorKind::Device(error.clone()),
        other => panic!("{other}"),
    };
    (kind, error.into_inner())
}

/// The renderer of a refused open opens a stream that plays.
fn plays(renderer: Renderer<f32>) {
    let card = FakeCard::new();
    let routing = Routing::new().connect(speaker_key(), 0, 0);
    let output = open(&card, stream_config(1), routing, renderer).unwrap();
    let mut buffer = [9.0_f32; 2];
    card.call_output(&mut buffer, Duration::ZERO, Duration::ZERO);
    drop(output);
    assert_eq!(buffer, [0.0, 1.0 / 1_048_576.0]);
}

#[test]
fn an_offline_renderer_is_refused() {
    let card = FakeCard::new();
    let (kind, renderer) = refused(&card, RenderMode::Offline, stream_config(1), Routing::new());
    assert!(matches!(kind, OpenErrorKind::OfflineGraph));
    assert_eq!(renderer.config().mode(), RenderMode::Offline);
}

#[test]
fn a_rate_other_than_the_graphs_is_refused() {
    let card = FakeCard::new();
    let other = StreamConfig {
        sample_rate: SampleRate::HZ_44100,
        ..stream_config(1)
    };
    let (kind, renderer) = refused(&card, RenderMode::Realtime, other, Routing::new());
    assert!(matches!(
        kind,
        OpenErrorKind::SampleRateMismatch { device, graph }
            if (device, graph) == (SampleRate::HZ_44100, SampleRate::HZ_48000)
    ));
    plays(renderer);
}

#[test]
fn a_device_channel_that_does_not_exist_is_refused() {
    let card = FakeCard::new();
    let routing = Routing::new().connect(speaker_key(), 0, 2);
    let (kind, renderer) = refused(&card, RenderMode::Realtime, stream_config(2), routing);
    assert!(matches!(
        kind,
        OpenErrorKind::ChannelNotFound {
            channel: 2,
            channels: ChannelCount::STEREO
        }
    ));
    plays(renderer);
}

#[test]
fn two_connections_to_one_device_channel_are_refused() {
    let card = FakeCard::new();
    let routing = Routing::new()
        .connect(speaker_key(), 0, 1)
        .connect(speaker_key(), 0, 1);
    let (kind, renderer) = refused(&card, RenderMode::Realtime, stream_config(2), routing);
    assert!(matches!(kind, OpenErrorKind::ChannelUsedTwice(1)));
    plays(renderer);
}

#[test]
fn a_stream_cpal_refuses_gives_the_renderer_back() {
    let card = FakeCard::new();
    card.refuse_to_open(ErrorKind::DeviceBusy);
    let (kind, renderer) = refused(
        &card,
        RenderMode::Realtime,
        stream_config(1),
        Routing::new(),
    );
    assert!(matches!(
        kind,
        OpenErrorKind::Device(error) if error.kind() == DeviceErrorKind::Busy
    ));
    plays(renderer);
}

#[test]
fn a_stream_opens_stopped_and_play_and_pause_reach_it() {
    let card = FakeCard::new();
    let (renderer, _graph) = build_graph(ChannelMap::MONO, ramp_signal(), RenderMode::Realtime);
    let output = open(&card, stream_config(1), Routing::new(), renderer).unwrap();
    assert_eq!(
        card.opened_config(),
        Some((
            cpal::StreamConfig {
                channels: 1,
                sample_rate: 48_000,
                buffer_size: cpal::BufferSize::Default,
            },
            cpal::SampleFormat::F32
        ))
    );
    assert!(!card.is_playing());
    output.play().unwrap();
    assert!(card.is_playing());
    output.pause().unwrap();
    assert!(!card.is_playing());
    card.call_output(&mut [0.0_f32; 1], Duration::ZERO, Duration::ZERO);
    drop(output);
    assert_eq!(card.opened_config(), None);
}
