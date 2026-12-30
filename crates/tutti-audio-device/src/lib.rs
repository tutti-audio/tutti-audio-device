//! Play a tutti audio graph on a sound card, and record from a sound card into one.
//!
//! An *audio graph* is a set of sound generators and effects wired together, built with
//! [`tutti_graph`]. This crate connects a graph to a device, such as speakers or a microphone. It
//! works with any device that implements [`OutputDevice`] or [`InputDevice`]. The devices of Linux,
//! macOS, Windows and web browsers are in `tutti-cpal`.
//!
//! Which devices to use is up to your program. An [`OutputConnection`] goes from one to the next.
//!
//! # Quick start
//!
//! This plays a graph on a device until the device is gone:
//!
//! ```no_run
//! use std::{thread, time::Duration};
//! use tutti_audio_device::tutti_graph::Renderer;
//! use tutti_audio_device::{Event, Output, OutputDevice, Routing};
//!
//! fn play(
//!     device: &impl OutputDevice,
//!     routing: Routing,
//!     renderer: Renderer<f32>,
//! ) -> Result<Renderer<f32>, Box<dyn std::error::Error>> {
//!     let config = device.output_config(None)?;
//!     let output = Output::open_resampled(device, config, routing, renderer)?;
//!     output.play()?;
//!     println!("playing on {device}");
//!     while !matches!(output.next_event(), Some(Event::Lost(_) | Event::Panicked)) {
//!         thread::sleep(Duration::from_millis(100));
//!     }
//!     // The renderer goes on where it was, on the next device.
//!     Ok(output.stop()?)
//! }
//! ```
//!
//! # Which type do you need?
//!
//! **To play a graph**, open an [`Output`] with a device and the graph's
//! [`Renderer`](tutti_graph::Renderer), the part that computes the sound. A [`Routing`] says
//! which of the graph's outputs plays on which speaker.
//!
//! **To record from a device**, or to run a microphone through effects, open an [`Input`]. It
//! pushes what the device records into an *inlet*, a node of [`tutti_nodes_inlet`] through
//! which sound from outside enters a graph. For a device that does not have the graph's sample
//! rate, use [`Input::open_resampled`].
//!
//! **To keep playing while devices come and go**, use an [`OutputConnection`], and an
//! [`InputConnection`] to record. They do the next two things for you. A [`ConnectionConfig`]
//! holds what a user chooses, the device among it, and can be saved. The connection says where it
//! is with [`state`](OutputConnection::state), and which devices there are with
//! [`devices`](OutputConnection::devices).
//!
//! **To move to another device**, call [`Output::stop`], which returns the renderer, and open a
//! new `Output` with it. Call [`Output::fade_out`] first, so that the sound does not
//! click. If opening fails, the [`OpenError`] gives the renderer back too.
//!
//! **To find out that a device is gone**, read [`Output::next_event`], which returns an
//! [`Event`]. Add a [`StallTimer`] for audio systems that stop without saying so. To be woken
//! instead of asking on a timer, use [`Output::with_notifier`].
//!
//! **To measure the stream** (delay, load, lost sound), read [`Output::status`] for a
//! [`OutputStatus`] and [`Input::status`] for an [`InputStatus`].
//!
//! **To line something up with what is heard**, take the [`OutputClock`] of a connection. Its
//! [`heard`](OutputClock::heard) frame is for a cursor on the screen, an [`InputTiming`] places a
//! key or a message on the graph, an [`OutputTiming`] says when to send one, and
//! [`InputClock::delay_behind`] how far to move a recording back.
//! [`unheard_frames`](OutputClock::unheard_frames) says what was rendered and never played. For one
//! open device, without a connection, there are [`OutputStatus::heard_at`],
//! [`OutputStatus::frame_at`] and [`OutputStatus::earliest_frame`].
//!
//! **To run without a sound card**, open a [`SilentDevice`]. For the tests of your program there is
//! `TestDevice`, behind the `test-device` feature.
//!
//! **To support another kind of device**, implement [`OutputDevice`] or [`InputDevice`], and
//! [`Stream`]. The device calls [`OutputCallback::render`] or [`InputCallback::capture`], and tells
//! a [`Reporter`] what goes wrong.
//!
//! # Sample rates and channels
//!
//! A graph has one sample rate (frames per second, where a *frame* is one value
//! for every channel). A device with another rate is an error at
//! [`Output::open`], and [`Output::open_resampled`] converts for it. The crate mixes no channels:
//! that is done by nodes in the graph.
//!
//! # Platforms
//!
//! The crate needs `std` and a target with native 64-bit atomics.
#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(unsafe_code)]

#[cfg(not(target_has_atomic = "64"))]
compile_error!(
    "tutti-audio-device needs native 64-bit atomics: it runs a graph in a device's callback and \
     reads its counts from another thread. There is no pure form of it: code with no audio \
     thread calls Renderer::render itself."
);

#[cfg(not(target_arch = "wasm32"))]
mod callback_state;
mod clock;
mod connection;
mod device;
mod error;
mod events;
mod fade;
mod id;
mod input;
mod input_connection;
mod output;
mod output_connection;
mod panic_catcher;
mod resampler;
mod routing;
mod silent;
mod stall;
mod status;
#[cfg(feature = "test-device")]
mod test_device;
#[cfg(any(target_arch = "wasm32", test))]
mod web_callback_state;

#[cfg(target_arch = "wasm32")]
use web_callback_state as callback_state;

pub use clock::{InputTiming, OutputClock, OutputTiming};
pub use connection::{
    ConnectionConfig, ConnectionError, ConnectionEvent, ConnectionState, ListedDevice, OpenDevice,
};
pub use device::{InputDevice, OutputDevice, Stream, StreamConfig};
pub use error::{DeviceError, DeviceErrorKind, OpenError, OpenErrorKind, StopError};
pub use events::{Event, Reporter};
pub use id::DeviceId;
pub use input::{Input, InputCallback, InputTime};
pub use input_connection::{InputClock, InputConnection, InputInlet};
pub use output::{Output, OutputCallback, OutputTime};
pub use output_connection::{GraphOutput, OutputConnection};
pub use routing::Routing;
pub use silent::SilentDevice;
pub use stall::StallTimer;
pub use status::{InputStatus, OutputStatus};
#[cfg(feature = "test-device")]
#[cfg_attr(docsrs, doc(cfg(feature = "test-device")))]
pub use test_device::TestDevice;

/// Runs the examples of the README as documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

/// [`Sample`](rubato::Sample), the second bound of the float of [`Output::open_resampled`],
/// re-exported.
pub use rubato;
/// The channel counts and sample formats this crate builds on, re-exported.
pub use tutti_buffers;
/// The audio graph, re-exported for the `Renderer`, node keys and units this crate takes.
pub use tutti_graph;
/// The inlet nodes, re-exported for the `InletWriter` an [`Input`] pushes into.
pub use tutti_nodes_inlet;
/// Wake-ups from the audio thread, re-exported for the `Notifier` a stream takes.
pub use tutti_rt_notify;
/// Clocks that also work in a web page, re-exported for the `Instant` this crate takes.
pub use web_time;
