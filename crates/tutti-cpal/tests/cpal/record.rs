//! The `record` example's recorder, on two fake devices that keep one time.

#[path = "../../examples/record/take.rs"]
mod take;

use crate::fake::FakeCard;
use std::io::Cursor;
use std::time::Duration;
use take::{DeviceSetup, Recorder};
use tutti_cpal::cpal::{Error, ErrorKind};
use tutti_cpal::tutti_audio_device::StreamConfig;
use tutti_cpal::tutti_audio_device::tutti_buffers::{ChannelMap, SampleFormat};
use tutti_cpal::tutti_audio_device::tutti_graph::SampleRate;
use tutti_cpal::tutti_audio_device::web_time::Instant;

const RATE: usize = 48_000;
/// The frames of a bar of four beats at 120 a minute.
const BAR_FRAMES: usize = 96_000;
/// What both devices' clocks read when input frame 0 is captured.
const CLOCK_START: Duration = Duration::from_secs(1);

/// The figures of a pair of devices.
#[derive(Clone, Copy)]
struct DeviceFigures {
    /// The frames of each callback.
    input_frames: usize,
    output_frames: usize,
    /// How long after its first frame was captured an input callback comes, and how long after
    /// an output callback its first frame is heard.
    input_latency: Duration,
    output_latency: Duration,
    /// How long after the input the output starts to call back.
    output_late: Duration,
    /// Whether the input states when it captured.
    input_is_timed: bool,
    /// How much faster the input's clock runs than the output's, in parts per million.
    drift: f64,
}

impl DeviceFigures {
    fn new(input_frames: usize, output_frames: usize, input_ms: u64, output_ms: u64) -> Self {
        Self {
            input_frames,
            output_frames,
            input_latency: Duration::from_millis(input_ms),
            output_latency: Duration::from_millis(output_ms),
            output_late: Duration::ZERO,
            input_is_timed: true,
            drift: 0.0,
        }
    }
}

fn to_frames(time: Duration) -> usize {
    (time.as_secs_f64() * RATE as f64).round() as usize
}

fn to_duration(frames: usize) -> Duration {
    Duration::from_secs_f64(frames as f64 / RATE as f64)
}

/// The two devices and what went through them.
struct Simulation {
    devices: DeviceFigures,
    input: FakeCard,
    output: FakeCard,
    input_calls: usize,
    output_calls: usize,
    /// Everything played.
    played_samples: Vec<f32>,
}

impl Simulation {
    fn new(devices: DeviceFigures) -> Self {
        let simulation = Self {
            devices,
            input: FakeCard::new(),
            output: FakeCard::new(),
            input_calls: 0,
            output_calls: 0,
            played_samples: Vec::new(),
        };
        let start = Instant::now();
        for (card, frames) in [
            (&simulation.input, devices.input_frames),
            (&simulation.output, devices.output_frames),
        ] {
            card.run_clock(start, CLOCK_START);
            card.set_buffer_size(frames as u32);
        }
        simulation
    }

    fn start_recorder(&self, monitor: bool) -> Recorder<Cursor<Vec<u8>>> {
        let config = StreamConfig {
            channels: ChannelMap::MONO,
            sample_rate: SampleRate::new(RATE as f64).unwrap(),
            format: SampleFormat::F32,
            buffer_size: None,
        };
        let (input, output) = (self.input.to_device(), self.output.to_device());
        let device_setup = |device| DeviceSetup { device, config };
        let file = Cursor::new(Vec::new());
        Recorder::start(device_setup(&input), device_setup(&output), monitor, file).unwrap()
    }

    /// The next callback of whichever device has one first, `microphone` saying what input
    /// frame `n` is; `true` for an output callback.
    fn call_next_device(&mut self, microphone: impl Fn(usize) -> f32) -> bool {
        let devices = self.devices;
        let first = self.input_calls * devices.input_frames;
        let captured = CLOCK_START + to_duration(first).div_f64(1.0 + devices.drift * 1e-6);
        let arrives = captured + devices.input_latency;
        let frame = self.output_calls * devices.output_frames;
        let plays = CLOCK_START + devices.input_latency + devices.output_late + to_duration(frame);
        if arrives <= plays {
            let buffer: Vec<f32> = (first..first + devices.input_frames)
                .map(microphone)
                .collect();
            let captured = if devices.input_is_timed {
                captured
            } else {
                arrives + Duration::from_millis(1)
            };
            self.input.call_input(&buffer, arrives, captured);
            self.input_calls += 1;
            false
        } else {
            let mut buffer = vec![0.0_f32; devices.output_frames];
            self.output
                .call_output(&mut buffer, plays, plays + devices.output_latency);
            self.played_samples.extend_from_slice(&buffer);
            self.output_calls += 1;
            true
        }
    }

    /// Calls the devices until the take ends, the app's tick after each output callback.
    fn until_recorded(
        &mut self,
        recorder: &mut Recorder<Cursor<Vec<u8>>>,
        microphone: impl Fn(usize) -> f32 + Copy,
    ) -> Result<(), String> {
        while self.played_samples.len() < 3 * BAR_FRAMES {
            if self.call_next_device(microphone) {
                match recorder.tick(Instant::now()) {
                    Ok(true) => return Ok(()),
                    Ok(false) => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
        }
        panic!("the take did not end");
    }
}

/// The samples of a mono `f32` WAV file.
fn read_samples(file: &[u8]) -> Vec<f32> {
    let data = file.windows(4).position(|bytes| bytes == b"data").unwrap() + 8;
    let (samples, _) = file[data..].as_chunks::<4>();
    samples
        .iter()
        .map(|&bytes| f32::from_le_bytes(bytes))
        .collect()
}

/// A player hears the output frame `into` frames after the punch in and answers it at once with
/// one sample: it belongs on frame `into` of the take.
fn pulse_lands_on_its_frame(devices: DeviceFigures, into: usize) {
    let mut simulation = Simulation::new(devices);
    let mut recorder = simulation.start_recorder(false);
    // The play starts one output buffer in, and the punch a bar after it.
    let punch = devices.output_frames + BAR_FRAMES;
    let answered = punch + into;
    // Output frame `f` is heard at this many frames past `f` on the input's count.
    let total_latency = devices.input_latency + devices.output_late + devices.output_latency;
    let nominal = (answered + to_frames(total_latency)) as f64;
    let pulse = (nominal * (1.0 + devices.drift * 1e-6)).round() as usize;
    simulation
        .until_recorded(
            &mut recorder,
            move |frame| if frame == pulse { 0.9 } else { 0.0 },
        )
        .unwrap();
    let (file, report) = recorder.finish().unwrap();
    let take = read_samples(file.get_ref());

    assert_eq!((report.frames, take.len()), (BAR_FRAMES as u64, BAR_FRAMES));
    let losses = [
        report.holes,
        report.tap_lost,
        report.input_dropped,
        report.inlet_lost,
        report.dropouts,
    ];
    assert_eq!(losses, [0; 5], "{report:?}");
    let (found, peak) = take
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .unwrap();
    assert!(peak.abs() > 0.3, "{peak}");
    assert!(found.abs_diff(into) <= 1, "{found} {into} {report:?}");
    // Behind the punch by at least what the inlet's ring holds.
    assert!(report.delay > 2048, "{report:?}");
}

#[test]
fn a_pulse_played_in_time_lands_on_its_frame_of_the_take() {
    pulse_lands_on_its_frame(DeviceFigures::new(480, 480, 30, 20), 10_000);
    pulse_lands_on_its_frame(DeviceFigures::new(480, 480, 45, 5), 10_000);
}

// With one device's callbacks several of the other's, the inlet's ring goes far up and down
// about its level, and the delay stays where the start put it.
#[test]
fn a_take_starts_in_its_place_whatever_the_callbacks_bring() {
    pulse_lands_on_its_frame(DeviceFigures::new(256, 1024, 30, 20), 10_000);
    pulse_lands_on_its_frame(DeviceFigures::new(1024, 256, 30, 20), 10_000);
}

// The inlet has not learned the difference this soon, and a sound drifts from its place as the
// take goes on, so this looks at the start of the take, which is what is placed.
#[test]
fn a_take_starts_in_its_place_with_the_devices_clocks_apart() {
    for drift in [1000.0, -1000.0] {
        let mut devices = DeviceFigures::new(480, 480, 30, 20);
        devices.drift = drift;
        pulse_lands_on_its_frame(devices, 200);
    }
}

#[test]
fn a_pulse_lands_on_its_frame_after_the_input_dropped_frames() {
    // The input runs 0.4 s before the output takes anything: more than the inlet's ring holds.
    let mut devices = DeviceFigures::new(480, 480, 30, 20);
    devices.output_late = Duration::from_millis(400);
    pulse_lands_on_its_frame(devices, 10_000);
}

#[test]
fn a_take_that_no_reading_can_place_is_refused() {
    let mut devices = DeviceFigures::new(480, 480, 30, 20);
    devices.input_is_timed = false;
    let mut simulation = Simulation::new(devices);
    let mut recorder = simulation.start_recorder(false);
    let error = simulation
        .until_recorded(&mut recorder, |_| 0.0)
        .unwrap_err();
    assert!(error.contains("could not be placed"), "{error}");
}

#[test]
fn the_input_is_heard_only_when_monitoring() {
    for (monitor, level) in [(false, 0.0), (true, 0.05)] {
        let mut simulation = Simulation::new(DeviceFigures::new(480, 480, 30, 20));
        let _recorder = simulation.start_recorder(monitor);
        while simulation.played_samples.len() <= 12_000 {
            simulation.call_next_device(|_| 0.5);
        }
        // Between the first click and the second, once the inlet has started.
        let between = simulation.played_samples[12_000];
        assert!((between - level).abs() < 0.001, "{monitor}: {between}");
    }
}

#[test]
fn a_recording_ends_when_a_stream_stalls_or_goes() {
    let mut simulation = Simulation::new(DeviceFigures::new(480, 480, 30, 20));
    let mut recorder = simulation.start_recorder(false);
    while !simulation.call_next_device(|_| 0.0) {}
    let start = Instant::now();
    assert!(!recorder.tick(start).unwrap());
    let stalled = recorder.tick(start + Duration::from_secs(2));
    assert!(stalled.unwrap_err().to_string().contains("stopped calling"));
    simulation
        .input
        .call_error(Error::new(ErrorKind::DeviceNotAvailable));
    let gone = recorder.tick(start);
    assert!(gone.unwrap_err().to_string().contains("gone"));
}
