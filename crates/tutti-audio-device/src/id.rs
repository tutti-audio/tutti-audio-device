use std::fmt;

/// The id of a device, to save in the settings of an app and find the device again.
///
/// On most systems it stays the same when the device is unplugged and plugged in again, and after a
/// restart of the computer. Android gives a device a new one each time it is connected. The text is the backend's and is not for users:
/// show them the name of the device.
///
/// With the `serde` feature it is saved as that text.
///
/// # Examples
///
/// ```
/// use tutti_audio_device::DeviceId;
///
/// let id = DeviceId::new("wasapi:{0.0.0.00000000}.{6b2f}");
/// let saved = id.to_string();
/// assert_eq!(DeviceId::new(saved), id);
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct DeviceId(String);

impl DeviceId {
    /// Creates an id from its text, as the backend has made it or an app has saved it.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the text of the id.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(all(test, feature = "serde"))]
mod tests {
    use super::*;

    #[test]
    fn it_is_saved_as_text() {
        let id = DeviceId::new("alsa:hw:CARD=Audio,DEV=0");
        let saved = serde_json::to_string(&id).unwrap();
        assert_eq!(saved, "\"alsa:hw:CARD=Audio,DEV=0\"");
        assert_eq!(serde_json::from_str::<DeviceId>(&saved).unwrap(), id);
    }
}
