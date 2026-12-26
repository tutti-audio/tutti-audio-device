//! The short fades that keep a stream from clicking where its sound begins or ends.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tutti_graph::Float;

/// How long a fade takes. The docs of `Output::fade_out` state it.
const FADE_TIME: Duration = Duration::from_millis(5);

/// No time yet.
const NONE: u64 = u64::MAX;

/// What the control side asks for, and what the callback says about it.
#[derive(Debug)]
struct Shared {
    is_silence_requested: AtomicBool,
    /// When the last of the sound is heard, in nanoseconds on the stream's clock.
    silent_at: AtomicU64,
}

/// The control side's end.
#[derive(Debug)]
pub(crate) struct FadeControl(Arc<Shared>);

/// The callback's end. It counts the frames of the graph, so that the graph stops where its sound
/// does, also if the sound is converted for the device after it.
#[derive(Debug)]
pub(crate) struct Fade {
    shared: Arc<Shared>,
    /// The frames of a whole fade.
    length: usize,
    /// How far the sound is faded in: silent at 0, whole at `length`.
    position: usize,
    /// Whether no frame was asked for yet.
    is_new: bool,
}

/// The fade of one callback.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ramp {
    is_out: bool,
    length: usize,
    position: usize,
}

/// Creates both ends, for a graph with `rate` frames in a second.
///
/// If `is_faded_in` the sound begins in the middle, so it fades in.
pub(crate) fn channel(rate: f64, is_faded_in: bool) -> (FadeControl, Fade) {
    let shared = Arc::new(Shared {
        is_silence_requested: AtomicBool::new(false),
        silent_at: AtomicU64::new(NONE),
    });
    let length = (FADE_TIME.as_secs_f64() * rate).ceil().max(1.0) as usize;
    let fade = Fade {
        shared: Arc::clone(&shared),
        length,
        position: if is_faded_in { 0 } else { length },
        is_new: true,
    };
    (FadeControl(shared), fade)
}

impl FadeControl {
    /// Asks for silence.
    pub(crate) fn request_silence(&self) {
        let shared = &*self.0;
        // A time from before the sound was wanted again is not when it ends this time.
        if !shared.is_silence_requested.load(Ordering::Relaxed) {
            shared.silent_at.store(NONE, Ordering::Relaxed);
            shared.is_silence_requested.store(true, Ordering::Relaxed);
        }
    }

    /// Asks for the sound again while `start` starts the stream, and for what it was before if that
    /// fails.
    pub(crate) fn resume_sound<E>(&self, start: impl FnOnce() -> Result<(), E>) -> Result<(), E> {
        let shared = &*self.0;
        let was_requested = shared.is_silence_requested.swap(false, Ordering::Relaxed);
        let silent_at = shared.silent_at.swap(NONE, Ordering::Relaxed);
        let started = start();
        if started.is_err() && was_requested {
            shared.silent_at.store(silent_at, Ordering::Relaxed);
            shared.is_silence_requested.store(true, Ordering::Relaxed);
        }
        started
    }

    /// When the last of the sound is heard, on the stream's clock, once the callback has faded it
    /// out.
    pub(crate) fn silent_at(&self) -> Option<Duration> {
        let shared = &*self.0;
        let nanos = shared.silent_at.load(Ordering::Relaxed);
        // A callback that began before the sound was wanted again can still write a time.
        let is_requested = shared.is_silence_requested.load(Ordering::Relaxed);
        (is_requested && nanos != NONE).then(|| Duration::from_nanos(nanos))
    }
}

impl Fade {
    /// Whether the sound has faded out.
    pub(crate) const fn has_ended(&self) -> bool {
        self.position == 0 && !self.is_new
    }

    /// Returns how many of a callback's `frames` have sound, and their fade, or `None` if they are
    /// not faded.
    ///
    /// `heard` returns when the frame of the callback with that number is heard.
    pub(crate) fn next(
        &mut self,
        frames: usize,
        heard: impl FnOnce(usize) -> Duration,
    ) -> (usize, Option<Ramp>) {
        let is_out = self.shared.is_silence_requested.load(Ordering::Relaxed);
        if is_out && self.is_new {
            // Nothing was heard yet, so there is nothing to fade.
            self.position = 0;
        }
        self.is_new &= frames == 0;
        let ramp = Ramp {
            is_out,
            length: self.length,
            position: self.position,
        };
        if is_out {
            let frames = frames.min(self.position);
            self.position -= frames;
            let is_known = self.shared.silent_at.load(Ordering::Relaxed) != NONE;
            if self.position == 0 && (frames > 0 || !is_known) {
                let nanos = u64::try_from(heard(frames).as_nanos()).unwrap_or(NONE - 1);
                self.shared.silent_at.store(nanos, Ordering::Relaxed);
            }
            return (frames, Some(ramp));
        }
        if frames > 0 {
            self.shared.silent_at.store(NONE, Ordering::Relaxed);
        }
        self.position = (self.position + frames).min(self.length);
        (frames, (ramp.position < ramp.length).then_some(ramp))
    }
}

impl Ramp {
    /// What frame `frame` of the callback is multiplied by.
    pub(crate) fn gain(self, frame: usize) -> f32 {
        let position = if self.is_out {
            self.position.saturating_sub(frame + 1)
        } else {
            (self.position + frame).min(self.length)
        };
        let part = position as f32 / self.length as f32;
        // It starts and ends level, so that the fade has no corners.
        part * part * (3.0 - 2.0 * part)
    }
}

/// Copies the frames of the callback from `start` on, faded.
pub(crate) fn apply_fade<F: Float>(values: &[F], out: &mut [F], ramp: Ramp, start: usize) {
    for ((frame, &value), out) in values.iter().enumerate().zip(out) {
        *out = value * F::from_f32(ramp.gain(start + frame));
    }
}
