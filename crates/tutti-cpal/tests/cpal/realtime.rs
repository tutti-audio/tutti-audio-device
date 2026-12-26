//! The callback allocates and frees nothing, from its first call.

use crate::setup::{play, ramp_signal, speaker_key};
use tutti_cpal::tutti_audio_device::Routing;
use tutti_cpal::tutti_audio_device::tutti_buffers::ChannelCount;
use tutti_cpal::tutti_audio_device::tutti_buffers::SampleFormat;
use tutti_cpal::tutti_audio_device::tutti_graph::ChannelMap;

#[test]
fn a_callback_does_not_allocate_or_free() {
    let routing = Routing::one_to_one(speaker_key(), ChannelCount::STEREO);
    let mut playing = play(
        ChannelMap::STEREO,
        ramp_signal(),
        2,
        SampleFormat::I16,
        routing,
    );
    let mut buffer = vec![0_i16; 2 * 1200];
    assert_no_alloc::assert_no_alloc(|| playing.call_output(&mut buffer));
    // A commit is adopted in the next callback.
    playing.graph.commit().unwrap();
    assert_no_alloc::assert_no_alloc(|| playing.call_output(&mut buffer));
    playing.graph.reclaim();
    drop(playing.output);
}
