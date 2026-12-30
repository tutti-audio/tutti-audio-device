//! Which frame of a graph is heard when, and when to play or send what came or goes at a time.

use crate::OutputStatus;
use crate::connection::SharedStream;
use core::fmt;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;
use tutti_graph::{Frame, Samples, Seconds};
use tutti_rt_lock::Mutex;
use web_time::Instant;

/// How old a message is, at most, when the delay of an [`InputTiming`] still grows for it, if
/// the callbacks of the device are shorter than this.
const MIN_MESSAGE_AGE: Duration = Duration::from_millis(10);
/// How far an [`OutputTiming`] may be from what the device says before it follows.
const TIMING_TOLERANCE: Duration = Duration::from_millis(2);
/// How long an [`OutputTiming`] goes on with one reading of the device, so that what is sent
/// together is timed by the same one.
const READING_LIFETIME: Duration = Duration::from_millis(1);

/// What a clock reads, whatever the float of the graph.
pub(crate) trait ReadOutput: Send + Sync {
    /// The status of the device that is open, or the frame to go on with if there is none.
    fn read_status(&self) -> Result<OutputStatus, u64>;
    /// The frame heard now, which never goes back.
    fn read_heard(&self) -> u64;
    /// The frames that the last stream taken away with sound on its way never played.
    fn read_unheard_frames(&self) -> Range<Frame>;
    /// The status of the device that is open, and the number of its stream.
    fn read_stream(&self) -> Option<(u64, OutputStatus)>;
}

impl<S> ReadOutput for Mutex<SharedStream<S>>
where
    S: Send + OutputStream,
{
    fn read_status(&self) -> Result<OutputStatus, u64> {
        let shared_stream = self.lock();
        shared_stream
            .stream
            .as_ref()
            .map(S::read_status)
            .ok_or(shared_stream.next_frame)
    }

    fn read_unheard_frames(&self) -> Range<Frame> {
        self.lock().unheard_frames.clone()
    }

    fn read_heard(&self) -> u64 {
        let mut shared_stream = self.lock();
        let heard = match &shared_stream.stream {
            Some(stream) => heard_now(&stream.read_status()),
            // The sound goes on from here, so all before it is over with.
            None => shared_stream.next_frame,
        };
        shared_stream.highest_heard_frame = shared_stream.highest_heard_frame.max(heard);
        shared_stream.highest_heard_frame
    }

    fn read_stream(&self) -> Option<(u64, OutputStatus)> {
        let shared_stream = self.lock();
        let status = shared_stream.stream.as_ref().map(S::read_status)?;
        Some((shared_stream.stream_number, status))
    }
}

/// An output stream that can be read.
pub(crate) trait OutputStream {
    fn read_status(&self) -> OutputStatus;
}

/// The frame that `status` says is heard now. It is not past what is rendered.
pub(crate) fn heard_now(status: &OutputStatus) -> u64 {
    if status.heard_at(status.rendered).is_none() {
        return status.rendered.get();
    }
    // The first frame may still be on its way.
    let heard = status.frame_at(Instant::now()).unwrap_or(Frame::ZERO);
    heard.min(status.rendered).get()
}

/// Says which frame of a graph is heard when, whichever device an
/// [`OutputConnection`](crate::OutputConnection) plays on.
///
/// It comes from [`OutputConnection::clock`](crate::OutputConnection::clock). All clones are one
/// clock. A clock can be read on any thread but the audio thread, and does not keep the device
/// open.
///
/// The frames are the graph's, and the numbers go on from one device to the next. What they mean in
/// a song, such as beats, is not its business.
///
/// # Examples
///
/// A lamp that goes on when a frame is heard, not when it is rendered:
///
/// ```no_run
/// use tutti_audio_device::OutputClock;
/// use tutti_audio_device::tutti_graph::Frame;
///
/// fn is_lamp_on(clock: &OutputClock, frame: Frame) -> bool {
///     clock.heard() >= frame
/// }
/// ```
#[derive(Clone)]
pub struct OutputClock(Arc<dyn ReadOutput>);

impl OutputClock {
    pub(crate) fn new(stream: Arc<dyn ReadOutput>) -> Self {
        Self(stream)
    }

    /// Returns the counts and timings of the device that is open, or `None` if none is.
    ///
    /// The counts begin again with each device.
    #[must_use]
    pub fn status(&self) -> Option<OutputStatus> {
        self.0.read_status().ok()
    }

    /// Returns the first frame that is not rendered yet.
    #[must_use]
    pub fn rendered(&self) -> Frame {
        self.0
            .read_status()
            .map_or_else(Frame::new, |status| status.rendered)
    }

    /// Returns the frame that is heard now, for a cursor on the screen or to see whether a change
    /// was heard.
    ///
    /// It never goes back: not when the clock of a device is uneven, when the device pauses, when
    /// the latency offset changes, nor when the device is lost or another one takes over. It waits
    /// then until the sound has caught up.
    ///
    /// It is not past [`rendered`](Self::rendered). It is that frame if no device is open, since
    /// the sound goes on from there, and if the device does not say when frames are heard. Until
    /// the first frame of the first device is heard, it is that frame.
    ///
    /// It goes past frames that were never heard once their device is gone: see
    /// [`unheard_frames`](Self::unheard_frames).
    #[must_use]
    pub fn heard(&self) -> Frame {
        Frame::new(self.0.read_heard())
    }

    /// Returns the frames that were rendered and never played, because a device went with sound
    /// on its way. It is empty if none has.
    ///
    /// Use it with [`heard`](Self::heard), which goes on past these frames once their device is
    /// gone, to tell whether a frame was in fact heard.
    ///
    /// A device goes with sound on its way when it is lost, when it stops answering while it fades
    /// out, and when the connection is dropped, which does not fade. A device that is faded out to
    /// the end, also by [`stop`](crate::OutputConnection::stop), has played everything.
    ///
    /// The range can take in frames that [`heard`](Self::heard) has already returned. That one
    /// goes by the clock, on which a device that hangs or is gone seems to play on, and it never
    /// goes back.
    ///
    /// Only the last such device counts: the next one replaces the range. A device that states no
    /// latency is taken to have nothing on its way.
    ///
    /// # Examples
    ///
    /// Tell whether a change on `frame` reached the speakers. Ask what is heard first, then what
    /// was not:
    ///
    /// ```no_run
    /// use tutti_audio_device::OutputClock;
    /// use tutti_audio_device::tutti_graph::Frame;
    ///
    /// fn was_heard(clock: &OutputClock, frame: Frame) -> bool {
    ///     frame < clock.heard() && !clock.unheard_frames().contains(&frame)
    /// }
    /// ```
    #[must_use]
    pub fn unheard_frames(&self) -> Range<Frame> {
        self.0.read_unheard_frames()
    }

    /// Returns the first frame at which a change sent now can still take effect. See
    /// [`OutputStatus::earliest_frame`].
    ///
    /// Without a device nothing is rendered in the meantime, so only `graph_latency` is added. The
    /// frame is therefore a little earlier after a device was closed than before.
    #[must_use]
    pub fn earliest_frame(&self, graph_latency: Samples) -> Frame {
        match self.0.read_status() {
            Ok(status) => status.earliest_frame(graph_latency),
            Err(frames) => Frame::new(frames.saturating_add(graph_latency.get() as u64)),
        }
    }

    /// Returns when `frame` is heard, or `None` if no device says so. See
    /// [`OutputStatus::heard_at`].
    #[must_use]
    pub fn heard_at(&self, frame: Frame) -> Option<Instant> {
        self.status()?.heard_at(frame)
    }

    /// Returns the frame that is heard at `at`, or `None` if no device says so. See
    /// [`OutputStatus::frame_at`].
    #[must_use]
    pub fn frame_at(&self, at: Instant) -> Option<Frame> {
        self.status()?.frame_at(at)
    }

    /// Returns the timing of one stream of input, such as the messages of a keyboard.
    ///
    /// See [`InputTiming`].
    #[must_use]
    pub fn input_timing(&self) -> InputTiming {
        InputTiming {
            clock: self.clone(),
            delay: Samples::ZERO,
            stream_number: 0,
            last_frame: Frame::ZERO,
        }
    }

    /// Returns the timing of one stream of output, such as the messages to a synthesizer.
    ///
    /// See [`OutputTiming`].
    #[must_use]
    pub fn output_timing(&self) -> OutputTiming {
        OutputTiming {
            clock: self.clone(),
            offset: Seconds::new(0.0),
            reading: None,
            anchor: None,
            last: None,
        }
    }
}

impl fmt::Debug for OutputClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputClock")
            .field("rendered", &self.rendered())
            .finish_non_exhaustive()
    }
}

/// Says at which frame of a graph to play what came in at a time, such as a key that was pressed.
///
/// What came in is played a little later than it came, soon and at even distances. The delay it
/// needs is the time it takes to arrive and then to reach a callback that can still play it. The
/// delay grows to the longest that was needed, up to one callback of the device (or 10 ms, if that
/// is more) beyond the least there can be: that is the margin. Two keys are played as far apart as
/// they were pressed if the second needs no longer delay than any before it, and not less than the
/// longest by more than the margin and one callback. A callback that comes late uses up some of
/// that.
///
/// One that needs a longer delay than all before it is played that much further from them. One that
/// needs a longer delay than the limit was stuck, and does not delay what comes after it. While the
/// device stalls, nothing is put further ahead than the margin and one callback. The delay starts
/// again with each device that is opened, and if the latency becomes so much shorter that the delay
/// is past the limit.
///
/// One `InputTiming` is for one stream of input, such as one keyboard, or all that goes into one
/// queue. The frames it returns never go back, so they can be pushed into a queue that wants them
/// in order.
///
/// # Examples
///
/// ```no_run
/// use tutti_audio_device::OutputClock;
/// use tutti_audio_device::tutti_graph::{Frame, Samples};
/// use tutti_audio_device::web_time::Instant;
///
/// fn receive(clock: &OutputClock, mut play: impl FnMut(Frame), presses: &[Instant]) {
///     let mut timing = clock.input_timing();
///     for &at in presses {
///         // Without a device nobody would hear it.
///         if let Some(frame) = timing.frame(at, Samples::ZERO) {
///             play(frame);
///         }
///     }
/// }
/// ```
#[derive(Clone, Debug)]
pub struct InputTiming {
    clock: OutputClock,
    delay: Samples,
    /// The stream that `delay` was worked out for.
    stream_number: u64,
    last_frame: Frame,
}

impl InputTiming {
    /// Returns the frame at which to play what came in at `at`, or `None` if no device is open.
    ///
    /// `graph_latency` is the delay of the graph's own nodes behind the one that gets it, as for
    /// [`OutputStatus::earliest_frame`]. Call it soon after the input came: the delay is worked out
    /// from how old `at` is now.
    #[must_use]
    pub fn frame(&mut self, at: Instant, graph_latency: Samples) -> Option<Frame> {
        let (stream_number, status) = self.clock.0.read_stream()?;
        if self.stream_number != stream_number {
            // Another device has another latency.
            self.stream_number = stream_number;
            self.delay = Samples::ZERO;
        }
        let earliest = status.earliest_frame(graph_latency);
        let frame = match status.frame_at(at).zip(status.sample_rate()) {
            Some((heard_then, sample_rate)) => {
                let max_age = MIN_MESSAGE_AGE.as_secs_f64() * sample_rate.get();
                let max_age = status.max_callback.max(Samples::new(max_age as usize));
                // Not what is heard now: that moves on through a callback while `earliest` stands,
                // and would cut a delay that the next callback needs again.
                let max_delay = status.ahead_of_heard_at_callback(earliest) + max_age;
                let needed = earliest.saturating_samples_since(heard_then);
                // Longer than the limit only if the latency is shorter now. Cut to the limit, it
                // would put everything at the latest frame there is.
                if self.delay > max_delay {
                    self.delay = Samples::ZERO;
                }
                if needed <= max_delay {
                    self.delay = needed.max(self.delay);
                }
                // The delay covers the wait for the next callback too, so one that waits less
                // for it is a callback further ahead at most.
                let latest = earliest + max_age + status.max_callback;
                (heard_then + self.delay).clamp(earliest, latest)
            }
            // Nothing is heard yet.
            None => earliest,
        };
        self.last_frame = self.last_frame.max(frame);
        Some(self.last_frame)
    }

    /// Returns the first frame at which something sent now can still take effect, and that is not
    /// before a frame that this has returned.
    ///
    /// Use it for what did not come in at a time, such as the end of the notes of a keyboard that
    /// was unplugged. It answers without a device too.
    #[must_use]
    pub fn earliest_frame(&mut self, graph_latency: Samples) -> Frame {
        let frame = self.clock.earliest_frame(graph_latency);
        self.last_frame = self.last_frame.max(frame);
        self.last_frame
    }
}

/// Says when to send what goes with a frame of a graph, such as a MIDI message beside a note.
///
/// The time is when the frame is heard. Frames keep their distance: the small unevenness of the
/// device's clock does not move messages against each other. The times never go back, so they can
/// be given to a port that wants them in order.
///
/// One `OutputTiming` is for one stream of output, such as one port.
///
/// # Examples
///
/// ```no_run
/// use tutti_audio_device::OutputClock;
/// use tutti_audio_device::tutti_graph::Frame;
/// use tutti_audio_device::web_time::Instant;
///
/// fn send_all(clock: &OutputClock, frames: &[Frame], mut send: impl FnMut(Instant)) {
///     let mut timing = clock.output_timing();
///     for &frame in frames {
///         let time = timing.instant(frame);
///         // Without a device there is no beat to be on.
///         send(time.unwrap_or_else(|| timing.now()));
///     }
/// }
/// ```
#[derive(Clone, Debug)]
pub struct OutputTiming {
    clock: OutputClock,
    offset: Seconds,
    /// What the clock said, and when.
    reading: Option<(Instant, OutputStatus)>,
    /// A frame and when it is heard, from which the others are counted.
    anchor: Option<(Frame, Instant)>,
    last: Option<Instant>,
}

impl OutputTiming {
    /// Adds `offset` to the time of each frame, for a receiver that is late or early by itself. A
    /// negative one sends earlier.
    ///
    /// The latency offset of the audio device is counted already. An offset that is infinite or
    /// not a number is zero.
    pub fn set_offset(&mut self, offset: Seconds) {
        let is_valid = offset.get().is_finite();
        self.offset = if is_valid { offset } else { Seconds::new(0.0) };
    }

    /// Returns when to send what goes with `frame`, or `None` if no device says when it is heard.
    #[must_use]
    pub fn instant(&mut self, frame: Frame) -> Option<Instant> {
        let status = self.read()?;
        let heard = status.heard_at(frame)?;
        let predicted = self.anchor.and_then(|(anchor, at)| {
            let frames = frame.get().abs_diff(anchor.get()) as f64;
            let distance =
                Duration::try_from_secs_f64(frames / status.sample_rate()?.get()).ok()?;
            if frame >= anchor {
                at.checked_add(distance)
            } else {
                at.checked_sub(distance)
            }
        });
        let is_near = |time: &Instant| {
            let ahead = time.saturating_duration_since(heard);
            ahead.max(heard.saturating_duration_since(*time)) <= TIMING_TOLERANCE
        };
        let time = if let Some(time) = predicted.filter(is_near) {
            time
        } else {
            self.anchor = Some((frame, heard));
            heard
        };
        let distance = Duration::try_from_secs_f64(self.offset.get().abs()).unwrap_or_default();
        let time = if self.offset.get() < 0.0 {
            time.checked_sub(distance)
        } else {
            time.checked_add(distance)
        };
        Some(self.keep_order(time.unwrap_or(heard)))
    }

    /// Returns the time now, or that of the newest thing sent if that is later.
    ///
    /// Use it for what is not on a beat, so that it does not overtake what is.
    #[must_use]
    pub fn now(&mut self) -> Instant {
        self.keep_order(Instant::now())
    }

    fn read(&mut self) -> Option<OutputStatus> {
        let now = Instant::now();
        let is_recent = |(at, _): &(Instant, OutputStatus)| {
            now.saturating_duration_since(*at) < READING_LIFETIME
        };
        if let Some((_, status)) = self.reading.filter(is_recent) {
            return Some(status);
        }
        let status = self.clock.status();
        self.reading = status.map(|status| (now, status));
        status
    }

    fn keep_order(&mut self, time: Instant) -> Instant {
        let time = self.last.map_or(time, |last| last.max(time));
        self.last = Some(time);
        time
    }
}

const _: () = {
    const fn is_send<T: Send>() {}
    const fn is_sync<T: Sync>() {}
    is_send::<OutputClock>();
    is_sync::<OutputClock>();
    is_send::<InputTiming>();
    is_send::<OutputTiming>();
};
