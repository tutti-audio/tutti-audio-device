//! The frames and times that a connection's clock gives, on test devices.

use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tutti_audio_device::tutti_buffers::ChannelMap;
use tutti_audio_device::tutti_graph::{
    Frame, Graph, NodeKey, Port, SampleRate, Samples, Seconds, Wire,
};
use tutti_audio_device::web_time::Instant;
use tutti_audio_device::{
    ConnectionConfig, ConnectionEvent, GraphOutput, InputConnection, OutputClock, OutputConnection,
    TestDevice,
};
use tutti_rt_lock::Mutex;

const SPEAKERS: NodeKey = NodeKey::new(1);
const MICROPHONE: NodeKey = NodeKey::new(2);
const CALLBACK: usize = 480;
/// One callback at 48 kHz.
const PERIOD: Duration = Duration::from_millis(10);

struct App {
    connection: OutputConnection<f32>,
    devices: Arc<Mutex<Vec<TestDevice>>>,
    now: Instant,
    // Dropped after `connection`, which holds the renderer.
    _graph: Graph<f32>,
}

impl App {
    /// An app that plays on the first of `devices`.
    fn start(devices: &[&TestDevice]) -> Self {
        let mut parts = Graph::<f32>::builder().build().unwrap();
        parts
            .graph
            .add_output(SPEAKERS, ChannelMap::STEREO)
            .unwrap();
        parts.graph.commit().unwrap();
        let devices: Vec<_> = devices.iter().copied().cloned().collect();
        let devices = Arc::new(Mutex::new(devices));
        let listed = Arc::clone(&devices);
        let speakers = GraphOutput::new(SPEAKERS, ChannelMap::STEREO);
        let connection = OutputConnection::new(
            parts.renderer,
            [speakers],
            ConnectionConfig::new(),
            move |_| listed.lock().clone(),
        );
        let mut app = Self {
            connection,
            devices,
            now: Instant::now(),
            _graph: parts.graph,
        };
        app.poll(Duration::ZERO);
        app
    }

    /// Polls until the connection waits for more than a moment, after `time` has passed.
    fn poll(&mut self, time: Duration) -> Vec<ConnectionEvent> {
        self.now += time;
        for _ in 0..4 {
            let next = self.connection.poll(self.now).unwrap();
            if next > self.now + Duration::from_millis(2) {
                break;
            }
            self.now = next;
        }
        std::iter::from_fn(|| self.connection.next_event()).collect()
    }

    fn clock(&self) -> OutputClock {
        self.connection.clock()
    }
}

fn render(device: &TestDevice, callbacks: usize) {
    for _ in 0..callbacks {
        device.render(CALLBACK).unwrap();
    }
}

fn frames(duration: Duration) -> Samples {
    Samples::new((duration.as_secs_f64() * 48_000.0).round() as usize)
}

#[test]
fn the_heard_frame_is_behind_by_the_latency() {
    let a = TestDevice::new("a").with_latency(Duration::from_millis(100));
    let app = App::start(&[&a]);
    render(&a, 50);
    let clock = app.clock();
    assert_eq!(clock.rendered(), Frame::new(24_000));
    // 100 ms of them are on their way.
    let heard = clock.heard().get();
    assert!((19_200..19_300).contains(&heard), "{heard}");
}

#[test]
fn the_heard_frame_never_goes_back_when_the_delay_grows() {
    let a = TestDevice::new("a");
    let mut app = App::start(&[&a]);
    render(&a, 100);
    let clock = app.clock();
    let before = clock.heard();
    let config = ConnectionConfig::new().latency_offset(Seconds::new(0.5));
    app.connection.set_config(config, app.now);
    render(&a, 1);
    // Every clone is the same clock, also one that was made later.
    assert_eq!(clock.heard(), before);
    assert_eq!(app.clock().heard(), before);
    // It goes on once the sound has caught up.
    a.advance(Duration::from_secs(1));
    assert!(clock.heard() > before);
}

#[test]
fn what_was_on_its_way_to_a_lost_device_was_not_heard() {
    let latency = Duration::from_millis(100);
    let a = TestDevice::new("a").with_latency(latency);
    let b = TestDevice::new("b").with_latency(latency);
    let mut app = App::start(&[&a]);
    render(&a, 50);
    let clock = app.clock();
    assert_eq!(clock.unheard(), None);
    let heard = clock.heard();
    *app.devices.lock() = vec![b.clone()];
    a.unplug();
    // Not noticed yet: the sound does not jump over what nobody hears.
    assert!(clock.heard() < Frame::new(20_000));
    app.connection.poll(app.now).unwrap();
    let event = app.connection.next_event();
    assert!(matches!(event, Some(ConnectionEvent::Lost(_))), "{event:?}");
    let unheard = clock.unheard().unwrap();
    assert_eq!(unheard.end, Frame::new(24_000));
    assert!(
        unheard.start >= heard && unheard.start < Frame::new(20_000),
        "{unheard:?}"
    );
    // Without a device all that is rendered is over with.
    assert_eq!(clock.heard(), Frame::new(24_000));
    // The next device goes on from there, and the clock does not go back while it starts.
    app.poll(PERIOD);
    assert_eq!(clock.unheard(), None);
    assert_eq!(clock.heard(), Frame::new(24_000));
    render(&b, 5);
    assert_eq!(clock.heard(), Frame::new(24_000));
    render(&b, 20);
    assert!(clock.heard() > Frame::new(24_000));
}

#[test]
fn a_device_that_is_closed_on_purpose_leaves_nothing_unheard() {
    let a = TestDevice::new("a").with_latency(Duration::from_millis(100));
    let mut app = App::start(&[&a]);
    render(&a, 50);
    app.connection.reopen(app.now);
    render(&a, 2);
    app.poll(PERIOD);
    assert_eq!(app.clock().unheard(), None);
}

#[test]
fn input_is_played_soon_and_at_even_distances() {
    let a = TestDevice::new("a").with_latency(Duration::from_millis(20));
    let app = App::start(&[&a]);
    render(&a, 50);
    let clock = app.clock();
    let mut timing = clock.input_timing();
    let now = Instant::now();
    let ago = |ms| now - Duration::from_millis(ms);
    let first = timing.frame(ago(8), Samples::ZERO).unwrap();
    let second = timing.frame(ago(5), Samples::ZERO).unwrap();
    let third = timing.frame(ago(2), Samples::ZERO).unwrap();
    let earliest = clock.earliest_frame(Samples::ZERO);
    assert!(first >= earliest, "{first:?} before {earliest:?}");
    // Soon: within a callback or 10 ms.
    assert!(third <= earliest + frames(PERIOD), "{third:?}");
    // The delay can grow by the little time between the calls, and no more.
    for (one, next) in [(first, second), (second, third)] {
        let distance = next.saturating_samples_since(one);
        let expected = frames(Duration::from_millis(3));
        let most = expected + frames(Duration::from_millis(1));
        // A frame of rounding.
        let least = expected.saturating_sub(Samples::new(1));
        assert!((least..=most).contains(&distance), "{distance:?}");
    }
}

#[test]
fn input_that_was_stuck_delays_no_other() {
    let a = TestDevice::new("a").with_latency(Duration::from_millis(20));
    let app = App::start(&[&a]);
    render(&a, 200);
    let clock = app.clock();
    let mut timing = clock.input_timing();
    let now = Instant::now();
    let earliest = clock.earliest_frame(Samples::ZERO);
    let stuck = timing.frame(now - Duration::from_secs(1), Samples::ZERO);
    assert_eq!(stuck, Some(earliest));
    // It is played as soon as it can be, not as late after it came as the stuck one.
    let fresh = timing.frame(now, Samples::ZERO).unwrap();
    let soon = earliest + frames(Duration::from_millis(2));
    assert!(fresh <= soon, "{fresh:?} after {earliest:?}");
}

#[test]
fn input_frames_never_go_back() {
    let a = TestDevice::new("a");
    let app = App::start(&[&a]);
    render(&a, 50);
    let mut timing = app.clock().input_timing();
    let now = Instant::now();
    let late = timing.frame(now, Samples::new(1_000)).unwrap();
    // One that was played earlier, but came in later.
    let early = timing.frame(now - Duration::from_millis(4), Samples::ZERO);
    assert_eq!(early, Some(late));
    assert_eq!(timing.earliest_frame(Samples::ZERO), late);
}

#[test]
fn a_stalled_device_takes_no_input_far_ahead() {
    let a = TestDevice::new("a");
    let app = App::start(&[&a]);
    render(&a, 50);
    a.advance(Duration::from_secs(10));
    let clock = app.clock();
    let frame = clock
        .input_timing()
        .frame(Instant::now(), Samples::ZERO)
        .unwrap();
    assert!(frame <= clock.earliest_frame(Samples::ZERO) + frames(PERIOD));
}

#[test]
fn input_has_no_frame_without_a_device() {
    let app = App::start(&[]);
    let mut timing = app.clock().input_timing();
    assert_eq!(timing.frame(Instant::now(), Samples::ZERO), None);
    // What has to be played anyway still has a place.
    assert_eq!(timing.earliest_frame(Samples::new(7)), Frame::new(7));
}

#[test]
fn output_times_keep_the_distance_of_their_frames() {
    let a = TestDevice::new("a").with_latency(Duration::from_millis(100));
    let mut app = App::start(&[&a]);
    render(&a, 50);
    let clock = app.clock();
    let mut timing = clock.output_timing();
    let first = timing.instant(Frame::new(24_000)).unwrap();
    let ahead = first.saturating_duration_since(Instant::now());
    assert!(ahead > Duration::from_millis(90), "{ahead:?}");
    // The device's clock keeps time, but is a little uneven from one callback to the next.
    let before = Instant::now();
    thread::sleep(Duration::from_millis(5));
    a.advance(before.elapsed() + Duration::from_micros(500));
    let second = timing.instant(Frame::new(24_240)).unwrap();
    let distance = second - first;
    let expected = Duration::from_micros(4_999)..=Duration::from_micros(5_001);
    assert!(expected.contains(&distance), "{distance:?}");
    // It follows where the device is off by more.
    let config = ConnectionConfig::new().latency_offset(Seconds::new(0.05));
    app.connection.set_config(config, app.now);
    // What is sent together goes by one reading of the device.
    thread::sleep(Duration::from_millis(5));
    let third = timing.instant(Frame::new(24_480)).unwrap();
    assert!(
        third - second > Duration::from_millis(40),
        "{:?}",
        third - second
    );
}

#[test]
fn output_times_never_go_back() {
    let a = TestDevice::new("a").with_latency(Duration::from_millis(100));
    let app = App::start(&[&a]);
    render(&a, 50);
    let mut timing = app.clock().output_timing();
    let first = timing.instant(Frame::new(24_000)).unwrap();
    assert_eq!(timing.instant(Frame::new(23_000)), Some(first));
    assert_eq!(timing.now(), first);
}

#[test]
fn an_offset_moves_the_output_times() {
    let a = TestDevice::new("a").with_latency(Duration::from_millis(100));
    let app = App::start(&[&a]);
    render(&a, 50);
    let clock = app.clock();
    let without = clock.output_timing().instant(Frame::new(24_000)).unwrap();
    let mut timing = clock.output_timing();
    timing.set_offset(Seconds::new(-0.03));
    let with = timing.instant(Frame::new(24_000)).unwrap();
    let moved = without - with;
    let expected = Duration::from_millis(29)..=Duration::from_millis(31);
    assert!(expected.contains(&moved), "{moved:?}");
}

#[test]
fn output_has_no_time_without_a_device() {
    let app = App::start(&[]);
    let mut timing = app.clock().output_timing();
    assert_eq!(timing.instant(Frame::new(0)), None);
    let before = Instant::now();
    assert!(timing.now() >= before);
}

#[test]
fn a_recording_is_behind_what_was_heard_by_both_latencies() {
    let speakers = TestDevice::new("speakers").with_latency(Duration::from_millis(30));
    let microphone = TestDevice::new("microphone")
        .with_channels(ChannelMap::MONO)
        .with_latency(Duration::from_millis(20));
    let max_block = Samples::new(CALLBACK);
    let parts = ConnectionConfig::new().input_inlet::<f32>(max_block, SampleRate::HZ_48000);
    let mut graph = Graph::<f32>::builder().build().unwrap();
    let added = graph.graph.add(MICROPHONE, parts.inlet).unwrap();
    let [heard] = added.audio_outputs().indices().unwrap();
    let mono = graph.graph.add_output(SPEAKERS, ChannelMap::MONO).unwrap();
    let wire = Wire::audio(Port::new(MICROPHONE, heard), mono);
    graph.graph.connect(wire).unwrap();
    graph.graph.commit().unwrap();
    let speakers = speakers.with_channels(ChannelMap::MONO);
    let found = speakers.clone();
    let mut output = OutputConnection::new(
        graph.renderer,
        [GraphOutput::new(SPEAKERS, ChannelMap::MONO)],
        ConnectionConfig::new(),
        move |_| [found.clone()],
    );
    let found = microphone.clone();
    let mut input = InputConnection::new(parts.writer, parts.config, move |_| [found.clone()]);
    let now = Instant::now();
    for _ in 0..4 {
        let _ = output.poll(now);
        let _ = input.poll(now);
    }
    let (output_clock, input_clock) = (output.clock(), input.clock());
    assert_eq!(input_clock.delay_behind(&output_clock), None);
    let block = [0.25; CALLBACK];
    for _ in 0..100 {
        assert!(microphone.record(&block));
        speakers.render(CALLBACK).unwrap();
    }
    let delay = input_clock.delay_behind(&output_clock).unwrap().get();
    // The two latencies are 2,400 frames, and the inlet holds its target of 1,920.
    assert!((3_800..=5_300).contains(&delay), "{delay}");
}
