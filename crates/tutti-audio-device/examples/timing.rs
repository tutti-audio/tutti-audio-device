//! A key that plays on a graph, and the time to send what goes with it, on a test device.
//!
//! `cargo run -p tutti-audio-device --example timing --features test-device`

use std::time::Duration;
use tutti_audio_device::tutti_buffers::ChannelMap;
use tutti_audio_device::tutti_graph::{Graph, NodeKey, Samples};
use tutti_audio_device::web_time::Instant;
use tutti_audio_device::{ConnectionConfig, GraphOutput, OutputConnection, TestDevice};

const SPEAKERS: NodeKey = NodeKey::new(1);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut parts = Graph::<f32>::builder().build()?;
    parts.graph.add_output(SPEAKERS, ChannelMap::STEREO)?;
    parts.graph.commit()?;

    let speakers = TestDevice::new("speakers").with_latency(Duration::from_millis(30));
    let found = speakers.clone();
    let output = GraphOutput::new(SPEAKERS, ChannelMap::STEREO);
    let config = ConnectionConfig::new();
    let mut connection =
        OutputConnection::new(parts.renderer, [output], config, move |_| [found.clone()]);
    let now = Instant::now();
    let _ = connection.poll(now);
    let _ = connection.poll(now);
    for _ in 0..100 {
        speakers.render(480);
    }

    let clock = connection.clock();
    println!(
        "rendered to frame {:?}, heard to {:?}",
        clock.rendered(),
        clock.heard()
    );

    let mut keyboard = clock.input_timing();
    let pressed = Instant::now() - Duration::from_millis(3);
    let Some(frame) = keyboard.frame(pressed, Samples::ZERO) else {
        return Err("there is no device".into());
    };
    let mut port = clock.output_timing();
    let time = port.instant(frame).unwrap_or_else(|| port.now());
    println!(
        "the key plays at frame {frame:?}, heard in {:?}",
        time.saturating_duration_since(Instant::now())
    );
    Ok(())
}
