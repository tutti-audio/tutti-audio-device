//! The short fades that keep a stream from clicking where its sound begins or ends.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tutti_graph::Float;

/// How long a fade takes. The docs of `Output::fade_out` state it.
const FADE_TIME: Duration = Duration::from_millis(5);

/// No time yet.
const NO_SILENT_TIME: u64 = u64::MAX;

/// What the control side asks for, and what the callback says about it.
#[derive(Debug)]
struct FadeState {
    is_silence_requested: AtomicBool,
    /// When the last of the sound is heard, in nanoseconds on the stream's clock.
    silent_at_nanos: AtomicU64,
}

/// The control side's end.
#[derive(Debug)]
pub(crate) struct FadeControl(Arc<FadeState>);

/// The callback's end. It counts the frames of the graph, so that the graph stops where its sound
/// does, also if the sound is converted for the device after it.
#[derive(Debug)]
pub(crate) struct Fader {
    state: Arc<FadeState>,
    /// The frames of a whole fade.
    length_in_frames: usize,
    /// How far the sound is faded in: silent at 0, whole at `length`.
    faded_in_frames: usize,
    /// Whether no frame was asked for yet.
    is_before_first_frame: bool,
}

/// The fade of one callback.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CallbackFade {
    is_fading_out: bool,
    length_in_frames: usize,
    faded_in_frames: usize,
}

/// Creates both ends, for a graph with `rate` frames in a second.
///
/// If `is_faded_in` the sound begins in the middle, so it fades in.
pub(crate) fn new_fade_pair(rate: f64, is_faded_in: bool) -> (FadeControl, Fader) {
    let state = Arc::new(FadeState {
        is_silence_requested: AtomicBool::new(false),
        silent_at_nanos: AtomicU64::new(NO_SILENT_TIME),
    });
    let length_in_frames = (FADE_TIME.as_secs_f64() * rate).ceil().max(1.0) as usize;
    let fader = Fader {
        state: Arc::clone(&state),
        length_in_frames,
        faded_in_frames: if is_faded_in { 0 } else { length_in_frames },
        is_before_first_frame: true,
    };
    (FadeControl(state), fader)
}

impl FadeControl {
    /// Asks for silence.
    pub(crate) fn request_silence(&self) {
        let state = &*self.0;
        // A time from before the sound was asked for again is not when it ends this time.
        if !state.is_silence_requested.load(Ordering::Relaxed) {
            state
                .silent_at_nanos
                .store(NO_SILENT_TIME, Ordering::Relaxed);
            state.is_silence_requested.store(true, Ordering::Relaxed);
        }
    }

    /// Asks for the sound again while `start` starts the stream, and for what it was before if that
    /// fails.
    pub(crate) fn resume_sound<E>(&self, start: impl FnOnce() -> Result<(), E>) -> Result<(), E> {
        let state = &*self.0;
        let was_requested = state.is_silence_requested.swap(false, Ordering::Relaxed);
        let silent_at_nanos = state
            .silent_at_nanos
            .swap(NO_SILENT_TIME, Ordering::Relaxed);
        let start_result = start();
        if start_result.is_err() && was_requested {
            state
                .silent_at_nanos
                .store(silent_at_nanos, Ordering::Relaxed);
            state.is_silence_requested.store(true, Ordering::Relaxed);
        }
        start_result
    }

    /// When the last of the sound is heard, on the stream's clock, once the callback has faded it
    /// out.
    pub(crate) fn silent_at(&self) -> Option<Duration> {
        let state = &*self.0;
        let nanos = state.silent_at_nanos.load(Ordering::Relaxed);
        // A callback that began before the sound was asked for again can still write a time.
        let is_requested = state.is_silence_requested.load(Ordering::Relaxed);
        (is_requested && nanos != NO_SILENT_TIME).then(|| Duration::from_nanos(nanos))
    }
}

impl Fader {
    /// Whether the sound has faded out.
    pub(crate) const fn has_faded_out(&self) -> bool {
        self.faded_in_frames == 0 && !self.is_before_first_frame
    }

    /// Returns how many of a callback's `frames` have sound, and their fade, or `None` if they are
    /// not faded.
    ///
    /// `time_heard` returns when the frame of the callback with that number is heard.
    pub(crate) fn plan_callback(
        &mut self,
        frames: usize,
        time_heard: impl FnOnce(usize) -> Duration,
    ) -> (usize, Option<CallbackFade>) {
        let is_fading_out = self.state.is_silence_requested.load(Ordering::Relaxed);
        if is_fading_out && self.is_before_first_frame {
            // Nothing was heard yet, so there is nothing to fade.
            self.faded_in_frames = 0;
        }
        self.is_before_first_frame &= frames == 0;
        let callback_fade = CallbackFade {
            is_fading_out,
            length_in_frames: self.length_in_frames,
            faded_in_frames: self.faded_in_frames,
        };
        if is_fading_out {
            let frames = frames.min(self.faded_in_frames);
            self.faded_in_frames -= frames;
            let is_known = self.state.silent_at_nanos.load(Ordering::Relaxed) != NO_SILENT_TIME;
            if self.faded_in_frames == 0 && (frames > 0 || !is_known) {
                let nanos =
                    u64::try_from(time_heard(frames).as_nanos()).unwrap_or(NO_SILENT_TIME - 1);
                self.state.silent_at_nanos.store(nanos, Ordering::Relaxed);
            }
            return (frames, Some(callback_fade));
        }
        if frames > 0 {
            self.state
                .silent_at_nanos
                .store(NO_SILENT_TIME, Ordering::Relaxed);
        }
        self.faded_in_frames = (self.faded_in_frames + frames).min(self.length_in_frames);
        (
            frames,
            (callback_fade.faded_in_frames < callback_fade.length_in_frames)
                .then_some(callback_fade),
        )
    }
}

impl CallbackFade {
    /// What frame `frame` of the callback is multiplied by.
    pub(crate) fn gain(self, frame: usize) -> f32 {
        let faded_in_frames = if self.is_fading_out {
            self.faded_in_frames.saturating_sub(frame + 1)
        } else {
            (self.faded_in_frames + frame).min(self.length_in_frames)
        };
        let fraction = faded_in_frames as f32 / self.length_in_frames as f32;
        // It starts and ends level, so that the fade has no corners.
        fraction * fraction * (3.0 - 2.0 * fraction)
    }
}

/// Copies the frames of the callback from `start` on, faded.
pub(crate) fn apply_fade<F: Float>(
    values: &[F],
    out: &mut [F],
    callback_fade: CallbackFade,
    start: usize,
) {
    for ((frame, &value), out) in values.iter().enumerate().zip(out) {
        *out = value * F::from_f32(callback_fade.gain(start + frame));
    }
}
