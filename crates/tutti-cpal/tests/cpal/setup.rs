//! Graphs of one source node and a fake device to play them on.

use crate::fake::FakeCard;
use std::sync::Arc;
use std::time::Duration;
use tutti_cpal::cpal::SizedSample;
use tutti_cpal::tutti_audio_device::StreamConfig;
use tutti_cpal::tutti_audio_device::tutti_buffers::{ChannelCount, SampleFormat};
use tutti_cpal::tutti_audio_device::tutti_graph::{
    ChannelMap, Declaration, Graph, Io, MaxBlock, Node, NodeKey, Port, PrepareContext,
    PrepareError, Processor, RenderMode, Renderer, SampleRate, Samples, Wire,
};
use tutti_cpal::tutti_audio_device::{Output, Routing};

/// The graph's largest block, in frames.
pub(crate) const BLOCK: usize = 512;

/// The key of the source and of the graph output it plays into.
pub(crate) fn source_key() -> NodeKey {
    NodeKey::new(1)
}

pub(crate) fn speaker_key() -> NodeKey {
    NodeKey::new(2)
}

/// The value of channel `channel` at output frame `frame`.
pub(crate) type Signal = Arc<dyn Fn(u64, usize) -> f32 + Send + Sync>;

/// A frame's count in steps of 2^-20, and each channel an eighth above the one before: exact in
/// an `f32` for the frames a test renders.
pub(crate) fn ramp_signal() -> Signal {
    Arc::new(|frame, channel| frame as f32 / 1_048_576.0 + channel as f32 / 8.0)
}

struct Source {
    map: ChannelMap,
    signal: Signal,
}

struct SourceProcessor {
    out: tutti_cpal::tutti_audio_device::tutti_graph::AudioOutput,
    signal: Signal,
}

impl Node<f32> for Source {
    fn prepare(
        &mut self,
        _: &mut PrepareContext<'_>,
    ) -> Result<(Declaration, Box<dyn Processor<f32>>), PrepareError> {
        let mut declaration = Declaration::new();
        let out = declaration.audio_output(self.map);
        let signal = Arc::clone(&self.signal);
        Ok((declaration, Box::new(SourceProcessor { out, signal })))
    }
}

impl Processor<f32> for SourceProcessor {
    fn process(&mut self, io: &mut Io<'_, '_, f32>) {
        let start = io.output_frame().get();
        let mut out = io.audio_output(self.out);
        for channel in 0..out.channels().count() {
            for (i, sample) in out.plane_mut(channel).iter_mut().enumerate() {
                *sample = (self.signal)(start + i as u64, channel);
            }
        }
    }
}

/// A committed graph in which a `map` source plays into an output of the same width.
pub(crate) fn build_graph(
    map: ChannelMap,
    signal: Signal,
    mode: RenderMode,
) -> (Renderer<f32>, Graph<f32>) {
    build_graph_in_blocks(map, signal, mode, BLOCK)
}

/// As [`build_graph`], with a largest block of `block` frames.
pub(crate) fn build_graph_in_blocks(
    map: ChannelMap,
    signal: Signal,
    mode: RenderMode,
    block: usize,
) -> (Renderer<f32>, Graph<f32>) {
    let parts = Graph::<f32>::builder()
        .sample_rate(SampleRate::HZ_48000)
        .max_block(MaxBlock::new(Samples::new(block)).unwrap())
        .mode(mode)
        .workers(0)
        .build()
        .unwrap();
    let mut graph = parts.graph;
    let declaration = graph
        .add(source_key(), Source { map, signal })
        .map_err(|error| error.to_string())
        .unwrap();
    let [out] = declaration.audio_outputs().indices().unwrap();
    let sink = graph.add_output(speaker_key(), map).unwrap();
    graph
        .connect(Wire::audio(Port::new(source_key(), out), sink))
        .unwrap();
    graph.commit().unwrap();
    (parts.renderer, graph)
}

/// Adds another source, `source`, that plays into another mono output, `output`.
pub(crate) fn add_mono_source(
    graph: &mut Graph<f32>,
    source: NodeKey,
    output: NodeKey,
    signal: Signal,
) {
    let map = ChannelMap::MONO;
    let declaration = graph
        .add(source, Source { map, signal })
        .map_err(|error| error.to_string())
        .unwrap();
    let [out] = declaration.audio_outputs().indices().unwrap();
    let sink = graph.add_output(output, map).unwrap();
    graph
        .connect(Wire::audio(Port::new(source, out), sink))
        .unwrap();
    graph.commit().unwrap();
}

/// A configuration for `channels` channels of 32-bit floats.
pub(crate) fn stream_config(channels: u16) -> StreamConfig {
    StreamConfig {
        channels: ChannelMap::default_for(ChannelCount::from_count(channels)),
        sample_rate: SampleRate::HZ_48000,
        format: SampleFormat::F32,
        buffer_size: None,
    }
}

/// A playing output on a fake device.
pub(crate) struct TestOutput {
    pub(crate) card: FakeCard,
    pub(crate) output: Output<f32>,
    // Dropped after `output`, which holds the renderer.
    pub(crate) graph: Graph<f32>,
}

pub(crate) fn play(
    map: ChannelMap,
    signal: Signal,
    channels: u16,
    format: SampleFormat,
    routing: Routing,
) -> TestOutput {
    play_on(FakeCard::new(), map, signal, channels, format, routing)
}

/// As [`play`], on `card`.
pub(crate) fn play_on(
    card: FakeCard,
    map: ChannelMap,
    signal: Signal,
    channels: u16,
    format: SampleFormat,
    routing: Routing,
) -> TestOutput {
    let (renderer, graph) = build_graph(map, signal, RenderMode::Realtime);
    let config = StreamConfig {
        format,
        ..stream_config(channels)
    };
    let output = Output::open(&card.to_device(), config, routing, renderer).unwrap();
    output.play().unwrap();
    TestOutput {
        card,
        output,
        graph,
    }
}

impl TestOutput {
    /// Calls the callback for `buffer`, with times that do not matter to the test.
    pub(crate) fn call_output<T: SizedSample>(&self, buffer: &mut [T]) {
        self.card
            .call_output(buffer, Duration::ZERO, Duration::ZERO);
    }
}
