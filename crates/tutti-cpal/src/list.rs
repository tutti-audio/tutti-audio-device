//! Finding the devices of the system.
//!
//! Each look makes a new host of cpal's: those of PipeWire and JACK keep the list from when they
//! were made.

use crate::Device;
use crate::error::to_device_error;
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{DeviceDirection, HostId};
use std::collections::HashSet;
use std::str::FromStr;
use tutti_audio_device::{DeviceError, DeviceId};

/// The first part of the ALSA names that are no devices of their own. They are other ways to a
/// device that `hw` names too, plugins, or nothing at all.
const ALSA_DUPLICATES: [&str; 29] = [
    "a52",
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
    "vdownmix",
];

/// The audio systems that are listed beside the default one when all are asked for, where they are
/// built in. Looking at them costs much, so nothing does it unasked. An app chooses one of them by
/// choosing one of its devices.
const OTHER_HOSTS: [&str; 2] = ["ASIO", "JACK"];

/// PipeWire's names for whatever is the default.
const PIPEWIRE_DEFAULTS: [&str; 3] = ["sink_default", "input_default", "output_default"];

impl Device {
    /// Lists the devices that play sound, to let the user choose one.
    ///
    /// Save the [`id`](Self::id) of the chosen one, and find it again with
    /// [`output`](Self::output). The default device is among them on some systems and not on
    /// others. Offer it as a choice of its own, which is [`default_output`](Self::default_output).
    ///
    /// They are those of cpal's default audio system, the ones to take while the user has chosen
    /// none. [`all_outputs`](Self::all_outputs) lists those of other systems too.
    ///
    /// This asks the system each time. It takes a few milliseconds, and can take much longer when a
    /// device does not answer, so do not call it on the thread that draws the user interface.
    ///
    /// On ALSA each device of a card is listed once, by its `hw` name. It cannot be opened while
    /// another program has it, such as a sound server. Get the other names, such as `surround51`,
    /// from cpal, and make a device with [`new`](Self::new).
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
        outputs_of(&cpal::default_host())
    }

    /// Lists the output devices of every audio system, for a menu that the user opens: those of
    /// [`outputs`](Self::outputs), and after them those of ASIO and JACK, with the features `asio`
    /// and `jack`.
    ///
    /// Call it only when the user asks to see them, for it disturbs other programs and devices:
    ///
    /// * ASIO has no list without loading. Each installed driver is loaded, started and unloaded,
    ///   which can take seconds, can open windows of the driver, and can take a sound card from
    ///   another program. While a device of ASIO is open, no other driver can be loaded beside
    ///   it, and the list of ASIO ends at the first one: it holds the open device if its driver
    ///   comes first, and no device of ASIO if not.
    /// * JACK and PipeWire's JACK get two new clients, which show in patch bays for a moment. JACK
    ///   lists its devices only while its server runs, which this does not start.
    ///
    /// It can take seconds, so call it on a thread of its own and hand the list over. Do not call
    /// it while a connection may be opening a device of ASIO: the device may then fail to open,
    /// or the list may take its driver away from it.
    ///
    /// # Errors
    ///
    /// Returns an error if the default audio system does not answer. Another one that does not
    /// answer is left out.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use tutti_cpal::Device;
    ///
    /// fn main() -> Result<(), Box<dyn std::error::Error>> {
    ///     for device in Device::all_outputs()? {
    ///         println!("{device}: {:?}", device.id());
    ///     }
    ///     Ok(())
    /// }
    /// ```
    pub fn all_outputs() -> Result<Vec<Self>, DeviceError> {
        list_hosts(outputs_of)
    }

    /// Lists the input devices of every audio system, for a menu that the user opens. It costs
    /// what [`all_outputs`](Self::all_outputs) does.
    ///
    /// # Errors
    ///
    /// Those of [`all_outputs`](Self::all_outputs).
    pub fn all_inputs() -> Result<Vec<Self>, DeviceError> {
        list_hosts(inputs_of)
    }

    /// Lists the devices that record sound, to let the user choose one.
    ///
    /// PipeWire and PulseAudio can also record what an output plays. Those are left out, so that
    /// nobody takes one for a microphone. [`input`](Self::input) opens them: on PipeWire by the id
    /// of the output, and on PulseAudio with `.monitor` after it.
    ///
    /// On PipeWire, programs that record are listed too: cpal does not tell them from microphones.
    ///
    /// The rest is as for [`outputs`](Self::outputs).
    ///
    /// # Errors
    ///
    /// Returns an error if the audio system does not answer.
    pub fn inputs() -> Result<Vec<Self>, DeviceError> {
        inputs_of(&cpal::default_host())
    }

    /// Finds the output device with an id that was saved, or returns `None` if it is not there now.
    ///
    /// Only the audio system that the id names is asked. It can take as long as
    /// [`outputs`](Self::outputs). For ASIO and JACK it stops at the first device with the id, but
    /// costs what [`all_outputs`](Self::all_outputs) says: ASIO loads each driver before it, and
    /// JACK makes its clients. A connection asks for a chosen device less and less often while it
    /// is missing or does not open, up to once a minute. An id of ASIO that names no driver here,
    /// such as one saved on another computer, makes every installed driver load each time.
    ///
    /// While a device of ASIO is open, one of another driver is not found, and one of the same
    /// driver, such as its input beside its output, only if no other driver comes before it.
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
        let host = find_host(id)?;
        if OTHER_HOSTS.contains(&host.id().name()) {
            return find_first(id, host.output_devices().ok()?);
        }
        let default = host.default_output_device();
        find_device(id, host.output_devices().ok()?.chain(default))
    }

    /// Finds the input device with an id that was saved, or returns `None` if it is not there now.
    ///
    /// The rest is as for [`output`](Self::output).
    #[must_use]
    pub fn input(id: &DeviceId) -> Option<Self> {
        let host = find_host(id)?;
        if OTHER_HOSTS.contains(&host.id().name()) {
            return find_first(id, host.input_devices().ok()?);
        }
        let default = host.default_input_device();
        find_device(id, host.input_devices().ok()?.chain(default))
    }
}

fn outputs_of(host: &cpal::Host) -> Result<Vec<Device>, DeviceError> {
    let devices = host.output_devices().map_err(to_device_error)?;
    let found = devices.filter_map(FoundDevice::new);
    Ok(menu_devices(
        found.filter(|found| !found.is_program()).collect(),
    ))
}

fn inputs_of(host: &cpal::Host) -> Result<Vec<Device>, DeviceError> {
    let devices = host.input_devices().map_err(to_device_error)?;
    let found = devices.filter_map(FoundDevice::new);
    let microphones = found.filter(|found| !found.is_output_monitor());
    Ok(menu_devices(microphones.collect()))
}

/// Returns what `list` finds on the default audio system, and on those of [`OTHER_HOSTS`] that
/// answer.
fn list_hosts(
    list: impl Fn(&cpal::Host) -> Result<Vec<Device>, DeviceError>,
) -> Result<Vec<Device>, DeviceError> {
    let default_host = cpal::default_host();
    let mut devices = list(&default_host)?;
    let others = cpal::available_hosts()
        .into_iter()
        .filter(|id| is_listed_beside(id.name(), default_host.id().name()));
    for id in others {
        // One that does not answer has no devices, and hides no others.
        if let Ok(found) = cpal::host_from_id(id).map(|host| list(&host)) {
            devices.extend(found.unwrap_or_default());
        }
    }
    Ok(devices)
}

/// Returns whether `host` is listed beside the default one.
fn is_listed_beside(host: &str, default_host: &str) -> bool {
    host != default_host && OTHER_HOSTS.contains(&host)
}

/// Returns a new host that has the device `id`.
fn find_host(id: &DeviceId) -> Option<cpal::Host> {
    let host = cpal::DeviceId::from_str(id.as_str()).ok()?.host();
    cpal::host_from_id(host).ok()
}

/// Returns the id of a device, or `None` if the device is gone.
pub(crate) fn device_id(device: &cpal::Device) -> Option<DeviceId> {
    let id = device.id().ok()?;
    Some(to_stable_id(
        id.host().name(),
        &id.to_string(),
        alsa_card_name,
    ))
}

/// A device of cpal and what the choice needs to know of it. The tests have other devices.
struct FoundDevice<D> {
    device: D,
    /// By name, because each system has only its own variants of [`HostId`].
    host: &'static str,
    /// The name of the device on the host.
    name: String,
    id: DeviceId,
    /// Only asked for where it is needed, since the answer can take a while.
    direction: Option<DeviceDirection>,
}

impl FoundDevice<cpal::Device> {
    fn new(device: cpal::Device) -> Option<Self> {
        let id = device.id().ok()?;
        let host = HostId::name(&id.host());
        let description = (host == "PipeWire").then(|| device.description().ok());
        Some(Self {
            host,
            name: id.id().to_owned(),
            id: device_id(&device)?,
            direction: description.flatten().map(|found| found.direction()),
            device,
        })
    }
}

impl<D> FoundDevice<D> {
    /// Returns whether this output is the sound of another program.
    fn is_program(&self) -> bool {
        // cpal says of each output of PipeWire that it also records.
        self.host == "PipeWire" && self.direction == Some(DeviceDirection::Output)
    }

    /// Returns whether this input is another name for what an output plays.
    fn is_output_monitor(&self) -> bool {
        match self.host {
            // A few devices really do both, and are not told apart.
            "PipeWire" => self.direction == Some(DeviceDirection::Duplex),
            "PulseAudio" => self.name.ends_with(".monitor"),
            _ => false,
        }
    }

    /// Returns the ALSA device among `all` that is this one with a conversion of formats.
    fn find_converting<'a>(&self, all: &'a [Self]) -> Option<&'a D> {
        let name = self.id.as_str().strip_prefix("alsa:hw:")?;
        let name = format!("alsa:plughw:{name}");
        let converting = all.iter().find(|other| other.id.as_str() == name);
        converting.map(|other| &other.device)
    }
}

/// Finds a device as [`find_device`] does, and asks for no more devices once it has it.
///
/// For the systems that list no other name for a device, and pay for each one they list.
fn find_first(id: &DeviceId, devices: impl Iterator<Item = cpal::Device>) -> Option<Device> {
    let cpal_id = cpal::DeviceId::from_str(id.as_str()).ok()?;
    let found = find_in_order(id, cpal_id.id(), devices.filter_map(FoundDevice::new))?;
    Some(Device::with_conversion(found.device, None))
}

/// Takes devices from `found` up to the first with this id, or with this name of cpal's.
fn find_in_order<D>(
    id: &DeviceId,
    name: &str,
    mut found: impl Iterator<Item = FoundDevice<D>>,
) -> Option<FoundDevice<D>> {
    found.find(|found| found.id == *id || found.name == name)
}

/// Finds a device by its own id, or by the one that cpal has for it.
fn find_device(id: &DeviceId, devices: impl Iterator<Item = cpal::Device>) -> Option<Device> {
    let all: Vec<_> = devices.filter_map(FoundDevice::new).collect();
    let cpal_id = cpal::DeviceId::from_str(id.as_str()).ok()?;
    let is_same = |found: &&FoundDevice<_>| found.id == *id || found.name == cpal_id.id();
    let found = all.iter().find(is_same)?;
    Some(to_device(found, &all))
}

fn to_device(found: &FoundDevice<cpal::Device>, all: &[FoundDevice<cpal::Device>]) -> Device {
    Device::with_conversion(found.device.clone(), found.find_converting(all).cloned())
}

fn menu_devices(all: Vec<FoundDevice<cpal::Device>>) -> Vec<Device> {
    without_duplicates(&all)
        .map(|found| to_device(found, &all))
        .collect()
}

/// Leaves out what is there twice, or is no device.
fn without_duplicates<D>(all: &[FoundDevice<D>]) -> impl Iterator<Item = &FoundDevice<D>> {
    let mut seen_ids = HashSet::new();
    all.iter()
        .filter(|found| !is_duplicate(found.host, &found.name))
        .filter(move |found| seen_ids.insert(&found.id))
}

/// Returns the id to save for cpal's `id` of a device of `host`.
fn to_stable_id(host: &str, id: &str, card_name: impl FnOnce(u32) -> Option<String>) -> DeviceId {
    match host {
        "ALSA" => DeviceId::new(with_card_name(id, card_name)),
        _ => DeviceId::new(id),
    }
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
fn with_card_name(id: &str, card_name: impl FnOnce(u32) -> Option<String>) -> String {
    let named = || {
        let (kind, card) = id.split_once(":CARD=")?;
        let (number, device) = card.split_once(',').unwrap_or((card, ""));
        let name = card_name(number.parse().ok()?)?;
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

// The list is made on one thread and shown on another.
const _: () = {
    const fn is_send<T: Send>() {}
    is_send::<Result<Vec<Device>, DeviceError>>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asio_and_jack_are_listed_beside_the_default_system() {
        assert!(is_listed_beside("JACK", "ALSA"));
        assert!(is_listed_beside("ASIO", "WASAPI"));
        // It is listed once, and the other sound systems hold the same cards again.
        assert!(!is_listed_beside("JACK", "JACK"));
        assert!(!is_listed_beside("ALSA", "PipeWire"));
    }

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

    #[test]
    fn a_lookup_stops_at_the_first_match() {
        let mut asked = 0;
        let names = ["first", "chosen", "behind"];
        let devices = names.iter().map(|name| {
            asked += 1;
            fake_device(asked, "ASIO", name)
        });
        let found = find_in_order(&DeviceId::new("asio:chosen"), "chosen", devices);
        assert_eq!(found.map(|found| found.name), Some("chosen".to_owned()));
        assert_eq!(asked, 2);
    }

    /// A device with its number in the list for a device.
    fn fake_device(device: usize, host: &'static str, name: &str) -> FoundDevice<usize> {
        let id = format!("{}:{name}", host.to_lowercase());
        let card_name = |number| (number == 0).then(|| "Audio".to_owned());
        FoundDevice {
            device,
            host,
            name: name.to_owned(),
            id: to_stable_id(host, &id, card_name),
            direction: None,
        }
    }

    #[test]
    fn the_menu_has_each_device_once_with_the_name_of_its_card() {
        let names = [
            "null",
            "default",
            "hw:CARD=Audio,DEV=0",
            "plughw:CARD=Audio,DEV=0",
            "hw:CARD=0,DEV=0",
            "plughw:CARD=0,DEV=0",
            "hw:CARD=0,DEV=1",
            "studio",
        ];
        let all = (0..)
            .zip(names)
            .map(|(index, name)| fake_device(index, "ALSA", name));
        let all: Vec<_> = all.collect();
        let menu = without_duplicates(&all).map(|found| (found.device, found.id.as_str()));
        let expected = [
            (2, "alsa:hw:CARD=Audio,DEV=0"),
            (6, "alsa:hw:CARD=Audio,DEV=1"),
            (7, "alsa:studio"),
        ];
        assert_eq!(menu.collect::<Vec<_>>(), expected);
        // Whichever name of the card the conversion has.
        let converting = |index: usize| all[index].find_converting(&all).copied();
        assert_eq!(converting(2), Some(3));
        assert_eq!(converting(4), Some(3));
        assert_eq!(converting(6), None);
        assert_eq!(converting(7), None);
    }

    #[test]
    fn the_two_kinds_of_pipewire_are_told_apart() {
        let node = |direction| FoundDevice {
            direction: Some(direction),
            ..fake_device(0, "PipeWire", "node")
        };
        let speakers = node(DeviceDirection::Duplex);
        assert!(speakers.is_output_monitor() && !speakers.is_program());
        assert!(!node(DeviceDirection::Input).is_output_monitor());
        assert!(node(DeviceDirection::Output).is_program());
    }

    #[test]
    fn what_an_output_plays_is_no_microphone() {
        assert!(fake_device(0, "PulseAudio", "alsa_output.pci.monitor").is_output_monitor());
        assert!(!fake_device(0, "PulseAudio", "alsa_input.pci").is_output_monitor());
        assert!(!fake_device(0, "CoreAudio", "phone.monitor").is_output_monitor());
    }

    /// Only checks something on a computer whose audio system lists a device.
    #[test]
    fn each_listed_device_is_found_by_its_id() {
        for device in Device::outputs().unwrap_or_default() {
            assert_eq!(Device::output(device.id().unwrap()), Some(device));
        }
        for device in Device::inputs().unwrap_or_default() {
            assert_eq!(Device::input(device.id().unwrap()), Some(device));
        }
        if let Some(device) = Device::default_output() {
            let found = device.id().and_then(Device::output);
            assert_eq!(found.unwrap().id(), device.id());
        }
    }
}
