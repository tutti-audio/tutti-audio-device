//! What a callback has counted, read from the control side as one reading.

use bytemuck::{Pod, Zeroable};
use core::ops::Range;
use std::cell::Cell;
use std::time::Duration;
use tutti_graph::{Frame, SampleRate, Samples, Seconds};
use tutti_nodes_inlet::InletPosition;
use tutti_rt_seqlock::{SeqLockReader, SeqLockWriter};
use tutti_units::SampleSpan;
use web_time::Instant;

/// Counts and timings of an output stream, from [`Output::status`](crate::Output::status).
///
/// Use it to show how hard the computer is working, to see whether sound is being lost, and to
/// line other things up with what is heard. A *frame* is one value for every channel at one
/// instant. A callback is one request from the device for a stretch of sound.
///
/// Counts run since [`open`](crate::Output::open) and are never reset, so subtract two readings
/// to get the figure for the time between them.
///
/// # Examples
///
/// ```no_run
/// use tutti_audio_device::Output;
///
/// fn report(output: &Output<f32>) {
///     let status = output.status();
///     println!(
///         "busiest callback used {:.0}% of its time, {} were too slow",
///         status.peak_load * 100.0,
///         status.over_budget,
///     );
/// }
/// ```
///
/// # When each figure is updated
///
/// `callbacks`, `frames`, `next_frame`, the callback sizes and the times come from the newest
/// callback as it starts. `busy`, `peak_load`, `over_budget`, `clipped` and `unrouted` are added
/// to as a callback ends. `dropouts` and `events_lost` are counted when the backend reports them.
///
/// # Frame numbers
///
/// Frames are the graph's. In a stream that [resamples](crate::Output::open_resampled), they are
/// not as many as the device's, and two callbacks of one length can differ by one frame:
/// [`max_callback`](Self::max_callback) is then the longer one.
///
/// [`Frame`] numbers count the frames the graph has rendered, from the start of its renderer, so
/// they carry on across a [`stop`](crate::Output::stop) and a new stream. What a callback renders
/// before the graph's first [`commit`](tutti_graph::Graph::commit) reaches it is not counted. Until
/// that commit arrives, [`next_frame`](Self::next_frame) and [`rendered`](Self::rendered) still
/// read the newest callback's length past the count.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct OutputStatus {
    /// The number of callbacks started.
    pub callbacks: u64,
    /// The number of frames those callbacks asked for, without the silent ones after
    /// [`Output::fade_out`](crate::Output::fade_out).
    pub frames: u64,
    /// The number of the first frame after the newest callback's. Nothing from it on is rendered.
    pub next_frame: Frame,
    /// The number of the first frame after the last callback that has ended.
    ///
    /// The whole graph has rendered every frame before it. If you drive a transport (the graph's
    /// play position and tempo), this is the value to give its `advance` method.
    pub rendered: Frame,
    /// The fewest frames one callback has asked for. Empty callbacks do not count.
    ///
    /// Before the first callback this is the expected size: the stream's buffer size, or, where the
    /// backend cannot say and none was asked for, the graph's largest block.
    pub min_callback: Samples,
    /// The most frames one callback has asked for. Before the first callback it is the expected
    /// size, as for [`min_callback`](Self::min_callback).
    pub max_callback: Samples,
    /// The total time spent inside the callback.
    pub busy: Duration,
    /// The highest share of its time budget that a callback has used.
    ///
    /// The budget is how long the callback's frames take to play: 1.0 is all of it, and above 1.0
    /// the sound arrives late.
    pub peak_load: f32,
    /// The number of callbacks that took longer than their frames take to play.
    pub over_budget: u64,
    /// The number of values that were too large for the device's integer format and were clipped.
    pub clipped: u64,
    /// The number of blocks in which a connected graph output or channel did not exist, and so
    /// played silence.
    pub unrouted: u64,
    /// The number of underruns and overruns the backend has reported: glitches where sound was not
    /// delivered in time.
    pub dropouts: u64,
    /// The number of errors from the backend that were dropped because there was no room to queue
    /// them as an [`Event`](crate::Event).
    pub events_lost: u64,
    /// How long after the newest callback its first frame reaches the speaker's converter (the
    /// chip that turns numbers into a signal), as the backend reported it, with the delay of the
    /// resampling added if there is one.
    ///
    /// `None` before the first callback, and when the backend gives a playback time earlier than
    /// the callback's.
    pub latency: Option<Duration>,
    /// From the newest callback with a playback time.
    heard_frame: Option<TimedFrame>,
    /// Whether the graph renders nothing after `next_frame`, since the sound was faded out.
    is_stopped: bool,
    /// The first frame since the stream was opened, or since the sound was faded out.
    start_frame: Frame,
}

impl OutputStatus {
    /// Moves the times by `offset`, by which the latency is longer than the backend reported.
    pub(crate) fn add_latency(&mut self, offset: Seconds) {
        self.latency = self.latency.map(|latency| add_offset(latency, offset));
        self.heard_frame = self.heard_frame.and_then(|heard| heard.with_offset(offset));
    }

    /// Returns the first frame at which a change sent now can still take effect.
    ///
    /// Use it to schedule a change to a transport (the graph's play position and tempo).
    /// `graph_latency` is the delay of the graph's own nodes, from
    /// [`Graph::output_latency`](tutti_graph::Graph::output_latency). The result is
    /// [`next_frame`](Self::next_frame) plus `graph_latency` plus one largest callback.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::Output;
    /// use tutti_audio_device::tutti_graph::{Frame, Graph};
    ///
    /// fn first_free_frame(output: &Output<f32>, graph: &Graph<f32>) -> Frame {
    ///     output.status().earliest_frame(graph.output_latency().get())
    /// }
    /// ```
    ///
    /// # How much margin it leaves
    ///
    /// The extra callback covers one more callback starting between this reading and the change
    /// reaching the graph. It does not cover your thread being stopped for longer than one callback
    /// lasts (1.3 ms for 64 frames at 48 kHz), or a backend that asks for several buffers at once,
    /// as some do when they start. Add frames of your own where you need more; a node counts a
    /// change that arrives late.
    ///
    /// The device's latency is not included: it delays when a frame is heard, not when it is
    /// rendered.
    #[must_use]
    pub fn earliest_frame(&self, graph_latency: Samples) -> Frame {
        Frame::new(
            self.next_frame
                .get()
                .saturating_add(graph_latency.get() as u64)
                .saturating_add(self.max_callback.get() as u64),
        )
    }

    /// The frames on their way to the speaker as of the newest callback, up to what is rendered:
    /// those that nobody hears if the device is lost then. They are as many as its latency holds.
    ///
    /// It does not ask what time it is, so it says the same however late the loss is noticed.
    pub(crate) fn on_its_way(&self) -> Range<Frame> {
        let end = self.rendered.get();
        let latency = self.latency.unwrap_or_default().as_secs_f64();
        let count = self
            .sample_rate()
            .map_or(0, |rate| (latency * rate.get()).round() as u64);
        // What came before this stream was not played by it.
        let start = end.saturating_sub(count).max(self.start_frame.get());
        Frame::new(start.min(end))..self.rendered
    }

    /// How far `frame` is ahead of what was heard as the newest timed callback came. It does not
    /// ask what time it is, so it does not change from one callback to the next of one size.
    pub(crate) fn ahead_of_heard_at_callback(&self, frame: Frame) -> Samples {
        let Some(newest) = self.heard_frame else {
            return Samples::ZERO;
        };
        let latency = self.latency.unwrap_or_default().as_secs_f64();
        let latency = (latency * newest.rate.get()).round() as u64;
        let ahead = frame.get().saturating_sub(newest.frame);
        Samples::new(usize::try_from(ahead.saturating_add(latency)).unwrap_or(usize::MAX))
    }

    /// The graph's sample rate, once a callback has said when its frames are heard.
    pub(crate) fn sample_rate(&self) -> Option<SampleRate> {
        Some(self.heard_frame?.rate)
    }

    /// Returns when `frame` is heard at the speaker.
    ///
    /// The time is worked out from the newest callback that came with a playback time, at the
    /// graph's sample rate. Returns `None` before there is such a callback, and for a time
    /// [`Instant`] cannot hold.
    ///
    /// A stream that has stalled does not move this on, so for a frame far past
    /// [`next_frame`](Self::next_frame) the answer is a guess. After
    /// [`Output::fade_out`](crate::Output::fade_out) it is `None` for a frame that is not rendered.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::Output;
    /// use tutti_audio_device::web_time::Instant;
    ///
    /// /// When the next frame to be rendered will be heard.
    /// fn next_heard(output: &Output<f32>) -> Option<Instant> {
    ///     let status = output.status();
    ///     status.heard_at(status.next_frame)
    /// }
    /// ```
    #[must_use]
    pub fn heard_at(&self, frame: Frame) -> Option<Instant> {
        if self.is_stopped && frame > self.next_frame {
            return None;
        }
        self.heard_frame?.instant_at(frame)
    }

    /// Returns the frame heard at time `at`, to the nearest frame.
    ///
    /// It is the reverse of [`heard_at`](Self::heard_at), and also returns `None` for a time
    /// before frame 0 is heard. After [`Output::fade_out`](crate::Output::fade_out) it stays at the
    /// frame where the sound ended, until the next one is heard. In a stream that goes on with a
    /// graph from another one, it begins with that graph's next frame.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::Output;
    /// use tutti_audio_device::tutti_graph::Frame;
    /// use tutti_audio_device::web_time::Instant;
    ///
    /// fn heard_now(output: &Output<f32>) -> Option<Frame> {
    ///     output.status().frame_at(Instant::now())
    /// }
    /// ```
    #[must_use]
    pub fn frame_at(&self, at: Instant) -> Option<Frame> {
        let frame = self.heard_frame?.frame_at(at);
        if self.start_frame == Frame::ZERO && !self.is_stopped {
            return frame;
        }
        // Until the first frame is heard, the sound stands where it ended.
        let frame = frame.unwrap_or(self.start_frame).max(self.start_frame);
        Some(if self.is_stopped {
            frame.min(self.next_frame)
        } else {
            frame
        })
    }
}

/// Counts and timings of an input stream, from [`Input::status`](crate::Input::status).
///
/// Counts run since [`open`](crate::Input::open) and are never reset. Frames here are the
/// device's, numbered from 0 at the first callback, and dropped frames are numbered with the rest.
/// In a stream that [resamples](crate::Input::open_resampled) they are those that the device's
/// become, at the inlet's rate.
///
/// # Examples
///
/// ```no_run
/// use tutti_audio_device::Input;
///
/// fn report(input: &Input<f32>) {
///     let status = input.status();
///     println!("{} frames recorded, {} dropped", status.frames, status.dropped_frames);
/// }
/// ```
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct InputStatus {
    /// The number of callbacks started.
    pub callbacks: u64,
    /// The number of frames those callbacks brought.
    pub frames: u64,
    /// The number of frames dropped: those the inlet's buffer had no room for, the newest first to
    /// go, and every frame recorded once the inlet's node is gone.
    pub dropped_frames: u64,
    /// The total time spent inside the callback.
    pub busy: Duration,
    /// The number of underruns and overruns the backend has reported: glitches where sound was not
    /// taken in time.
    pub dropouts: u64,
    /// The number of errors from the backend that were dropped because there was no room to queue
    /// them as an [`Event`](crate::Event).
    pub events_lost: u64,
    /// How long before the newest callback its first frame was at the microphone's converter, as
    /// the backend reported it, with the delay of the resampling added if there is one.
    ///
    /// `None` before the first callback, and when the backend gives a capture time later than the
    /// callback's.
    pub latency: Option<Duration>,
    /// From the newest callback with a capture time.
    captured_frame: Option<TimedFrame>,
    /// The device frames of the callbacks that have ended.
    ended_frames: u64,
    /// The end of the newest callback that dropped frames.
    last_drop_end: u64,
    /// The frames the writer had accepted when this stream took it.
    pub(crate) accepted_before: u64,
}

impl InputStatus {
    /// Moves the times by `offset`, by which the latency is longer than the backend reported.
    pub(crate) fn add_latency(&mut self, offset: Seconds) {
        self.latency = self.latency.map(|latency| add_offset(latency, offset));
        // A longer latency means that a frame was recorded earlier.
        self.captured_frame = self
            .captured_frame
            .and_then(|captured| captured.with_offset(-offset));
    }

    /// Returns when `frame` was recorded.
    ///
    /// The time is worked out from the newest callback that came with a capture time, at the
    /// stream's sample rate. Returns `None` before there is such a callback, and for a time
    /// [`Instant`] cannot hold.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::Input;
    /// use tutti_audio_device::tutti_graph::Frame;
    /// use tutti_audio_device::web_time::Instant;
    ///
    /// fn first_recorded(input: &Input<f32>) -> Option<Instant> {
    ///     input.status().captured_at(Frame::new(0))
    /// }
    /// ```
    #[must_use]
    pub fn captured_at(&self, frame: Frame) -> Option<Instant> {
        self.captured_frame?.instant_at(frame)
    }

    /// Returns the frame recorded at time `at`, to the nearest frame.
    ///
    /// It is the reverse of [`captured_at`](Self::captured_at), and also returns `None` for a time
    /// before frame 0 was recorded. [`inlet_frame`](Self::inlet_frame) has an example.
    #[must_use]
    pub fn frame_at(&self, at: Instant) -> Option<Frame> {
        self.captured_frame?.frame_at(at)
    }

    /// Returns the number the inlet uses for device frame `frame`.
    ///
    /// An inlet counts the frames it has accepted, which is what the `input` field of an
    /// [`InletPosition`] means. That count includes frames its writer accepted before this stream
    /// opened and leaves out dropped ones, so it differs from the device's numbering. Use this to
    /// find where in the graph's output a recorded moment ended up.
    ///
    /// Returns `None` for a frame whose callback has not ended. It also returns `None` for a frame
    /// in or before the newest callback that dropped frames, because this reading cannot tell its
    /// number.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_audio_device::Input;
    /// use tutti_audio_device::web_time::Instant;
    ///
    /// /// The inlet's number for what was recorded at `at`.
    /// fn inlet_frame(input: &Input<f32>, at: Instant) -> Option<u64> {
    ///     let status = input.status();
    ///     status.inlet_frame(status.frame_at(at)?)
    /// }
    /// ```
    #[must_use]
    pub fn inlet_frame(&self, frame: Frame) -> Option<u64> {
        let frame = frame.get();
        (self.last_drop_end <= frame && frame < self.ended_frames)
            .then(|| self.accepted_before + frame - self.dropped_frames)
    }

    /// Returns the frame of the graph at which the inlet plays what was recorded at `at`.
    ///
    /// `position` is what the inlet played last, from
    /// [`InletPositions::latest`](tutti_nodes_inlet::InletPositions::latest). An
    /// [`InputClock`](crate::InputClock) does the same without it, and
    /// [explains](crate::InputClock::graph_frame_at) what the frame is good for and when it is
    /// `None`.
    #[must_use]
    pub fn graph_frame_at(&self, at: Instant, position: InletPosition) -> Option<Frame> {
        let recorded = self.inlet_frame(self.frame_at(at)?)?;
        // What the inlet played last came before this stream, and it was silent since for a time
        // that nobody knows.
        if position.input.get() < self.accepted_before as f64 {
            return None;
        }
        position.output_at(SampleSpan::clamped(recorded as f64))
    }
}

/// A frame and the time it is at the converter.
#[derive(Clone, Copy, Debug)]
struct TimedFrame {
    frame: u64,
    at: Instant,
    rate: SampleRate,
}

impl TimedFrame {
    /// The time of `frame`, at `nanos` on the stream's clock, which reads `stream_now` at
    /// `now`; `None` for `UNKNOWN_NANOS` and for a time `Instant` cannot hold.
    fn new(
        rate: SampleRate,
        frame: u64,
        nanos: u64,
        stream_now: Duration,
        now: Instant,
    ) -> Option<Self> {
        if nanos == UNKNOWN_NANOS {
            return None;
        }
        let time = Duration::from_nanos(nanos);
        let at = match time.checked_sub(stream_now) {
            Some(ahead) => now.checked_add(ahead),
            None => now.checked_sub(stream_now - time),
        }?;
        Some(Self { frame, at, rate })
    }

    /// The same frame, `offset` later.
    fn with_offset(self, offset: Seconds) -> Option<Self> {
        let distance = Duration::try_from_secs_f64(offset.get().abs()).unwrap_or_default();
        let at = if offset.get() < 0.0 {
            self.at.checked_sub(distance)
        } else {
            self.at.checked_add(distance)
        };
        Some(Self { at: at?, ..self })
    }

    fn instant_at(self, frame: Frame) -> Option<Instant> {
        let frames = frame.get().abs_diff(self.frame);
        let distance = Duration::from_secs_f64(frames as f64 / self.rate.get());
        if frame.get() >= self.frame {
            self.at.checked_add(distance)
        } else {
            self.at.checked_sub(distance)
        }
    }

    fn frame_at(self, at: Instant) -> Option<Frame> {
        let frames = |distance: Duration| (distance.as_secs_f64() * self.rate.get()).round() as u64;
        let frame = match at.checked_duration_since(self.at) {
            Some(after) => self.frame.checked_add(frames(after))?,
            None => self.frame.checked_sub(frames(self.at.duration_since(at)))?,
        };
        Some(Frame::new(frame))
    }
}

/// No value: no latency, or no timed callback yet.
const UNKNOWN_NANOS: u64 = u64::MAX;

/// What the callback publishes: words only, so that it crosses the seqlock as it is.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct OutputCounts {
    callbacks: u64,
    frames: u64,
    next_frame: u64,
    rendered: u64,
    min_callback: u64,
    max_callback: u64,
    /// 1 if the graph renders nothing more, since the sound was faded out.
    is_stopped: u64,
    /// The first frame since the stream was opened, or since the sound was faded out.
    start_frame: u64,
    busy_nanos: u64,
    peak_load: f64,
    over_budget: u64,
    clipped: u64,
    unrouted: u64,
    latency_nanos: u64,
    /// The first frame of the newest timed callback, and when it is heard on the stream's
    /// clock; `playback_nanos` is `UNKNOWN_NANOS` before one.
    timed_frame: u64,
    playback_nanos: u64,
}

impl OutputCounts {
    /// The counts of a stream that has not called back: the renderer is at `frame` and the
    /// stream's buffer is `buffer` frames.
    fn initial(frame: u64, buffer: usize) -> Self {
        Self {
            next_frame: frame,
            rendered: frame,
            min_callback: buffer as u64,
            max_callback: buffer as u64,
            is_stopped: 0,
            start_frame: frame,
            latency_nanos: UNKNOWN_NANOS,
            playback_nanos: UNKNOWN_NANOS,
            ..Self::zeroed()
        }
    }
}

/// The callback's side: the counts it adds to and the cell it publishes them in.
pub(crate) struct StatusWriter {
    counts: OutputCounts,
    /// Whether the sizes in `counts` are those of a callback, not the expected ones.
    has_callback_size: bool,
    cell: SeqLockWriter<OutputCounts>,
}

/// The control side's end of a cell.
pub(crate) struct StatusReader<C: Pod = OutputCounts> {
    cell: SeqLockReader<C>,
    /// The newest reading taken, for one the writer overlaps.
    last_reading: Cell<C>,
    rate: SampleRate,
}

/// A cell that holds `counts`, and the reader of it.
fn counts_channel<C: Pod>(counts: C, rate: SampleRate) -> (SeqLockWriter<C>, StatusReader<C>) {
    let mut cell = SeqLockWriter::new();
    cell.write(counts);
    let reader = StatusReader {
        cell: cell.reader(),
        last_reading: Cell::new(counts),
        rate,
    };
    (cell, reader)
}

impl<C: Pod> StatusReader<C> {
    /// The newest counts. Never waits.
    fn latest_counts(&self) -> C {
        if let Some(counts) = self.cell.read() {
            self.last_reading.set(counts);
        }
        self.last_reading.get()
    }
}

/// A writer and its reader, for a renderer at `frame` in a stream of `buffer` frames.
pub(crate) fn status_channel(
    rate: SampleRate,
    frame: u64,
    buffer: usize,
) -> (StatusWriter, StatusReader) {
    let counts = OutputCounts::initial(frame, buffer);
    let (cell, status_reader) = counts_channel(counts, rate);
    let status_writer = StatusWriter {
        counts,
        has_callback_size: false,
        cell,
    };
    (status_writer, status_reader)
}

/// How long the callback is that a [`StatusWriter`] counts.
#[derive(Clone, Copy, Debug)]
pub(crate) enum CallbackSize {
    /// All of its frames are rendered. One as long can have up to `max`.
    Whole { max: usize },
    /// The sound ends in it, or ended before.
    Cut,
}

impl StatusWriter {
    /// A callback for `frames` frames of the graph starts, the renderer being at `frame`, `latency`
    /// before it is heard at `playback` on the stream's clock; `None` when the backend states a
    /// playback time before the callback's. Publishes before anything renders.
    ///
    pub(crate) fn start(
        &mut self,
        frame: u64,
        frames: usize,
        callback: CallbackSize,
        timing: Option<(Duration, Duration)>,
    ) {
        let counts = &mut self.counts;
        let size = frames as u64;
        if let CallbackSize::Whole { max } = callback
            && size > 0
        {
            let max = max as u64;
            if self.has_callback_size {
                counts.min_callback = counts.min_callback.min(size);
                counts.max_callback = counts.max_callback.max(max);
            } else {
                (counts.min_callback, counts.max_callback) = (size, max);
            }
            self.has_callback_size = true;
        }
        // Without a new frame there is nothing to say about when frames are heard.
        let is_stopped = matches!(callback, CallbackSize::Cut);
        if counts.is_stopped != 0 && !is_stopped && size > 0 {
            counts.start_frame = frame;
        }
        counts.is_stopped = u64::from(is_stopped);
        counts.callbacks += 1;
        counts.frames += size;
        counts.next_frame = frame + size;
        counts.latency_nanos = UNKNOWN_NANOS;
        if let Some((latency, playback)) = timing {
            counts.latency_nanos = to_nanos(latency);
            if !is_stopped || size > 0 {
                counts.timed_frame = frame;
                counts.playback_nanos = to_nanos(playback);
            }
        }
        self.cell.write(*counts);
    }

    /// The callback ends, having taken `took` for frames that play for `budget` seconds.
    pub(crate) fn finish(&mut self, budget: f64, took: Duration, clipped: u64, unrouted: u64) {
        let counts = &mut self.counts;
        counts.busy_nanos = counts.busy_nanos.saturating_add(to_nanos(took));
        counts.clipped = counts.clipped.saturating_add(clipped);
        counts.unrouted = counts.unrouted.saturating_add(unrouted);
        counts.rendered = counts.next_frame;
        if budget > 0.0 {
            let load = took.as_secs_f64() / budget;
            counts.peak_load = counts.peak_load.max(load);
            counts.over_budget += u64::from(load > 1.0);
        }
        self.cell.write(*counts);
    }
}

fn to_nanos(duration: Duration) -> u64 {
    // Short of `UNKNOWN_NANOS`, five centuries in.
    u64::try_from(duration.as_nanos())
        .unwrap_or(UNKNOWN_NANOS - 1)
        .min(UNKNOWN_NANOS - 1)
}

impl StatusReader {
    /// The newest reading, with the stream's clock reading `stream_now` at `now`.
    pub(crate) fn read(&self, stream_now: Duration, now: Instant) -> OutputStatus {
        let counts = self.latest_counts();
        let heard = TimedFrame::new(
            self.rate,
            counts.timed_frame,
            counts.playback_nanos,
            stream_now,
            now,
        );
        OutputStatus {
            callbacks: counts.callbacks,
            frames: counts.frames,
            next_frame: Frame::new(counts.next_frame),
            rendered: Frame::new(counts.rendered),
            min_callback: Samples::new(counts.min_callback as usize),
            max_callback: Samples::new(counts.max_callback as usize),
            busy: Duration::from_nanos(counts.busy_nanos),
            peak_load: counts.peak_load as f32,
            over_budget: counts.over_budget,
            clipped: counts.clipped,
            unrouted: counts.unrouted,
            dropouts: 0,
            events_lost: 0,
            latency: (counts.latency_nanos != UNKNOWN_NANOS)
                .then(|| Duration::from_nanos(counts.latency_nanos)),
            heard_frame: heard,
            is_stopped: counts.is_stopped != 0,
            start_frame: Frame::new(counts.start_frame),
        }
    }
}

/// As [`OutputCounts`], for capture.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct InputCounts {
    callbacks: u64,
    frames: u64,
    dropped_frames: u64,
    busy_nanos: u64,
    latency_nanos: u64,
    timed_frame: u64,
    capture_nanos: u64,
    ended_frames: u64,
    last_drop_end: u64,
}

/// The input callback's side.
pub(crate) struct InputStatusWriter {
    counts: InputCounts,
    cell: SeqLockWriter<InputCounts>,
}

pub(crate) fn input_status_channel(
    rate: SampleRate,
) -> (InputStatusWriter, StatusReader<InputCounts>) {
    let counts = InputCounts {
        latency_nanos: UNKNOWN_NANOS,
        capture_nanos: UNKNOWN_NANOS,
        ..InputCounts::zeroed()
    };
    let (cell, status_reader) = counts_channel(counts, rate);
    (InputStatusWriter { counts, cell }, status_reader)
}

impl InputStatusWriter {
    /// A callback with `frames` frames starts, the first of them captured at `capture` on the
    /// stream's clock, `latency` before the callback; `None` for what is not known.
    pub(crate) fn start(
        &mut self,
        frames: usize,
        latency: Option<Duration>,
        capture: Option<Duration>,
    ) {
        let counts = &mut self.counts;
        counts.latency_nanos = latency.map_or(UNKNOWN_NANOS, to_nanos);
        if let Some(capture) = capture {
            counts.timed_frame = counts.frames;
            counts.capture_nanos = to_nanos(capture);
        }
        counts.callbacks += 1;
        counts.frames += frames as u64;
        self.cell.write(*counts);
    }

    /// The callback ends, having taken `took` and dropped `dropped_frames`.
    pub(crate) fn finish(&mut self, took: Duration, dropped_frames: u64) {
        let counts = &mut self.counts;
        counts.busy_nanos = counts.busy_nanos.saturating_add(to_nanos(took));
        counts.dropped_frames = counts.dropped_frames.saturating_add(dropped_frames);
        counts.ended_frames = counts.frames;
        if dropped_frames > 0 {
            counts.last_drop_end = counts.frames;
        }
        self.cell.write(*counts);
    }
}

impl StatusReader<InputCounts> {
    /// The number of frames dropped, which can be read after the end of the stream too.
    pub(crate) fn dropped_frames(&self) -> u64 {
        self.latest_counts().dropped_frames
    }

    pub(crate) fn read(&self, stream_now: Duration, now: Instant) -> InputStatus {
        let counts = self.latest_counts();
        let captured = TimedFrame::new(
            self.rate,
            counts.timed_frame,
            counts.capture_nanos,
            stream_now,
            now,
        );
        InputStatus {
            callbacks: counts.callbacks,
            frames: counts.frames,
            dropped_frames: counts.dropped_frames,
            busy: Duration::from_nanos(counts.busy_nanos),
            dropouts: 0,
            events_lost: 0,
            latency: (counts.latency_nanos != UNKNOWN_NANOS)
                .then(|| Duration::from_nanos(counts.latency_nanos)),
            captured_frame: captured,
            ended_frames: counts.ended_frames,
            last_drop_end: counts.last_drop_end,
            accepted_before: 0,
        }
    }
}

/// `time` and `offset` together, or zero if that is less.
pub(crate) fn add_offset(time: Duration, offset: Seconds) -> Duration {
    // An offset that no `Duration` can hold is no offset.
    let distance = Duration::try_from_secs_f64(offset.get().abs()).unwrap_or_default();
    if offset.get() < 0.0 {
        time.saturating_sub(distance)
    } else {
        time.saturating_add(distance)
    }
}

#[cfg(test)]
mod tests {
    //! The arithmetic of times and load, over constructed times.

    use super::*;
    use tutti_nodes_inlet::ClockRatio;

    const RATE: SampleRate = SampleRate::HZ_48000;

    fn read_status(status_reader: &StatusReader, stream_now: u64, now: Instant) -> OutputStatus {
        status_reader.read(Duration::from_millis(stream_now), now)
    }

    #[test]
    fn a_frame_is_heard_at_its_distance_from_the_timed_one() {
        let (mut status_writer, status_reader) = status_channel(RATE, 1000, 480);
        let now = Instant::now();
        let status = read_status(&status_reader, 0, now);
        assert_eq!(status.heard_at(Frame::new(1000)), None);
        assert_eq!(status.frame_at(now), None);
        assert_eq!(status.latency, None);

        // Frame 1000 is heard at 530 ms on the stream's clock, 30 ms after the callback.
        let timing = (Duration::from_millis(30), Duration::from_millis(530));
        status_writer.start(1000, 480, CallbackSize::Whole { max: 480 }, Some(timing));
        // Read when the stream's clock is at 510 ms: 20 ms before the frame is heard.
        let status = read_status(&status_reader, 510, now);
        let ms = Duration::from_millis;
        assert_eq!(status.latency, Some(ms(30)));
        assert_eq!(status.heard_at(Frame::new(1000)), Some(now + ms(20)));
        assert_eq!(status.heard_at(Frame::new(1480)), Some(now + ms(30)));
        assert_eq!(status.heard_at(Frame::new(520)), Some(now + ms(10)));
        assert_eq!(status.frame_at(now + ms(20)), Some(Frame::new(1000)));
        assert_eq!(status.frame_at(now + ms(30)), Some(Frame::new(1480)));
        // The frames before it were heard from another stream, so it stands there until then.
        assert_eq!(status.frame_at(now), Some(Frame::new(1000)));
        assert_eq!(status.frame_at(now - ms(50)), Some(Frame::new(1000)));
        // Read after the frame was heard.
        let status = read_status(&status_reader, 540, now);
        assert_eq!(status.heard_at(Frame::new(1000)), Some(now - ms(10)));
    }

    #[test]
    fn no_frame_is_heard_before_the_first_one() {
        let (mut status_writer, status_reader) = status_channel(RATE, 0, 480);
        let now = Instant::now();
        let ms = Duration::from_millis;
        let whole = CallbackSize::Whole { max: 480 };
        status_writer.start(0, 480, whole, Some((ms(30), ms(530))));
        let status = read_status(&status_reader, 510, now);
        assert_eq!(status.frame_at(now), None);
        assert_eq!(status.frame_at(now + ms(20)), Some(Frame::new(0)));
    }

    #[test]
    fn frames_count_as_rendered_when_their_callback_ends() {
        let (mut status_writer, status_reader) = status_channel(RATE, 1000, 480);
        let now = Instant::now();
        assert_eq!(
            read_status(&status_reader, 0, now).rendered,
            Frame::new(1000)
        );
        status_writer.start(1000, 480, CallbackSize::Whole { max: 480 }, None);
        let status = read_status(&status_reader, 0, now);
        assert_eq!(status.rendered, Frame::new(1000));
        assert_eq!(status.next_frame, Frame::new(1480));
        status_writer.finish(0.01, Duration::ZERO, 0, 0);
        assert_eq!(
            read_status(&status_reader, 0, now).rendered,
            Frame::new(1480)
        );
    }

    #[test]
    fn a_callback_with_no_usable_time_states_no_latency_and_keeps_the_last_time() {
        let (mut status_writer, status_reader) = status_channel(RATE, 0, 480);
        let now = Instant::now();
        let ms = Duration::from_millis;
        status_writer.start(
            0,
            480,
            CallbackSize::Whole { max: 480 },
            Some((ms(10), ms(100))),
        );
        status_writer.start(480, 480, CallbackSize::Whole { max: 480 }, None);
        let status = read_status(&status_reader, 100, now);
        assert_eq!(status.latency, None);
        assert_eq!(status.heard_at(Frame::new(480)), Some(now + ms(10)));
    }

    #[test]
    fn load_is_the_time_taken_over_the_time_the_frames_last() {
        let (mut status_writer, status_reader) = status_channel(RATE, 0, 480);
        let now = Instant::now();
        let ms = Duration::from_millis;
        // 480 frames last 10 ms.
        status_writer.finish(0.01, ms(4), 0, 0);
        status_writer.finish(0.01, ms(15), 2, 1);
        status_writer.finish(0.01, ms(10), 1, 0);
        let status = read_status(&status_reader, 0, now);
        assert_eq!(status.busy, ms(29));
        assert_eq!(status.peak_load, 1.5);
        assert_eq!(status.over_budget, 1);
        assert_eq!(status.clipped, 3);
        assert_eq!(status.unrouted, 1);
    }

    #[test]
    fn a_recorded_moment_is_carried_at_the_ratio_of_the_clocks() {
        let now = Instant::now();
        let status = InputStatus {
            callbacks: 1,
            frames: 200_000,
            dropped_frames: 0,
            busy: Duration::ZERO,
            dropouts: 0,
            events_lost: 0,
            latency: None,
            captured_frame: Some(TimedFrame {
                frame: 0,
                at: now,
                rate: RATE,
            }),
            ended_frames: 200_000,
            last_drop_end: 0,
            accepted_before: 0,
        };
        let position = InletPosition {
            output: Frame::new(500_000),
            input: SampleSpan::clamped(100_100.0),
            ratio: ClockRatio::clamped(1.001),
            first_input: SampleSpan::NEUTRAL,
            end_input: None,
        };
        let frame_after = |frames: f64| {
            let at = now + Duration::from_secs_f64(frames / RATE.get());
            status.graph_frame_at(at, position).map(Frame::get)
        };
        assert_eq!(frame_after(100_100.0), Some(500_000));
        // 100,100 frames of the input are 100,000 of the output.
        assert_eq!(frame_after(0.0), Some(400_000));
        assert_eq!(frame_after(199_999.0), Some(599_799));
        assert_eq!(frame_after(200_000.0), None);
    }
}
