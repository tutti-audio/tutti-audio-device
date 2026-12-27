//! The device for tests, used as a program would use it.

use std::time::Duration;
use tutti_audio_device::tutti_buffers::ChannelMap;
use tutti_audio_device::tutti_graph::{
    Declaration, Graph, Io, Node, NodeKey, PrepareContext, PrepareError, Processor, SampleRate,
    Samples,
};
use tutti_audio_device::tutti_nodes_inlet::Inlet;
use tutti_audio_device::{
    DeviceErrorKind, Event, Input, InputDevice, OpenErrorKind, Output, OutputDevice, Routing,
    StopError, StreamConfig, TestDevice,
};

fn play(device: &TestDevice) -> (Graph<f32>, Output<f32>) {
    let config = device.output_config(None).unwrap();
    let builder = Graph::<f32>::builder().sample_rate(config.sample_rate);
    let parts = builder.build().unwrap();
    let output = Output::open(device, config, Routing::new(), parts.renderer).unwrap();
    output.play().unwrap();
    (parts.graph, output)
}

#[test]
fn it_plays_only_while_a_stream_does() {
    let device = TestDevice::new("Speakers").with_channels(ChannelMap::MONO);
    assert_eq!(device.to_string(), "Speakers");
    assert_eq!(device.render(4), None);
    let (_graph, output) = play(&device);
    assert_eq!(device.render(4), Some(vec![0.0; 4]));
    output.pause().unwrap();
    assert_eq!(device.render(4), None);
    output.play().unwrap();
    assert_eq!(device.render(2), Some(vec![0.0; 2]));
    assert_eq!(output.status().frames, 6);
    drop(output);
    assert_eq!(
        (device.render(4), device.opened_output_config()),
        (None, None)
    );
    assert_eq!(device.open_count(), 1);
}

#[test]
fn its_clock_goes_on_with_the_sound() {
    let latency = Duration::from_millis(30);
    let device = TestDevice::new("Speakers").with_latency(latency);
    let (_graph, output) = play(&device);
    device.render(480).unwrap();
    assert_eq!(output.status().latency, Some(latency));
    output.fade_out();
    // The last of the sound is asked for 15 ms after the start, and heard 30 ms later.
    device.render(480).unwrap();
    device.advance(Duration::from_millis(24));
    assert!(!output.is_silent());
    device.advance(Duration::from_millis(1));
    assert!(output.is_silent());
}

#[test]
fn it_refuses_channels_that_it_does_not_have() {
    let device = TestDevice::new("Speakers");
    let config = StreamConfig {
        channels: ChannelMap::MONO,
        ..device.output_config(None).unwrap()
    };
    let renderer = Graph::<f32>::builder().build().unwrap().renderer;
    assert!(Output::open(&device, config, Routing::new(), renderer).is_err());
}

#[test]
fn it_has_the_rates_it_was_given() {
    let rates = [SampleRate::HZ_44100, SampleRate::HZ_96000];
    let device = TestDevice::new("Speakers").with_sample_rates(rates);
    let rate = |requested_rate| device.output_config(requested_rate).unwrap().sample_rate;
    assert_eq!(rate(None), rates[0]);
    assert_eq!(rate(Some(rates[1])), rates[1]);
    assert_eq!(rate(Some(SampleRate::HZ_48000)), rates[0]);
}

#[test]
fn it_refuses_and_is_unplugged_on_request() {
    let device = TestDevice::new("Headphones");
    let config = device.output_config(None).unwrap();
    let renderer = Graph::<f32>::builder().build().unwrap().renderer;
    device.refuse_to_open(DeviceErrorKind::Busy);
    let error = Output::open(&device, config, Routing::new(), renderer).unwrap_err();
    assert!(matches!(
        error.kind(),
        OpenErrorKind::Device(error) if error.kind() == DeviceErrorKind::Busy
    ));
    device.refuse_to_open(None);

    let (_graph, output) = play(&device);
    device.refuse_to_play(DeviceErrorKind::Other);
    assert_eq!(output.play().unwrap_err().kind(), DeviceErrorKind::Other);
    output.pause().unwrap();
    device.refuse_to_play(None);
    output.play().unwrap();
    device.report_error(DeviceErrorKind::Moved);
    assert!(matches!(output.next_event(), Some(Event::Notice(_))));

    device.unplug();
    assert!(matches!(output.next_event(), Some(Event::Lost(_))));
    assert_eq!(device.render(1), None);
    assert!(device.output_config(None).is_err());
    let error = Output::open(&device, config, Routing::new(), error.into_inner()).unwrap_err();
    device.plug_in();
    // The lost stream does not play again, and its end does not close the next one.
    assert!(output.play().is_err());
    assert_eq!(device.render(1), None);
    let next = Output::open(&device, config, Routing::new(), error.into_inner()).unwrap();
    next.play().unwrap();
    assert!(output.pause().is_err());
    drop(output);
    assert_eq!(device.render(1), Some(vec![0.0; 2]));
    device.report_error(DeviceErrorKind::Invalidated);
    assert!(next.play().is_err());
    assert_eq!(device.render(1), None);
}

#[test]
fn it_keeps_a_callback_like_a_backend_that_hangs() {
    let device = TestDevice::new("Speakers");
    let (_graph, output) = play(&device);
    device.keep_callbacks();
    assert_eq!(output.stop().unwrap_err(), StopError::NotReturned);
    device.drop_callbacks();

    let (_graph, output) = play(&device);
    assert!(output.stop().is_ok());
    let (_graph, output) = play(&device);
    device.drop_callbacks();
    assert!(output.is_closed());
}

/// A node that uses the device while it renders, as a test in one process can.
#[test]
fn a_callback_can_use_the_device() {
    let device = TestDevice::new("Speakers");
    let config = device.output_config(None).unwrap();
    let mut parts = Graph::<f32>::builder().build().unwrap();
    let same_device = device.clone();
    let node = CallingNode(Some(Box::new(move || {
        assert_eq!(same_device.render(1), None);
        same_device.unplug();
    })));
    let added = parts.graph.add(NodeKey::new(1), node);
    added.map_err(|error| error.to_string()).unwrap();
    parts.graph.commit().unwrap();
    let output = Output::open(&device, config, Routing::new(), parts.renderer).unwrap();
    output.play().unwrap();
    device.render(64).unwrap();
    assert!(matches!(output.next_event(), Some(Event::Lost(_))));
}

#[test]
fn it_records() {
    let device = TestDevice::new("Headset")
        .with_channels(ChannelMap::MONO)
        .with_latency(Duration::from_millis(5));
    let rate = SampleRate::HZ_48000;
    let (_node, writer) = Inlet::<f32>::new(ChannelMap::MONO, Samples::new(1_000), rate);
    let config = device.input_config(Some(rate)).unwrap();
    let input = Input::open(&device, config, &[0], writer).unwrap();
    assert!(!device.record(&[0.5; 480]));
    input.play().unwrap();
    assert!(device.record(&[0.5; 480]));
    device.report_error(DeviceErrorKind::Moved);
    assert!(matches!(input.next_event(), Some(Event::Notice(_))));
    let status = input.status();
    assert_eq!(status.frames, 480);
    // 10 ms of sound, handed over once it is complete.
    assert_eq!(status.latency, Some(Duration::from_millis(15)));
    assert_eq!(device.opened_input_config(), Some(config));
}

/// A node that calls some code each time it is asked for sound.
struct CallingNode(Option<Box<dyn FnMut() + Send>>);

struct CallingProcessor(Box<dyn FnMut() + Send>);

impl Node<f32> for CallingNode {
    fn prepare(
        &mut self,
        _: &mut PrepareContext<'_>,
    ) -> Result<(Declaration, Box<dyn Processor<f32>>), PrepareError> {
        let code = self.0.take().expect("it is prepared once");
        let mut declaration = Declaration::new();
        declaration.audio_output(ChannelMap::MONO);
        Ok((declaration, Box::new(CallingProcessor(code))))
    }
}

impl Processor<f32> for CallingProcessor {
    fn process(&mut self, _: &mut Io<'_, '_, f32>) {
        (self.0)();
    }
}

#[test]
fn frames_for_an_inlet_that_is_gone_are_counted_as_dropped() {
    let device = TestDevice::new("Headset").with_channels(ChannelMap::MONO);
    let rate = SampleRate::HZ_48000;
    let (node, writer) = Inlet::<f32>::new(ChannelMap::MONO, Samples::new(1_000), rate);
    let config = device.input_config(Some(rate)).unwrap();
    let input = Input::open(&device, config, &[0], writer).unwrap();
    input.play().unwrap();
    drop(node);
    // Both buffers fit the ring of 1000 frames, which no node reads.
    assert!(device.record(&[0.5; 480]));
    assert!(device.record(&[0.5; 1_000]));
    assert_eq!(input.status().dropped_frames, 1_480);
}

#[test]
fn a_loss_the_backend_repeats_is_reported_once() {
    let device = TestDevice::new("Speakers");
    let (_graph, output) = play(&device);
    device.unplug();
    assert!(matches!(output.next_event(), Some(Event::Lost(_))));
    device.report_error(DeviceErrorKind::NotAvailable);
    assert!(output.next_event().is_none());
    // Nor is it a second event that found no room.
    device.report_error(DeviceErrorKind::NotAvailable);
    device.report_error(DeviceErrorKind::Invalidated);
    assert!(output.next_event().is_none());
    assert_eq!(output.status().events_lost, 0);
}
