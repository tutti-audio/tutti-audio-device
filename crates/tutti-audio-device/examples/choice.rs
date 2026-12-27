//! A connection whose device the user chooses, on two test devices that need no sound card.
//!
//! `cargo run -p tutti-audio-device --example choice --features test-device`

use std::time::Duration;
use tutti_audio_device::tutti_buffers::ChannelMap;
use tutti_audio_device::tutti_graph::{Graph, NodeKey};
use tutti_audio_device::web_time::Instant;
use tutti_audio_device::{ConnectionConfig, GraphOutput, OutputConnection, TestDevice};

const SPEAKERS: NodeKey = NodeKey::new(1);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut parts = Graph::<f32>::builder().build()?;
    parts.graph.add_output(SPEAKERS, ChannelMap::STEREO)?;
    parts.graph.commit()?;

    let (speakers, headphones) = (TestDevice::new("speakers"), TestDevice::new("headphones"));
    let devices = [speakers.clone(), headphones.clone()];
    let output = GraphOutput::new(SPEAKERS, ChannelMap::STEREO);
    let config = ConnectionConfig::new();
    let mut connection =
        OutputConnection::new(parts.renderer, [output], config, move |_| devices.clone());

    // What a program does on its own thread, here on a clock that goes on by itself.
    let mut now = Instant::now();
    let played = [speakers, headphones.clone()];

    println!("the default:");
    run(&mut connection, &mut now, &played);
    println!("devices: {:?}", connection.devices());

    println!("the headphones, chosen:");
    let config = ConnectionConfig::new().device(headphones.id());
    connection.set_config(config, now);
    run(&mut connection, &mut now, &played);
    println!("state: {:?}", connection.state());

    println!("they are unplugged:");
    headphones.unplug();
    run(&mut connection, &mut now, &played);
    println!("state: {:?}", connection.state());
    Ok(())
}

/// Polls for three seconds, in which the devices ask for sound, and prints what happens.
fn run(connection: &mut OutputConnection<f32>, now: &mut Instant, devices: &[TestDevice]) {
    let end = *now + Duration::from_secs(3);
    while let Some(next) = connection.poll(*now) {
        while let Some(event) = connection.next_event() {
            println!("  {event:?}");
        }
        if next > end {
            break;
        }
        for device in devices {
            device.render(480);
        }
        *now = next;
    }
    *now = end;
}
