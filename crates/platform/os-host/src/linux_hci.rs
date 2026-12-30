//! The Bluetooth controllers the kernel's driver runs, as sysfs lists them:
//! read from its files alone. The files name no address, and none is asked
//! for.

use std::fs;
use std::path::Path;

use os_api::adapters::SystemController;
use os_api::radios::WindowsRadio;

use crate::linux_usb::{folders, ids, instance_id, text};

/// One folder per controller ("hci0") and per connection ("hci0:12")
pub(crate) const CONTROLLERS: &str = "/sys/class/bluetooth";
/// The wireless switches, one folder each
pub(crate) const SWITCHES: &str = "/sys/class/rfkill";

/// N of "hciN"; None for a connection's folder
fn index(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("hci")?;
    digits.bytes().all(|b| b.is_ascii_digit()).then(|| digits.parse().ok())?
}

/// Whether `name` is a controller's: "hci0", not its connection "hci0:12"
pub(crate) fn is_controller(name: &str) -> bool {
    index(name).is_some()
}

/// The USB device the controller is a function of, as the device list has it:
/// `device` leads to its interface ("…/1-4.2/1-4.2:1.0")
fn usb_instance_id(interface: &Path) -> Option<String> {
    let device = interface.parent()?;
    Some(instance_id(ids(device)?, device.file_name()?.to_str()?))
}

/// One controller; `id`: its folder's name
fn controller(root: &Path, switches: &Path, id: String) -> SystemController {
    let behind = fs::canonicalize(root.join(&id).join("device")).ok();
    let place = behind.as_deref().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned());
    SystemController {
        usb_instance_id: behind.as_deref().and_then(usb_instance_id),
        place: place.unwrap_or_else(|| id.clone()),
        blocked: blocked(switches, &id),
        id,
    }
}

/// A wireless switch for Bluetooth: a controller's own, which has its name,
/// or one of the computer's, which cuts the power of a built-in adapter
struct Switch {
    name: String,
    /// Off, by software or by a key
    off: bool,
}

fn bluetooth_switches(switches: &Path) -> Vec<Switch> {
    let folders = folders(switches).into_iter().map(|n| switches.join(n));
    folders
        .filter(|s| text(s, "type").as_deref() == Some("bluetooth"))
        .map(|s| Switch {
            name: text(&s, "name").unwrap_or_default(),
            off: ["soft", "hard"].iter().any(|by| text(&s, by).as_deref() == Some("1")),
        })
        .collect()
}

/// Whether the controller's own switch is off
fn blocked(switches: &Path, id: &str) -> bool {
    bluetooth_switches(switches).iter().any(|s| s.name == id && s.off)
}

/// Whether a program made the controller, through the kernel's virtual HCI
/// device: it belongs to no device of this computer. BlueCaster makes one for
/// the system while it shares its adapter, and must never take it.
fn is_virtual(root: &Path, id: &str) -> bool {
    fs::canonicalize(root.join(id)).is_ok_and(|p| p.ends_with(Path::new("devices/virtual/bluetooth").join(id)))
}

/// In the order of their numbers, without virtual ones; none where there is
/// no sysfs
pub(crate) fn controllers(root: &Path, switches: &Path) -> Vec<SystemController> {
    let mut found: Vec<(u32, String)> = folders(root).into_iter().filter_map(|n| Some((index(&n)?, n))).collect();
    found.retain(|(_, id)| !is_virtual(root, id));
    found.sort();
    found.into_iter().map(|(_, id)| controller(root, switches, id)).collect()
}

/// [`controllers`] as the core knows a radio of the system. sysfs tells
/// where one is, but not its address, its name or its maker.
pub(crate) fn radios(root: &Path, switches: &Path) -> Vec<WindowsRadio> {
    let radio = |c: SystemController| WindowsRadio {
        instance_ids: vec![c.instance_id()],
        name: String::new(),
        address: None,
        hci_version: None,
        lmp_version: None,
        manufacturer: None,
    };
    controllers(root, switches).into_iter().map(radio).collect()
}

/// Whether one of the [`controllers`] is switched on. Without a controller,
/// whether the computer's own switches leave Bluetooth on: one that is off can
/// take the adapter away. None: there is no switch to tell.
pub(crate) fn switched_on(root: &Path, switches: &Path) -> Option<bool> {
    let controllers = controllers(root, switches);
    let mut found = bluetooth_switches(switches);
    if controllers.is_empty() {
        // Not that of a virtual controller
        found.retain(|s| !is_controller(&s.name));
    } else {
        found.retain(|s| controllers.iter().any(|c| c.id == s.name));
    }
    (!found.is_empty()).then(|| found.iter().any(|s| !s.off))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    struct Sys(PathBuf);

    impl Drop for Sys {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    impl Sys {
        fn files(&self, folder: &str, files: &[(&str, &str)]) {
            let dir = self.0.join(folder);
            fs::create_dir_all(&dir).unwrap();
            for (name, value) in files {
                fs::write(dir.join(name), format!("{value}\n")).unwrap();
            }
        }

        /// A controller whose `device` is `target` in the devices' folder
        fn controller(&self, id: &str, target: &str) {
            self.files(&format!("class/{id}"), &[]);
            symlink(self.0.join("devices").join(target), self.0.join("class").join(id).join("device")).unwrap();
        }

        fn switch(&self, folder: &str, kind: &str, name: &str, soft: &str, hard: &str) {
            let files = [("type", kind), ("name", name), ("soft", soft), ("hard", hard)];
            self.files(&format!("rfkill/{folder}"), &files);
        }

        fn found(&self) -> Vec<SystemController> {
            controllers(&self.0.join("class"), &self.0.join("rfkill"))
        }

        fn on(&self) -> Option<bool> {
            switched_on(&self.0.join("class"), &self.0.join("rfkill"))
        }
    }

    #[test]
    fn controllers_name_their_usb_adapter_and_their_switch() {
        let sys = Sys(std::env::temp_dir().join(format!("bluecaster-hci-{}", std::process::id())));
        let _ = fs::remove_dir_all(&sys.0);
        assert!(sys.found().is_empty());
        sys.files("devices/usb1/1-4/1-4.2", &[("idVendor", "0bda"), ("idProduct", "8771"), ("serial", "SECRET42")]);
        sys.files("devices/usb1/1-4/1-4.2/1-4.2:1.0", &[]);
        sys.files("devices/serial0/serial0-0", &[]);
        sys.controller("hci10", "usb1/1-4/1-4.2/1-4.2:1.0");
        sys.controller("hci2", "serial0/serial0-0");
        sys.files("class/hci3", &[]);
        // One that a program made, BlueCaster for one
        sys.files("devices/virtual/bluetooth/hci4", &[]);
        symlink(sys.0.join("devices/virtual/bluetooth/hci4"), sys.0.join("class/hci4")).unwrap();
        // A connection of hci10's
        sys.files("class/hci10:12", &[]);
        sys.switch("rfkill0", "wlan", "hci2", "1", "1");
        sys.switch("rfkill1", "bluetooth", "hci10", "0", "0");
        sys.switch("rfkill2", "bluetooth", "hci3", "1", "0");
        sys.switch("rfkill3", "bluetooth", "hci2", "0", "0");

        let found = sys.found();
        let listed: Vec<_> = found.iter().map(|c| (c.id.as_str(), c.usb_instance_id.as_deref(), c.blocked)).collect();
        // As linux_usb and hci-transport write the same adapter
        let adapter = Some(r"USB\VID_0BDA&PID_8771\1-4.2");
        assert_eq!(listed, [("hci2", None, false), ("hci3", None, true), ("hci10", adapter, false)]);
        assert!(!format!("{found:?}").contains("SECRET42"));
        let places: Vec<_> = found.iter().map(|c| c.place.as_str()).collect();
        assert_eq!(places, ["serial0-0", "hci3", "1-4.2:1.0"]);
        sys.switch("rfkill1", "bluetooth", "hci10", "0", "1");
        assert!(sys.found()[2].blocked, "by a key");
    }

    #[test]
    fn radios_are_on_when_a_switch_of_theirs_is() {
        let sys = Sys(std::env::temp_dir().join(format!("bluecaster-radios-{}", std::process::id())));
        let _ = fs::remove_dir_all(&sys.0);
        let radios = || radios(&sys.0.join("class"), &sys.0.join("rfkill"));
        assert_eq!((radios(), sys.on()), (Vec::new(), None));
        sys.switch("rfkill0", "wlan", "phy0", "0", "0");
        assert_eq!(sys.on(), None, "Wi-Fi's");
        // The computer's switch is off, and its adapter gone with it
        sys.switch("rfkill1", "bluetooth", "tpacpi_bluetooth_sw", "1", "0");
        assert_eq!(sys.on(), Some(false));
        sys.switch("rfkill1", "bluetooth", "tpacpi_bluetooth_sw", "0", "0");
        assert_eq!(sys.on(), Some(true));

        sys.files("devices/usb1/1-4", &[("idVendor", "0bda"), ("idProduct", "8771")]);
        sys.files("devices/usb1/1-4/1-4:1.0", &[]);
        sys.files("devices/serial0/serial0-0", &[]);
        sys.controller("hci0", "usb1/1-4/1-4:1.0");
        sys.controller("hci1", "serial0/serial0-0");
        assert_eq!(sys.on(), None, "neither has a switch");
        sys.switch("rfkill2", "bluetooth", "hci0", "1", "0");
        sys.switch("rfkill3", "bluetooth", "hci1", "0", "1");
        assert_eq!(sys.on(), Some(false));
        sys.switch("rfkill3", "bluetooth", "hci1", "0", "0");
        assert_eq!(sys.on(), Some(true));
        let found = radios();
        assert_eq!(found.len(), 2);
        // As the adapter list names them
        assert!(found[0].on_device(r"USB\VID_0BDA&PID_8771\1-4") && found[1].on_device(r"HCI\serial0-0"));
    }

    #[test]
    fn whatever_this_machine_has_is_listed() {
        let (controllers_here, switches) = (Path::new(CONTROLLERS), Path::new(SWITCHES));
        assert_eq!(controllers(controllers_here, switches).len(), radios(controllers_here, switches).len());
        switched_on(controllers_here, switches);
    }
}
