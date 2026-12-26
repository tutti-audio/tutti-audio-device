//! A stream in a web page, which may not play before the user has done something.

use crate::device::CpalStream;
use js_sys::Reflect;
use std::cell::Cell;
use std::time::Duration;
use tutti_audio_device::tutti_graph::Samples;
use tutti_audio_device::web_time::Instant;
use tutti_audio_device::{DeviceError, Stream};

/// Between two requests to play while the user has done nothing. The browser keeps each request
/// until it grants it.
const REQUEST_INTERVAL: Duration = Duration::from_secs(1);

pub(crate) struct WebStream {
    stream: CpalStream,
    /// Whether it is to play, which the browser was asked for.
    is_playing: Cell<bool>,
    last_request: Cell<Option<Instant>>,
}

impl WebStream {
    pub(crate) const fn new(stream: CpalStream) -> Self {
        Self {
            stream,
            is_playing: Cell::new(false),
            last_request: Cell::new(None),
        }
    }
}

impl Stream for WebStream {
    fn play(&self) -> Result<(), DeviceError> {
        // Not only after the user has acted: a page in a frame may play after a click on the page
        // around it, and is not told of that.
        let now = Instant::now();
        let is_too_early = self
            .last_request
            .get()
            .is_some_and(|last| now.saturating_duration_since(last) < REQUEST_INTERVAL);
        if self.is_waiting_for_user() && is_too_early && !has_user_acted() {
            return Ok(());
        }
        self.last_request.set(Some(now));
        self.stream.play()?;
        self.is_playing.set(true);
        Ok(())
    }

    fn pause(&self) -> Result<(), DeviceError> {
        self.stream.pause()?;
        self.is_playing.set(false);
        Ok(())
    }

    fn now(&self) -> Duration {
        self.stream.now()
    }

    fn is_waiting_for_user(&self) -> bool {
        // The clock of the sound stands at zero until the page may play.
        self.is_playing.get() && self.now().is_zero()
    }

    fn buffer_size(&self) -> Option<Samples> {
        self.stream.buffer_size()
    }
}

/// Returns whether the user has clicked on the page or pressed a key, or `true` if the browser does
/// not say.
fn has_user_acted() -> bool {
    let get = |object, name: &str| Reflect::get(&object, &name.into());
    get(js_sys::global().into(), "navigator")
        .and_then(|navigator| get(navigator, "userActivation"))
        .and_then(|activation| get(activation, "hasBeenActive"))
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}
