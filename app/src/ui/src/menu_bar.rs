//! What the menu of macOS' menu bar item shows and does, apart from AppKit
//! (os/macos/status_item.rs), so that the tests run on every system.

use gpui_kit::App;
use ipc::Method;
use ui_model::view::menu_bar::{MenuAction, MenuRow, menu_rows};

use crate::{app, app_menu, windows};

/// The menu for the core's state now
pub fn rows(cx: &App) -> Vec<MenuRow> {
    menu_rows(app::core(cx).read(cx).snap())
}

/// Does what a chosen row says
pub fn choose(action: MenuAction, cx: &mut App) {
    match action {
        MenuAction::Open => windows::show_main(None, true, cx),
        MenuAction::Connect(profile) => app::send(Method::StreamStart { profile }, cx),
        MenuAction::Noise(mode) => app::send(Method::StreamSetNoiseControl { mode }, cx),
        MenuAction::MuteMic(muted) => app::send(Method::ProfileSetMicMuted { name: None, muted }, cx),
        MenuAction::Resync => app::send(Method::StreamResync, cx),
        MenuAction::Disconnect => app::send(Method::StreamStop, cx),
        MenuAction::Quit => app_menu::quit(cx),
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;
    use serde_json::{Value, json};

    use super::*;
    use crate::testing::{Answer, Harness, device, profile, snapshot};

    const XM5: &str = "AA:BB:CC:00:00:01";
    const BUDS: &str = "AA:BB:CC:00:00:02";

    /// Two saved devices, not connected
    fn two_devices() -> Value {
        let mut s = snapshot();
        s["devices"] = json!([device(XM5, "WH-1000XM5"), device(BUDS, "Buds")]);
        s["profiles"] =
            json!([profile("p-xm5", XM5, "WH-1000XM5", json!({})), profile("p-buds", BUDS, "Buds", json!({}))]);
        s["active_profile"] = "p-buds".into();
        s
    }

    fn connect(s: &mut Value) {
        s["stream"] = json!({
            "state": "streaming", "message": {"key": "status.connected", "args": []}, "profile": "p-buds",
            "battery": 80,
            "buds": {"noise": "transparency", "noise_modes": ["off", "transparency"]}
        });
    }

    /// The menu in short: "-" a separator, "# " a text, "[x] " with a check
    /// mark, "( )" around a row that cannot be chosen
    fn shown(cx: &TestAppContext) -> Vec<String> {
        let line = |row| match row {
            MenuRow::Separator => "-".into(),
            MenuRow::Text(text) => format!("# {text}"),
            MenuRow::Item { text, enabled: false, .. } => format!("({text})"),
            MenuRow::Item { text, checked: true, .. } => format!("[x] {text}"),
            MenuRow::Item { text, .. } => text,
        };
        cx.read(rows).into_iter().map(line).collect()
    }

    /// Chooses the row that says `text`, as a click does
    fn click(text: &str, cx: &mut TestAppContext) {
        let action = cx.read(rows).into_iter().find_map(|row| match row {
            MenuRow::Item { text: t, enabled: true, action, .. } if t == text => Some(action),
            _ => None,
        });
        let action = action.unwrap_or_else(|| panic!("no row {text} to choose"));
        cx.update(|cx| choose(action, cx));
    }

    #[gpui_kit::test]
    fn without_a_device_it_opens_and_quits(cx: &mut TestAppContext) {
        let _h = Harness::start(cx, snapshot());
        let rows = ["# Disconnected", "-", "Open BlueCaster", "-", "(Disconnect)", "-", "Quit BlueCaster"];
        assert_eq!(shown(cx), rows);
    }

    #[gpui_kit::test]
    fn it_lists_the_devices_and_checks_the_connected_one(cx: &mut TestAppContext) {
        let mut h = Harness::start(cx, two_devices());
        let idle = [
            "# Disconnected",
            "-",
            "Open BlueCaster",
            "-",
            "Buds",
            "WH-1000XM5",
            "-",
            "(Disconnect)",
            "-",
            "Quit BlueCaster",
        ];
        assert_eq!(shown(cx), idle);
        h.edit(cx, connect);
        let connected = [
            "# Connected (Buds)",
            "# Battery 80%",
            "-",
            "Open BlueCaster",
            "-",
            "[x] Buds",
            "WH-1000XM5",
            "-",
            "# Noise control",
            "Off",
            "[x] Transparency",
            "-",
            "Disconnect",
            "-",
            "Quit BlueCaster",
        ];
        assert_eq!(shown(cx), connected);
    }

    #[gpui_kit::test]
    fn another_app_that_controls_the_earbuds_leaves_no_modes(cx: &mut TestAppContext) {
        let mut h = Harness::start(cx, two_devices());
        h.edit(cx, |s| {
            connect(s);
            s["stream"]["buds"] = json!({"noise": "off", "noise_modes": [], "read_only": true});
        });
        assert!(!shown(cx).contains(&"# Noise control".to_string()));
    }

    /// It can be ended, but no device is connected
    #[gpui_kit::test]
    fn a_broadcast_checks_no_device(cx: &mut TestAppContext) {
        let mut h = Harness::start(cx, two_devices());
        h.edit(cx, |s| {
            s["stream"] = json!({
                "state": "streaming", "message": {"key": "status.broadcasting", "args": []},
                "broadcast": "BlueCaster", "battery": 80
            });
        });
        let rows = shown(cx);
        assert_eq!(rows[..2], ["# Broadcasting", "-"]);
        assert!(rows.contains(&"Buds".to_string()) && rows.contains(&"Disconnect".to_string()));
    }

    #[gpui_kit::test]
    fn it_lists_ten_devices(cx: &mut TestAppContext) {
        let address = |i: usize| format!("AA:BB:CC:00:00:{i:02}");
        let mut s = snapshot();
        s["devices"] = (0..12).map(|i| device(&address(i), &format!("Device {i:02}"))).collect();
        s["profiles"] = (0..12).map(|i| profile(&format!("p{i}"), &address(i), "", json!({}))).collect();
        let _h = Harness::start(cx, s);
        let listed: Vec<String> = shown(cx).into_iter().filter(|r| r.starts_with("Device")).collect();
        assert_eq!(listed.len(), 10);
        assert_eq!(listed[9], "Device 09");
    }

    #[gpui_kit::test]
    fn a_row_asks_the_core_for_what_it_says(cx: &mut TestAppContext) {
        let mut h = Harness::start(cx, two_devices());
        h.edit(cx, connect);
        for method in ["stream.start", "stream.set_noise_control", "stream.stop"] {
            h.answer(method, Answer::Ok(Value::Null));
        }
        click("WH-1000XM5", cx);
        click("Off", cx);
        click("Disconnect", cx);
        h.settle(cx);
        assert_eq!(h.calls("stream.start")[0], json!({"profile": "p-xm5"}));
        assert_eq!(h.calls("stream.set_noise_control")[0], json!({"mode": "off"}));
        assert_eq!(h.calls("stream.stop").len(), 1);
    }

    /// The microphone and the delay, while the stream has them
    #[gpui_kit::test]
    fn the_stream_adds_its_own_rows(cx: &mut TestAppContext) {
        let mut h = Harness::start(cx, two_devices());
        h.edit(cx, |s| {
            connect(s);
            s["profiles"][1]["mic_device_id"] = "{cable}".into();
            s["profiles"][1]["headset_mic"] = "auto".into();
            s["profiles"][1]["mic_muted"] = true.into();
            s["stream"]["info"] = json!({
                "codec": "AAC", "bitrate_kbps": 256, "sample_rate": 44100, "channels": 2, "bits": 16,
                "source_sample_rate": 48000, "source_channels": 2, "source_bits": 32, "requested_codec": null,
                "requested_in_use": false, "abr": false, "bitrate_capped": false, "hi_res_set": false
            });
        });
        let rows = shown(cx);
        assert!(rows.ends_with(
            &["[x] Mute microphone", "Reset audio delay", "Disconnect", "-", "Quit BlueCaster"].map(str::to_owned)
        ));
        for method in ["profile.set_mic_muted", "stream.resync"] {
            h.answer(method, Answer::Ok(Value::Null));
        }
        click("Mute microphone", cx);
        click("Reset audio delay", cx);
        h.settle(cx);
        assert_eq!(h.calls("profile.set_mic_muted")[0]["muted"], json!(false));
        assert_eq!(h.calls("stream.resync").len(), 1);
    }

    #[gpui_kit::test]
    fn open_opens_the_window_and_quit_ends_the_core(cx: &mut TestAppContext) {
        let mut h = Harness::start(cx, snapshot());
        h.answer("app.quit", Answer::Ok(Value::Null));
        click("Open BlueCaster", cx);
        h.settle(cx);
        assert_eq!(cx.windows().len(), 1);
        assert!(h.calls("app.quit").is_empty());
        click("Quit BlueCaster", cx);
        h.settle(cx);
        assert_eq!(h.calls("app.quit").len(), 1);
    }
}
