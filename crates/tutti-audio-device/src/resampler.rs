//! Conversion from the graph's sample rate to the device's, and the other way round.

use crate::fade::{Ramp, apply_fade};
use crate::routing::Connection;
use rubato::audioadapter_buffers::direct::SequentialSliceOfVecs;
use rubato::{
    Async, FixedAsync, Indexing, Resampler as _, Resizable, SincInterpolationParameters,
    WindowFunction,
};
use std::time::Duration;
use tutti_graph::{Float, NodeKey, SampleRate};

/// The most device frames converted at once.
pub(crate) const MAX_FRAMES: usize = 1024;

/// The length of the filter, in frames of the lower rate.
const FILTER_LEN: usize = 256;

/// The most frames of the graph for one of the device. The filter is as many times longer, and so
/// are the buffers.
const MAX_STEP: f64 = 64.0;

/// The silent frames in front of the graph's first one.
///
/// Two make the frames that the graph has rendered for the device's enough for the filter. The
/// third is for the filter's position, a float whose rounding adds up: by a few thousandths of a
/// frame in a day.
const MARGIN: usize = 3;

/// The number of graph frames for each number of device frames, in whole numbers, so that it does
/// not drift however long the stream plays.
#[derive(Clone, Copy, Debug)]
struct Steps {
    graph: u64,
    device: u64,
    /// The part of a graph frame that the device is ahead, in `device`ths.
    ahead: u64,
}

impl Steps {
    /// Returns `None` if a rate is not a whole number of hertz.
    fn new(graph: SampleRate, device: SampleRate) -> Option<Self> {
        // A rate is above zero, so a whole one is at least 1.
        let whole = |rate: SampleRate| {
            let hertz = rate.get();
            (hertz.fract() == 0.0 && hertz <= f64::from(u32::MAX)).then_some(hertz as u64)
        };
        Some(Self {
            graph: whole(graph)?,
            device: whole(device)?,
            ahead: 0,
        })
    }

    /// The graph frames for the next `frames` of the device.
    fn frames(self, frames: usize) -> usize {
        ((self.ahead + frames as u64 * self.graph) / self.device) as usize
    }

    /// The most device frames that `frames` of the graph are enough for.
    fn frames_from(self, frames: usize) -> usize {
        // The largest number whose `frames` are not more.
        (((frames as u64 + 1) * self.device - 1 - self.ahead) / self.graph) as usize
    }

    /// The most graph frames that `frames` of the device can take.
    fn max_frames(self, frames: usize) -> usize {
        (frames as u64 * self.graph).div_ceil(self.device) as usize
    }

    fn advance(&mut self, frames: usize) {
        self.ahead = (self.ahead + frames as u64 * self.graph) % self.device;
    }
}

/// Converts the channels of the graph that play on the device.
pub(crate) struct Resampler<F: Float> {
    filter: Box<dyn Filter<F>>,
    steps: Steps,
    rate: SampleRate,
    /// The frames of the graph by which the output is late.
    delay: f64,
    /// The channels of the graph's outputs, each once.
    sources: Vec<(NodeKey, usize)>,
    /// The graph's frames of each source.
    input: Vec<Vec<F>>,
    /// The frames in `input` that the filter has not taken yet.
    waiting: usize,
    /// The device's frames of each source.
    output: Vec<Vec<F>>,
    /// The frames in `output`.
    frames: usize,
}

impl<F: Float> Resampler<F> {
    /// Returns `None` if a rate is not a whole number of hertz, or if the graph's is more
    /// than [`MAX_STEP`] times the device's.
    pub(crate) fn new(
        graph: SampleRate,
        device: SampleRate,
        connections: &[Connection],
    ) -> Option<Self>
    where
        F: rubato::Sample,
    {
        let steps = Steps::new(graph, device)?;
        let step = graph.get() / device.get();
        if step > MAX_STEP {
            return None;
        }
        let mut sources = Vec::new();
        for connection in connections {
            let source = (connection.key, connection.from);
            if !sources.contains(&source) {
                sources.push(source);
            }
        }
        let (filter, delay) = new_filter(step, MAX_FRAMES, sources.len().max(1))?;
        let channel = |frames| vec![vec![F::SILENCE; frames]; sources.len().max(1)];
        Some(Self {
            filter,
            steps,
            rate: graph,
            delay,
            input: channel(MARGIN + steps.max_frames(MAX_FRAMES)),
            waiting: MARGIN,
            output: channel(MAX_FRAMES),
            frames: 0,
            sources,
        })
    }

    /// The graph frames for the next `frames` of the device.
    pub(crate) fn frames(&self, frames: usize) -> usize {
        self.steps.frames(frames)
    }

    /// The most graph frames that `frames` of the device can take.
    pub(crate) fn max_frames(&self, frames: usize) -> usize {
        self.steps.max_frames(frames)
    }

    /// How long after the device's next frame the graph's next frame is heard.
    pub(crate) fn delay(&self) -> Duration {
        let ahead = self.steps.ahead as f64 / self.steps.device as f64;
        Duration::from_secs_f64((self.delay - ahead) / self.rate.get())
    }

    /// Gives `render` the channels to fill with the graph's next frames, which are silent, and
    /// converts them to the next `frames` of the device, at most [`MAX_FRAMES`].
    pub(crate) fn process(
        &mut self,
        frames: usize,
        render: impl FnOnce(usize, &mut Channels<'_, F>),
    ) {
        self.frames = frames;
        if frames == 0 {
            return;
        }
        let new = self.steps.frames(frames);
        self.steps.advance(frames);
        let end = self.waiting + new;
        for channel in &mut self.input {
            channel[self.waiting..end].fill(F::SILENCE);
        }
        if new > 0 {
            let mut channels = Channels {
                sources: &self.sources,
                input: &mut self.input,
                start: self.waiting,
            };
            render(new, &mut channels);
        }
        let taken = self
            .filter
            .process(&self.input, end, &mut self.output, frames);
        for channel in &mut self.input {
            channel.copy_within(taken..end, 0);
        }
        self.waiting = end - taken;
    }

    /// The device's frames of the source of `connection`, from the last [`process`](Self::process).
    pub(crate) fn output(&self, connection: &Connection) -> &[F] {
        let source = (connection.key, connection.from);
        let index = self.sources.iter().position(|other| *other == source);
        index.map_or(&[], |index| &self.output[index][..self.frames])
    }
}

/// The channels that the graph's next frames are written to.
pub(crate) struct Channels<'a, F> {
    sources: &'a [(NodeKey, usize)],
    input: &'a mut [Vec<F>],
    start: usize,
}

impl<F: Float> Channels<'_, F> {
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
        fade: Option<(Ramp, usize)>,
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
pub(crate) const MAX_INPUT: usize = 256;

/// Converts what a device records to the sample rate of an inlet.
///
/// It gives the most frames that the recorded ones are enough for. The few that are left wait for
/// the next ones.
pub(crate) struct InputResampler<F> {
    filter: Box<dyn Filter<F>>,
    /// The device's frames for those of the inlet: here the device is where the sound comes from.
    steps: Steps,
    /// The device's.
    rate: SampleRate,
    /// The frames of the device by which the output is late.
    delay: f64,
    /// The device's frames of each channel of the inlet.
    input: Vec<Vec<F>>,
    /// The frames in `input` that the filter has not taken yet.
    waiting: usize,
    /// The frames after those that no frame of the inlet needed so far.
    left: usize,
    /// The inlet's frames of each channel.
    output: Vec<Vec<F>>,
}

impl<F: Float> InputResampler<F> {
    /// Returns `None` if a rate is not a whole number of hertz, or if one is more than
    /// [`MAX_STEP`] times the other.
    pub(crate) fn new(device: SampleRate, inlet: SampleRate, channels: usize) -> Option<Self>
    where
        F: rubato::Sample,
    {
        let steps = Steps::new(device, inlet)?;
        let step = device.get() / inlet.get();
        if !(1.0 / MAX_STEP..=MAX_STEP).contains(&step) {
            return None;
        }
        let max_left = MAX_STEP as usize;
        // One more for a frame of the inlet that the frames before were not enough for.
        let max_output = ((MAX_INPUT + max_left) as f64 / step).ceil() as usize + 1;
        let (filter, delay) = new_filter(step, max_output, channels.max(1))?;
        let channel = |frames| vec![vec![F::SILENCE; frames]; channels.max(1)];
        Some(Self {
            filter,
            steps,
            rate: device,
            delay,
            // The filter may take one frame less than the steps say, and catches up later.
            input: channel(MARGIN + 1 + max_left + MAX_INPUT),
            waiting: MARGIN,
            left: 0,
            output: channel(max_output),
        })
    }

    /// The inlet's frames that the next `frames` of the device give.
    pub(crate) fn frames(&self, frames: usize) -> usize {
        if frames == 0 {
            return 0;
        }
        self.steps.frames_from(self.left + frames)
    }

    /// How long before the device's next frame the inlet's next frame was recorded.
    pub(crate) fn delay(&self) -> Duration {
        let ahead = self.steps.ahead as f64 / self.steps.device as f64;
        Duration::from_secs_f64((self.left as f64 + self.delay - ahead) / self.rate.get())
    }

    /// Converts the next `frames` of the device, at most [`MAX_INPUT`], which `record` writes to
    /// the slice it gets for each channel. Returns the inlet's frames of each channel, and how many
    /// they are.
    pub(crate) fn process(
        &mut self,
        frames: usize,
        mut record: impl FnMut(usize, &mut [F]),
    ) -> (&[Vec<F>], usize) {
        let start = self.waiting + self.left;
        let end = start + frames;
        for (index, channel) in self.input.iter_mut().enumerate() {
            record(index, &mut channel[start..end]);
        }
        let count = self.frames(frames);
        let used = self.waiting + self.steps.frames(count);
        self.left = end - used;
        if count > 0 {
            self.steps.advance(count);
            let taken = self
                .filter
                .process(&self.input, used, &mut self.output, count);
            for channel in &mut self.input {
                channel.copy_within(taken..end, 0);
            }
            self.waiting = used - taken;
        }
        (&self.output, count)
    }
}

/// Creates a filter that gives up to `max_output` frames, each `step` frames after the one before,
/// and the frames by which they are late, with [`MARGIN`] in front.
fn new_filter<F: Float + rubato::Sample>(
    step: f64,
    max_output: usize,
    channels: usize,
) -> Option<(Box<dyn Filter<F>>, f64)> {
    // `rubato` rounds the length up to a multiple of 8 too.
    let filter_len = ((FILTER_LEN as f64 * step.max(1.0)).ceil() as usize).next_multiple_of(8);
    let filter = Async::<F>::new_sinc(
        1.0 / step,
        1.0,
        &SincInterpolationParameters::new(filter_len, WindowFunction::BlackmanHarris2),
        max_output,
        channels,
        FixedAsync::Output,
    )
    .ok()?;
    // The filter is centred on its middle, and its first value is one step in.
    Some((Box::new(filter), (filter_len / 2 + MARGIN) as f64 - step))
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
        let connections = [Connection {
            key: NodeKey::new(1),
            from: 0,
            to: 0,
        }];
        for device in [8_000, 44_100, 47_999, 48_001, 96_000, 384_001] {
            let graph = SampleRate::HZ_48000;
            let rate = SampleRate::new(f64::from(device)).unwrap();
            let mut resampler = Resampler::<f32>::new(graph, rate, &connections).unwrap();
            for frames in [1, 480, 7, 1_024, 64].into_iter().cycle().take(100) {
                resampler.process(frames, |_, _| {});
                assert!(resampler.waiting >= 1, "at {device} Hz");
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
                let expected = resampler.frames(frames);
                let (_, count) = resampler.process(frames, |_, _| {});
                assert_eq!(count, expected);
                assert!(resampler.waiting >= 1, "at {device} Hz");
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
