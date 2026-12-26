//! Finding the devices of the system.
//!
//! Each look makes a new host of cpal's: those of PipeWire and JACK keep the list from when they
//! were made.

use crate::Device;
use crate::error::device_error;
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{DeviceType, HostId};
use std::collections::HashSet;
use std::str::FromStr;
use tutti_audio_device::{DeviceError, DeviceId};

/// The first part of the ALSA names that are no devices of their own. They are other ways to a
/// device that `hw` names too, plugins, or nothing at all.
const ALSA_DUPLICATES: [&str; 27] = [
    "center_lfe",
    "default",
    "dmix",
    "dsnoop",
    "front",
    "hdmi",
    "iec958",
    "lavrate",
    "modem",
    "null",
    "phoneline",
    "plughw",
    "rear",
    "samplerate",
    "side",
    "spdif",
    "speex",
    "speexrate",
    "surround21",
    "surround40",
    "surround41",
    "surround50",
    "surround51",
    "surround71",
    "sysdefault",
    "upmix",
    "usbstream",
];

/// PipeWire's names for whatever is the default.
const PIPEWIRE_DEFAULTS: [&str; 3] = ["sink_default", "input_default", "output_default"];

impl Device {
    /// Lists the devices that play sound, to let the user choose one.
    ///
    /// Save the [`id`](Self::id) of the chosen one, and find it again with [`output`](Self::output).
    /// The default device is among them on some systems and not on others. Offer it as a choice of
    /// its own, which is [`default_output`](Self::default_output).
    ///
    /// This asks the system each time. It takes a few milliseconds, and can take much longer when a
    /// device does not answer, so do not call it on the thread that draws the user interface.
    ///
    /// On ALSA each device of a card is listed once, by its `hw` name. Get the other names, such as
    /// `surround51`, from cpal, and make a device with [`new`](Self::new).
    ///
    /// # Errors
    ///
    /// Returns an error if the audio system does not answer.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_cpal::Device;
    ///
    /// fn main() -> Result<(), Box<dyn std::error::Error>> {
    ///     for device in Device::outputs()? {
    ///         println!("{device}: {:?}", device.id());
    ///     }
    ///     Ok(())
    /// }
    /// ```
    pub fn outputs() -> Result<Vec<Self>, DeviceError> {
        let devices = cpal::default_host()
            .output_devices()
            .map_err(device_error)?;
        Ok(for_a_menu(devices))
    }

    /// Lists the devices that record sound, to let the user choose one.
    ///
    /// PipeWire and PulseAudio can also record what an output plays. Those are left out as far as
    /// their names tell, so that nobody takes one for a microphone. [`input`](Self::input) opens
    /// them: on PipeWire by the id of the output, and on PulseAudio with `.monitor` after it.
    ///
    /// The rest is as for [`outputs`](Self::outputs).
    ///
    /// # Errors
    ///
    /// Returns an error if the audio system does not answer.
    pub fn inputs() -> Result<Vec<Self>, DeviceError> {
        let devices = cpal::default_host().input_devices().map_err(device_error)?;
        Ok(for_a_menu(
            devices.filter(|device| !records_an_output(device)),
        ))
    }

    /// Finds the output device with an id that was saved, or returns `None` if it is not there now.
    ///
    /// It can take as long as [`outputs`](Self::outputs).
    ///
    /// # Examples
    ///
    /// The device from the settings, or the default one while it is unplugged:
    ///
    /// ```no_run
    /// use tutti_cpal::Device;
    /// use tutti_cpal::tutti_audio_device::DeviceId;
    ///
    /// fn speakers(saved: Option<&DeviceId>) -> Option<Device> {
    ///     saved
    ///         .and_then(Device::output)
    ///         .or_else(Device::default_output)
    /// }
    /// ```
    #[must_use]
    pub fn output(id: &DeviceId) -> Option<Self> {
        find(id, host_of(id)?.output_devices().ok()?)
    }

    /// Finds the input device with an id that was saved, or returns `None` if it is not there now.
    ///
    /// The rest is as for [`output`](Self::output).
    #[must_use]
    pub fn input(id: &DeviceId) -> Option<Self> {
        find(id, host_of(id)?.input_devices().ok()?)
    }

    /// Returns the id of the device, to save it, or `None` if the device is gone.
    ///
    /// The default device of Windows has the id of the device that is the default now, so its id
    /// changes when the user chooses another default.
    ///
    /// The id of an ALSA card has the name of the card, and not its number, which can be another one
    /// after a restart. Of two cards of the same kind, which one is which can still change.
    #[must_use]
    pub fn id(&self) -> Option<DeviceId> {
        let id = self.as_cpal().id().ok()?;
        if host_name(id.host()) == "ALSA" {
            let name = with_card_name(id.id(), alsa_card_name);
            return Some(DeviceId::new(format!("{}:{name}", id.host())));
        }
        Some(DeviceId::new(id.to_string()))
    }
}

/// Returns a new host that has the device `id`.
fn host_of(id: &DeviceId) -> Option<cpal::Host> {
    let host = cpal::DeviceId::from_str(id.as_str()).ok()?.host();
    cpal::host_from_id(host).ok()
}

fn find(id: &DeviceId, devices: impl Iterator<Item = cpal::Device>) -> Option<Device> {
    let mut devices = devices.map(Device::new);
    devices.find(|device| device.id().as_ref() == Some(id))
}

/// Leaves out what is there twice, or is no device.
fn for_a_menu(devices: impl Iterator<Item = cpal::Device>) -> Vec<Device> {
    let mut seen = HashSet::new();
    let is_listed = |device: &cpal::Device| {
        let id = device.id();
        id.is_ok_and(|id| !is_duplicate(host_name(id.host()), id.id()))
    };
    let devices = devices.filter(is_listed).map(Device::new);
    devices
        .filter(|device| device.id().is_some_and(|id| seen.insert(id)))
        .collect()
}

/// Returns whether an input device is another name for what an output plays.
fn records_an_output(device: &cpal::Device) -> bool {
    let kind = device.description().map(|found| found.device_type());
    let is_for_listening = matches!(kind, Ok(DeviceType::Speaker | DeviceType::Headphones));
    let id = device.id();
    id.is_ok_and(|id| is_monitor(host_name(id.host()), id.id(), is_for_listening))
}

fn is_monitor(host: &str, id: &str, is_for_listening: bool) -> bool {
    match host {
        // cpal says that each output of it is an input too.
        "PipeWire" => {
            let is_output = ["alsa_output.", "bluez_output."]
                .iter()
                .any(|start| id.starts_with(start));
            is_for_listening || is_output
        }
        "PulseAudio" => id.ends_with(".monitor"),
        _ => false,
    }
}

/// The hosts are compared by name, because each system has only its own variants of [`HostId`].
fn host_name(host: HostId) -> &'static str {
    host.name()
}

/// Returns whether `id` of `host` is another name for a device that has one already.
fn is_duplicate(host: &str, id: &str) -> bool {
    match host {
        "ALSA" => {
            let kind = id.split(':').next().unwrap_or(id);
            ALSA_DUPLICATES.contains(&kind)
        }
        "PipeWire" => PIPEWIRE_DEFAULTS.contains(&id),
        _ => false,
    }
}

/// Returns an ALSA name such as `hw:CARD=0,DEV=1` with the name of the card for its number.
fn with_card_name(id: &str, name_of: impl FnOnce(u32) -> Option<String>) -> String {
    let named = || {
        let (kind, card) = id.split_once(":CARD=")?;
        let (number, device) = card.split_once(',').unwrap_or((card, ""));
        let name = name_of(number.parse().ok()?)?;
        let comma = if device.is_empty() { "" } else { "," };
        Some(format!("{kind}:CARD={name}{comma}{device}"))
    };
    named().unwrap_or_else(|| id.to_owned())
}

/// Returns the name that ALSA has given to a card, which it gives to no other one.
fn alsa_card_name(number: u32) -> Option<String> {
    let name = std::fs::read_to_string(format!("/proc/asound/card{number}/id")).ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_of_alsa_is_listed_once() {
        let is_duplicate = |id| is_duplicate("ALSA", id);
        assert!(!is_duplicate("hw:CARD=0,DEV=0"));
        assert!(!is_duplicate("hw:CARD=Audio,DEV=1"));
        for id in [
            "null",
            "default",
            "default:CARD=Audio",
            "sysdefault:CARD=Audio",
            "front:CARD=Audio,DEV=0",
            "surround51:CARD=Audio,DEV=0",
            "hdmi:CARD=NVidia,DEV=1",
            "plughw:CARD=0,DEV=0",
        ] {
            assert!(is_duplicate(id), "{id}");
        }
        // Sound servers, and names from the settings of the user.
        assert!(!is_duplicate("pipewire"));
        assert!(!is_duplicate("studio_monitors"));
    }

    #[test]
    fn the_defaults_of_pipewire_are_no_devices() {
        assert!(is_duplicate("PipeWire", "output_default"));
        assert!(!is_duplicate("PipeWire", "alsa_output.usb-Audio-00.sink"));
        // Another system may have a device of that name.
        assert!(!is_duplicate("CoreAudio", "default"));
    }

    #[test]
    fn what_an_output_plays_is_no_microphone() {
        assert!(is_monitor(
            "PipeWire",
            "alsa_output.usb-Audio-00.sink",
            false
        ));
        assert!(is_monitor("PipeWire", "bluez_output.00_11", false));
        assert!(is_monitor("PipeWire", "speakers", true));
        assert!(!is_monitor(
            "PipeWire",
            "alsa_input.usb-Audio-00.source",
            false
        ));
        assert!(is_monitor("PulseAudio", "alsa_output.pci.monitor", false));
        assert!(!is_monitor("PulseAudio", "alsa_input.pci", false));
        // A conference phone is one device that does both.
        assert!(!is_monitor("CoreAudio", "phone", true));
    }

    #[test]
    fn the_number_of_a_card_becomes_its_name() {
        let named = |id| with_card_name(id, |number| (number == 2).then(|| "Audio".to_owned()));
        assert_eq!(named("hw:CARD=2,DEV=0"), "hw:CARD=Audio,DEV=0");
        assert_eq!(named("sysdefault:CARD=2"), "sysdefault:CARD=Audio");
        // It has a name already, the card is gone, or it is no card.
        assert_eq!(named("hw:CARD=Audio,DEV=0"), "hw:CARD=Audio,DEV=0");
        assert_eq!(named("hw:CARD=3,DEV=0"), "hw:CARD=3,DEV=0");
        assert_eq!(named("pipewire"), "pipewire");
    }

    #[test]
    fn an_id_of_another_system_finds_nothing() {
        for id in ["", "speakers", "nothing:speakers", "custom:speakers"] {
            assert_eq!(Device::output(&DeviceId::new(id)), None, "{id}");
            assert_eq!(Device::input(&DeviceId::new(id)), None, "{id}");
        }
    }

    /// Only checks something on a computer whose audio system lists a device.
    #[test]
    fn each_listed_device_is_found_by_its_id() {
        let outputs = Device::outputs().unwrap_or_default();
        let ids: HashSet<_> = outputs.iter().map(|device| device.id().unwrap()).collect();
        assert_eq!(ids.len(), outputs.len());
        for device in outputs {
            let found = Device::output(&device.id().unwrap()).unwrap();
            assert_eq!(found.id(), device.id());
        }
        for device in Device::inputs().unwrap_or_default() {
            assert!(Device::input(&device.id().unwrap()).is_some());
        }
    }
}
