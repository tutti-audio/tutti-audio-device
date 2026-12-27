//! Plays a quiet 440 Hz tone on the default output, and when that device goes away, carries
//! on with another one. Unplug headphones to see it. Ctrl-C ends it.
//!
//! `cargo run --example unplug`

#[path = "../sine/patch.rs"]
mod patch;

use patch::{Patch, SPEAKER, patch};
use std::thread;
use tutti_cpal::Device;
use tutti_cpal::tutti_audio_device::tutti_graph::{ChannelMap, SampleRate};
use tutti_cpal::tutti_audio_device::web_time::Instant;
use tutti_cpal::tutti_audio_device::{
    ConnectionConfig, ConnectionEvent, DeviceId, GraphOutput, OutputConnection,
};

/// The outputs there are now, the default one first.
fn find_devices(_: Option<&DeviceId>) -> Vec<Device> {
    let others = Device::outputs().unwrap_or_default();
    Device::default_output().into_iter().chain(others).collect()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The sound is converted for a device without this rate. `graph` is bound before the
    // connection, so it goes after it: the connection holds its renderer.
    let Patch {
        renderer,
        graph: _graph,
    } = patch(SampleRate::HZ_48000)?;
    let tone = GraphOutput::new(SPEAKER, ChannelMap::MONO);
    let config = ConnectionConfig::new();
    let mut connection = OutputConnection::new(renderer, [tone], config, find_devices);
    while let Some(next) = connection.poll(Instant::now()) {
        while let Some(event) = connection.next_event() {
            match event {
                ConnectionEvent::Opened(device) => println!("playing on {}", device.name),
                ConnectionEvent::Lost { error, .. } => println!("no sound: {error}"),
                other => println!("{other:?}"),
            }
        }
        thread::park_timeout(next.saturating_duration_since(Instant::now()));
    }
    Ok(())
}
