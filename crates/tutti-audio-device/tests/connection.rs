//! A connection goes from device to device by its rules, on a clock that the test moves.

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use tutti_audio_device::tutti_buffers::{ChannelCount, ChannelMap, SoundSystem};
use tutti_audio_device::tutti_graph::{
    Float, Frame, Graph, MaxBlock, NodeKey, Port, SampleRate, Samples, Seconds, Wire,
};
use tutti_audio_device::tutti_nodes_inlet::Inlet;
use tutti_audio_device::web_time::Instant;
use tutti_audio_device::{
    ConnectionConfig, ConnectionError, ConnectionEvent, ConnectionState, DeviceError,
    DeviceErrorKind, DeviceId, GraphOutput, InputCallback, InputClock, InputConnection,
    InputDevice, InputTime, OutputCallback, OutputClock, OutputConnection, OutputDevice, Reporter,
    StopError, Stream, StreamConfig, TestDevice,
};
use tutti_rt_lock::Mutex;

const SPEAKERS: NodeKey = NodeKey::new(1);

/// The devices that are listed, which a test changes.
type DeviceList = Arc<Mutex<Vec<TestDevice>>>;

struct TestApp {
    connection: OutputConnection<f32>,
    devices: DeviceList,
    /// How often the list was read.
    search_count: Arc<Mutex<usize>>,
    now: Instant,
    // Dropped after `connection`, which holds the renderer.
    _graph: Graph<f32>,
}

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn device(name: &str) -> TestDevice {
    TestDevice::new(name)
}

fn start_app(devices: &[&TestDevice], config: ConnectionConfig) -> TestApp {
    let speakers = GraphOutput::new(SPEAKERS, ChannelMap::STEREO);
    start_app_with_outputs(devices, config, &[speakers])
}

fn start_app_with_outputs(
    devices: &[&TestDevice],
    config: ConnectionConfig,
    outputs: &[GraphOutput],
) -> TestApp {
    let mut parts = Graph::<f32>::builder().build().unwrap();
    for output in outputs {
        parts.graph.add_output(output.key, output.channels).unwrap();
    }
    parts.graph.commit().unwrap();
    let device_list: DeviceList = Arc::new(Mutex::new(devices.iter().copied().cloned().collect()));
    let search_count = Arc::new(Mutex::new(0));
    let (listed, counted) = (Arc::clone(&device_list), Arc::clone(&search_count));
    let find_devices = move |_: Option<&DeviceId>| {
        *counted.lock() += 1;
        listed.lock().clone()
    };
    let outputs = outputs.to_vec();
    TestApp {
        connection: OutputConnection::new(parts.renderer, outputs, config, find_devices),
        devices: device_list,
        search_count,
        now: Instant::now(),
        _graph: parts.graph,
    }
}

impl TestApp {
    /// Lets `time` pass, in which the connection is polled when it asks to be and `playing_devices`
    /// ask for sound all the time. Returns what happened.
    fn run(&mut self, time: Duration, playing_devices: &[&TestDevice]) -> Vec<String> {
        let end = self.now + time;
        let mut events = Vec::new();
        // Bounded, so that a connection that never waits fails the test.
        for _ in 0..100_000 {
            let next = self.connection.poll(self.now);
            while let Some(event) = self.connection.next_event() {
                events.push(match event {
                    ConnectionEvent::Opened(device) => format!("opened {}", device.name),
                    ConnectionEvent::Running => "running".into(),
                    ConnectionEvent::WaitingForUser(device) => format!("waiting {}", device.name),
                    // Tests of the list read it themselves.
                    ConnectionEvent::DevicesChanged => continue,
                    ConnectionEvent::NotOpened { name, .. } => format!("not {name}"),
                    ConnectionEvent::Lost { error, .. } => format!("lost: {error}"),
                    ConnectionEvent::Notice(error) => format!("notice: {error}"),
                    ConnectionEvent::Ended { error, .. } => format!("ended: {error}"),
                    _ => unreachable!(),
                });
            }
            let Some(next) = next else { return events };
            assert!(next >= self.now);
            if next > end {
                self.now = end;
                return events;
            }
            let passed = next - self.now;
            self.now = next;
            for device in playing_devices {
                let frames = (passed.as_secs_f64() * 48_000.0) as usize;
                device.render(frames);
            }
        }
        panic!("it asks to be polled all the time");
    }

    fn set_devices(&self, devices: &[&TestDevice]) {
        *self.devices.lock() = devices.iter().copied().cloned().collect();
    }

    fn device_name(&self) -> Option<&str> {
        self.connection.device().map(|device| &*device.name)
    }

    fn search_count(&self) -> usize {
        *self.search_count.lock()
    }
}

#[test]
fn it_opens_the_best_device_and_starts_it_at_the_next_poll() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    assert_eq!(app.connection.poll(app.now), Some(app.now));
    let opened = app.connection.next_event();
    let Some(ConnectionEvent::Opened(open)) = opened else {
        panic!("{opened:?}");
    };
    assert_eq!((&*open.name, open.id), ("a", Some(a.id())));
    assert_eq!(open.config.buffer_size, Some(Samples::new(512)));
    // Still silent, so that the app can send the graph its first patch.
    assert_eq!((app.connection.next_event(), a.render(1)), (None, None));
    assert_eq!(app.run(ms(1), &[]), ["running"]);
    assert!(a.render(1).is_some());
    assert_eq!(b.open_count(), 0);
}

#[test]
fn the_next_device_plays_if_the_best_is_in_use_and_the_sound_is_left_alone() {
    let (a, b) = (device("a"), device("b"));
    a.refuse_to_open(DeviceErrorKind::Busy);
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    assert_eq!(app.run(ms(10), &[&b]), ["not a", "opened b", "running"]);
    // It would open now, but a try could interrupt the sound for nothing.
    a.refuse_to_open(None);
    assert_eq!(app.run(ms(20_000), &[&b]), [""; 0]);
    // At the start, and every two seconds.
    assert_eq!(app.search_count(), 11);
    // Until it was gone and is back.
    app.set_devices(&[&b]);
    assert_eq!(app.run(ms(2_000), &[&b]), [""; 0]);
    app.set_devices(&[&a, &b]);
    assert_eq!(app.run(ms(2_100), &[&a, &b]), ["opened a", "running"]);
}

#[test]
fn a_reopen_tries_a_device_that_did_not_open_again() {
    let (a, b) = (device("a"), device("b"));
    a.refuse_to_open(DeviceErrorKind::Busy);
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    app.run(ms(10), &[&b]);
    a.refuse_to_open(None);
    app.connection.reopen(app.now);
    assert_eq!(app.run(ms(50), &[&a, &b]), ["opened a", "running"]);
}

#[test]
fn a_better_device_that_is_plugged_in_plays_from_where_the_sound_ended() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&b], ConnectionConfig::new());
    let clock = app.connection.clock();
    app.run(ms(3_000), &[&b]);
    app.set_devices(&[&a, &b]);
    let events = app.run(ms(1_500), &[&b]);
    // It leaves no earlier than the sound has faded out.
    assert_eq!(events, ["opened a", "running"]);
    let frame = clock.rendered();
    assert!(clock.status().unwrap().callbacks == 0 && frame > Frame::new(48_000));
    a.render(480).unwrap();
    assert_eq!(clock.rendered(), Frame::new(frame.get() + 480));
    assert_eq!(app.device_name(), Some("a"));
}

#[test]
fn a_device_that_never_fades_out_is_left_in_the_end() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&b], ConnectionConfig::new());
    app.run(ms(100), &[&b]);
    app.set_devices(&[&a, &b]);
    app.connection.reopen(app.now);
    // `b` asks for nothing any more.
    assert_eq!(app.run(ms(490), &[]), [""; 0]);
    assert_eq!(app.run(ms(20), &[]), ["opened a", "running"]);
}

#[test]
fn a_device_that_plays_goes_on_if_it_is_not_listed() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&b], ConnectionConfig::new());
    app.run(ms(10), &[&b]);
    // As ASIO, which lists no driver while one is in use, or only others.
    app.set_devices(&[]);
    assert_eq!(app.run(ms(5_000), &[&b]), [""; 0]);
    app.set_devices(&[&a]);
    assert_eq!(app.run(ms(5_000), &[&b]), [""; 0]);
}

#[test]
fn an_unplugged_device_is_replaced_at_once_and_comes_back() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    app.run(ms(10_000), &[&a]);
    // The system still lists it for a while.
    a.unplug();
    let lost = "lost: the device failed";
    let events = app.run(ms(100), &[&b]);
    assert_eq!(events, [lost, "not a", "opened b", "running"]);
    app.set_devices(&[&b]);
    assert_eq!(app.run(ms(3_000), &[&b]), [""; 0]);
    a.plug_in();
    app.set_devices(&[&a, &b]);
    assert_eq!(app.run(ms(2_100), &[&a, &b]), ["opened a", "running"]);
}

#[test]
fn a_device_whose_settings_changed_is_opened_again_at_once() {
    let a = device("a");
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(10_000), &[&a]);
    a.report_error(DeviceErrorKind::Invalidated);
    let events = app.run(ms(60), &[&a]);
    assert_eq!(events, ["lost: the device failed", "opened a", "running"]);
}

#[test]
fn without_a_device_it_waits_longer_each_time() {
    let a = device("a");
    a.refuse_to_open(DeviceErrorKind::Busy);
    let mut app = start_app(&[&a], ConnectionConfig::new());
    let clock = app.connection.clock();
    let start = app.now;
    let mut tries = Vec::new();
    for _ in 0..4_000 {
        // Each try is a change of the reason, to see when it is.
        let kinds = [DeviceErrorKind::Busy, DeviceErrorKind::Other];
        a.refuse_to_open(kinds[tries.len() % 2]);
        if !app.run(ms(10), &[]).is_empty() {
            tries.push((app.now - start).as_millis() / 1_000);
        }
    }
    // After 1, 2, 4, 8 and 8 seconds.
    assert_eq!(tries, [0, 1, 3, 7, 15, 23, 31, 39]);
    assert!(clock.status().is_none() && clock.frame_at(app.now).is_none());
    assert_eq!(clock.earliest_frame(Samples::new(5)), Frame::new(5));

    // A new device does not wait for the next try.
    let b = device("b");
    app.set_devices(&[&a, &b]);
    assert_eq!(app.run(ms(2_000), &[&b]), ["not a", "opened b", "running"]);
}

#[test]
fn a_device_that_is_lost_again_and_again_is_not_opened_all_the_time() {
    let a = device("a");
    let mut app = start_app(&[&a], ConnectionConfig::new());
    for _ in 0..3_000 {
        app.run(ms(10), &[&a]);
        a.report_error(DeviceErrorKind::Invalidated);
    }
    // At 0, again at once, and then at 1, 3, 7, 15 and 23 seconds.
    assert_eq!(a.open_count(), 7);
}

#[test]
fn a_device_that_does_not_start_is_no_device() {
    let (a, b) = (device("a"), device("b"));
    a.refuse_to_play(DeviceErrorKind::Other);
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    let lost = "lost: the device failed";
    let events = app.run(ms(10), &[&b]);
    assert_eq!(events, ["opened a", lost, "opened b", "running"]);
    assert_eq!(a.open_count(), 1);
}

#[test]
fn a_reason_is_reported_again_after_a_device_ran() {
    let a = device("a");
    let mut app = start_app(&[&a], ConnectionConfig::new());
    for _ in 0..2 {
        app.run(ms(10_000), &[&a]);
        a.drop_callbacks();
        let events = app.run(ms(60), &[&a]);
        assert_eq!(events, ["lost: the device failed", "opened a", "running"]);
    }
}

#[test]
fn a_reason_is_reported_once() {
    let mut app = start_app(&[], ConnectionConfig::new());
    assert_eq!(app.run(ms(10_000), &[]), ["lost: there is no device"]);
    let a = device("a").with_channels(ChannelMap::MONO);
    app.set_devices(&[&a]);
    let reason = "lost: the device has 1 channels, which do not fit the graph's 2";
    assert_eq!(app.run(ms(10_000), &[]), [reason]);
}

#[test]
fn a_device_that_stops_asking_is_lost() {
    let a = device("a");
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(5_000), &[&a]);
    assert_eq!(app.run(ms(1_900), &[]), [""; 0]);
    let events = app.run(ms(200), &[]);
    assert_eq!(
        events,
        ["lost: the device has stopped", "opened a", "running"]
    );
}

#[test]
fn a_notice_does_not_interrupt() {
    let a = device("a");
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(10), &[&a]);
    a.report_error(DeviceErrorKind::Moved);
    let events = app.run(ms(100), &[&a]);
    assert_eq!(events, ["notice: the sound moved to another device"]);
}

#[test]
fn the_configuration_decides_how_a_device_is_opened() {
    let rate = SampleRate::HZ_96000;
    let a = device("a")
        .with_sample_rates([rate])
        .with_channels(ChannelMap::from(SoundSystem::Quad));
    let config = ConnectionConfig::new()
        .buffer_size(Samples::new(100))
        .channels([2, 3]);
    let mut app = start_app(&[&a], config.clone());
    app.run(ms(10), &[&a]);
    let open = a.opened_output_config().unwrap();
    // 100 frames of the graph at 48 kHz.
    assert_eq!(open.buffer_size, Some(Samples::new(200)));
    assert_eq!(open.sample_rate, rate);

    // A correction of the delay needs no other stream.
    let later = config.clone().latency_offset(Seconds::new(0.01));
    app.connection.set_config(later.clone(), app.now);
    assert_eq!(app.run(ms(100), &[&a]), [""; 0]);
    let latency = app.connection.clock().status().unwrap().latency.unwrap();
    assert!(latency >= ms(10));

    app.connection
        .set_config(later.exact_sample_rate(), app.now);
    let reason = "lost: the device has 96000 Hz, and the graph 48000 Hz";
    assert_eq!(app.run(ms(100), &[&a]), [reason]);
}

#[test]
fn the_best_output_that_the_device_has_the_channels_for_plays() {
    let surround = ChannelMap::from(SoundSystem::Surround51);
    let surround = GraphOutput::new(NodeKey::new(1), surround);
    let stereo = GraphOutput::new(NodeKey::new(2), ChannelMap::STEREO);
    let a = device("a");
    let mut app = start_app_with_outputs(&[&a], ConnectionConfig::new(), &[surround, stereo]);
    app.run(ms(100), &[&a]);
    // The stereo output exists, so nothing is without a sound.
    assert_eq!(app.connection.clock().status().unwrap().unrouted, 0);
    let chosen = ConnectionConfig::new().channels([0, 1]);
    let mut app = start_app_with_outputs(&[&a], chosen.clone(), &[surround, stereo]);
    assert_eq!(app.run(ms(100), &[&a]), ["opened a", "running"]);
    let mut app = start_app_with_outputs(&[&a], chosen, &[surround]);
    assert!(app.run(ms(100), &[&a])[0].starts_with("lost: the device has 2 channels"));
    let mut app = start_app_with_outputs(&[&a], ConnectionConfig::new(), &[surround]);
    let reason = "lost: the device has 2 channels, which do not fit the graph's 6";
    assert_eq!(app.run(ms(100), &[&a]), [reason]);
}

#[test]
fn stop_gives_the_renderer_back() {
    let a = device("a");
    let mut first = start_app(&[&a], ConnectionConfig::new());
    first.run(ms(100), &[&a]);
    let clock = first.connection.clock();
    let rendered = clock.rendered();
    let renderer = first.connection.stop().unwrap();
    assert_eq!(Frame::new(renderer.frames_rendered()), rendered);
    assert!(a.opened_output_config().is_none() && clock.status().is_none());

    // A connection with that renderer goes on from there.
    let speakers = GraphOutput::new(SPEAKERS, ChannelMap::STEREO);
    let next = OutputConnection::new(
        renderer,
        [speakers],
        ConnectionConfig::new(),
        |_: Option<&DeviceId>| Vec::<TestDevice>::new(),
    );
    assert_eq!(next.clock().rendered(), rendered);

    let second = start_app(&[&a], ConnectionConfig::new());
    assert!(second.connection.stop().is_ok());
}

/// What is heard comes after what is rendered by the latency of the device, from the first frame on.
#[test]
fn the_clock_says_which_frame_is_heard() {
    // The device stands still, but real time passes while the clock is read. It is less than this.
    let assert_heard = |clock: &OutputClock, frame: u64| {
        let heard = clock.heard().get();
        assert!(
            (frame..frame + 2_400).contains(&heard),
            "{heard} at {frame}"
        );
        assert!(clock.heard() <= clock.rendered());
    };
    let a = device("a").with_latency(ms(300));
    let mut app = start_app(&[&a], ConnectionConfig::new());
    let clock = app.connection.clock();
    assert_eq!(clock.heard(), Frame::ZERO, "no device");
    app.run(ms(0), &[]);
    a.render(4_800);
    assert_eq!(clock.heard(), Frame::ZERO, "all is on its way");
    a.render(9_600);
    a.render(4_800);
    assert_eq!(clock.rendered(), Frame::new(19_200));
    assert_heard(&clock, 4_800);
    a.advance(ms(100));
    assert_heard(&clock, 9_600);
    // The device asks for nothing more, and so nothing after the last frame is heard.
    a.advance(ms(1_000));
    assert_eq!(clock.heard(), Frame::new(19_200));

    // The next device goes on with the frame after the last one that the first has rendered.
    let b = device("b").with_latency(ms(300));
    app.set_devices(&[&b]);
    a.unplug();
    app.run(ms(0), &[]);
    let start = clock.rendered();
    assert_eq!(clock.heard(), start);
    b.render(4_800);
    assert_eq!(clock.heard(), start);
    b.render(14_400);
    assert_heard(&clock, start.get() + 4_800);

    drop(app);
    assert!(clock.status().is_none());
    assert_eq!(clock.heard(), clock.rendered(), "it would go on from there");
}

/// The device goes on while the sound fades out.
#[test]
fn the_clock_is_at_the_last_frame_after_stop() {
    let a = device("a");
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(100), &[&a]);
    let clock = app.connection.clock();
    let before = clock.rendered();
    let is_over = Arc::new(AtomicBool::new(false));
    let (ends, playing_device) = (Arc::clone(&is_over), a.clone());
    let thread = thread::spawn(move || {
        while !ends.load(Relaxed) {
            playing_device.render(48);
            thread::sleep(ms(1));
        }
    });
    let renderer = app.connection.stop().unwrap();
    is_over.store(true, Relaxed);
    thread.join().unwrap();
    let rendered = Frame::new(renderer.frames_rendered());
    assert!(rendered > before);
    assert_eq!(clock.rendered(), rendered);
}

/// Opening the next device can take seconds.
#[test]
fn a_loss_is_told_before_the_next_device_is_opened() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    app.run(ms(100), &[&a]);
    a.unplug();
    assert_eq!(app.connection.poll(app.now), Some(app.now));
    let event = app.connection.next_event();
    assert!(matches!(event, Some(ConnectionEvent::Lost { .. })));
    assert!(app.connection.device().is_none() && b.open_count() == 0);
    assert!(app.connection.poll(app.now).is_some());
    assert_eq!(b.open_count(), 1);
}

/// It would differ from itself, and open the device again each time.
#[test]
fn an_offset_that_is_no_number_changes_nothing() {
    let none = ConnectionConfig::new();
    for offset in [f64::NAN, f64::INFINITY] {
        assert_eq!(none.clone().latency_offset(Seconds::new(offset)), none);
    }
}

#[test]
fn a_clock_does_not_keep_a_device_open() {
    let a = device("a");
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(100), &[&a]);
    let clock = app.connection.clock();
    let rendered = clock.rendered();
    assert!(rendered > Frame::new(0));
    drop(app);
    assert!(a.opened_output_config().is_none() && clock.status().is_none());
    assert_eq!(clock.rendered(), rendered, "it does not go back");
}

#[test]
fn a_backend_that_keeps_the_graph_ends_the_connection() {
    let a = device("a");
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(100), &[&a]);
    let clock = app.connection.clock();
    let rendered = clock.rendered();
    assert!(rendered > Frame::new(0));
    a.keep_callbacks();
    a.unplug();
    let events = app.run(ms(100), &[]);
    assert_eq!(events, ["ended: the system did not close the device"]);
    assert_eq!(app.connection.poll(app.now), None);
    assert_eq!(clock.rendered(), rendered);
    assert_eq!(app.connection.stop().unwrap_err(), StopError::NotReturned);
}

/// The loop that the documentation shows: it reads the events only after a poll that asks for one
/// more.
#[test]
fn a_loop_that_ends_with_the_connection_reads_why() {
    let a = device("a").with_latency(ms(10));
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(100), &[&a]);
    let clock = app.connection.clock();
    a.keep_callbacks();
    a.unplug();
    let mut last = None;
    while app.connection.poll(app.now).is_some() {
        while let Some(event) = app.connection.next_event() {
            last = Some(event);
        }
    }
    let Some(ConnectionEvent::Ended {
        error,
        unheard_frames,
    }) = last
    else {
        panic!("{last:?}");
    };
    assert_eq!(error, ConnectionError::NotClosed);
    // What was on its way to the device goes with it.
    assert!(
        unheard_frames.start < unheard_frames.end && unheard_frames.end == clock.rendered(),
        "{unheard_frames:?}"
    );
}

#[test]
fn a_better_device_that_never_asks_gives_way() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    app.run(ms(60_000), &[&b]);
    assert_eq!(
        (app.device_name(), a.open_count(), b.open_count()),
        (Some("b"), 1, 1)
    );
}

#[test]
fn a_device_that_waits_for_the_user_is_not_given_up() {
    let (a, b) = (device("a"), device("b"));
    a.set_waiting_for_user(true);
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    assert!(!app.connection.is_waiting_for_user());
    assert_eq!(app.run(ms(60_000), &[]), ["opened a", "waiting a"]);
    assert!(app.connection.is_waiting_for_user());
    assert!(matches!(
        app.connection.state(),
        ConnectionState::WaitingForUser(device) if device.name == "a"
    ));

    // The click. The next poll starts the sound.
    a.set_waiting_for_user(false);
    assert_eq!(app.run(ms(100), &[]), ["running"]);
    assert!(!app.connection.is_waiting_for_user());
    assert!(matches!(
        app.connection.state(),
        ConnectionState::Running(_)
    ));
    assert!(a.render(4).is_some());

    // From here on it can stall. It is opened once more, since it has worked.
    app.run(ms(5_000), &[&b]);
    assert_eq!((app.device_name(), a.open_count()), (Some("b"), 2));
}

#[test]
fn waiting_for_the_user_does_not_count_towards_a_stall() {
    let a = device("a");
    a.set_waiting_for_user(true);
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(10_000), &[]);
    a.set_waiting_for_user(false);
    app.run(ms(1_500), &[]);
    assert_eq!(a.open_count(), 1);
}

#[test]
fn a_click_during_the_fade_does_not_bring_the_sound_back() {
    let (a, b) = (device("a"), device("b"));
    a.set_waiting_for_user(true);
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(1_000), &[]);
    app.devices.lock().insert(0, b.clone());
    app.connection.reopen(app.now);
    a.set_waiting_for_user(false);
    // Much less than the longest time that a fade may take.
    app.run(ms(100), &[&a, &b]);
    assert_eq!(app.device_name(), Some("b"));
}

#[test]
fn a_device_that_waits_for_the_user_can_be_closed() {
    let (a, b) = (device("a"), device("b"));
    a.set_waiting_for_user(true);
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(1_000), &[]);
    app.devices.lock().insert(0, b.clone());
    app.connection.reopen(app.now);
    app.run(ms(1_000), &[&b]);
    assert_eq!(app.device_name(), Some("b"));
    assert!(!app.connection.is_waiting_for_user());
}

#[test]
fn devices_that_never_ask_do_not_delay_one_that_works() {
    let (a, b, c) = (device("a"), device("b"), device("c"));
    let mut app = start_app(&[&a, &b, &c], ConnectionConfig::new());
    // Two seconds for each.
    app.run(ms(4_500), &[&c]);
    assert_eq!(
        (app.device_name(), a.open_count(), b.open_count()),
        (Some("c"), 1, 1)
    );
    app.run(ms(60_000), &[&c]);
    assert_eq!((a.open_count(), b.open_count(), c.open_count()), (1, 1, 1));
}

#[test]
fn a_device_that_is_lost_twice_comes_back() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    app.run(ms(20_000), &[&a]);
    a.report_error(DeviceErrorKind::Invalidated);
    app.run(ms(3_000), &[&a]);
    a.report_error(DeviceErrorKind::Invalidated);
    let events = app.run(ms(100), &[&b]);
    assert_eq!(events, ["lost: the device failed", "opened b", "running"]);
    assert_eq!(app.run(ms(3_000), &[&a, &b]), ["opened a", "running"]);
}

/// As a system that reports a change of the settings twice.
#[test]
fn a_device_that_is_lost_again_before_it_plays_comes_back() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    app.run(ms(20_000), &[&a]);
    a.report_error(DeviceErrorKind::Invalidated);
    // It is open again, and does not run yet.
    app.connection.poll(app.now).unwrap();
    app.connection.poll(app.now).unwrap();
    assert_eq!((app.device_name(), a.open_count()), (Some("a"), 2));
    a.report_error(DeviceErrorKind::Invalidated);
    app.run(ms(100), &[&b]);
    assert_eq!(app.device_name(), Some("b"));
    assert_eq!(app.run(ms(3_000), &[&a, &b]), ["opened a", "running"]);
}

#[test]
fn a_device_that_was_in_use_before_it_worked_is_opened_again_at_once() {
    let (a, b) = (device("a"), device("b"));
    a.refuse_to_open(DeviceErrorKind::Busy);
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(14_000), &[]);
    a.refuse_to_open(None);
    app.run(ms(4_000), &[&a]);
    assert_eq!(app.device_name(), Some("a"));
    app.set_devices(&[&a, &b]);
    a.report_error(DeviceErrorKind::Invalidated);
    let events = app.run(ms(60), &[&a, &b]);
    assert_eq!(events, ["lost: the device failed", "opened a", "running"]);
    // After the next loss it waits for one second, and not for eight.
    app.set_devices(&[&a]);
    a.report_error(DeviceErrorKind::Invalidated);
    assert_eq!(app.run(ms(900), &[&a]), ["lost: the device failed"]);
    assert_eq!(app.run(ms(200), &[&a]), ["opened a", "running"]);
}

#[test]
fn a_better_device_that_was_in_use_goes_before_a_new_one() {
    let (a, b) = (device("a"), device("b"));
    a.refuse_to_open(DeviceErrorKind::Busy);
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(6_900), &[]);
    a.refuse_to_open(None);
    app.set_devices(&[&a, &b]);
    app.run(ms(1_000), &[&a, &b]);
    assert_eq!((app.device_name(), b.open_count()), (Some("a"), 0));
}

#[test]
fn a_device_that_is_back_interrupts_no_other_one_later() {
    let (a, b, c) = (device("a"), device("b"), device("c"));
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    app.run(ms(10_000), &[&a]);
    a.report_error(DeviceErrorKind::Invalidated);
    app.run(ms(1_000), &[&a]);
    app.set_devices(&[&c, &a, &b]);
    app.run(ms(2_500), &[&a, &c]);
    assert_eq!(app.device_name(), Some("c"));
    a.refuse_to_open(DeviceErrorKind::Busy);
    c.unplug();
    app.set_devices(&[&a, &b]);
    app.run(ms(20_000), &[&b]);
    assert_eq!((app.device_name(), b.open_count()), (Some("b"), 1));
}

#[test]
fn a_device_that_never_lasts_leaves_the_next_one_alone() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    for _ in 0..1_200 {
        app.run(ms(100), &[&a, &b]);
        if app.device_name() == Some("a") {
            a.report_error(DeviceErrorKind::Invalidated);
        }
    }
    // At once again after the first time, and then until the third failure.
    assert_eq!((app.device_name(), a.open_count()), (Some("b"), 4));
}

#[test]
fn a_device_that_is_lost_before_it_plays_did_not_work() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&b], ConnectionConfig::new());
    app.run(ms(1_000), &[&b]);
    app.set_devices(&[&a, &b]);
    while app.device_name() != Some("a") {
        app.connection.poll(app.now).unwrap();
        b.render(480);
        app.now += ms(10);
    }
    a.report_error(DeviceErrorKind::Invalidated);
    a.refuse_to_open(DeviceErrorKind::Busy);
    app.run(ms(20_000), &[&b]);
    assert_eq!((app.device_name(), b.open_count()), (Some("b"), 2));
}

/// As ASIO, which does not list a driver that is in use.
#[test]
fn a_device_that_is_not_listed_while_it_plays_is_not_opened_all_the_time() {
    let a = device("a");
    let mut app = start_app(&[&a], ConnectionConfig::new());
    let other = device("other").with_channels(ChannelMap::MONO);
    let end = app.now + ms(60_000);
    while app.now < end {
        app.run(ms(100), &[&a]);
        if app.device_name().is_some() {
            app.set_devices(&[&other]);
            app.run(ms(2_500), &[&a]);
            app.set_devices(&[&a]);
            a.report_error(DeviceErrorKind::Invalidated);
        }
    }
    // It waits up to 8 seconds between them. Without that it would be opened 23 times.
    assert!(a.open_count() <= 10, "{}", a.open_count());
}

#[test]
fn a_device_that_does_not_start_is_lost_each_time() {
    let a = device("a");
    a.refuse_to_play(DeviceErrorKind::Other);
    let mut app = start_app(&[&a], ConnectionConfig::new());
    let events = app.run(ms(1_500), &[]);
    let lost = "lost: the device failed";
    assert_eq!(events, ["opened a", lost, "opened a", lost]);
}

#[test]
fn only_a_better_device_is_reported_as_not_opened() {
    let (a, b) = (device("a"), device("b"));
    a.refuse_to_open(DeviceErrorKind::Busy);
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(10), &[]);
    app.set_devices(&[&b, &a]);
    assert_eq!(app.run(ms(2_000), &[&b]), ["opened b", "running"]);
}

#[test]
fn the_reason_is_that_of_the_best_device() {
    let (a, b) = (device("a"), device("b").with_channels(ChannelMap::MONO));
    a.refuse_to_open(DeviceErrorKind::Busy);
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    assert_eq!(app.run(ms(40_000), &[]), ["lost: the device failed"]);

    // Also if the other one is tried at other times.
    let mut app = start_app(&[&a], ConnectionConfig::new());
    assert_eq!(app.run(ms(1_500), &[]), ["lost: the device failed"]);
    app.set_devices(&[&a, &b]);
    assert_eq!(app.run(ms(40_000), &[]), [""; 0]);
}

#[test]
fn a_device_that_was_unplugged_for_a_moment_comes_back() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    app.run(ms(10_000), &[&a]);
    a.unplug();
    app.run(ms(100), &[&b]);
    assert_eq!(app.device_name(), Some("b"));
    // Before the next look, so the list never was without it.
    a.plug_in();
    assert_eq!(app.run(ms(2_100), &[&a, &b]), ["opened a", "running"]);
}

#[test]
fn a_device_that_stays_lost_interrupts_the_next_one_once() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    app.run(ms(10_000), &[&a]);
    // It stays in the list.
    a.unplug();
    app.run(ms(60_000), &[&b]);
    assert_eq!((app.device_name(), b.open_count()), (Some("b"), 2));
}

#[test]
fn failures_from_before_a_device_worked_do_not_count() {
    let (a, b) = (device("a"), device("b"));
    a.refuse_to_open(DeviceErrorKind::Busy);
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(30_000), &[]);
    a.refuse_to_open(None);
    app.run(ms(20_000), &[&a]);
    app.set_devices(&[&a, &b]);
    for _ in 0..2 {
        a.report_error(DeviceErrorKind::Invalidated);
        let events = app.run(ms(9_000), &[&a]);
        assert_eq!(events, ["lost: the device failed", "opened a", "running"]);
    }
}

#[test]
fn a_list_that_is_empty_for_a_moment_does_not_interrupt() {
    let (a, b) = (device("a"), device("b"));
    a.refuse_to_open(DeviceErrorKind::Busy);
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    app.run(ms(10), &[&b]);
    app.set_devices(&[]);
    app.run(ms(2_000), &[&b]);
    app.set_devices(&[&a, &b]);
    assert_eq!(app.run(ms(10_000), &[&b]), [""; 0]);
}

#[test]
fn a_change_before_the_device_runs_opens_it_again() {
    let a = device("a");
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.connection.poll(app.now).unwrap();
    let config = ConnectionConfig::new().buffer_size(Samples::new(64));
    app.connection.set_config(config, app.now);
    assert_eq!(app.run(ms(10), &[&a]), ["opened a", "opened a", "running"]);
    let size = a.opened_output_config().unwrap().buffer_size;
    assert_eq!(size, Some(Samples::new(64)));
}

#[test]
fn a_device_with_a_long_buffer_is_not_lost() {
    let a = device("a");
    let config = ConnectionConfig::new().buffer_size(Samples::new(144_000));
    let mut app = start_app(&[&a], config);
    app.run(ms(10), &[]);
    a.render(144_000).unwrap();
    // The next call is due after three seconds.
    assert_eq!(app.run(ms(3_000), &[]), [""; 0]);
}

#[test]
fn a_correction_of_the_delay_holds_from_the_start() {
    let a = device("a").with_latency(ms(5));
    let config = ConnectionConfig::new().latency_offset(Seconds::new(0.1));
    let mut app = start_app(&[&a], config);
    app.run(ms(100), &[&a]);
    let latency = app.connection.clock().status().unwrap().latency;
    assert_eq!(latency, Some(ms(105)));
}

#[test]
fn the_end_waits_for_the_fade() {
    let a = device("a");
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(100), &[&a]);
    let before = app.connection.clock().rendered().get();
    let playing = a.clone();
    let thread = thread::spawn(move || {
        while playing.render(50).is_some() {
            thread::sleep(ms(1));
        }
    });
    let renderer = app.connection.stop().unwrap();
    thread.join().unwrap();
    // It ends with the 5 ms of the fade, and not where a buffer of 50 frames does.
    let rendered = renderer.frames_rendered() - before;
    assert!(rendered >= 240 && rendered % 50 == 40, "{rendered}");
}

/// A [`TestDevice`] as some backends are: without an id, with stereo unless it is asked for more, and
/// slow to start and to close.
#[derive(Clone)]
struct QuirkyDevice {
    device: TestDevice,
    id: Option<DeviceId>,
    /// What reads the time while the device starts and closes.
    clock: Arc<Mutex<Option<OutputClock>>>,
    should_panic: Arc<AtomicBool>,
}

impl QuirkyDevice {
    fn new(device: &TestDevice) -> Self {
        Self {
            device: device.clone(),
            id: None,
            clock: Arc::default(),
            should_panic: Arc::default(),
        }
    }
}

struct QuirkyStream {
    stream: Box<dyn Stream>,
    clock: Arc<Mutex<Option<OutputClock>>>,
    should_panic: Arc<AtomicBool>,
}

impl QuirkyStream {
    /// Another thread gets an answer from the clock while the device is busy.
    fn read_clock(&self) {
        let Some(clock) = self.clock.lock().clone() else {
            return;
        };
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(clock.rendered()));
        let answer = receiver.recv_timeout(ms(5_000));
        assert!(answer.is_ok_and(|frame| frame == Frame::new(4_800)));
    }
}

impl Stream for QuirkyStream {
    fn play(&self) -> Result<(), DeviceError> {
        assert!(!self.should_panic.load(Relaxed), "the backend panics");
        self.read_clock();
        self.stream.play()
    }

    fn pause(&self) -> Result<(), DeviceError> {
        self.stream.pause()
    }

    fn now(&self) -> Duration {
        self.stream.now()
    }
}

impl Drop for QuirkyStream {
    fn drop(&mut self) {
        // Not a second one while it unwinds, which would abort.
        let is_first = !thread::panicking();
        assert!(
            !(is_first && self.should_panic.load(Relaxed)),
            "the backend panics"
        );
        self.read_clock();
    }
}

impl fmt::Display for QuirkyDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.device.fmt(f)
    }
}

impl OutputDevice for QuirkyDevice {
    fn output_id(&self) -> Option<DeviceId> {
        self.id.clone()
    }

    fn output_config(&self, rate: Option<SampleRate>) -> Result<StreamConfig, DeviceError> {
        let config = self.device.output_config(rate)?;
        Ok(StreamConfig {
            channels: ChannelMap::STEREO,
            ..config
        })
    }

    fn open_output<F: Float>(
        &self,
        config: StreamConfig,
        callback: OutputCallback<F>,
        reporter: Reporter,
    ) -> Result<Box<dyn Stream>, DeviceError> {
        let stream = self.device.open_output(config, callback, reporter)?;
        Ok(Box::new(QuirkyStream {
            stream,
            clock: Arc::clone(&self.clock),
            should_panic: Arc::clone(&self.should_panic),
        }))
    }
}

fn device_list(devices: &[&QuirkyDevice]) -> Arc<Mutex<Vec<QuirkyDevice>>> {
    Arc::new(Mutex::new(devices.iter().copied().cloned().collect()))
}

/// A connection to `devices`, which are quirky, and its graph.
fn connect_quirky(
    devices: Arc<Mutex<Vec<QuirkyDevice>>>,
    config: ConnectionConfig,
) -> (OutputConnection<f32>, Graph<f32>) {
    let mut parts = Graph::<f32>::builder().build().unwrap();
    parts
        .graph
        .add_output(SPEAKERS, ChannelMap::STEREO)
        .unwrap();
    parts.graph.commit().unwrap();
    let speakers = GraphOutput::new(SPEAKERS, ChannelMap::STEREO);
    let find_devices = move |_: Option<&DeviceId>| devices.lock().clone();
    let connection = OutputConnection::new(parts.renderer, [speakers], config, find_devices);
    (connection, parts.graph)
}

#[test]
fn a_clock_does_not_wait_for_a_device() {
    let (a, b) = (
        QuirkyDevice::new(&device("a")),
        QuirkyDevice::new(&device("b")),
    );
    let (mut connection, _graph) = connect_quirky(device_list(&[&a, &b]), ConnectionConfig::new());
    let now = Instant::now();
    connection.poll(now).unwrap();
    connection.poll(now).unwrap();
    a.device.render(4_800).unwrap();
    for device in [&a, &b] {
        *device.clock.lock() = Some(connection.clock());
    }
    // The close of one, the start of the next and its close.
    a.device.unplug();
    connection.poll(now).unwrap();
    connection.poll(now).unwrap();
    assert_eq!(connection.device().unwrap().name, "b");
    connection.stop().unwrap();
}

#[test]
fn devices_with_one_name_and_no_id_are_two() {
    let (a, b) = (device("USB"), device("USB"));
    a.refuse_to_open(DeviceErrorKind::Busy);
    let devices = [&QuirkyDevice::new(&a), &QuirkyDevice::new(&b)];
    let (mut connection, _graph) = connect_quirky(device_list(&devices), ConnectionConfig::new());
    connection.poll(Instant::now()).unwrap();
    assert!(b.opened_output_config().is_some());
}

/// The second becomes the first when that is gone.
#[test]
fn a_better_device_is_found_after_one_with_the_same_name_is_gone() {
    let (a, b, c) = (device("USB"), device("USB"), device("c"));
    a.refuse_to_open(DeviceErrorKind::Busy);
    let (first, second, third) = (
        QuirkyDevice::new(&a),
        QuirkyDevice::new(&b),
        QuirkyDevice::new(&c),
    );
    let list = device_list(&[&first, &second]);
    let (mut connection, _graph) = connect_quirky(Arc::clone(&list), ConnectionConfig::new());
    let now = Instant::now();
    for passed in 0..60 {
        if passed == 10 {
            *list.lock() = vec![third.clone(), second.clone()];
        }
        connection.poll(now + ms(100) * passed).unwrap();
        b.render(4_800);
        c.render(4_800);
    }
    assert!(c.opened_output_config().is_some());
}

/// A backend whose stream panics when it starts, in an app that catches that.
#[test]
fn a_panic_of_a_backend_ends_the_connection() {
    let a = QuirkyDevice::new(&device("a"));
    let (mut connection, _graph) = connect_quirky(device_list(&[&a]), ConnectionConfig::new());
    let now = Instant::now();
    connection.poll(now).unwrap();
    a.should_panic.store(true, Relaxed);
    let panic = catch_unwind(AssertUnwindSafe(|| connection.poll(now)));
    assert!(panic.is_err());
    assert_ended(&mut connection, now);
}

/// The next poll says that the connection is over, and is the last one.
fn assert_ended(connection: &mut OutputConnection<f32>, now: Instant) {
    connection.poll(now).unwrap();
    let mut last = None;
    while let Some(event) = connection.next_event() {
        last = Some(event);
    }
    assert!(matches!(last, Some(ConnectionEvent::Ended { .. })));
    assert!(connection.device().is_none() && connection.poll(now).is_none());
}

#[test]
fn a_panic_while_a_device_closes_ends_the_connection() {
    let a = QuirkyDevice::new(&device("a"));
    let (mut connection, _graph) = connect_quirky(device_list(&[&a]), ConnectionConfig::new());
    let now = Instant::now();
    connection.poll(now).unwrap();
    connection.poll(now).unwrap();
    a.should_panic.store(true, Relaxed);
    connection.reopen(now);
    // The sound never fades out, since the device asks for none.
    let later = now + ms(600);
    let panic = catch_unwind(AssertUnwindSafe(|| connection.poll(later)));
    assert!(panic.is_err());
    assert_ended(&mut connection, later);
}

#[test]
fn devices_with_one_name_are_told_apart_by_their_ids() {
    let (a, b) = (device("USB"), device("USB"));
    a.refuse_to_open(DeviceErrorKind::Busy);
    let with_id = |device, id: &str| QuirkyDevice {
        id: Some(DeviceId::new(id)),
        ..QuirkyDevice::new(device)
    };
    let (first, second) = (with_id(&a, "1"), with_id(&b, "2"));
    let list = Arc::new(Mutex::new(vec![second.clone()]));
    let (mut connection, _graph) = connect_quirky(Arc::clone(&list), ConnectionConfig::new());
    let now = Instant::now();
    connection.poll(now).unwrap();
    connection.poll(now).unwrap();
    // The first in the list is another one now, and better.
    a.refuse_to_open(None);
    *list.lock() = vec![first, second];
    for passed in 0..30 {
        b.render(4_800);
        connection.poll(now + ms(100) * passed).unwrap();
    }
    assert!(a.opened_output_config().is_some());
}

#[test]
fn a_stream_gets_the_channels_that_were_chosen() {
    let a = device("a").with_channels(ChannelMap::Discrete(ChannelCount::from_count(4)));
    let config = ConnectionConfig::new().channels([2, 3]);
    let (mut connection, _graph) = connect_quirky(device_list(&[&QuirkyDevice::new(&a)]), config);
    connection.poll(Instant::now()).unwrap();
    let open = a.opened_output_config().unwrap();
    assert_eq!(open.channels.channels().count(), 4);
}

/// Whatever happens to the devices, the sound is back once they work, and then nothing interrupts it.
#[test]
fn the_sound_comes_back_after_anything() {
    let mut random = 1_u32;
    let mut random_below = |count: u32| {
        // Numerical Recipes' generator. Its high bits are the better ones.
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (random >> 16) % count
    };
    for run in 0..20 {
        let devices = [device("a"), device("b"), device("c")];
        let all = [&devices[0], &devices[1], &devices[2]];
        let mut app = start_app(&all, ConnectionConfig::new());
        let clock = app.connection.clock();
        let mut rendered = clock.rendered();
        for _ in 0..30 {
            let device = all[random_below(3) as usize];
            match random_below(10) {
                0 => device.unplug(),
                1 | 2 => device.plug_in(),
                3 => device.refuse_to_open(DeviceErrorKind::Busy),
                4 => device.refuse_to_play(DeviceErrorKind::Other),
                5 => device.report_error(DeviceErrorKind::Invalidated),
                6 => app.set_devices(&all[random_below(3) as usize..]),
                7 => app.connection.reopen(app.now),
                8 => device.drop_callbacks(),
                _ => {
                    device.refuse_to_open(None);
                    device.refuse_to_play(None);
                }
            }
            // Sometimes one of them never asks for sound.
            let responsive = &all[random_below(2) as usize..];
            app.run(ms(u64::from(random_below(4_000))), responsive);
            assert!(clock.rendered() >= rendered, "run {run}");
            rendered = clock.rendered();
        }
        for device in all {
            device.plug_in();
            device.refuse_to_open(None);
            device.refuse_to_play(None);
        }
        app.set_devices(&all);
        // The longest wait is 8 seconds, and a device that waits longer than another can still
        // interrupt that one once.
        app.run(ms(30_000), &all);
        let events = app.run(ms(60_000), &all);
        assert_eq!(events, [""; 0], "run {run}");
        assert!(app.device_name().is_some(), "run {run}");
    }
}

fn connect_input(
    devices: &[&TestDevice],
    map: ChannelMap,
    config: ConnectionConfig,
) -> (InputConnection<f32>, impl Sized + use<>) {
    let (node, writer) = Inlet::<f32>::new(map, Samples::new(48_000), SampleRate::HZ_48000);
    let list: Vec<_> = devices.iter().copied().cloned().collect();
    let find_devices = move |_: Option<&DeviceId>| list.clone();
    let max_block = Samples::new(512);
    let connection = InputConnection::new(writer, max_block, config, find_devices);
    (connection, node)
}

#[test]
fn an_input_goes_to_the_next_device_and_the_inlet_counts_on() {
    let (a, b) = (
        device("a").with_channels(ChannelMap::MONO),
        device("b").with_sample_rates([SampleRate::HZ_96000]),
    );
    let (mut connection, _node) =
        connect_input(&[&a, &b], ChannelMap::STEREO, ConnectionConfig::new());
    let clock = connection.clock();
    let now = Instant::now();
    connection.poll(now).unwrap();
    connection.poll(now).unwrap();
    // One channel, for both of the inlet.
    assert!(a.record(&[0.5; 100]));
    assert_eq!(clock.status().unwrap().frames, 100);
    a.unplug();
    connection.poll(now).unwrap();
    connection.poll(now).unwrap();
    connection.poll(now).unwrap();
    assert_eq!(connection.device().unwrap().name, "b");
    assert!(b.record(&[0.5; 2_000]));
    let status = clock.status().unwrap();
    assert_eq!(status.inlet_frame(Frame::new(0)), Some(100));
    let writer = connection.stop().unwrap();
    assert_eq!(writer.accepted(), 100 + status.frames);
    assert!(clock.status().is_none());
}

#[test]
fn an_input_counts_the_lost_frames_of_all_its_devices() {
    let (a, b) = (device("a"), device("b"));
    let (mut connection, _node) =
        connect_input(&[&a, &b], ChannelMap::MONO, ConnectionConfig::new());
    let now = Instant::now();
    connection.poll(now).unwrap();
    connection.poll(now).unwrap();
    assert_eq!(connection.losses(), Samples::ZERO);
    // The inlet has room for 48,000 frames, and no graph plays them.
    let frames = |count: usize| vec![0.5; count * 2];
    a.record(&frames(48_000 + 300));
    assert_eq!(connection.losses(), Samples::new(300));
    a.unplug();
    connection.poll(now).unwrap();
    assert_eq!(connection.losses(), Samples::new(300));
    connection.poll(now).unwrap();
    connection.poll(now).unwrap();
    assert_eq!(connection.device().unwrap().name, "b");
    assert_eq!(connection.losses(), Samples::new(300));
    b.record(&frames(20));
    assert_eq!(connection.losses(), Samples::new(320));
}

/// Runs the callback of an open stream with this many frames.
type RunCapture = Box<dyn FnMut(usize) + Send>;

/// A microphone with one channel whose callback the test runs, also before the start and while the
/// stream closes.
#[derive(Clone, Default)]
struct ManualMicrophone {
    capture: Arc<Mutex<Option<RunCapture>>>,
    /// How many frames it brings while its stream closes.
    last_frames: usize,
}

impl ManualMicrophone {
    fn record(&self, frames: usize) {
        self.capture.lock().as_mut().expect("it is open")(frames);
    }
}

impl fmt::Display for ManualMicrophone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("microphone")
    }
}

impl InputDevice for ManualMicrophone {
    fn input_config(&self, rate: Option<SampleRate>) -> Result<StreamConfig, DeviceError> {
        device("microphone")
            .with_channels(ChannelMap::MONO)
            .input_config(rate)
    }

    fn open_input<F: Float>(
        &self,
        _: StreamConfig,
        mut callback: InputCallback<F>,
        _: Reporter,
    ) -> Result<Box<dyn Stream>, DeviceError> {
        *self.capture.lock() = Some(Box::new(move |frames| {
            callback.capture(&vec![0.5_f32; frames], InputTime::default(), |sample| {
                sample
            });
        }));
        Ok(Box::new(ManualStream(self.clone())))
    }
}

struct ManualStream(ManualMicrophone);

impl Stream for ManualStream {
    fn play(&self) -> Result<(), DeviceError> {
        Ok(())
    }

    fn pause(&self) -> Result<(), DeviceError> {
        Ok(())
    }

    fn now(&self) -> Duration {
        Duration::ZERO
    }
}

impl Drop for ManualStream {
    fn drop(&mut self) {
        self.0.record(self.0.last_frames);
        drop(self.0.capture.lock().take());
    }
}

#[test]
fn an_input_counts_each_lost_frame_once() {
    let microphone = ManualMicrophone {
        last_frames: 100,
        ..ManualMicrophone::default()
    };
    let (_node, writer) =
        Inlet::<f32>::new(ChannelMap::MONO, Samples::new(48_000), SampleRate::HZ_48000);
    let (found, config) = (microphone.clone(), ConnectionConfig::new());
    let max_block = Samples::new(512);
    let mut connection = InputConnection::new(writer, max_block, config, move |_| [found.clone()]);
    let now = Instant::now();
    connection.poll(now).unwrap();
    microphone.record(48_300);
    assert_eq!(connection.losses(), Samples::new(300), "before the start");
    connection.poll(now).unwrap();
    assert_eq!(connection.losses(), Samples::new(300), "after the start");
    // The next poll closes the stream.
    connection.reopen(now);
    connection.poll(now).unwrap();
    assert_eq!(connection.losses(), Samples::new(400), "after the end");
}

#[test]
fn an_input_records_the_channels_that_were_chosen() {
    let quad = ChannelMap::from(SoundSystem::Quad);
    let a = device("a").with_channels(quad);
    let config = ConnectionConfig::new().channels([3]);
    let (mut connection, _node) = connect_input(&[&a], ChannelMap::MONO, config);
    connection.poll(Instant::now()).unwrap();
    assert!(connection.device().is_some());

    let (mut connection, _node) = connect_input(
        &[&a],
        ChannelMap::from(SoundSystem::Surround51),
        ConnectionConfig::new(),
    );
    connection.poll(Instant::now()).unwrap();
    assert!(matches!(
        connection.next_event(),
        Some(ConnectionEvent::Lost {
            error: ConnectionError::ChannelMismatch { .. },
            ..
        })
    ));
}

/// A graph that plays what it records, both on devices of the test.
struct Monitor {
    input: InputConnection<f32>,
    output: OutputConnection<f32>,
    speaker: TestDevice,
    /// Everything the speaker got, on its first channel.
    played: Vec<f32>,
    now: Instant,
    _graph: Graph<f32>,
}

impl Monitor {
    fn new(microphones: &[&TestDevice]) -> Self {
        const MICROPHONE: NodeKey = NodeKey::new(2);
        let (inlet, writer) =
            Inlet::<f32>::new(ChannelMap::MONO, Samples::new(48_000), SampleRate::HZ_48000);
        let mut parts = Graph::<f32>::builder().build().unwrap();
        let added = parts.graph.add(MICROPHONE, inlet).unwrap();
        let [heard] = added.audio_outputs().indices().unwrap();
        let speakers = parts.graph.add_output(SPEAKERS, ChannelMap::MONO).unwrap();
        let wire = Wire::audio(Port::new(MICROPHONE, heard), speakers);
        parts.graph.connect(wire).unwrap();
        parts.graph.commit().unwrap();
        let speaker = device("speaker").with_channels(ChannelMap::MONO);
        let (found, outputs) = (
            speaker.clone(),
            [GraphOutput::new(SPEAKERS, ChannelMap::MONO)],
        );
        let microphones: Vec<_> = microphones.iter().copied().cloned().collect();
        let config = ConnectionConfig::new;
        let mut monitor = Self {
            input: InputConnection::new(writer, Samples::new(512), config(), move |_| {
                microphones.clone()
            }),
            output: OutputConnection::new(parts.renderer, outputs, config(), move |_| {
                [found.clone()]
            }),
            speaker,
            played: Vec::new(),
            now: Instant::now(),
            _graph: parts.graph,
        };
        monitor.poll();
        monitor
    }

    fn poll(&mut self) {
        for _ in 0..3 {
            let _ = self.input.poll(self.now);
            let _ = self.output.poll(self.now);
        }
    }

    fn play(&mut self, frames: usize) {
        self.played.extend(self.speaker.render(frames).unwrap());
    }

    /// The frame of the loudest sample played since frame `from`.
    fn loudest_frame(&self, from: usize) -> u64 {
        let (index, sample) = self.played[from..]
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
            .unwrap();
        assert!(sample.abs() > 0.1, "no click was played");
        (from + index) as u64
    }
}

/// A click at `frame` of `frames` recorded ones.
fn click(frame: usize, frames: usize) -> Vec<f32> {
    let mut samples = vec![0.0; frames];
    samples[frame] = 1.0;
    samples
}

/// Checks that `clock` finds what was recorded `ago` at `frame` of the graph.
///
/// The clock of a test device stands still while the test runs, so what was recorded `ago` is
/// a little later for a clock that is read a little later.
fn assert_found_at(clock: &InputClock, ago: Duration, frame: u64) {
    let now = Instant::now();
    let found = clock.graph_frame_at(now - ago).unwrap().get();
    let slack = (now.elapsed().as_secs_f64() * 48_000.0).ceil() as u64 + 1;
    assert!(
        (frame - slack.min(frame)..=frame + 1).contains(&found),
        "found at {found} and not at {frame}, with {slack} frames of slack"
    );
}

#[test]
fn a_clock_finds_a_recorded_click_in_the_graph() {
    let microphone = device("microphone")
        .with_channels(ChannelMap::MONO)
        .with_latency(ms(7));
    microphone.advance(ms(100));
    let mut monitor = Monitor::new(&[&microphone]);
    let clock = monitor.input.clock();
    // The graph has rendered 4,800 frames before the first sound comes in.
    monitor.play(4_800);
    microphone.record(&click(1_520, 2_000));
    // The click is 480 frames before the end, which is itself 7 ms old.
    let ago = ms(10 + 7);
    let unplayed = clock.graph_frame_at(Instant::now() - ago);
    assert_eq!(unplayed, None, "the inlet has not played");

    monitor.play(1_000);
    assert_found_at(&clock, ago, 4_800 + 1_520);
    monitor.play(1_000);
    assert_eq!(monitor.loudest_frame(0), 4_800 + 1_520);
    assert_found_at(&clock, ago, 4_800 + 1_520);

    let later = Instant::now() + ms(1_000);
    assert_eq!(clock.graph_frame_at(later), None, "not recorded yet");
}

#[test]
fn a_clock_finds_a_click_from_the_next_device() {
    let first = device("first").with_channels(ChannelMap::MONO);
    let second = device("second")
        .with_channels(ChannelMap::MONO)
        .with_sample_rates([SampleRate::HZ_96000]);
    let mut monitor = Monitor::new(&[&first, &second]);
    let clock = monitor.input.clock();
    first.record(&[0.0; 700]);
    monitor.play(700);
    first.unplug();
    monitor.poll();
    assert_eq!(monitor.input.device().unwrap().name, "second");

    // It is converted to 48 kHz, which delays the click.
    second.record(&click(3_200, 8_000));
    monitor.play(2_500);
    assert_found_at(&clock, ms(50), monitor.loudest_frame(700));
}

#[test]
fn a_clock_waits_until_the_next_device_is_played() {
    let first = device("first").with_channels(ChannelMap::MONO);
    let second = device("second").with_channels(ChannelMap::MONO);
    let mut monitor = Monitor::new(&[&first, &second]);
    let clock = monitor.input.clock();
    first.record(&[0.5; 700]);
    monitor.play(700);
    assert_found_at(&clock, ms(10), 220);
    first.unplug();
    monitor.poll();
    // Silence of a length that only the graph knows.
    monitor.play(48_000);
    second.record(&click(520, 1_000));
    let ago = ms(10);
    assert_eq!(clock.graph_frame_at(Instant::now() - ago), None);

    monitor.play(1_000);
    assert_eq!(monitor.loudest_frame(700), 48_700 + 520);
    assert_found_at(&clock, ago, 48_700 + 520);
}

#[test]
fn a_clock_finds_nothing_across_a_gap_in_the_sound() {
    let microphone = device("microphone").with_channels(ChannelMap::MONO);
    let mut monitor = Monitor::new(&[&microphone]);
    let clock = monitor.input.clock();
    microphone.record(&click(520, 1_000));
    let ago = ms(10);
    monitor.play(500);
    assert_found_at(&clock, ago, 520);
    // The device brings nothing for a while, and then goes on.
    monitor.play(5_000);
    assert_found_at(&clock, ago, 520);
    microphone.record(&click(520, 1_000));
    let unplayed = clock.graph_frame_at(Instant::now() - ago);
    assert_eq!(unplayed, None, "nobody knows how long the gap is");
    monitor.play(1_000);
    assert_eq!(monitor.loudest_frame(5_500), 5_500 + 520);
    assert_found_at(&clock, ago, 5_500 + 520);
    let before_gap = Instant::now() - ms(25);
    assert_eq!(clock.graph_frame_at(before_gap), None);
}

#[test]
fn a_clock_does_not_guess_where_a_recording_is_after_frames_were_dropped() {
    let microphone = device("microphone").with_channels(ChannelMap::MONO);
    let mut monitor = Monitor::new(&[&microphone]);
    let clock = monitor.input.clock();
    microphone.record(&[0.5; 1_000]);
    monitor.play(500);
    assert_found_at(&clock, ms(10), 520);
    microphone.record(&[0.5; 60_000]);
    assert!(clock.status().unwrap().dropped_frames > 0);
    assert_eq!(clock.graph_frame_at(Instant::now() - ms(10)), None);
    microphone.unplug();
    monitor.poll();
    let without_device = clock.graph_frame_at(Instant::now() - ms(10));
    assert_eq!(without_device, None);
}

#[test]
fn choosing_the_device_that_plays_leaves_it_alone() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    app.run(ms(100), &[&a]);
    let chosen = ConnectionConfig::new().device(a.id());
    app.connection.set_config(chosen, app.now);
    assert_eq!(app.run(ms(3_000), &[&a]), [""; 0]);
    assert_eq!(a.open_count(), 1);
}

#[test]
fn choosing_the_device_that_stood_in_says_that_it_no_longer_does() {
    let (a, b) = (device("a"), device("b"));
    let config = ConnectionConfig::new().device(b.id());
    let mut app = start_app(&[&a], config);
    app.run(ms(100), &[&a]);
    assert!(app.connection.device().unwrap().is_fallback);
    let chosen = ConnectionConfig::new().device(a.id());
    app.connection.set_config(chosen, app.now);
    let ConnectionState::Running(open) = app.connection.state() else {
        panic!("{:?}", app.connection.state());
    };
    assert!(!open.is_fallback);
    assert_eq!(app.run(ms(3_000), &[&a]), ["running"]);
    assert_eq!((a.open_count(), b.open_count()), (1, 0));
}

#[test]
fn a_list_in_another_order_is_the_same_list() {
    let (a, b, c, d) = (device("a"), device("b"), device("c"), device("d"));
    let mut app = start_app(&[&a, &b, &c], ConnectionConfig::new());
    app.run(ms(100), &[&a]);
    // Read the events of each poll, also those that the helper leaves out.
    let changes = |app: &mut TestApp, devices: &[&TestDevice]| {
        app.set_devices(devices);
        a.render(480);
        app.now += ms(2_000);
        let _ = app.connection.poll(app.now);
        let events = std::iter::from_fn(|| app.connection.next_event());
        events
            .filter(|event| *event == ConnectionEvent::DevicesChanged)
            .count()
    };
    // The first stays, so that the same device plays.
    assert_eq!(changes(&mut app, &[&a, &c, &b]), 0);
    assert_eq!(changes(&mut app, &[&a, &c, &b, &d]), 1);
}

#[test]
fn a_list_that_changes_unread_is_reported_once() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(100), &[&a]);
    for devices in [vec![&a, &b], vec![&a], vec![&a, &b]] {
        app.set_devices(&devices);
        // The device goes on, so that it is not taken for one that stopped.
        a.render(480);
        app.now += ms(2_000);
        let _ = app.connection.poll(app.now);
    }
    let events = std::iter::from_fn(|| app.connection.next_event());
    let changes = events.filter(|event| *event == ConnectionEvent::DevicesChanged);
    assert_eq!(changes.count(), 1);
}

#[test]
fn the_wait_for_the_user_ends_at_the_poll_that_asks_again() {
    let a = device("a");
    a.set_waiting_for_user(true);
    let mut app = start_app(&[&a], ConnectionConfig::new());
    assert_eq!(app.run(ms(100), &[]), ["opened a", "waiting a"]);
    a.set_waiting_for_user(false);
    let _ = app.connection.poll(app.now);
    let events = std::iter::from_fn(|| app.connection.next_event());
    assert_eq!(events.collect::<Vec<_>>(), [ConnectionEvent::Running]);
}

#[test]
fn a_device_that_is_lost_as_the_wait_ends_is_not_said_to_run() {
    let a = device("a");
    a.set_waiting_for_user(true);
    let mut app = start_app(&[&a], ConnectionConfig::new());
    app.run(ms(100), &[]);
    a.set_waiting_for_user(false);
    a.drop_callbacks();
    let _ = app.connection.poll(app.now);
    let events: Vec<_> = std::iter::from_fn(|| app.connection.next_event()).collect();
    assert!(
        matches!(events[..], [ConnectionEvent::Lost { .. }]),
        "{events:?}"
    );
}

/// A connection with a chosen device that the search only gives when it is asked for it, as one of
/// another audio system. Returns how long after the start it was asked for.
struct Lookups {
    connection: OutputConnection<f32>,
    /// Whether the chosen device is there.
    is_plugged_in: Arc<AtomicBool>,
    /// The devices that are listed without being asked for.
    others: DeviceList,
    events: Vec<ConnectionEvent>,
    asked_at: Arc<Mutex<Vec<u64>>>,
    seconds: Arc<Mutex<u64>>,
    start: Instant,
    now: Instant,
    _graph: Graph<f32>,
}

impl Lookups {
    fn new(chosen: &TestDevice, others: &[&TestDevice]) -> Self {
        let config = ConnectionConfig::new().device(chosen.id());
        Self::with_config(chosen, others, config)
    }

    fn with_config(chosen: &TestDevice, others: &[&TestDevice], config: ConnectionConfig) -> Self {
        let mut parts = Graph::<f32>::builder().build().unwrap();
        parts
            .graph
            .add_output(SPEAKERS, ChannelMap::STEREO)
            .unwrap();
        parts.graph.commit().unwrap();
        let is_plugged_in = Arc::new(AtomicBool::new(false));
        let asked_at = Arc::new(Mutex::new(Vec::new()));
        let seconds = Arc::new(Mutex::new(0));
        let others: DeviceList = Arc::new(Mutex::new(others.iter().copied().cloned().collect()));
        let find_devices = {
            let others = Arc::clone(&others);
            let chosen = chosen.clone();
            let is_plugged_in = Arc::clone(&is_plugged_in);
            let (asked_at, seconds) = (Arc::clone(&asked_at), Arc::clone(&seconds));
            move |looked_up_id: Option<&DeviceId>| {
                let mut devices = others.lock().clone();
                if looked_up_id == Some(&chosen.id()) {
                    asked_at.lock().push(*seconds.lock());
                    if is_plugged_in.load(Relaxed) {
                        devices.push(chosen.clone());
                    }
                }
                devices
            }
        };
        let speakers = GraphOutput::new(SPEAKERS, ChannelMap::STEREO);
        let start = Instant::now();
        Self {
            connection: OutputConnection::new(parts.renderer, [speakers], config, find_devices),
            is_plugged_in,
            others,
            events: Vec::new(),
            asked_at,
            seconds,
            start,
            now: start,
            _graph: parts.graph,
        }
    }

    /// Runs until `seconds` after the start, with `playing` asking for sound, and returns when
    /// the chosen device was asked for meanwhile.
    fn run_to(&mut self, seconds: u64, playing: &[&TestDevice]) -> Vec<u64> {
        let end = self.start + ms(1_000 * seconds);
        // Bounded, so that a connection that never waits fails the test.
        for _ in 0..100_000 {
            *self.seconds.lock() = (self.now - self.start).as_secs();
            let next = self.connection.poll(self.now).unwrap();
            let connection = &mut self.connection;
            self.events
                .extend(std::iter::from_fn(|| connection.next_event()));
            if next > end {
                break;
            }
            let frames = ((next - self.now).as_secs_f64() * 48_000.0) as usize;
            for device in playing {
                device.render(frames);
            }
            self.now = next;
        }
        std::mem::take(&mut *self.asked_at.lock())
    }
}

#[test]
fn a_chosen_device_that_is_missing_is_asked_for_less_and_less_often() {
    let (chosen, other) = (device("chosen"), device("other"));
    let mut lookups = Lookups::new(&chosen, &[&other]);
    let asked = lookups.run_to(200, &[&other]);
    assert_eq!(asked, [0, 2, 6, 14, 30, 62, 122, 182]);
    lookups.connection.reopen(lookups.now);
    let asked = lookups.run_to(203, &[&other]);
    assert_eq!(asked.len(), 2, "{asked:?}");
}

#[test]
fn a_chosen_device_that_runs_is_not_asked_for_and_stays_in_the_list() {
    let (chosen, other) = (device("chosen"), device("other"));
    let mut lookups = Lookups::new(&chosen, &[&other]);
    lookups.run_to(7, &[&other]);
    lookups.is_plugged_in.store(true, Relaxed);
    // Found at the next lookup, which is 14 seconds after the start, and asked for once more to
    // open it.
    assert_eq!(lookups.run_to(20, &[&chosen, &other]), [14, 14]);
    let asked = lookups.run_to(40, &[&chosen]);
    assert_eq!(asked, [0; 0]);
    assert_eq!(lookups.connection.device().unwrap().name, "chosen");
    let listed = lookups.connection.devices();
    assert!(listed.iter().any(|one| one.name == "chosen"), "{listed:?}");
    // Lost again, it is asked for at once, and then from the shortest wait.
    lookups.is_plugged_in.store(false, Relaxed);
    chosen.unplug();
    let asked = lookups.run_to(48, &[&other]);
    let waits: Vec<_> = asked.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert_eq!(waits, [2, 4], "{asked:?}");
}

#[test]
fn a_device_is_asked_for_at_once_when_it_is_chosen() {
    let (chosen, other) = (device("chosen"), device("other"));
    let mut lookups = Lookups::new(&chosen, &[&other]);
    lookups.run_to(20, &[&other]);
    // The one that stands in is chosen, and then the missing one again.
    let now = lookups.now;
    let config = ConnectionConfig::new().device(other.id());
    lookups.connection.set_config(config, now);
    lookups.run_to(21, &[&other]);
    let config = ConnectionConfig::new().device(chosen.id());
    lookups.connection.set_config(config, now);
    assert!(!lookups.run_to(22, &[&other]).is_empty());
}

#[test]
fn a_device_is_asked_for_the_graph_s_largest_block() {
    let a = device("a");
    let mut parts = Graph::<f32>::builder()
        .max_block(MaxBlock::new(Samples::new(256)).unwrap())
        .build()
        .unwrap();
    parts
        .graph
        .add_output(SPEAKERS, ChannelMap::STEREO)
        .unwrap();
    parts.graph.commit().unwrap();
    let found = a.clone();
    let mut connection = OutputConnection::new(
        parts.renderer,
        [GraphOutput::new(SPEAKERS, ChannelMap::STEREO)],
        ConnectionConfig::new(),
        move |_| [found.clone()],
    );
    connection.poll(Instant::now()).unwrap();
    assert_eq!(
        a.opened_output_config().unwrap().buffer_size,
        Some(Samples::new(256))
    );
}

#[test]
fn an_input_is_asked_for_the_largest_block_of_its_graph() {
    let a = device("a").with_channels(ChannelMap::MONO);
    let (_node, writer) =
        Inlet::<f32>::new(ChannelMap::MONO, Samples::new(48_000), SampleRate::HZ_48000);
    let found = a.clone();
    let max_block = Samples::new(256);
    let config = ConnectionConfig::new();
    let mut connection = InputConnection::new(writer, max_block, config, move |_| [found.clone()]);
    connection.poll(Instant::now()).unwrap();
    assert_eq!(
        a.opened_input_config().unwrap().buffer_size,
        Some(max_block)
    );
}

#[test]
fn settings_cannot_make_an_inlet_that_takes_all_the_memory() {
    let rate = SampleRate::HZ_48000;
    let max_block = Samples::new(512);
    // No device has a second in its buffer.
    let long = ConnectionConfig::new().buffer_size(Samples::new(1 << 40));
    let parts = long.input_inlet::<f32>(max_block, rate);
    let most = Samples::new((48_000 + 512) * 8);
    assert!(parts.writer.remaining_capacity() <= most);
    // Nor so many channels.
    let wide = ConnectionConfig::new().channels([1024]);
    for wide in [wide, ConnectionConfig::new().channels(0..=u16::MAX)] {
        let parts = wide.input_inlet::<f32>(max_block, rate);
        assert_eq!(parts.writer.map().channels().count(), 1);
    }
}

#[test]
fn no_device_is_opened_with_channels_that_none_has() {
    let a = device("a");
    let is_mismatch = |event: Option<ConnectionEvent>| {
        matches!(
            event,
            Some(ConnectionEvent::Lost {
                error: ConnectionError::ChannelMismatch { .. },
                ..
            })
        )
    };
    let config = ConnectionConfig::new().channels([0, u16::MAX]);
    let mut app = start_app(&[&a], config.clone());
    let _ = app.connection.poll(app.now);
    assert!(is_mismatch(app.connection.next_event()));
    let (mut connection, _node) = connect_input(&[&a], ChannelMap::STEREO, config);
    connection.poll(Instant::now()).unwrap();
    assert!(is_mismatch(connection.next_event()));
    assert_eq!(a.open_count(), 0);
}

#[test]
fn a_loss_asks_for_the_missing_device_at_once() {
    let (chosen, other) = (device("chosen"), device("other"));
    let mut lookups = Lookups::new(&chosen, &[&other]);
    // The next lookup would be 30 seconds after the start.
    assert_eq!(lookups.run_to(20, &[&other]), [0, 2, 6, 14]);
    other.report_error(DeviceErrorKind::NotAvailable);
    assert!(!lookups.run_to(22, &[&other]).is_empty());
}

#[test]
fn a_choice_that_is_taken_back_while_the_sound_fades_is_reported_once() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    app.run(ms(100), &[&a]);
    app.connection
        .set_config(ConnectionConfig::new().device(b.id()), app.now);
    app.connection
        .set_config(ConnectionConfig::new().device(a.id()), app.now);
    assert_eq!(app.run(ms(3_000), &[&a]), ["opened a", "running"]);
    assert_eq!(b.open_count(), 0);
}

#[test]
fn a_chosen_device_that_does_not_open_is_asked_for_less_and_less_often() {
    let (chosen, other) = (device("chosen"), device("other"));
    chosen.refuse_to_open(DeviceErrorKind::Busy);
    let mut lookups = Lookups::new(&chosen, &[&other]);
    lookups.is_plugged_in.store(true, Relaxed);
    let asked = lookups.run_to(150, &[&other]);
    assert_eq!(asked, [0, 2, 6, 14, 30, 62, 122]);
    assert_eq!(lookups.connection.device().unwrap().name, "other");
    // It stays in the list meanwhile, and the list does not change to and fro.
    assert_eq!(lookups.connection.devices().len(), 2);
    let events = std::mem::take(&mut lookups.events);
    let changes = events
        .iter()
        .filter(|event| **event == ConnectionEvent::DevicesChanged);
    assert_eq!(changes.count(), 0, "{events:?}");
}

#[test]
fn new_settings_and_a_new_device_ask_for_the_chosen_one_at_once() {
    let (chosen, other, new) = (device("chosen"), device("other"), device("new"));
    chosen.refuse_to_open(DeviceErrorKind::Busy);
    let mut lookups = Lookups::new(&chosen, &[&other]);
    lookups.is_plugged_in.store(true, Relaxed);
    lookups.run_to(40, &[&other]);
    // The next lookup would be 62 seconds after the start.
    let config = ConnectionConfig::new()
        .device(chosen.id())
        .latency_offset(Seconds::new(0.01));
    lookups.connection.set_config(config, lookups.now);
    let asked = lookups.run_to(50, &[&other]);
    assert!(matches!(asked[..], [39..=42, ..]), "{asked:?}");
    lookups.others.lock().push(new.clone());
    let asked = lookups.run_to(54, &[&other]);
    assert!(matches!(asked[..], [50..=52, ..]), "{asked:?}");
}

#[test]
fn a_chosen_device_alone_is_tried_at_each_lookup() {
    let chosen = device("chosen");
    chosen.refuse_to_open(DeviceErrorKind::Busy);
    let config = ConnectionConfig::new()
        .device(chosen.id())
        .without_fallback();
    let mut lookups = Lookups::with_config(&chosen, &[], config);
    lookups.is_plugged_in.store(true, Relaxed);
    assert_eq!(lookups.run_to(20, &[]), [0, 2, 6, 14]);
    // The reason stays, although the searches between the lookups find nothing.
    let events = std::mem::take(&mut lookups.events);
    assert!(
        matches!(
            events[..],
            [ConnectionEvent::Lost {
                error: ConnectionError::Device(_),
                ..
            }]
        ),
        "{events:?}"
    );
    chosen.refuse_to_open(None);
    assert_eq!(lookups.run_to(31, &[&chosen]), [30]);
    assert_eq!(lookups.connection.device().unwrap().name, "chosen");
}

#[test]
fn a_chosen_device_that_opens_again_after_it_worked_is_not_delayed() {
    let (chosen, other) = (device("chosen"), device("other"));
    let mut lookups = Lookups::new(&chosen, &[&other]);
    lookups.is_plugged_in.store(true, Relaxed);
    lookups.run_to(20, &[&chosen]);
    chosen.report_error(DeviceErrorKind::Invalidated);
    assert!(!lookups.run_to(21, &[&chosen]).is_empty());
    assert_eq!(lookups.connection.device().unwrap().name, "chosen");
}

#[test]
fn new_settings_try_a_chosen_device_at_once_if_nothing_plays() {
    let chosen = device("chosen");
    chosen.refuse_to_open(DeviceErrorKind::Busy);
    let config = ConnectionConfig::new()
        .device(chosen.id())
        .without_fallback();
    let mut lookups = Lookups::with_config(&chosen, &[], config.clone());
    lookups.is_plugged_in.store(true, Relaxed);
    lookups.run_to(40, &[]);
    // It would be tried again 62 seconds after the start.
    chosen.refuse_to_open(None);
    let config = config.latency_offset(Seconds::new(0.01));
    lookups.connection.set_config(config, lookups.now);
    lookups.run_to(43, &[&chosen]);
    assert_eq!(lookups.connection.device().unwrap().name, "chosen");
}

#[test]
fn a_chosen_device_that_the_search_lists_by_itself_leaves_the_list_with_it() {
    let (chosen, other) = (device("chosen"), device("other"));
    chosen.refuse_to_open(DeviceErrorKind::Busy);
    let mut lookups = Lookups::new(&chosen, &[&chosen, &other]);
    lookups.run_to(15, &[&other]);
    lookups.others.lock().remove(0);
    // The next lookup is 30 seconds after the start, and the list does not wait for it.
    assert_eq!(lookups.run_to(19, &[&other]), [0; 0]);
    let listed = lookups.connection.devices();
    assert!(listed.iter().all(|one| one.name != "chosen"), "{listed:?}");
}

#[test]
fn a_chosen_device_that_is_switched_on_is_found_when_another_one_appears() {
    let (chosen, other, new) = (device("chosen"), device("other"), device("new"));
    let mut lookups = Lookups::new(&chosen, &[&other]);
    assert_eq!(lookups.run_to(123, &[&other]), [0, 2, 6, 14, 30, 62, 122]);
    lookups.is_plugged_in.store(true, Relaxed);
    // As a USB interface adds devices of the default system beside its own.
    lookups.others.lock().push(new.clone());
    lookups.run_to(127, &[&chosen, &other]);
    assert_eq!(lookups.connection.device().unwrap().name, "chosen");
}

#[test]
fn a_chosen_device_that_is_chosen_again_is_asked_for_at_once() {
    let (chosen, other) = (device("chosen"), device("other"));
    let config = ConnectionConfig::new().device(chosen.id());
    let mut lookups = Lookups::with_config(&chosen, &[&other], config.clone());
    lookups.run_to(123, &[&other]);
    lookups.is_plugged_in.store(true, Relaxed);
    lookups.connection.set_config(config, lookups.now);
    lookups.run_to(127, &[&chosen, &other]);
    assert_eq!(lookups.connection.device().unwrap().name, "chosen");
}

#[test]
fn a_chosen_device_that_comes_but_does_not_open_backs_off_anew() {
    let (chosen, other) = (device("chosen"), device("other"));
    chosen.refuse_to_open(DeviceErrorKind::Busy);
    let mut lookups = Lookups::new(&chosen, &[&other]);
    lookups.run_to(70, &[&other]);
    // The next lookup is 122 seconds after the start, and finds it.
    lookups.is_plugged_in.store(true, Relaxed);
    let mut asked = lookups.run_to(137, &[&other]);
    asked.dedup();
    assert_eq!(asked, [122, 124, 128, 136]);
}

/// A search as an app may write it: the device that was looked up, the default one and all of
/// them. A lookup may give the saved one under another id, as cpal's and the stable one differ.
#[test]
fn a_lookup_that_lists_more_does_not_make_it_search_all_the_time() {
    let (a, b, other_form) = (device("a"), device("b"), device("saved in another form"));
    let mut parts = Graph::<f32>::builder().build().unwrap();
    parts
        .graph
        .add_output(SPEAKERS, ChannelMap::STEREO)
        .unwrap();
    parts.graph.commit().unwrap();
    let search_count = Arc::new(Mutex::new(0));
    let lookup_count = Arc::new(Mutex::new(0));
    let find_devices = {
        let (a, b) = (a.clone(), b.clone());
        let search_count = Arc::clone(&search_count);
        let lookup_count = Arc::clone(&lookup_count);
        move |looked_up_id: Option<&DeviceId>| {
            *search_count.lock() += 1;
            // From the second lookup on, it gives one that no other search lists.
            let looked_up = looked_up_id.and_then(|_| {
                let mut count = lookup_count.lock();
                *count += 1;
                (*count > 1).then(|| other_form.clone())
            });
            let default = [b.clone()];
            let all = [a.clone(), b.clone()];
            looked_up.into_iter().chain(default).chain(all)
        }
    };
    let config = ConnectionConfig::new().device(DeviceId::new("saved"));
    let speakers = GraphOutput::new(SPEAKERS, ChannelMap::STEREO);
    let mut connection = OutputConnection::new(parts.renderer, [speakers], config, find_devices);
    let start = Instant::now();
    let mut now = start;
    for _ in 0..10_000 {
        let next = connection.poll(now).unwrap();
        while connection.next_event().is_some() {}
        if next > start + ms(100_000) {
            break;
        }
        b.render(((next - now).as_secs_f64() * 48_000.0) as usize);
        now = next;
    }
    // Every two seconds.
    let search_count = *search_count.lock();
    assert!((50..=55).contains(&search_count), "{search_count}");
    // At 0, 2, 6, 14, 30 and 62 seconds: a lookup does not start the distances again.
    assert_eq!(*lookup_count.lock(), 6);
}

#[test]
fn a_device_that_comes_and_goes_is_new_once() {
    let (chosen, other) = (device("chosen"), device("other"));
    let (flickering, new) = (device("flickering"), device("new"));
    let mut lookups = Lookups::new(&chosen, &[&other]);
    let mut asked = Vec::new();
    for seconds in (2..=200).step_by(2) {
        {
            let mut others = lookups.others.lock();
            others.truncate(1);
            if seconds % 4 == 0 {
                others.push(flickering.clone());
            }
        }
        asked.extend(lookups.run_to(seconds, &[&other]));
    }
    // Once from the start again, when it first appeared.
    assert!(asked.len() <= 11, "{asked:?}");
    lookups.others.lock().push(new.clone());
    assert!(!lookups.run_to(204, &[&other]).is_empty());
}

#[test]
fn a_device_that_is_lost_before_it_asked_for_sound_does_not_hurry_the_lookup() {
    let (chosen, mute) = (device("chosen"), device("mute"));
    let mut lookups = Lookups::new(&chosen, &[&mute]);
    // It never asks, so it is given up after two seconds, again and again.
    let asked = lookups.run_to(60, &[]);
    assert!(asked.len() <= 6, "{asked:?}");
}

#[test]
fn a_device_seen_before_the_chosen_one_ran_is_new_again_after_its_loss() {
    let (chosen, other, new) = (device("chosen"), device("other"), device("new"));
    let mut lookups = Lookups::new(&chosen, &[&other]);
    lookups.is_plugged_in.store(true, Relaxed);
    lookups.run_to(10, &[&chosen]);
    // While it runs, one comes and goes.
    lookups.others.lock().push(new.clone());
    lookups.run_to(14, &[&chosen]);
    lookups.others.lock().truncate(1);
    lookups.is_plugged_in.store(false, Relaxed);
    chosen.unplug();
    assert_eq!(lookups.run_to(130, &[&other]), [14, 16, 20, 28, 44, 76]);
    lookups.others.lock().push(new.clone());
    assert!(!lookups.run_to(134, &[&other]).is_empty());
}

#[test]
fn a_device_seen_before_the_chosen_one_was_found_is_new_again_after_it() {
    let (chosen, other, new) = (device("chosen"), device("other"), device("new"));
    chosen.refuse_to_open(DeviceErrorKind::Busy);
    let mut lookups = Lookups::new(&chosen, &[&other]);
    lookups.run_to(10, &[&other]);
    lookups.others.lock().push(new.clone());
    lookups.run_to(20, &[&other]);
    lookups.others.lock().truncate(1);
    // It is there for the lookup at 30 seconds, does not open, and is gone again.
    lookups.is_plugged_in.store(true, Relaxed);
    lookups.run_to(31, &[&other]);
    lookups.is_plugged_in.store(false, Relaxed);
    lookups.run_to(130, &[&other]);
    lookups.others.lock().push(new.clone());
    assert!(!lookups.run_to(134, &[&other]).is_empty());
}

/// `a` never asks for anything when it is first opened. Opened again, it works, and is lost
/// before a poll has seen it work. It is opened again at once, as every device that is lost after
/// it worked, and nothing changes after that.
#[test]
fn a_device_that_is_lost_right_after_it_came_to_work_is_opened_again_at_once() {
    let (a, b) = (device("a"), device("b"));
    let mut app = start_app(&[&a, &b], ConnectionConfig::new());
    app.run(ms(10_000), &[&b]);
    assert_eq!((app.device_name(), a.open_count()), (Some("b"), 1));

    // `b` is unplugged, so `a` is opened again.
    b.unplug();
    app.set_devices(&[&a]);
    for _ in 0..10 {
        let _ = app.connection.poll(app.now);
        if a.open_count() == 2 && matches!(app.connection.state(), ConnectionState::Running(_)) {
            break;
        }
        app.now += ms(10);
    }
    assert_eq!((app.device_name(), a.open_count()), (Some("a"), 2));
    // This time it asks for sound, and is lost before the next poll.
    a.render(480).expect("it plays");
    a.report_error(DeviceErrorKind::Invalidated);
    b.plug_in();
    app.set_devices(&[&a, &b]);
    app.run(ms(40), &[&a, &b]);
    assert_eq!(
        (app.device_name(), a.open_count()),
        (Some("a"), 3),
        "`a` was tried after `b`, as if it never asked for anything"
    );

    let events = app.run(ms(10_000), &[&a, &b]);
    assert_eq!(
        (app.device_name(), a.open_count(), events),
        (Some("a"), 3, Vec::new())
    );
}
