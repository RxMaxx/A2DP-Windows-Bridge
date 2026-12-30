//! The menu of macOS' menu bar item: what the tray icon's menu has on
//! Windows, in its order (app/src/core/src/tray.rs `tray_model`), below
//! the connection and the battery, which are in the tray icon's tooltip there.
//!
//! The devices are the flyout's ([`switcher_choices`]), as macOS has no
//! flyout. Windows lists them by their profiles in the core, which has no
//! view of the window's rules.
//!
//! Not in this menu: the adapter's hand-over, as macOS has no driver to
//! change, and the devices after the first ten.

use ipc::{NoiseMode, Snapshot, StreamState};

use super::devices::switcher_choices;
use super::stream::{battery_text, mic_shown, noise_choices, read_only_buds, tray_status};
use crate::i18n::t;

/// Devices listed in the menu, as in the tray menu on Windows
const DEVICES: usize = 10;

/// What choosing a row does
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction {
    Open,
    /// Connects the device of this profile
    Connect(String),
    Noise(NoiseMode),
    /// Mutes the headset microphone or not
    MuteMic(bool),
    /// Restarts the A2DP stream
    Resync,
    Disconnect,
    Quit,
}

/// A line of the menu
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuRow {
    /// Only says something
    Text(String),
    Separator,
    Item {
        text: String,
        /// Has a check mark
        checked: bool,
        /// Can be chosen
        enabled: bool,
        action: MenuAction,
    },
}

fn item(text: String, checked: bool, action: MenuAction) -> MenuRow {
    MenuRow::Item { text, checked, enabled: true, action }
}

/// The menu for the core's state; None: not connected to the core
pub fn menu_rows(snap: Option<&Snapshot>) -> Vec<MenuRow> {
    let mut rows = vec![MenuRow::Text(tray_status(snap))];
    let streaming = snap.filter(|s| s.stream.state == StreamState::Streaming);
    // A broadcast goes to no device: no battery and no check mark
    let connected = streaming.filter(|s| s.stream.broadcast.is_none());
    if let Some(battery) = connected.and_then(|s| s.stream.battery) {
        rows.push(MenuRow::Text(battery_text(Some(battery))));
    }
    rows.push(MenuRow::Separator);
    rows.push(item(t("tray.open"), false, MenuAction::Open));
    rows.push(MenuRow::Separator);

    let devices = snap.map(switcher_choices).unwrap_or_default();
    if !devices.is_empty() {
        let active = connected.and_then(|s| s.active_profile.as_deref());
        rows.extend(devices.into_iter().take(DEVICES).map(|(profile, name)| {
            let checked = active == Some(profile.as_str());
            item(name, checked, MenuAction::Connect(profile))
        }));
        rows.push(MenuRow::Separator);
    }

    // Not while another app controls the earbuds: nothing to choose
    if let Some(stream) = streaming.map(|s| &s.stream).filter(|s| !read_only_buds(s)) {
        let (modes, current) = noise_choices(stream);
        if !modes.is_empty() {
            rows.push(MenuRow::Text(t("ui.home.noise_control")));
            rows.extend(modes.into_iter().map(|(m, name)| item(name, current == Some(m), MenuAction::Noise(m))));
            rows.push(MenuRow::Separator);
        }
    }

    // As Home's microphone button
    let in_use = snap.and_then(|s| s.profiles.iter().find(|p| s.stream.profile.as_deref() == Some(p.name.as_str())));
    if let Some(p) = in_use.filter(|_| snap.is_some_and(|s| mic_shown(s, in_use))) {
        rows.push(item(t("tray.mute_mic"), p.mic_muted, MenuAction::MuteMic(!p.mic_muted)));
    }
    if connected.and_then(|s| s.stream.info.as_ref()).is_some_and(|i| i.le.is_none()) {
        rows.push(item(t("ui.settings.resync_key"), false, MenuAction::Resync));
    }
    rows.push(MenuRow::Item {
        text: t("tray.disconnect"),
        checked: false,
        enabled: streaming.is_some(),
        action: MenuAction::Disconnect,
    });
    rows.push(MenuRow::Separator);
    // "Quit", as macOS calls it, where Windows says "Exit"
    rows.push(item(t("ui.settings.quit"), false, MenuAction::Quit));
    rows
}
