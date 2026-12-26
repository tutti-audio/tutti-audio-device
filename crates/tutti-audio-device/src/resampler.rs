//! Conversion from the graph's sample rate to the device's, and the other way round.

use crate::fade::{CallbackFade, apply_fade};
use crate::routing::ChannelConnection;
use rubato::audioadapter_buffers::direct::SequentialSliceOfVecs;
use rubato::{
    Async, FixedAsync, Indexing, Resampler as _, Resizable, SincInterpolationParameters,
    WindowFunction,
};
use std::time::Duration;
use tutti_graph::{Float, NodeKey, SampleRate};

/// The most device frames converted at once.
pub(crate) const MAX_DEVICE_FRAMES: usize = 1024;

/// The length of the filter, in frames of the lower rate.
const FILTER_LEN: usize = 256;

/// The most frames of the graph for one of the device. The filter is as many times longer, and so
/// are the buffers.
const MAX_RATE_RATIO: f64 = 64.0;

/// The silent frames in front of the graph's first one.
///
/// Two make the frames that the graph has rendered for the device's enough for the filter. The
/// third is for the filter's position, a float whose rounding adds up: by a few thousandths of a
/// frame in a day.
const MARGIN_FRAMES: usize = 3;

/// The number of source frames for each number of target frames, in whole numbers, so that it does
/// not drift however long the stream plays.
#[derive(Clone, Copy, Debug)]
struct FrameRatio {
    source: u64,
    target: u64,
    /// The part of a source frame that the target is ahead, in `target`ths.
    ahead: u64,
}

impl FrameRatio {
    /// Returns `None` if a rate is not a whole number of hertz.
    fn new(source: SampleRate, target: SampleRate) -> Option<Self> {
        // A rate is above zero, so a whole one is at least 1.
        let to_whole_hertz = |rate: SampleRate| {
            let hertz = rate.get();
            (hertz.fract() == 0.0 && hertz <= f64::from(u32::MAX)).then_some(hertz as u64)
        };
        Some(Self {
            source: to_whole_hertz(source)?,
            target: to_whole_hertz(target)?,
            ahead: 0,
        })
    }

    /// The source frames for the next `frames` of the target.
    fn source_frames(self, frames: usize) -> usize {
        ((self.ahead + frames as u64 * self.source) / self.target) as usize
    }

    /// The most target frames that `frames` of the source are enough for.
    fn target_frames_from(self, frames: usize) -> usize {
        // The largest number whose `frames` are not more.
        (((frames as u64 + 1) * self.target - 1 - self.ahead) / self.source) as usize
    }

    /// The most source frames that `frames` of the target can take.
    fn max_source_frames(self, frames: usize) -> usize {
        (frames as u64 * self.source).div_ceil(self.target) as usize
    }

    fn advance(&mut self, frames: usize) {
        self.ahead = (self.ahead + frames as u64 * self.source) % self.target;
    }
}

/// Converts the channels of the graph that play on the device.
pub(crate) struct Resampler<F: Float> {
    filter: Box<dyn Filter<F>>,
    frame_ratio: FrameRatio,
    graph_rate: SampleRate,
    /// The frames of the graph by which the output is late.
    delay: f64,
    /// The channels of the graph's outputs, each once.
    sources: Vec<(NodeKey, usize)>,
    /// The graph's frames of each source.
    input: Vec<Vec<F>>,
    /// The frames in `input` that the filter has not taken yet.
    waiting_frames: usize,
    /// The device's frames of each source.
    output: Vec<Vec<F>>,
    /// The frames in `output`.
    output_frames: usize,
}

impl<F: Float> Resampler<F> {
    /// Returns `None` if a rate is not a whole number of hertz, or if the graph's is more
    /// than [`MAX_RATE_RATIO`] times the device's.
    pub(crate) fn new(
        graph: SampleRate,
        device: SampleRate,
        connections: &[ChannelConnection],
    ) -> Option<Self>
    where
        F: rubato::Sample,
    {
        let frame_ratio = FrameRatio::new(graph, device)?;
        let rate_ratio = graph.get() / device.get();
        if rate_ratio > MAX_RATE_RATIO {
            return None;
        }
        let mut sources = Vec::new();
        for connection in connections {
            let source = (connection.key, connection.graph_channel);
            if !sources.contains(&source) {
                sources.push(source);
            }
        }
        let (filter, delay) = new_filter(rate_ratio, MAX_DEVICE_FRAMES, sources.len().max(1))?;
        let silent_channels = |frames| vec![vec![F::SILENCE; frames]; sources.len().max(1)];
        Some(Self {
            filter,
            frame_ratio,
            graph_rate: graph,
            delay,
            input: silent_channels(
                MARGIN_FRAMES + frame_ratio.max_source_frames(MAX_DEVICE_FRAMES),
            ),
            waiting_frames: MARGIN_FRAMES,
            output: silent_channels(MAX_DEVICE_FRAMES),
            output_frames: 0,
            sources,
        })
    }

    /// The graph frames for the next `frames` of the device.
    pub(crate) fn graph_frames(&self, frames: usize) -> usize {
        self.frame_ratio.source_frames(frames)
    }

    /// The most graph frames that `frames` of the device can take.
    pub(crate) fn max_graph_frames(&self, frames: usize) -> usize {
        self.frame_ratio.max_source_frames(frames)
    }

    /// How long after the device's next frame the graph's next frame is heard.
    pub(crate) fn delay(&self) -> Duration {
        let ahead = self.frame_ratio.ahead as f64 / self.frame_ratio.target as f64;
        Duration::from_secs_f64((self.delay - ahead) / self.graph_rate.get())
    }

    /// Gives `render` the channels to fill with the graph's next frames, which are silent, and
    /// converts them to the next `frames` of the device, at most [`MAX_DEVICE_FRAMES`].
    pub(crate) fn process(
        &mut self,
        frames: usize,
        render: impl FnOnce(usize, &mut SourceChannels<'_, F>),
    ) {
        self.output_frames = frames;
        if frames == 0 {
            return;
        }
        let new_frames = self.frame_ratio.source_frames(frames);
        self.frame_ratio.advance(frames);
        let end = self.waiting_frames + new_frames;
        for channel in &mut self.input {
            channel[self.waiting_frames..end].fill(F::SILENCE);
        }
        if new_frames > 0 {
            let mut channels = SourceChannels {
                sources: &self.sources,
                input: &mut self.input,
                start: self.waiting_frames,
            };
            render(new_frames, &mut channels);
        }
        let taken_frames = self
            .filter
            .process(&self.input, end, &mut self.output, frames);
        for channel in &mut self.input {
            channel.copy_within(taken_frames..end, 0);
        }
        self.waiting_frames = end - taken_frames;
    }

    /// The device's frames of the source of `connection`, from the last [`process`](Self::process).
    pub(crate) fn channel_output(&self, connection: &ChannelConnection) -> &[F] {
        let source = (connection.key, connection.graph_channel);
        let index = self.sources.iter().position(|other| *other == source);
        index.map_or(&[], |index| &self.output[index][..self.output_frames])
    }
}

/// The channels that the graph's next frames are written to.
pub(crate) struct SourceChannels<'a, F> {
    sources: &'a [(NodeKey, usize)],
    input: &'a mut [Vec<F>],
    start: usize,
}

impl<F: Float> SourceChannels<'_, F> {
    /// Copies `values`, which start at frame `offset`, if they are those of a source.
    ///
    /// If they are faded, `fade` is the fade of the callback and the frame of it that they start
    /// at.
    pub(crate) fn write(
        &mut self,
        key: NodeKey,
        channel: usize,
        offset: usize,
        values: &[F],
        fade: Option<(CallbackFade, usize)>,
    ) {
        let source = (key, channel);
        if let Some(index) = self.sources.iter().position(|other| *other == source) {
            let start = self.start + offset;
            let input = &mut self.input[index][start..start + values.len()];
            match fade {
                Some((ramp, start)) => apply_fade(values, input, ramp, start),
                None => input.copy_from_slice(values),
            }
        }
    }
}

/// The most frames of the device that an [`InputResampler`] takes at once.
pub(crate) const MAX_INPUT_FRAMES: usize = 256;

/// Converts what a device records to the sample rate of an inlet.
///
/// It gives the most frames that the recorded ones are enough for. The few that are left wait for
/// the next ones.
pub(crate) struct InputResampler<F> {
    filter: Box<dyn Filter<F>>,
    /// The device's frames for those of the inlet: here the device is the source.
    frame_ratio: FrameRatio,
    /// The device's.
    device_rate: SampleRate,
    /// The frames of the device by which the output is late.
    delay: f64,
    /// The device's frames of each channel of the inlet.
    input: Vec<Vec<F>>,
    /// The frames in `input` that the filter has not taken yet.
    waiting_frames: usize,
    /// The frames after those that no frame of the inlet needed so far.
    left_frames: usize,
    /// The inlet's frames of each channel.
    output: Vec<Vec<F>>,
}

impl<F: Float> InputResampler<F> {
    /// Returns `None` if a rate is not a whole number of hertz, or if one is more than
    /// [`MAX_RATE_RATIO`] times the other.
    pub(crate) fn new(device: SampleRate, inlet: SampleRate, channels: usize) -> Option<Self>
    where
        F: rubato::Sample,
    {
        let frame_ratio = FrameRatio::new(device, inlet)?;
        let rate_ratio = device.get() / inlet.get();
        if !(1.0 / MAX_RATE_RATIO..=MAX_RATE_RATIO).contains(&rate_ratio) {
            return None;
        }
        let max_left = MAX_RATE_RATIO as usize;
        // One more for a frame of the inlet that the frames before were not enough for.
        let max_output = ((MAX_INPUT_FRAMES + max_left) as f64 / rate_ratio).ceil() as usize + 1;
        let (filter, delay) = new_filter(rate_ratio, max_output, channels.max(1))?;
        let silent_channels = |frames| vec![vec![F::SILENCE; frames]; channels.max(1)];
        Some(Self {
            filter,
            frame_ratio,
            device_rate: device,
            delay,
            // The filter may take one frame less than the frame ratio says, and catches up later.
            input: silent_channels(MARGIN_FRAMES + 1 + max_left + MAX_INPUT_FRAMES),
            waiting_frames: MARGIN_FRAMES,
            left_frames: 0,
            output: silent_channels(max_output),
        })
    }

    /// The inlet's frames that the next `frames` of the device give.
    pub(crate) fn inlet_frames(&self, frames: usize) -> usize {
        if frames == 0 {
            return 0;
        }
        self.frame_ratio
            .target_frames_from(self.left_frames + frames)
    }

    /// How long before the device's next frame the inlet's next frame was recorded.
    pub(crate) fn delay(&self) -> Duration {
        let ahead = self.frame_ratio.ahead as f64 / self.frame_ratio.target as f64;
        Duration::from_secs_f64(
            (self.left_frames as f64 + self.delay - ahead) / self.device_rate.get(),
        )
    }

    /// Converts the next `frames` of the device, at most [`MAX_INPUT_FRAMES`], which `record`
    /// writes to the slice it gets for each channel. Returns the inlet's frames of each channel,
    /// and how many they are.
    pub(crate) fn process(
        &mut self,
        frames: usize,
        mut record: impl FnMut(usize, &mut [F]),
    ) -> (&[Vec<F>], usize) {
        let start = self.waiting_frames + self.left_frames;
        let end = start + frames;
        for (index, channel) in self.input.iter_mut().enumerate() {
            record(index, &mut channel[start..end]);
        }
        let count = self.inlet_frames(frames);
        let used_frames = self.waiting_frames + self.frame_ratio.source_frames(count);
        self.left_frames = end - used_frames;
        if count > 0 {
            self.frame_ratio.advance(count);
            let taken_frames =
                self.filter
                    .process(&self.input, used_frames, &mut self.output, count);
            for channel in &mut self.input {
                channel.copy_within(taken_frames..end, 0);
            }
            self.waiting_frames = used_frames - taken_frames;
        }
        (&self.output, count)
    }
}

/// Creates a filter that gives up to `max_output` frames, each `rate_ratio` frames after the one
/// before, and the frames by which they are late, with [`MARGIN_FRAMES`] in front.
fn new_filter<F: Float + rubato::Sample>(
    rate_ratio: f64,
    max_output: usize,
    channels: usize,
) -> Option<(Box<dyn Filter<F>>, f64)> {
    // `rubato` rounds the length up to a multiple of 8 too.
    let filter_len =
        ((FILTER_LEN as f64 * rate_ratio.max(1.0)).ceil() as usize).next_multiple_of(8);
    let filter = Async::<F>::new_sinc(
        1.0 / rate_ratio,
        1.0,
        &SincInterpolationParameters::new(filter_len, WindowFunction::BlackmanHarris2),
        max_output,
        channels,
        FixedAsync::Output,
    )
    .ok()?;
    // The filter is centred on its middle, and its first value is one step in.
    Some((
        Box::new(filter),
        (filter_len / 2 + MARGIN_FRAMES) as f64 - rate_ratio,
    ))
}

/// The filter, without `rubato`'s bound on the float, so that a stream that converts nothing does
/// not need it.
trait Filter<F>: Send {
    /// Fills `frames` frames of `output` and returns how many of the `available` frames of `input`
    /// it took.
    fn process(
        &mut self,
        input: &[Vec<F>],
        available: usize,
        output: &mut [Vec<F>],
        frames: usize,
    ) -> usize;
}

impl<F: Float + rubato::Sample> Filter<F> for Async<F> {
    fn process(
        &mut self,
        input: &[Vec<F>],
        available: usize,
        output: &mut [Vec<F>],
        frames: usize,
    ) -> usize {
        self.set_chunk_size(frames)
            .expect("there are at most as many frames as the filter was made for");
        let needed = self.input_frames_next();
        debug_assert!(needed <= available, "{needed} of {available} frames");
        let indexing = Indexing::new().partial_len(available.min(needed));
        let channels = input.len();
        let input = SequentialSliceOfVecs::new(input, channels, available)
            .expect("the channels have these frames");
        let mut output = SequentialSliceOfVecs::new_mut(output, channels, frames)
            .expect("the channels have these frames");
        let (taken, _) = self
            .process_into_buffer(&input, &mut output, Some(&indexing))
            .expect("the channels have the size of the filter");
        taken.min(available)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rounding of the filter's position takes hours to add up, so a frame has to be left over
    /// for it from the start.
    #[test]
    fn a_frame_is_always_left_over() {
        let connections = [ChannelConnection {
            key: NodeKey::new(1),
            graph_channel: 0,
            device_channel: 0,
        }];
        for device in [8_000, 44_100, 47_999, 48_001, 96_000, 384_001] {
            let graph = SampleRate::HZ_48000;
            let rate = SampleRate::new(f64::from(device)).unwrap();
            let mut resampler = Resampler::<f32>::new(graph, rate, &connections).unwrap();
            for frames in [1, 480, 7, 1_024, 64].into_iter().cycle().take(100) {
                resampler.process(frames, |_, _| {});
                assert!(resampler.waiting_frames >= 1, "at {device} Hz");
            }
        }
    }

    /// The same for an input, whose frames of the device come in any number.
    #[test]
    fn an_input_always_has_enough_frames_and_room() {
        for device in [1_000_u32, 8_000, 44_100, 47_999, 48_001, 96_000, 384_001] {
            let inlet = SampleRate::HZ_48000;
            let rate = SampleRate::new(f64::from(device)).unwrap();
            let mut resampler = InputResampler::<f32>::new(rate, inlet, 1).unwrap();
            let (mut taken, mut given) = (0, 0);
            for frames in [1, 256, 7, 255, 64].into_iter().cycle().take(50) {
                let expected = resampler.inlet_frames(frames);
                let (_, count) = resampler.process(frames, |_, _| {});
                assert_eq!(count, expected);
                assert!(resampler.waiting_frames >= 1, "at {device} Hz");
                (taken, given) = (taken + frames as u64, given + count as u64);
                // Every frame of the inlet that there can be, and none before its time.
                let exact = |frames: u64| frames * u64::from(device) / 48_000;
                assert!(
                    exact(given) <= taken && taken < exact(given + 1),
                    "at {device} Hz"
                );
            }
        }
    }
}
