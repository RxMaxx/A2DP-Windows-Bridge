//! Shortcut keys where the core cannot register any yet

use gpui_kit::{App, Keystroke};
use ipc::Snapshot;

/// No press is recorded
pub fn spec_of(_k: &Keystroke) -> Option<String> {
    None
}

/// The actions whose key is not in force: the core says so for each one
pub fn failed(snap: &Snapshot, _cx: &App) -> Vec<String> {
    snap.hotkeys_failed.clone()
}

/// No key is in force
pub fn normalize(_spec: &str) -> Option<String> {
    None
}
