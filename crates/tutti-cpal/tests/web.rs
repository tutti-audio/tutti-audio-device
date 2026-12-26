//! The default output of a browser, in a page that nobody has clicked on.
#![cfg(target_arch = "wasm32")]

use std::time::Duration;
use tutti_audio_device::tutti_buffers::ChannelMap;
use tutti_audio_device::tutti_graph::{Graph, NodeKey};
use tutti_audio_device::web_time::Instant;
use tutti_audio_device::{
    ConnectionConfig, ConnectionEvent, GraphOutput, Output, OutputConnection, OutputDevice, Routing,
};
use tutti_cpal::Device;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};

wasm_bindgen_test_configure!(run_in_browser);

async fn sleep(time: Duration) {
    let milliseconds = time.as_millis().to_string();
    let code = format!("return new Promise(done => setTimeout(done, {milliseconds}))");
    let promise = js_sys::Function::new_no_args(&code)
        .call0(&js_sys::global())
        .unwrap();
    JsFuture::from(js_sys::Promise::from(promise))
        .await
        .unwrap();
}

/// Longer than a device may go without asking for sound.
const LONGER_THAN_A_STALL: Duration = Duration::from_secs(3);

#[wasm_bindgen_test]
async fn a_page_without_a_click_waits_and_gives_the_renderer_back() {
    let speakers = GraphOutput::new(NodeKey::new(1), ChannelMap::STEREO);
    let mut parts = Graph::<f32>::builder().build().unwrap();
    parts
        .graph
        .add_output(speakers.key, speakers.channels)
        .unwrap();
    parts.graph.commit().unwrap();
    let config = ConnectionConfig::new();
    let mut connection = OutputConnection::new(parts.renderer, [speakers], config, || {
        Device::default_output()
    });

    let start = Instant::now();
    let mut events = Vec::new();
    while start.elapsed() < LONGER_THAN_A_STALL {
        let next = connection.poll(Instant::now()).unwrap();
        events.extend(std::iter::from_fn(|| connection.next_event()));
        sleep(next.saturating_duration_since(Instant::now())).await;
    }
    assert!(
        matches!(
            events[..],
            [ConnectionEvent::Opened(_), ConnectionEvent::Running]
        ),
        "{events:?}"
    );
    assert!(connection.is_waiting_for_user());
    assert!(connection.stop().is_ok());
}

#[wasm_bindgen_test]
async fn a_short_buffer_is_made_longer() {
    let device = Device::default_output().unwrap();
    let mut config = device.output_config(None).unwrap();
    config.buffer_size = Some(tutti_audio_device::tutti_graph::Samples::new(128));
    let parts = Graph::<f32>::builder()
        .sample_rate(config.sample_rate)
        .build()
        .unwrap();
    let output = Output::open(&device, config, Routing::new(), parts.renderer).unwrap();
    output.play().unwrap();
    // The browser asks for both of its buffers before the click.
    while output.status().callbacks < 2 {
        sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(output.status().frames, 2 * 2048);
    assert!(output.is_waiting_for_user());
}
