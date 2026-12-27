//! Sound cards for tutti, through [`cpal`].
//!
//! [`Device`] is a device of the system, such as speakers or a microphone. [`tutti_audio_device`]
//! plays an *audio graph* on it, a set of sound generators and effects wired together, or records
//! from it into one.
//!
//! # Quick start
//!
//! This plays a tone for two seconds on the default device. It needs `tutti-nodes-oscillator`
//! and `tutti-units` beside this crate; the README has the `[dependencies]` lines.
//!
//! ```no_run
//! use std::{thread, time::Duration};
//! use tutti_cpal::Device;
//! use tutti_cpal::tutti_audio_device::tutti_graph::{ChannelMap, Graph, NodeKey, Port, Wire};
//! use tutti_cpal::tutti_audio_device::{Output, OutputDevice, Routing};
//! use tutti_nodes_oscillator::{Oscillator, OscillatorWave};
//! use tutti_units::{Amplitude, Hz};
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // The speakers or headphones the system uses by default, and settings they accept.
//!     let device = Device::default_output().ok_or("no output device")?;
//!     let config = device.output_config(None)?;
//!
//!     // A graph with one node, a 440 Hz sine wave at a tenth of full volume. The graph has to run at
//!     // the device's sample rate: `open` does not resample.
//!     let parts = Graph::<f32>::builder().sample_rate(config.sample_rate).build()?;
//!     let mut graph = parts.graph;
//!     let amplitude = Amplitude::new(0.1).ok_or("no amplitude")?;
//!     let (sine, _controls) = Oscillator::new(OscillatorWave::Sine, Hz::new(440.0), amplitude);
//!     // Keys are names you choose for the nodes and outputs of a graph.
//!     let (oscillator, speaker) = (NodeKey::new(1), NodeKey::new(2));
//!     let added = graph.add(oscillator, sine).map_err(|error| error.to_string())?;
//!     let [sine_out] = added.audio_outputs().indices()?;
//!     // Wire the sine to a one-channel output of the graph.
//!     let output_port = graph.add_output(speaker, ChannelMap::MONO)?;
//!     graph.connect(Wire::audio(Port::new(oscillator, sine_out), output_port))?;
//!     graph.commit()?;
//!
//!     // Play that one channel on the left and the right speaker of the device.
//!     let routing = Routing::by_speaker(speaker, ChannelMap::MONO, config.channels);
//!     let routing = routing.ok_or("no speakers")?;
//!     // Declared after `graph`, so it is dropped before it.
//!     let output = Output::open(&device, config, routing, parts.renderer)?;
//!     output.play()?;
//!     thread::sleep(Duration::from_secs(2));
//!     Ok(())
//! }
//! ```
//!
//! # What is where
//!
//! This crate has the devices, and [`tutti_audio_device`] has what is done with them: playing,
//! recording, and finding out that a device is gone. Its page says which type to use for what.
//!
//! # Letting the user choose a device
//!
//! [`Device::outputs`] and [`Device::inputs`] list the devices for a menu. Save the
//! [`Device::id`] of the chosen one, and find it again with [`Device::output`] or
//! [`Device::input`]. With the `serde` feature the id can be part of the settings.
//! [`Device::output_capabilities`] has the sample rates and buffer sizes to choose from.
//!
//! Whether it is a pair of headphones or a Bluetooth device is in cpal's description, which
//! [`Device::as_cpal`] leads to. Many audio systems do not say it.
//!
//! # Which speaker is which channel
//!
//! cpal does not say it, so [`StreamConfig::channels`](tutti_audio_device::StreamConfig::channels)
//! is the usual order of the audio system. One and two channels are mono and stereo everywhere.
//!
//! | Audio system | 4 channels | 6 channels | 8 channels |
//! |---|---|---|---|
//! | ALSA | front, back | front, back, centre, low | front, back, centre, low, sides |
//! | WASAPI, PulseAudio | front, back | front, centre, low, back | front, centre, low, back, sides |
//! | WebAudio | front, back | front, centre, low, sides | numbered |
//! | others | numbered | numbered | numbered |
//!
//! PulseAudio also has:
//!
//! | Channels | Speakers |
//! |---|---|
//! | 3 | front, centre |
//! | 5 | front, centre, back |
//! | 7 | front, centre, low, back, back centre |
//! | 10 | the 8 above, front top |
//! | 12 | the 10 above, back top |
//!
//! All other counts are numbered. Speakers that the user has set up in another order are not
//! recognized, and neither is an audio interface whose outputs are no speakers.
//!
//! # Examples in the repository
//!
//! Each is started with `cargo run --example <name>`:
//!
//! * `sine`: a tone on the default output.
//! * `microphone`: the default microphone, played back quieter.
//! * `record`: four beats from the microphone into a WAV file, after four clicks.
//! * `transport`: a metronome that starts, loops, changes tempo and stops.
//! * `unplug`: a tone that moves to the new default device when its device goes away.
//!
//! # Platform support
//!
//! Linux, macOS, Windows and web browsers (`wasm32-unknown-unknown`, through WebAudio).
//!
//! In a web page:
//!
//! * There is no sound before the user has clicked on the page or pressed a key. See
//!   [`Output::is_waiting_for_user`](tutti_audio_device::Output::is_waiting_for_user).
//! * There is only the default output, and no input.
//! * The buffer lasts at least 43 ms, which is 2048 frames at 48 kHz, because browsers lose sound
//!   with shorter ones.
//!
//! Building on Linux needs the ALSA headers (`libasound2-dev` and `pkg-config` on Debian and
//! Ubuntu). It needs `std` and a target with native 64-bit atomics.
//!
//! # Crate features
//!
//! * `realtime` (default): asks the system for real-time priority for the callback's thread,
//!   where cpal starts that thread.
//! * `realtime-dbus`: asks for it on Linux through D-Bus, which needs the libdbus headers.
//! * `asio`: the ASIO audio system on Windows.
//! * `jack`: the JACK audio server, which is used while it runs and not started.
//! * `pipewire`: the PipeWire audio server.
//! * `pulseaudio`: the PulseAudio sound server.
//! * `wasm-bindgen`: WebAudio, for web browsers.
//! * `serde`: saves a [`DeviceId`](tutti_audio_device::DeviceId) and a
//!   [`ConnectionConfig`](tutti_audio_device::ConnectionConfig) with the settings of an app.
//!
//! [`Device::outputs`] and [`Device::inputs`] list the devices of the default audio system.
//! [`Device::all_outputs`] and [`Device::all_inputs`] list those of ASIO and JACK too, for a menu
//! that the user opens.
//!
//! Each but `serde` turns on the cpal feature of the same name; cpal's documentation says what each
//! needs to build.
#![forbid(unsafe_code)]

mod capabilities;
mod device;
mod error;
mod format;
mod list;
mod speakers;
#[cfg(target_arch = "wasm32")]
mod web;

pub use capabilities::Capabilities;
pub use device::Device;

/// Runs the examples of the README as documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

/// cpal, re-exported for the devices that a [`Device`] is made from.
pub use cpal;
/// What plays on a [`Device`] and records from it, re-exported.
pub use tutti_audio_device;
