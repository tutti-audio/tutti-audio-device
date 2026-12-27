//! The default output of a browser, in a page that nobody has clicked on.
#![cfg(target_arch = "wasm32")]

use std::time::Duration;
use tutti_audio_device::tutti_buffers::ChannelMap;
use tutti_audio_device::tutti_graph::{Graph, NodeKey, SampleRate, Samples};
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
    let mut connection = OutputConnection::new(parts.renderer, [speakers], config, |_| {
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
            [
                ConnectionEvent::Opened(_),
                ConnectionEvent::WaitingForUser(_)
            ]
        ),
        "{events:?}"
    );
    assert!(connection.is_waiting_for_user());
    assert!(connection.stop().is_ok());
}

async fn play_first_buffers(rate: f64, buffer_size: Option<usize>) -> Output<f32> {
    let device = Device::default_output().unwrap();
    let mut config = device.output_config(SampleRate::new(rate)).unwrap();
    config.buffer_size = buffer_size.map(Samples::new);
    let parts = Graph::<f32>::builder()
        .sample_rate(config.sample_rate)
        .build()
        .unwrap();
    let output = Output::open(&device, config, Routing::new(), parts.renderer).unwrap();
    assert!(!output.is_waiting_for_user());
    output.play().unwrap();
    // The browser asks for both of its buffers before the click.
    while output.status().callbacks < 2 {
        sleep(Duration::from_millis(10)).await;
    }
    output
}

#[wasm_bindgen_test]
async fn a_short_buffer_is_made_longer() {
    let output = play_first_buffers(48_000.0, Some(128)).await;
    assert_eq!(output.status().frames, 2 * 2048);
    assert!(output.is_waiting_for_user());
    output.pause().unwrap();
    assert!(!output.is_waiting_for_user());
}

#[wasm_bindgen_test]
async fn a_buffer_lasts_as_long_at_a_higher_rate() {
    let output = play_first_buffers(192_000.0, None).await;
    assert_eq!(output.status().frames, 2 * 8192);
}

/// Chrome keeps each request until the click. A page in a frame is not told of a click around it, so
/// the requests must not end.
#[wasm_bindgen_test]
async fn the_browser_is_asked_once_a_second_before_the_click() {
    let count = |code: &str| js_sys::Function::new_no_args(code).call0(&js_sys::global());
    count(
        "globalThis.requests = 0; const resume = AudioContext.prototype.resume; \
         AudioContext.prototype.resume = function() { requests++; return resume.call(this); }",
    )
    .unwrap();
    let output = play_first_buffers(48_000.0, None).await;
    for _ in 0..10 {
        output.play().unwrap();
    }
    assert_eq!(count("return requests").unwrap().as_f64(), Some(1.0));
    sleep(Duration::from_millis(1100)).await;
    for _ in 0..10 {
        output.play().unwrap();
    }
    assert_eq!(count("return requests").unwrap().as_f64(), Some(2.0));
}
