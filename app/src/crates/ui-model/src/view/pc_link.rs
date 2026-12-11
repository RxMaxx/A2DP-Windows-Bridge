//! Developer > Tools > PC audio link: one PC sends what it plays to another
//! PC on the local network, and that PC plays it (Settings.pc_link,
//! Snapshot.pc_link). The role, the receiving PC's address and the port are
//! settings; the state comes from the core about once a second.

use ipc::{PC_LINK_PORT, PcLinkPeer, PcLinkState, Settings};

use super::developer::feature;
use crate::i18n::{t, tm};

/// The roles, in the order the choice lists them
pub const ROLES: [&str; 3] = ["off", "send", "receive"];

/// The language key of a role's label
pub fn role_key(role: &str) -> &'static str {
    match role {
        "send" => "ui.dev.pc_link_send",
        "receive" => "ui.dev.pc_link_receive",
        _ => "ui.dev.pc_link_off",
    }
}

/// The role the settings have: anything unknown counts as off
pub fn role(s: &Settings) -> &'static str {
    ROLES.into_iter().find(|r| *r == s.pc_link.role).unwrap_or("off")
}

/// The PC audio link is offered as an Output Source: developer mode, its
/// feature on and this PC receiving
pub fn as_source(s: &Settings) -> bool {
    feature(s, |f| f.pc_link) && role(s) == "receive"
}

/// The receiving PC's address as typed: trimmed
pub fn commit_host(text: &str) -> String {
    text.trim().to_owned()
}

/// The port as typed: empty is the default port; None for anything that is
/// not a whole number in 1..=65535 (the field shows the saved port again)
pub fn commit_port(text: &str) -> Option<u16> {
    let text = text.trim();
    if text.is_empty() {
        return Some(PC_LINK_PORT);
    }
    text.parse::<u16>().ok().filter(|p| *p != 0)
}

/// Why the link does not run, in words; None while it runs
pub fn error_text(s: &PcLinkState) -> Option<String> {
    s.error.as_ref().map(|m| tm(Some(m))).filter(|e| !e.is_empty())
}

/// The sending PC's line: whether the receiving PC answers
pub fn send_status(s: &PcLinkState) -> String {
    t(if s.answered { "ui.dev.pc_link_answered" } else { "ui.dev.pc_link_no_answer" })
}

/// A sending PC's name; a fallback before the PC gave one
pub fn peer_name(p: &PcLinkPeer) -> String {
    let name = p.name.trim();
    if name.is_empty() { t("ui.dev.pc_link_unnamed") } else { name.to_owned() }
}

/// Whether a sending PC plays, in words
pub fn peer_status(p: &PcLinkPeer) -> String {
    t(if p.playing { "ui.dev.multi_playing" } else { "ui.dev.pc_link_not_playing" })
}

/// The receiving PC's line above the sending PCs: none sends yet, where the
/// audio plays
pub fn receive_status(s: &PcLinkState) -> String {
    t(if s.peers.is_empty() {
        "ui.dev.pc_link_none"
    } else if s.direct {
        "ui.dev.pc_link_direct"
    } else {
        "ui.dev.pc_link_via_output"
    })
}

#[cfg(test)]
mod tests {
    use ipc::{DevFeatures, Msg};

    use super::*;

    fn settings(developer: bool, pc_link: bool, role: &str) -> Settings {
        let mut s: Settings = serde_json::from_value(serde_json::json!({
            "language": "en", "theme": "system", "start_with_windows": false, "start_minimized": false,
            "minimize_to_tray": false, "check_updates_on_startup": true, "include_prereleases": false,
            "media_keys": true, "developer_mode": developer, "bt_chip_pid": 0, "bt_chip_fw_stem": "",
            "afh": "auto", "remote_sink": ""
        }))
        .unwrap();
        s.dev_features = DevFeatures { pc_link, ..Default::default() };
        s.pc_link.role = role.into();
        s
    }

    fn peer(name: &str, playing: bool) -> PcLinkPeer {
        PcLinkPeer { name: name.into(), packets: 100, lost: 1, playing, ..Default::default() }
    }

    #[test]
    fn roles_read_unknown_as_off() {
        assert_eq!(role(&settings(true, true, "send")), "send");
        assert_eq!(role(&settings(true, true, "relay")), "off");
        assert_eq!(role(&settings(true, true, "")), "off");
        assert_eq!(ROLES.map(role_key), ["ui.dev.pc_link_off", "ui.dev.pc_link_send", "ui.dev.pc_link_receive"]);
    }

    #[test]
    fn the_source_is_offered_only_while_receiving_in_developer_mode() {
        assert!(as_source(&settings(true, true, "receive")));
        assert!(!as_source(&settings(true, true, "send")));
        assert!(!as_source(&settings(true, true, "off")));
        assert!(!as_source(&settings(true, false, "receive")), "feature off");
        assert!(!as_source(&settings(false, true, "receive")), "developer mode off");
    }

    #[test]
    fn the_host_is_trimmed_and_the_port_held_to_its_range() {
        assert_eq!(commit_host("  192.168.1.20 \t"), "192.168.1.20");
        assert_eq!(commit_host("   "), "");
        assert_eq!(commit_port("51210"), Some(51210));
        assert_eq!(commit_port(" 1 "), Some(1));
        assert_eq!(commit_port("65535"), Some(65535));
        assert_eq!(commit_port(""), Some(PC_LINK_PORT));
        assert_eq!(commit_port("0"), None);
        assert_eq!(commit_port("65536"), None);
        assert_eq!(commit_port("12a"), None);
        assert_eq!(commit_port("-5"), None);
    }

    #[test]
    fn the_send_status_says_whether_the_receiving_pc_answers() {
        let mut s = PcLinkState { role: "send".into(), packets: 500, lost: 3, ..Default::default() };
        assert_eq!(send_status(&s), t("ui.dev.pc_link_no_answer"));
        s.answered = true;
        assert_eq!(send_status(&s), t("ui.dev.pc_link_answered"));
        assert_eq!(error_text(&s), None);
        s.error = Some(Msg::new("error.pc_link_no_host"));
        assert_eq!(error_text(&s), Some(t("error.pc_link_no_host")));
        assert_ne!(t("error.pc_link_no_host"), "error.pc_link_no_host", "the key has a text");
    }

    #[test]
    fn the_receive_status_follows_the_sending_pcs() {
        let mut s = PcLinkState { role: "receive".into(), ..Default::default() };
        assert_eq!(receive_status(&s), t("ui.dev.pc_link_none"));
        s.peers = vec![peer("Office", true)];
        assert_eq!(receive_status(&s), t("ui.dev.pc_link_via_output"));
        s.direct = true;
        s.peers = vec![peer("Office", true), peer("", false), peer("Den", false), peer(" ", false)];
        assert_eq!(receive_status(&s), t("ui.dev.pc_link_direct"));
        let names: Vec<String> = s.peers.iter().map(peer_name).collect();
        let unnamed = t("ui.dev.pc_link_unnamed");
        assert_eq!(names, ["Office".to_owned(), unnamed.clone(), "Den".to_owned(), unnamed]);
        assert_eq!(peer_status(&s.peers[0]), t("ui.dev.multi_playing"));
        assert_eq!(peer_status(&s.peers[1]), t("ui.dev.pc_link_not_playing"));
    }

    #[test]
    fn every_error_the_core_reports_has_a_text() {
        for key in [
            "error.pc_link_no_host",
            "error.pc_link_unresolved",
            "error.pc_link_port_in_use",
            "error.pc_link_no_capture",
            "error.pc_link_socket",
        ] {
            assert!(crate::i18n::has_key(key), "{key}");
        }
    }
}
