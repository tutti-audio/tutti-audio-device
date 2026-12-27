//! What a configuration chooses, and what a connection says of where it is.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;
use tutti_audio_device::tutti_buffers::ChannelMap;
use tutti_audio_device::tutti_graph::{Graph, NodeKey, SampleRate, Samples, Seconds};
use tutti_audio_device::web_time::Instant;
use tutti_audio_device::{
    ConnectionConfig, ConnectionError, ConnectionEvent, ConnectionState, DeviceId, GraphOutput,
    OutputConnection, TestDevice,
};
use tutti_rt_lock::Mutex;

const SPEAKERS: NodeKey = NodeKey::new(1);

struct App {
    connection: OutputConnection<f32>,
    devices: Arc<Mutex<Vec<TestDevice>>>,
    /// The chosen device that the last search was asked for.
    asked_for: Arc<Mutex<Option<DeviceId>>>,
    is_search_broken: Arc<AtomicBool>,
    now: Instant,
    // Dropped after `connection`, which holds the renderer.
    _graph: Graph<f32>,
}

impl App {
    fn new(devices: &[&TestDevice], config: ConnectionConfig) -> Self {
        let mut parts = Graph::<f32>::builder().build().unwrap();
        parts
            .graph
            .add_output(SPEAKERS, ChannelMap::STEREO)
            .unwrap();
        parts.graph.commit().unwrap();
        let devices: Vec<_> = devices.iter().copied().cloned().collect();
        let devices = Arc::new(Mutex::new(devices));
        let asked_for = Arc::new(Mutex::new(None));
        let is_search_broken = Arc::new(AtomicBool::new(false));
        let (listed, asked) = (Arc::clone(&devices), Arc::clone(&asked_for));
        let is_broken = Arc::clone(&is_search_broken);
        let connection = OutputConnection::new(
            parts.renderer,
            [GraphOutput::new(SPEAKERS, ChannelMap::STEREO)],
            config,
            move |chosen| {
                *asked.lock() = chosen.cloned();
                assert!(!is_broken.load(Relaxed), "the search fails");
                listed.lock().clone()
            },
        );
        Self {
            connection,
            devices,
            asked_for,
            is_search_broken,
            now: Instant::now(),
            _graph: parts.graph,
        }
    }

    /// Polls for `time`, with the devices that are open asking for sound.
    fn run(&mut self, time: Duration) -> Vec<ConnectionEvent> {
        let end = self.now + time;
        let mut events = Vec::new();
        while let Some(next) = self.connection.poll(self.now) {
            events.extend(std::iter::from_fn(|| self.connection.next_event()));
            if next > end {
                break;
            }
            let frames = ((next - self.now).as_secs_f64() * 48_000.0) as usize;
            for device in self.devices.lock().iter() {
                device.render(frames);
            }
            self.now = next;
        }
        self.now = end;
        events
    }

    fn set_config(&mut self, config: ConnectionConfig) {
        self.connection.set_config(config, self.now);
    }

    fn running(&self) -> (String, bool) {
        match self.connection.state() {
            ConnectionState::Running(device) => (device.name, device.is_fallback),
            state => panic!("{state:?}"),
        }
    }
}

fn names(app: &App) -> Vec<String> {
    let devices = app.connection.devices().iter();
    devices.map(|device| device.name.clone()).collect()
}

const SECOND: Duration = Duration::from_secs(1);

fn chosen(device: &TestDevice) -> ConnectionConfig {
    ConnectionConfig::new().device(device.id())
}

#[test]
fn the_chosen_device_plays_and_another_in_its_place() {
    let (a, b) = (TestDevice::new("a"), TestDevice::new("b"));
    let mut app = App::new(&[&a, &b], chosen(&b));
    assert_eq!(app.connection.state(), ConnectionState::Opening);
    app.run(SECOND);
    assert_eq!(app.running(), ("b".into(), false));
    assert_eq!(app.asked_for.lock().as_ref(), Some(&b.id()));
    b.unplug();
    app.run(SECOND);
    assert_eq!(app.running(), ("a".into(), true));
    b.plug_in();
    app.run(10 * SECOND);
    assert_eq!(app.running(), ("b".into(), false));
}

#[test]
fn without_a_fallback_only_the_chosen_device_plays() {
    let (a, b) = (TestDevice::new("a"), TestDevice::new("b"));
    b.unplug();
    let mut app = App::new(&[&a, &b], chosen(&b).without_fallback());
    app.run(SECOND);
    let lost = app.connection.state();
    assert!(matches!(lost, ConnectionState::Lost(_)), "{lost:?}");
    assert_eq!(a.open_count(), 0);
    // Those it may not open are listed all the same, to choose from.
    assert_eq!(names(&app), ["a", "b"]);
    b.plug_in();
    app.run(10 * SECOND);
    assert_eq!(app.running(), ("b".into(), false));

    *app.devices.lock() = vec![a.clone()];
    b.unplug();
    app.run(10 * SECOND);
    let lost = app.connection.state();
    assert_eq!(lost, ConnectionState::Lost(ConnectionError::NoDevice));
}

#[test]
fn another_chosen_device_opens_and_the_same_one_goes_on() {
    let (a, b) = (TestDevice::new("a"), TestDevice::new("b"));
    let mut app = App::new(&[&a, &b], ConnectionConfig::new());
    app.run(SECOND);
    // Choosing what plays already, forbidding a fallback and moving the delay change no stream.
    app.set_config(ConnectionConfig::new().without_fallback());
    let offset = Seconds::new(0.01);
    app.set_config(ConnectionConfig::new().latency_offset(offset));
    app.run(SECOND);
    assert_eq!(a.open_count(), 1);
    app.set_config(chosen(&b));
    app.run(SECOND);
    assert_eq!(app.running(), ("b".into(), false));
    app.set_config(chosen(&b).without_fallback());
    app.run(SECOND);
    assert_eq!((a.open_count(), b.open_count()), (1, 1));
}

#[test]
fn a_fallback_stops_when_it_is_forbidden() {
    let (a, b) = (TestDevice::new("a"), TestDevice::new("b"));
    b.unplug();
    let mut app = App::new(&[&a, &b], chosen(&b));
    app.run(SECOND);
    assert_eq!(app.running(), ("a".into(), true));
    app.set_config(chosen(&b).without_fallback());
    app.run(SECOND);
    let lost = app.connection.state();
    assert!(matches!(lost, ConnectionState::Lost(_)), "{lost:?}");
    assert_eq!(a.opened_output_config(), None);
    app.set_config(chosen(&b));
    app.run(SECOND);
    assert_eq!(app.running(), ("a".into(), true));
}

#[test]
fn a_change_of_the_list_is_told_once() {
    let (a, b) = (TestDevice::new("a"), TestDevice::new("b"));
    let mut app = App::new(&[&a], ConnectionConfig::new());
    assert!(app.connection.devices().is_empty());
    let events = app.run(5 * SECOND);
    assert!(!events.contains(&ConnectionEvent::DevicesChanged));
    assert_eq!(names(&app), ["a"]);
    // One that a search gives twice is listed once.
    *app.devices.lock() = vec![a.clone(), b.clone(), a.clone()];
    let events = app.run(5 * SECOND);
    assert_eq!(events, [ConnectionEvent::DevicesChanged]);
    assert_eq!(names(&app), ["a", "b"]);
}

#[test]
fn a_search_that_panics_finds_nothing_and_the_next_one_counts() {
    let a = TestDevice::new("a");
    let mut app = App::new(&[&a], ConnectionConfig::new());
    app.is_search_broken.store(true, Relaxed);
    app.run(SECOND);
    let lost = app.connection.state();
    assert_eq!(lost, ConnectionState::Lost(ConnectionError::NoDevice));
    app.is_search_broken.store(false, Relaxed);
    app.run(10 * SECOND);
    assert_eq!(app.running(), ("a".into(), false));
}

#[test]
fn an_inlet_has_the_channels_that_are_chosen() {
    let max_block = Samples::new(256);
    for (channels, expected) in [
        (None, 1),
        (Some(vec![3]), 1),
        (Some(vec![0, 1]), 2),
        (Some(vec![0, 1, 2, 3]), 4),
    ] {
        let mut config = ConnectionConfig::new();
        if let Some(channels) = channels {
            config = config.channels(channels);
        }
        let parts = config.input_inlet::<f32>(max_block, SampleRate::HZ_48000);
        assert_eq!(parts.writer.map().channels().count(), expected);
    }
}

#[cfg(feature = "serde")]
#[test]
fn a_configuration_is_saved_and_read_back() {
    let config = ConnectionConfig::new()
        .device(DeviceId::new("alsa:hw:CARD=Audio,DEV=0"))
        .without_fallback()
        .buffer_size(Samples::new(128))
        .channels([2, 3])
        .latency_offset(Seconds::new(0.01))
        .exact_sample_rate();
    let saved = serde_json::to_string(&config).unwrap();
    assert_eq!(
        serde_json::from_str::<ConnectionConfig>(&saved).unwrap(),
        config
    );
    // What an older version did not save is as by default.
    let read: ConnectionConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(read, ConnectionConfig::new());
}

#[test]
fn an_empty_list_of_channels_is_none() {
    let none = ConnectionConfig::new();
    assert_eq!(ConnectionConfig::new().channels([]), none);
    #[cfg(feature = "serde")]
    assert_eq!(
        serde_json::from_str::<ConnectionConfig>(r#"{"channels": []}"#).unwrap(),
        none
    );
}

#[test]
fn what_is_chosen_can_be_read() {
    let id = DeviceId::new("speakers");
    let config = ConnectionConfig::new()
        .device(id.clone())
        .without_fallback()
        .buffer_size(Samples::new(64))
        .channels([2, 3])
        .latency_offset(Seconds::new(0.01))
        .exact_sample_rate();
    assert_eq!(config.device, Some(id));
    assert!(!config.has_fallback);
    assert_eq!(config.buffer_size, Some(Samples::new(64)));
    assert_eq!(config.channels, Some(vec![2, 3]));
    assert_eq!(config.latency_offset, Seconds::new(0.01));
    assert!(config.is_sample_rate_exact);
}

#[test]
fn an_offset_that_is_no_number_is_zero() {
    let none = ConnectionConfig::new();
    for offset in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut set = ConnectionConfig::new();
        set.latency_offset = Seconds::new(offset);
        assert_eq!(set, none);
        assert_eq!(set, set.clone());
        assert_eq!(none.clone().latency_offset(Seconds::new(offset)), none);
        #[cfg(feature = "serde")]
        {
            let saved = serde_json::to_string(&set).unwrap();
            let read: ConnectionConfig = serde_json::from_str(&saved).unwrap();
            assert_eq!(read.latency_offset, Seconds::new(0.0));
        }
    }
    let mut other = ConnectionConfig::new();
    other.latency_offset = Seconds::new(0.01);
    assert_ne!(other, none);
}

#[test]
fn an_empty_list_of_channels_that_is_set_is_none() {
    let a = TestDevice::new("a");
    let mut app = App::new(&[&a], ConnectionConfig::new());
    app.run(SECOND);
    let mut config = ConnectionConfig::new();
    config.channels = Some(Vec::new());
    assert_eq!(config, ConnectionConfig::new());
    app.set_config(config.clone());
    app.run(SECOND);
    assert_eq!(a.open_count(), 1);
    // It also opens with it.
    let mut app = App::new(&[&a], config);
    app.run(SECOND);
    assert_eq!(app.running(), ("a".into(), false));
}
