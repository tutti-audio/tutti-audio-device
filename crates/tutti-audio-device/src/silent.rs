//! A device that plays nowhere.

use crate::{
    DeviceError, DeviceErrorKind, DeviceId, OutputCallback, OutputDevice, OutputTime, Reporter,
    Stream, StreamConfig,
};
use core::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tutti_buffers::{ChannelMap, SampleFormat};
use tutti_graph::{Float, SampleRate, Samples};
use web_time::Instant;

/// The frames asked for at once, if the configuration does not say.
const BUFFER: Samples = Samples::new(512);

/// The most values asked for at once, 11 seconds of stereo at 48 kHz. A device refuses a size like
/// that.
const MAX_BUFFER: usize = 1 << 20;

/// The time that is made up for after the thread slept too long, or 8 buffers if they are longer.
/// More is left out, as after the computer was asleep. A timer can be 16 ms late.
const MAX_BEHIND: Duration = Duration::from_millis(100);

/// A device that plays the graph in real time and throws the sound away.
///
/// Use it on a computer without a sound card, such as a server, or while the user has none plugged
/// in: the graph runs as with a sound card, so its time goes on and meters move.
///
/// It asks for sound on a thread of its own, at the rate that the graph wants (48 kHz if it does
/// not matter), for two channels and 512 frames at a time. It takes another [`StreamConfig`] too.
/// The thread has an ordinary priority, and nothing is late if it is late.
///
/// It needs threads, so in a web page it does not open.
///
/// # Examples
///
/// ```
/// use std::{thread, time::Duration};
/// use tutti_audio_device::tutti_graph::Graph;
/// use tutti_audio_device::{Output, OutputDevice, Routing, SilentDevice};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let config = SilentDevice.output_config(None)?;
/// let parts = Graph::<f32>::builder().sample_rate(config.sample_rate).build()?;
/// let output = Output::open(&SilentDevice, config, Routing::new(), parts.renderer)?;
/// output.play()?;
/// while output.status().frames == 0 {
///     thread::sleep(Duration::from_millis(1));
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SilentDevice;

impl fmt::Display for SilentDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("No sound")
    }
}

impl OutputDevice for SilentDevice {
    fn output_id(&self) -> Option<DeviceId> {
        Some(DeviceId::new("silent"))
    }

    fn output_config(&self, sample_rate: Option<SampleRate>) -> Result<StreamConfig, DeviceError> {
        Ok(StreamConfig {
            channels: ChannelMap::STEREO,
            sample_rate: sample_rate.unwrap_or(SampleRate::HZ_48000),
            format: SampleFormat::F32,
            buffer_size: Some(BUFFER),
        })
    }

    fn open_output<F: Float>(
        &self,
        config: StreamConfig,
        mut callback: OutputCallback<F>,
        reporter: Reporter,
    ) -> Result<Box<dyn Stream>, DeviceError> {
        let refused = || DeviceError::new(DeviceErrorKind::UnsupportedConfig);
        let frames = config.buffer_size.unwrap_or(BUFFER).get().max(1);
        let channels = config.channels.channels().count();
        if channels == 0 || frames.saturating_mul(channels) > MAX_BUFFER {
            return Err(refused());
        }
        let period = Duration::try_from_secs_f64(frames as f64 / config.sample_rate.get())
            .map_err(|_| refused())?;
        let shared = Arc::new(Shared::default());
        let start = Instant::now();
        let on_thread = Arc::clone(&shared);
        let run = move || {
            // Dropped with the callback, when the stream closes.
            let _reporter = reporter;
            let mut buffer = vec![0.0_f32; frames * channels];
            on_thread.run(period, || {
                let now = start.elapsed();
                let time = OutputTime {
                    called: now,
                    heard: now + period,
                };
                callback.render(&mut buffer, time, |value: f32| value);
            });
        };
        let thread = thread::Builder::new().name("silent device".into());
        let thread = thread.spawn(run).map_err(|error| {
            DeviceError::new(DeviceErrorKind::Other).with_message(error.to_string())
        })?;
        Ok(Box::new(SilentStream {
            shared,
            start,
            frames: Samples::new(frames),
            thread: Some(thread),
        }))
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Clone, Copy, Default)]
struct State {
    is_playing: bool,
    is_closed: bool,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, update: impl FnOnce(&mut State)) {
        update(&mut self.state());
        self.changed.notify_one();
    }

    /// Calls `render` once in each `period` while the stream plays, until it is closed.
    fn run(&self, period: Duration, mut render: impl FnMut()) {
        let mut next = None;
        let mut state = self.state();
        while !state.is_closed {
            if !state.is_playing {
                next = None;
                state = self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            let now = Instant::now();
            let due = *next.get_or_insert(now);
            if let Some(early) = due
                .checked_duration_since(now)
                .filter(|early| !early.is_zero())
            {
                let waited = self.changed.wait_timeout(state, early);
                state = waited.unwrap_or_else(PoisonError::into_inner).0;
                continue;
            }
            next = Some(next_due(due, now, period));
            drop(state);
            render();
            state = self.state();
        }
    }
}

/// Returns when to render after the time `due`, if it is `now` already.
fn next_due(due: Instant, now: Instant, period: Duration) -> Instant {
    let longest = MAX_BEHIND.max(period.saturating_mul(8));
    if now.saturating_duration_since(due) > longest {
        return now + period;
    }
    // From the time it was due, so that no lateness adds up.
    due + period
}

struct SilentStream {
    shared: Arc<Shared>,
    start: Instant,
    frames: Samples,
    thread: Option<JoinHandle<()>>,
}

impl Stream for SilentStream {
    fn play(&self) -> Result<(), DeviceError> {
        self.shared.update(|state| state.is_playing = true);
        Ok(())
    }

    fn pause(&self) -> Result<(), DeviceError> {
        self.shared.update(|state| state.is_playing = false);
        Ok(())
    }

    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn buffer_size(&self) -> Option<Samples> {
        Some(self.frames)
    }
}

impl Drop for SilentStream {
    fn drop(&mut self) {
        self.shared.update(|state| state.is_closed = true);
        if let Some(thread) = self.thread.take() {
            // The graph's panics do not leave the callback, so there is nothing to pass on.
            let _ = thread.join();
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::{Output, Routing};
    use tutti_graph::Graph;

    fn output(config: StreamConfig) -> (Graph<f32>, Output<f32>) {
        let rate = config.sample_rate;
        let parts = Graph::<f32>::builder().sample_rate(rate).build().unwrap();
        let output = Output::open(&SilentDevice, config, Routing::new(), parts.renderer).unwrap();
        (parts.graph, output)
    }

    #[test]
    fn it_plays_in_real_time_and_only_while_it_plays() {
        let rate = SampleRate::HZ_96000;
        let config = SilentDevice.output_config(Some(rate)).unwrap();
        assert_eq!(config.sample_rate, rate);
        let (_graph, output) = output(config);
        thread::sleep(Duration::from_millis(20));
        assert_eq!(output.status().callbacks, 0);

        let start = Instant::now();
        output.play().unwrap();
        while output.status().frames < 19_200 {
            thread::sleep(Duration::from_millis(1));
        }
        // 200 ms, less the buffer that is asked for at once. A busy computer can only be later.
        assert!(start.elapsed() >= Duration::from_millis(190));
        let period = Duration::from_secs_f64(512.0 / 96_000.0);
        assert_eq!(output.status().latency, Some(period));

        output.pause().unwrap();
        // The callback that was running.
        thread::sleep(Duration::from_millis(20));
        let frames = output.status().frames;
        thread::sleep(Duration::from_millis(50));
        assert_eq!(output.status().frames, frames);
        output.play().unwrap();
        while output.status().frames == frames {
            thread::sleep(Duration::from_millis(1));
        }
        output.stop().unwrap();
    }

    #[test]
    fn lateness_does_not_add_up_and_a_long_sleep_is_left_out() {
        let ms = Duration::from_millis;
        let due = Instant::now();
        assert_eq!(next_due(due, due + ms(3), ms(10)), due + ms(10));
        // A late timer is made up for, also with short buffers.
        assert_eq!(next_due(due, due + ms(90), ms(1)), due + ms(1));
        assert_eq!(next_due(due, due + ms(700), ms(100)), due + ms(100));
        let hour = ms(3_600_000);
        assert_eq!(next_due(due, due + hour, ms(10)), due + hour + ms(10));
    }

    #[test]
    fn it_refuses_what_no_device_has() {
        let config = SilentDevice.output_config(None).unwrap();
        let huge = StreamConfig {
            buffer_size: Some(Samples::new(usize::MAX / 2)),
            ..config
        };
        // It is opened with its own size then, as a device is.
        let (_graph, output) = output(huge);
        output.play().unwrap();
        while output.status().callbacks == 0 {
            thread::sleep(Duration::from_millis(1));
        }
        let none = StreamConfig {
            channels: ChannelMap::EMPTY,
            ..config
        };
        let renderer = Graph::<f32>::builder().build().unwrap().renderer;
        assert!(Output::open(&SilentDevice, none, Routing::new(), renderer).is_err());
    }

    #[test]
    fn it_takes_other_settings() {
        let config = StreamConfig {
            channels: ChannelMap::MONO,
            buffer_size: Some(Samples::new(100)),
            ..SilentDevice.output_config(None).unwrap()
        };
        let (_graph, output) = output(config);
        output.play().unwrap();
        while output.status().callbacks == 0 {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(output.status().max_callback, Samples::new(100));
    }
}
