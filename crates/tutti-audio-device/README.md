# tutti-audio-device

[![CI](https://github.com/tutti-audio/tutti-audio-device/actions/workflows/ci.yml/badge.svg)](https://github.com/tutti-audio/tutti-audio-device/actions/workflows/ci.yml)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![rust 1.100+](https://img.shields.io/badge/rust-1.100%2B-orange.svg)](https://github.com/tutti-audio/tutti-audio-device/blob/main/Cargo.toml)

tutti-audio-device lets a Rust program play an audio graph on a sound device, and record from one
into a graph. An audio graph is a set of sound generators and effects wired together.

* Play a graph, also on a device with another sample rate.
* Feed a microphone or line input into the graph.
* Keep playing when a device is unplugged, and go to a better one when it is plugged in.
* Let the user choose a device, and save the choice.
* Measure the delay and the glitches, and line up what is on screen, what is played on a keyboard
  and what is recorded with what is heard.
* Run without a sound card, and test without one.
* Support a new kind of device by implementing two small traits.

The sound cards of Linux, macOS, Windows and web browsers are in
[tutti-cpal](https://github.com/tutti-audio/tutti-audio-device/tree/main/crates/tutti-cpal). Its page has a
program to start from.

## Example

This plays on the first of `devices` that opens, and on the next one when it is gone:

```rust,no_run
use std::thread;
use tutti_audio_device::tutti_graph::Renderer;
use tutti_audio_device::web_time::Instant;
use tutti_audio_device::{
    ConnectionConfig, DeviceId, GraphOutput, OutputConnection, OutputDevice,
};

fn play<D: OutputDevice + 'static>(
    renderer: Renderer<f32>,
    speakers: GraphOutput,
    devices: impl FnMut(Option<&DeviceId>) -> Vec<D> + Send + 'static,
) {
    // The default: the first that opens. `ConnectionConfig::device` chooses one.
    let config = ConnectionConfig::new();
    let mut connection = OutputConnection::new(renderer, [speakers], config, devices);
    while let Some(next) = connection.poll(Instant::now()) {
        while let Some(event) = connection.next_event() {
            println!("{event:?}");
        }
        thread::park_timeout(next.saturating_duration_since(Instant::now()));
    }
}
```

## More

* The examples run without a sound card: `cargo run --example choice --features test-device`
  chooses devices, and `--example timing` places a key on the graph.
* `cargo doc --open` shows the documentation of every type. The page of `OutputDevice` has a whole
  device of one's own.
* Needs Rust 1.100 or newer.

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/tutti-audio/tutti-audio-device/blob/main/LICENSE-APACHE) or
[MIT license](https://github.com/tutti-audio/tutti-audio-device/blob/main/LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
this crate by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.
