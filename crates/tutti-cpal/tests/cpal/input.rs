//! A device feeding an inlet.

use crate::fake::FakeCard;
use crate::setup::{speaker_key, stream_config};
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Waker};
use std::time::Duration;
use tutti_cpal::cpal::{Error, ErrorKind, I24, SizedSample};
use tutti_cpal::tutti_audio_device::tutti_buffers::SampleFormat;
use tutti_cpal::tutti_audio_device::tutti_graph::{
    ChannelMap, Frame, Graph, NodeKey, Port, Renderer, SampleRate, Samples, Wire,
};
use tutti_cpal::tutti_audio_device::tutti_nodes_inlet::{Inlet, InletWriter};
use tutti_cpal::tutti_audio_device::web_time::Instant;
use tutti_cpal::tutti_audio_device::{DeviceErrorKind, Event, Input, OpenErrorKind, StreamConfig};

/// A graph that plays an inlet, and the inlet's writer.
pub(crate) struct InletGraph {
    renderer: Renderer<f32>,
    // Dropped after `renderer`, which holds the inlet's node.
    _graph: Graph<f32>,
}

pub(crate) fn build_inlet(map: ChannelMap, capacity: usize) -> (InletGraph, InletWriter<f32>) {
    let parts = Graph::<f32>::builder()
        .sample_rate(SampleRate::HZ_48000)
        .workers(0)
        .build()
        .unwrap();
    let mut graph = parts.graph;
    let (node, writer) = Inlet::<f32>::new(map, Samples::new(capacity), SampleRate::HZ_48000);
    let source = NodeKey::new(1);
    let declaration = graph
        .add(source, node)
        .map_err(|error| error.to_string())
        .unwrap();
    let [out] = declaration.audio_outputs().indices().unwrap();
    let sink = graph.add_output(speaker_key(), map).unwrap();
    graph
        .connect(Wire::audio(Port::new(source, out), sink))
        .unwrap();
    graph.commit().unwrap();
    let inlet_graph = InletGraph {
        renderer: parts.renderer,
        _graph: graph,
    };
    (inlet_graph, writer)
}

impl InletGraph {
    /// The graph's next `frames` frames, one `Vec` for each channel.
    pub(crate) fn render(&mut self, frames: usize) -> Vec<Vec<f32>> {
        let mut channels: Vec<Vec<f32>> = Vec::new();
        self.renderer
            .render(Samples::new(frames), |offset, _, planes| {
                for channel in 0.. {
                    let Some(plane) = planes.get_plane(channel) else {
                        break;
                    };
                    if channels.len() <= channel {
                        channels.push(vec![f32::NAN; frames]);
                    }
                    channels[channel][offset.get()..][..plane.len()].copy_from_slice(plane);
                }
            });
        channels
    }
}

fn open(
    card: &FakeCard,
    channels: u16,
    format: SampleFormat,
    taken: &[u16],
    writer: InletWriter<f32>,
) -> Input<f32> {
    let config = StreamConfig {
        format,
        ..stream_config(channels)
    };
    let input = Input::open(&card.to_device(), config, taken, writer).unwrap();
    input.play().unwrap();
    input
}

fn capture<T: SizedSample>(card: &FakeCard, buffer: &[T]) {
    card.call_input(buffer, Duration::ZERO, Duration::ZERO);
}

/// Sample `n` of a capture: a value of its own, exact in an `f32`.
fn sample_value(n: usize) -> f32 {
    n as f32 / 65_536.0
}

#[test]
fn each_inlet_channel_takes_its_device_channel() {
    let (mut inlet_graph, writer) = build_inlet(ChannelMap::STEREO, 4096);
    let card = FakeCard::new();
    let _input = open(&card, 3, SampleFormat::F32, &[2, 0], writer);
    // More frames than are converted at once, in two callbacks.
    let buffer: Vec<f32> = (0..1000 * 3).map(sample_value).collect();
    capture(&card, &buffer[..999 * 3]);
    capture(&card, &buffer[999 * 3..]);
    let planes = inlet_graph.render(1000);
    let taken = |channel: usize| {
        (0..1000)
            .map(|frame| sample_value(frame * 3 + channel))
            .collect::<Vec<_>>()
    };
    assert_eq!(planes, [taken(2), taken(0)]);
}

#[test]
fn every_format_arrives_as_the_graphs_float() {
    fn check_format<T: SizedSample>(format: SampleFormat, device: [T; 3], graph: [f32; 3]) {
        let (mut inlet_graph, writer) = build_inlet(ChannelMap::MONO, 64);
        let card = FakeCard::new();
        let _input = open(&card, 1, format, &[0], writer);
        capture(&card, &device);
        assert_eq!(inlet_graph.render(3), [graph.to_vec()], "{format:?}");
    }
    let exact = [0.0, 0.5, -1.0];
    check_format(SampleFormat::I8, [0_i8, 64, -128], exact);
    check_format(SampleFormat::I16, [0_i16, 16_384, -32_768], exact);
    check_format(
        SampleFormat::I24,
        [0, 4_194_304, -8_388_608].map(|value| I24::new(value).unwrap()),
        exact,
    );
    check_format(SampleFormat::I32, [0_i32, 1 << 30, i32::MIN], exact);
    check_format(SampleFormat::U8, [128_u8, 192, 0], exact);
    check_format(SampleFormat::U16, [32_768_u16, 49_152, 0], exact);
    check_format(SampleFormat::U32, [1_u32 << 31, 3 << 30, 0], exact);
    check_format(SampleFormat::F32, exact, exact);
    check_format(SampleFormat::F64, [0.0_f64, 0.5, -1.0], exact);
}

#[test]
fn frames_the_ring_has_no_room_for_are_the_newest_and_are_counted() {
    let (mut inlet_graph, writer) = build_inlet(ChannelMap::MONO, 500);
    let card = FakeCard::new();
    let input = open(&card, 1, SampleFormat::F32, &[0], writer);
    let buffer: Vec<f32> = (0..600).map(sample_value).collect();
    capture(&card, &buffer);
    assert_eq!(input.status().dropped, 100);
    capture(&card, &buffer[..10]);
    assert_eq!(input.status().dropped, 110);
    assert_eq!(inlet_graph.render(500), [buffer[..500].to_vec()]);
    // There is room again.
    capture(&card, &buffer[..10]);
    assert_eq!(input.status().dropped, 110);
    assert_eq!(inlet_graph.render(10), [buffer[..10].to_vec()]);
}

#[test]
fn an_input_status_counts_and_states_when_a_frame_was_captured() {
    let (_inlet_graph, writer) = build_inlet(ChannelMap::MONO, 4096);
    let card = FakeCard::new();
    let input = open(&card, 2, SampleFormat::F32, &[0], writer);
    let status = input.status();
    assert_eq!((status.callbacks, status.latency), (0, None));
    assert!(status.captured_at(Frame::new(0)).is_none());

    let ms = Duration::from_millis;
    // Frame 0 was captured at 970 ms on the stream's clock, which reads 1,000 ms.
    card.call_input(&[0.0_f32; 960], ms(1000), ms(970));
    card.call_input(&[0.0_f32; 960], ms(1010), ms(980));
    card.set_now(ms(1000));
    let before = Instant::now();
    let status = input.status();
    let after = Instant::now();
    assert_eq!((status.callbacks, status.frames), (2, 960));
    assert_eq!(status.latency, Some(ms(30)));
    // The newest callback's first frame, 480.
    let captured = status.captured_at(Frame::new(480)).unwrap();
    assert!(before - ms(20) <= captured && captured <= after - ms(20));
    assert_eq!(status.captured_at(Frame::new(0)), Some(captured - ms(10)));

    // And back: the frame captured at an instant.
    assert_eq!(status.frame_at(captured), Some(Frame::new(480)));
    assert_eq!(status.frame_at(captured - ms(10)), Some(Frame::new(0)));
    assert_eq!(status.frame_at(captured - ms(11)), None);

    // A capture time after the callback's is no time.
    card.call_input(&[0.0_f32; 2], ms(2000), ms(2001));
    assert_eq!(input.status().latency, None);
    assert!(input.status().captured_at(Frame::new(0)).is_some());
}

#[test]
fn each_refusal_gives_the_writer_back() {
    let (mut inlet_graph, writer) = build_inlet(ChannelMap::MONO, 64);
    let card = FakeCard::new();
    let open_refused = |writer, sample_rate, channels: &[u16]| {
        let config = StreamConfig {
            sample_rate,
            ..stream_config(2)
        };
        let error = Input::open(&card.to_device(), config, channels, writer).unwrap_err();
        let kind = format!("{:?}", error.kind());
        (kind, error.into_inner())
    };
    let rate = SampleRate::HZ_48000;
    let (kind, writer) = open_refused(writer, SampleRate::HZ_44100, &[0]);
    assert!(kind.starts_with("SampleRateMismatch"), "{kind}");
    let (kind, writer) = open_refused(writer, rate, &[0, 1]);
    assert_eq!(kind, "ChannelCountMismatch { given: 2, inlet: 1 }");
    let (kind, writer) = open_refused(writer, rate, &[2]);
    assert!(kind.starts_with("ChannelNotFound { channel: 2,"), "{kind}");
    card.refuse_to_open(ErrorKind::DeviceBusy);
    let error = Input::open(&card.to_device(), stream_config(2), &[0], writer).unwrap_err();
    assert!(matches!(
        error.kind(),
        OpenErrorKind::Device(error) if error.kind() == DeviceErrorKind::Busy
    ));

    let card = FakeCard::new();
    let _input = open(&card, 1, SampleFormat::F32, &[0], error.into_inner());
    capture(&card, &[0.25_f32]);
    assert_eq!(inlet_graph.render(1), [vec![0.25]]);
}

/// Stops `input`, the callbacks `card` was told to keep dropped on another thread once the
/// stream is gone.
fn stop(input: Input<f32>, card: &FakeCard) -> InletWriter<f32> {
    let backend_card = card.clone();
    let backend = std::thread::spawn(move || {
        while backend_card.opened_config().is_some() {
            std::thread::yield_now();
        }
        backend_card.drop_callbacks();
    });
    let writer = input.stop().unwrap();
    backend.join().unwrap();
    writer
}

#[test]
fn the_writer_that_comes_back_feeds_the_same_inlet() {
    let (mut inlet_graph, writer) = build_inlet(ChannelMap::MONO, 64);
    let card = FakeCard::new();
    let input = open(&card, 1, SampleFormat::F32, &[0], writer);
    card.keep_callbacks();
    capture(&card, &[0.25_f32]);
    let writer = stop(input, &card);

    let card = FakeCard::new();
    let _input = open(&card, 1, SampleFormat::F32, &[0], writer);
    capture(&card, &[0.5_f32]);
    assert_eq!(inlet_graph.render(2), [vec![0.25, 0.5]]);
}

#[test]
fn a_capture_callback_does_not_allocate_or_free_even_once_its_inlet_is_gone() {
    let (inlet_graph, writer) = build_inlet(ChannelMap::STEREO, 100);
    let card = FakeCard::new();
    let input = open(&card, 2, SampleFormat::I16, &[0, 1], writer);
    let buffer = vec![0_i16; 2000];
    assert_no_alloc::assert_no_alloc(|| capture(&card, &buffer));
    drop(inlet_graph);
    assert_no_alloc::assert_no_alloc(|| capture(&card, &buffer));
    card.call_error(Error::new(ErrorKind::DeviceNotAvailable));
    assert!(matches!(input.next_event(), Some(Event::Lost(_))));
    card.call_error(Error::new(ErrorKind::Xrun));
    assert_eq!(input.status().dropouts, 1);
}

#[test]
fn a_device_frame_has_the_number_the_inlet_counts_past_a_drop() {
    let (mut inlet_graph, writer) = build_inlet(ChannelMap::MONO, 500);
    let card = FakeCard::new();
    let input = open(&card, 1, SampleFormat::F32, &[0], writer);
    let buffer: Vec<f32> = (0..600).map(sample_value).collect();
    capture(&card, &buffer[..400]);
    assert_eq!(input.status().accepted_frame(Frame::new(399)), Some(399));
    assert_eq!(input.status().accepted_frame(Frame::new(400)), None);
    // 100 of these fit, and 100 are dropped.
    capture(&card, &buffer[400..]);
    for frame in [0, 399, 450, 599] {
        assert_eq!(input.status().accepted_frame(Frame::new(frame)), None);
    }
    assert_eq!(inlet_graph.render(500), [buffer[..500].to_vec()]);
    capture(&card, &buffer[..10]);
    let status = input.status();
    // Device frame 600 is the 501st the writer accepted.
    assert_eq!(status.accepted_frame(Frame::new(600)), Some(500));
    assert_eq!(status.accepted_frame(Frame::new(609)), Some(509));
    assert_eq!(status.accepted_frame(Frame::new(610)), None);
}

#[test]
fn a_device_frame_counts_on_from_an_earlier_stream_of_the_writer() {
    let (mut inlet_graph, writer) = build_inlet(ChannelMap::MONO, 100);
    let card = FakeCard::new();
    let input = open(&card, 1, SampleFormat::F32, &[0], writer);
    card.keep_callbacks();
    // 100 of these fit, and 20 are dropped.
    capture(&card, &[0.25_f32; 120]);
    let writer = stop(input, &card);

    assert_eq!(writer.accepted(), 100);
    inlet_graph.render(100);
    let card = FakeCard::new();
    let input = open(&card, 1, SampleFormat::F32, &[0], writer);
    capture(&card, &[0.5_f32; 10]);
    let status = input.status();
    assert_eq!(status.accepted_frame(Frame::new(0)), Some(100));
    assert_eq!(status.accepted_frame(Frame::new(9)), Some(109));
    assert_eq!(status.accepted_frame(Frame::new(10)), None);
}

#[test]
fn an_input_notifies_of_a_report_and_of_its_close() {
    let (notifiers, _tick) = tutti_rt_notify::Notifiers::new();
    let (notifier, mut listener) = notifiers.notifier();
    let mut notified = || {
        let mut context = Context::from_waker(Waker::noop());
        pin!(listener.notified()).poll(&mut context).is_ready()
    };
    let (_inlet_graph, writer) = build_inlet(ChannelMap::MONO, 64);
    let card = FakeCard::new();
    let input = open(&card, 1, SampleFormat::F32, &[0], writer).with_notifier(notifier);
    assert!(notified());
    card.call_error(Error::new(ErrorKind::DeviceNotAvailable));
    assert!(notified() && !input.is_closed());
    card.drop_callbacks();
    assert!(notified() && input.is_closed());
    assert!(matches!(input.next_event(), Some(Event::Lost(_))));
}
