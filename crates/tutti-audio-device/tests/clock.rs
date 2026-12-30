//! The frames and times that a connection's clock gives, on test devices.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;
use tutti_audio_device::tutti_buffers::ChannelMap;
use tutti_audio_device::tutti_graph::{
    Frame, Graph, NodeKey, Port, SampleRate, Samples, Seconds, Wire,
};
use tutti_audio_device::web_time::Instant;
use tutti_audio_device::{
    ConnectionConfig, ConnectionError, ConnectionEvent, GraphOutput, InputConnection, InputTiming,
    OutputClock, OutputConnection, TestDevice,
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

/// Runs `test` until it has run without much real time passing, and returns what it returned then.
///
/// The clock of a test device stands still, while the real one goes on. A clock reads both, so what
/// it says about two moments only holds together if little time passed between the two questions.
fn in_no_time<T>(mut test: impl FnMut() -> T) -> T {
    for _ in 0..10_000 {
        let started = Instant::now();
        let result = test();
        if started.elapsed() < Duration::from_micros(500) {
            return result;
        }
        thread::yield_now();
    }
    panic!("the computer is too busy to tell");
}

/// The frames that the events say nobody heard.
fn unheard_frames(events: &[ConnectionEvent]) -> Range<Frame> {
    let mut ranges = events.iter().filter_map(|event| match event {
        ConnectionEvent::Lost { unheard_frames, .. } => Some(unheard_frames.clone()),
        _ => None,
    });
    let range = ranges.next().expect("no loss");
    assert_eq!(ranges.next(), None);
    range
}

fn frame_range(start: u64, end: u64) -> Range<Frame> {
    Frame::new(start)..Frame::new(end)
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
    *app.devices.lock() = vec![b.clone()];
    a.unplug();
    // Not noticed yet: the sound does not jump over what nobody hears.
    assert!(clock.heard() < Frame::new(20_000));
    // The last 100 ms of what was rendered were still on their way.
    let events = app.poll(Duration::ZERO);
    assert_eq!(unheard_frames(&events), frame_range(19_200, 24_000));
    // Without a device all that is rendered is over with.
    assert_eq!(clock.heard(), Frame::new(24_000));
    // The next device goes on from there, and the clock does not go back while it starts.
    app.poll(PERIOD);
    render(&b, 5);
    assert_eq!(clock.heard(), Frame::new(24_000));
    render(&b, 20);
    assert!(clock.heard() > Frame::new(24_000));
}

#[test]
fn a_loss_that_is_noticed_late_loses_the_same() {
    let a = TestDevice::new("a").with_latency(Duration::from_millis(20));
    let mut app = App::start(&[&a]);
    render(&a, 50);
    a.unplug();
    a.advance(Duration::from_secs(1));
    let events = app.poll(Duration::from_secs(1));
    assert_eq!(unheard_frames(&events), frame_range(23_040, 24_000));
}

#[test]
fn a_device_that_stalls_loses_what_was_on_its_way() {
    let a = TestDevice::new("a").with_latency(Duration::from_millis(20));
    let mut app = App::start(&[&a]);
    render(&a, 50);
    // The poll that sees the last callback.
    app.poll(PERIOD);
    a.advance(Duration::from_secs(3));
    let events = app.poll(Duration::from_secs(3));
    let is_stall = |event: &ConnectionEvent| {
        matches!(
            event,
            ConnectionEvent::Lost {
                error: ConnectionError::Stalled,
                ..
            }
        )
    };
    assert!(events.iter().any(is_stall), "{events:?}");
    assert_eq!(unheard_frames(&events), frame_range(23_040, 24_000));
}

#[test]
fn a_device_loses_nothing_that_it_did_not_play() {
    let latency = Duration::from_millis(100);
    let a = TestDevice::new("a").with_latency(latency);
    let b = TestDevice::new("b").with_latency(latency);
    let mut app = App::start(&[&a]);
    render(&a, 50);
    *app.devices.lock() = vec![b.clone()];
    a.unplug();
    app.poll(Duration::ZERO);
    app.poll(PERIOD);
    // Gone after one buffer, while less than its latency has been rendered for it.
    render(&b, 1);
    b.unplug();
    let events = app.poll(PERIOD);
    assert_eq!(unheard_frames(&events), frame_range(24_000, 24_480));
}

#[test]
fn a_device_that_is_closed_on_purpose_loses_nothing() {
    let a = TestDevice::new("a").with_latency(Duration::from_millis(100));
    let mut app = App::start(&[&a]);
    render(&a, 50);
    app.connection.reopen(app.now);
    render(&a, 2);
    let events = app.poll(PERIOD);
    let is_loss = |event: &ConnectionEvent| matches!(event, ConnectionEvent::Lost { .. });
    assert!(!events.iter().any(is_loss), "{events:?}");
}

#[test]
fn input_is_played_soon_and_at_even_distances() {
    let a = TestDevice::new("a").with_latency(Duration::from_millis(20));
    let app = App::start(&[&a]);
    render(&a, 50);
    let clock = app.clock();
    let (first, second, third) = in_no_time(|| {
        let mut timing = clock.input_timing();
        let now = Instant::now();
        let mut ago = |ms| {
            let at = now - Duration::from_millis(ms);
            timing.frame(at, Samples::ZERO).unwrap()
        };
        (ago(8), ago(5), ago(2))
    });
    let earliest = clock.earliest_frame(Samples::ZERO);
    assert!(first >= earliest, "{first:?} before {earliest:?}");
    // Soon: within a callback or 10 ms.
    assert!(third <= earliest + frames(PERIOD), "{third:?}");
    for (one, next) in [(first, second), (second, third)] {
        let distance = next.saturating_samples_since(one).get();
        let expected = frames(Duration::from_millis(3)).get();
        // The time between the calls, and a frame of rounding.
        assert!(distance.abs_diff(expected) <= 25, "{distance}");
    }
}

#[test]
fn a_new_device_starts_the_delay_again() {
    // The delay for `a` is still within the limit of `b`.
    let a = TestDevice::new("a").with_latency(Duration::from_millis(18));
    let b = TestDevice::new("b").with_latency(Duration::from_millis(10));
    let mut app = App::start(&[&a]);
    render(&a, 50);
    let clock = app.clock();
    let mut timing = clock.input_timing();
    let press = Instant::now() - Duration::from_millis(5);
    let _ = timing.frame(press, Samples::ZERO).unwrap();
    *app.devices.lock() = vec![b.clone()];
    a.unplug();
    app.poll(Duration::ZERO);
    app.poll(PERIOD);
    render(&b, 50);
    // What comes in now takes no time to arrive, so it is played as soon as anything can be.
    let (frame, earliest) = in_no_time(|| {
        let frame = timing.frame(Instant::now(), Samples::ZERO).unwrap();
        (frame, clock.earliest_frame(Samples::ZERO))
    });
    let soon = earliest + frames(Duration::from_millis(1));
    assert!(frame <= soon, "{frame:?} after {earliest:?}");
}

#[test]
fn a_shorter_latency_shortens_the_delay() {
    let a = TestDevice::new("a");
    let mut app = App::start(&[&a]);
    render(&a, 50);
    let late = ConnectionConfig::new().latency_offset(Seconds::new(0.2));
    app.connection.set_config(late, app.now);
    render(&a, 50);
    let mut timing = app.clock().input_timing();
    let press = Instant::now() - Duration::from_millis(5);
    let _ = timing.frame(press, Samples::ZERO).unwrap();
    app.connection.set_config(ConnectionConfig::new(), app.now);
    render(&a, 50);
    // Two presses 3 ms apart are still 3 ms apart, not both at the latest frame there is.
    let (first, second) = in_no_time(|| {
        let mut timing = timing.clone();
        let now = Instant::now();
        let mut ago = |ms| {
            let at = now - Duration::from_millis(ms);
            timing.frame(at, Samples::ZERO).unwrap()
        };
        (ago(8), ago(5))
    });
    let distance = second.saturating_samples_since(first).get();
    assert!((120..=170).contains(&distance), "{distance}");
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
    // The margin, and one callback: a key is delayed by its wait for the next callback too, and
    // is that much further ahead if that wait turns out not to be needed.
    let limit = clock.earliest_frame(Samples::ZERO) + frames(PERIOD) + Samples::new(CALLBACK);
    assert!(frame <= limit, "{frame:?} past {limit:?}");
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
    let config = ConnectionConfig::new();
    let mut input = InputConnection::new(parts.writer, max_block, config, move |_| [found.clone()]);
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

#[test]
fn what_is_sent_together_goes_by_one_reading_of_the_device() {
    let a = TestDevice::new("a").with_latency(Duration::from_millis(100));
    let app = App::start(&[&a]);
    render(&a, 50);
    let clock = app.clock();
    let (first, second) = in_no_time(|| {
        let mut timing = clock.output_timing();
        let first = timing.instant(Frame::new(24_000)).unwrap();
        // The device is read anew for the second otherwise, and says something else by now.
        a.advance(Duration::from_millis(10));
        (first, timing.instant(Frame::new(24_240)).unwrap())
    });
    let expected = Duration::from_micros(4_999)..=Duration::from_micros(5_001);
    assert!(expected.contains(&(second - first)), "{:?}", second - first);
}

/// Devices with all kinds of latency come and go, stall and are changed, at random but the same on
/// each run. Whatever happens, a clock does not go back and does not say more was heard than was
/// rendered.
#[test]
fn no_clock_goes_back_whatever_happens() {
    let mut random = 1_u32;
    let mut random_below = |count: u32| {
        // Numerical Recipes' generator. Its high bits are the better ones.
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (random >> 16) % count
    };
    for run in 0..40 {
        let devices = [0, 20, 300].map(|latency| {
            TestDevice::new(format!("{latency} ms")).with_latency(Duration::from_millis(latency))
        });
        let mut app = App::start(&[&devices[0]]);
        let clock = app.clock();
        let mut input = clock.input_timing();
        let mut output = clock.output_timing();
        let (mut rendered, mut heard) = (Frame::ZERO, Frame::ZERO);
        let (mut played, mut sent) = (Frame::ZERO, None);
        for step in 0..40 {
            let at = format!("run {run}, step {step}");
            let device = &devices[random_below(3) as usize];
            match random_below(8) {
                0 => device.unplug(),
                1 => device.plug_in(),
                2 => *app.devices.lock() = vec![device.clone()],
                3 => device.advance(Duration::from_millis(u64::from(random_below(3_000)))),
                4 => {
                    let offset = f64::from(random_below(200)) / 1000.0 - 0.1;
                    let config = ConnectionConfig::new().latency_offset(Seconds::new(offset));
                    app.connection.set_config(config, app.now);
                }
                _ => {
                    for device in &devices {
                        for _ in 0..random_below(20) {
                            let _ = device.render(CALLBACK);
                        }
                    }
                }
            }
            let time = Duration::from_millis(u64::from(random_below(2_500)));
            for event in app.poll(time) {
                if let ConnectionEvent::Lost { unheard_frames, .. } = event {
                    assert!(
                        unheard_frames.start <= unheard_frames.end,
                        "{at}: {unheard_frames:?}"
                    );
                    assert!(
                        unheard_frames.end <= clock.rendered(),
                        "{at}: {unheard_frames:?}"
                    );
                }
            }
            assert!(clock.rendered() >= rendered, "{at}");
            rendered = clock.rendered();
            assert!(clock.heard() >= heard, "{at}");
            heard = clock.heard();
            assert!(heard <= rendered, "{at}: {heard:?} of {rendered:?}");
            let press = Instant::now() - Duration::from_millis(u64::from(random_below(30)));
            if let Some(frame) = input.frame(press, Samples::ZERO) {
                assert!(frame >= played, "{at}");
                played = frame;
            }
            if let Some(time) = output.instant(heard) {
                assert!(sent.is_none_or(|sent| time >= sent), "{at}");
                sent = Some(time);
            }
        }
    }
}

/// The delay has grown for a key that waited long for its callback. A later callback that is late
/// does not cut it.
#[test]
fn a_late_callback_does_not_bring_two_keys_closer() {
    let a = TestDevice::new("a").with_latency(Duration::from_millis(20));
    let app = App::start(&[&a]);
    render(&a, 50);
    let clock = app.clock();
    let (first, second) = in_no_time(|| {
        let mut timing = clock.input_timing();
        let press = |timing: &mut InputTiming| {
            let at = Instant::now() - Duration::from_millis(8);
            timing.frame(at, Samples::ZERO).unwrap()
        };
        let first = press(&mut timing);
        // The next callback is 9 ms late by now.
        a.advance(Duration::from_millis(9));
        let second = press(&mut timing);
        // Each try starts at the same phase.
        render(&a, 1);
        (first, second)
    });
    let distance = second.saturating_samples_since(first).get();
    assert!((431..=433).contains(&distance), "{distance}");
}

/// Keys pressed at any time between two callbacks, that take 0 to 8 ms more or less to arrive: at
/// random, but the same on each run.
#[test]
fn two_keys_keep_their_distance_when_lateness_is_uneven() {
    let mut random = 1_u32;
    let mut microseconds_below = |count: u32| {
        // Numerical Recipes' generator. Its high bits are the better ones.
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        Duration::from_micros(u64::from((random >> 16) % count))
    };
    let a = TestDevice::new("a").with_latency(Duration::from_millis(20));
    let app = App::start(&[&a]);
    render(&a, 50);
    let clock = app.clock();
    let mut timing = clock.input_timing();
    // Returns how much later a key is played than it was pressed, with a constant left out.
    let mut press = |phase: Duration, lateness: Duration| {
        let started = timing.clone();
        in_no_time(|| {
            timing = started.clone();
            // Twice, so that no key is pressed before the one before it.
            render(&a, 2);
            // As if `phase` had passed since that callback.
            let at = Instant::now() + phase - lateness;
            let frame = timing.frame(at, Samples::ZERO).unwrap();
            let next = clock.earliest_frame(Samples::ZERO);
            frame.saturating_samples_since(next).get() + frames(lateness).get()
                - frames(phase).get()
        })
    };
    // The longest delay that any of them needs.
    let longest = press(Duration::ZERO, Duration::from_millis(8));
    for key in 0..500 {
        let phase = microseconds_below(10_000);
        let lateness = microseconds_below(8_000);
        let delay = press(phase, lateness);
        // 1 ms.
        assert!(
            delay.abs_diff(longest) <= 48,
            "key {key}: {delay}, {longest}"
        );
    }
}

/// Takes every device away, so that the one that plays is faded out, and renders until it closes.
fn fade_out_and_close(app: &mut App, device: &TestDevice) {
    let clock = app.clock();
    app.devices.lock().clear();
    app.connection.reopen(app.now);
    for _ in 0..30 {
        let _ = device.render(CALLBACK);
        app.poll(Duration::from_millis(20));
        if clock.status().is_none() {
            return;
        }
    }
    panic!("the device stays open");
}

/// A device with 100 ms of latency that has rendered 24 000 frames: the last 4 800 are on their
/// way.
fn playing_device(name: &str) -> (TestDevice, App) {
    let device = TestDevice::new(name).with_latency(Duration::from_millis(100));
    let app = App::start(&[&device]);
    render(&device, 50);
    (device, app)
}

#[test]
fn a_device_that_is_faded_out_has_played_everything() {
    let (a, mut app) = playing_device("a");
    let clock = app.clock();
    assert!(clock.unheard_frames().is_empty());
    fade_out_and_close(&mut app, &a);
    assert!(clock.unheard_frames().is_empty());
    assert_eq!(clock.heard(), clock.rendered());
}

#[test]
fn a_device_that_is_lost_leaves_what_the_event_says_unheard() {
    let (a, mut app) = playing_device("a");
    let clock = app.clock();
    *app.devices.lock() = vec![TestDevice::new("b")];
    a.unplug();
    let events = app.poll(Duration::from_millis(100));
    assert_eq!(unheard_frames(&events), frame_range(19_200, 24_000));
    assert_eq!(clock.unheard_frames(), frame_range(19_200, 24_000));
    assert_eq!(clock.heard(), Frame::new(24_000));
}

#[test]
fn a_device_that_hangs_while_it_fades_leaves_its_last_frames_unheard() {
    let (_a, mut app) = playing_device("a");
    let b = TestDevice::new("b").with_latency(Duration::from_millis(100));
    let clock = app.clock();
    *app.devices.lock() = vec![b];
    app.connection.reopen(app.now);
    // `a` asks for nothing any more, so the fade never ends.
    let events = app.poll(Duration::from_secs(1));
    let is_loss = |event: &ConnectionEvent| matches!(event, ConnectionEvent::Lost { .. });
    assert!(!events.iter().any(is_loss), "{events:?}");
    assert_eq!(clock.status().map(|status| status.callbacks), Some(0));
    assert_eq!(clock.unheard_frames(), frame_range(19_200, 24_000));
    assert_eq!(clock.heard(), Frame::new(24_000));
}

#[test]
fn a_connection_dropped_mid_sound_leaves_its_last_frames_unheard() {
    let (_a, app) = playing_device("a");
    let clock = app.clock();
    drop(app);
    assert_eq!(clock.unheard_frames(), frame_range(19_200, 24_000));
}

#[test]
fn a_connection_stopped_while_its_device_goes_on_asking_has_played_everything() {
    let (a, app) = playing_device("a");
    let clock = app.clock();
    let is_over = Arc::new(AtomicBool::new(false));
    let callbacks = {
        let (a, is_over) = (a.clone(), Arc::clone(&is_over));
        thread::spawn(move || {
            while !is_over.load(Ordering::Relaxed) {
                let _ = a.render(CALLBACK);
                thread::sleep(Duration::from_millis(1));
            }
        })
    };
    app.connection.stop().unwrap();
    is_over.store(true, Ordering::Relaxed);
    callbacks.join().unwrap();
    assert_eq!(clock.unheard_frames(), frame_range(0, 0));
    assert_eq!(clock.heard(), clock.rendered());
}

/// A cursor on the screen reads what is heard by the clock, on which a device that asks for
/// nothing seems to play on. That takes nothing from what was never played.
#[test]
fn a_clock_read_while_a_device_hangs_in_its_fade_does_not_shorten_what_was_not_heard() {
    let (a, mut app) = playing_device("a");
    let b = TestDevice::new("b").with_latency(Duration::from_millis(100));
    let clock = app.clock();
    *app.devices.lock() = vec![b];
    app.connection.reopen(app.now);
    a.advance(Duration::from_millis(200));
    let heard = clock.heard();
    assert_eq!(heard, Frame::new(24_000), "by the clock, all of it");
    app.poll(Duration::from_secs(1));
    assert_eq!(clock.unheard_frames(), frame_range(19_200, 24_000));
    assert_eq!(clock.heard(), heard, "it does not go back");
}

#[test]
fn a_clock_read_before_a_loss_is_noticed_does_not_shorten_what_was_not_heard() {
    let (a, mut app) = playing_device("a");
    let clock = app.clock();
    *app.devices.lock() = vec![TestDevice::new("b")];
    a.unplug();
    a.advance(Duration::from_millis(40));
    let heard = clock.heard();
    assert!(heard > Frame::new(19_200), "{heard:?}");
    let events = app.poll(Duration::from_millis(100));
    assert_eq!(unheard_frames(&events), frame_range(19_200, 24_000));
    assert_eq!(clock.unheard_frames(), frame_range(19_200, 24_000));
}

#[test]
fn a_device_faded_out_later_does_not_clear_what_was_not_heard() {
    let (a, mut app) = playing_device("a");
    let clock = app.clock();
    a.unplug();
    app.devices.lock().clear();
    app.poll(Duration::from_millis(100));
    let b = TestDevice::new("b").with_latency(Duration::from_millis(100));
    *app.devices.lock() = vec![b.clone()];
    app.poll(Duration::from_secs(5));
    render(&b, 50);
    fade_out_and_close(&mut app, &b);
    assert!(clock.rendered() > Frame::new(48_000));
    assert_eq!(clock.unheard_frames(), frame_range(19_200, 24_000));
}

/// The device has rendered the whole fade, but its latency has not passed when it is unplugged.
/// Noticed late, the time alone says that the fade was heard.
#[test]
fn a_device_lost_before_its_fade_was_heard_leaves_the_end_of_it_unheard() {
    let (a, mut app) = playing_device("a");
    let clock = app.clock();
    *app.devices.lock() = vec![TestDevice::new("b")];
    app.connection.reopen(app.now);
    // The whole 5 ms of the fade.
    let _ = a.render(CALLBACK);
    a.unplug();
    a.advance(Duration::from_millis(200));
    let events = app.poll(Duration::from_millis(10));
    assert_eq!(unheard_frames(&events), frame_range(19_440, 24_240));
    assert_eq!(clock.unheard_frames(), frame_range(19_440, 24_240));
}

#[test]
fn a_device_unplugged_while_a_stop_waits_leaves_its_last_frames_unheard() {
    let (a, app) = playing_device("a");
    let clock = app.clock();
    let unplugs = {
        let a = a.clone();
        thread::spawn(move || {
            // By now `stop` has most likely begun to fade.
            thread::sleep(Duration::from_millis(50));
            let _ = a.render(CALLBACK);
            a.unplug();
            a.advance(Duration::from_millis(200));
        })
    };
    app.connection.stop().unwrap();
    unplugs.join().unwrap();
    // The last 100 ms, wherever the fade was. The clock goes on to their end.
    let unheard = clock.unheard_frames();
    assert_eq!(unheard.end, clock.heard());
    assert_eq!(unheard.end.get() - unheard.start.get(), 4_800);
}

/// A callback that runs while the stream stops renders what nobody hears. Another thread renders
/// without a pause, and the close is tried often enough to meet it.
#[test]
fn what_is_rendered_while_a_device_closes_is_unheard_too() {
    for attempt in 0..300 {
        let device = TestDevice::new("a").with_latency(Duration::from_millis(100));
        let mut app = App::start(&[&device]);
        render(&device, 10);
        let clock = app.clock();
        app.devices.lock().clear();
        let is_over = Arc::new(AtomicBool::new(false));
        let callbacks = {
            let (device, is_over) = (device.clone(), Arc::clone(&is_over));
            thread::spawn(move || {
                while !is_over.load(Ordering::Relaxed) {
                    let _ = device.render(CALLBACK);
                }
            })
        };
        thread::yield_now();
        device.unplug();
        for _ in 0..4 {
            app.poll(Duration::from_millis(500));
        }
        is_over.store(true, Ordering::Relaxed);
        callbacks.join().unwrap();
        assert_eq!(
            clock.unheard_frames().end,
            clock.rendered(),
            "attempt {attempt}"
        );
    }
}
