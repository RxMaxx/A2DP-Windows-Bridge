//! Developer > Tools > PC audio link: one PC sends what it plays to another
//! PC on the local network, which plays it (Settings.pc_link; the core's
//! lan-audio). A choice of role: off, send (the receiving PC's address and
//! port) or receive (the port). Under it the link's state (Snapshot.pc_link,
//! about once a second while on): why it does not run, whether the
//! receiving PC answers, or the PCs sending to this one. The address and the
//! port are saved when their field is left or Enter is pressed.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::{
    App, AppContext as _, Context, Div, Entity, Focusable as _, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Window, div, px,
};
use ipc::{PC_LINK_PORT, PcLinkState, Settings};
use ui_model::i18n::t;
use ui_model::t;
use ui_model::view::pc_link::{
    ROLES, commit_host, commit_port, error_text, peer_name, peer_status, receive_status, role, role_key, send_status,
};

use crate::app;
use crate::core::Core;
use crate::theme;
use crate::ui::{self, BannerKind, Choice};

pub struct PcLink {
    core: Entity<Core>,
    /// The receiving PC's address (send)
    host: Entity<InputState>,
    /// The port (send and receive)
    port: Entity<InputState>,
    _subs: Vec<Subscription>,
}

/// A sending PC as its line shows it
#[derive(Debug, Clone, PartialEq, Eq)]
struct PeerLine {
    name: String,
    status: String,
    counts: String,
}

impl PcLink {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> PcLink {
        let core = app::core(cx);
        let saved = core.read(cx).snap().map(|s| s.settings.pc_link.clone()).unwrap_or_default();
        let host = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(saved.host)
                .placeholder(t("ui.dev.pc_link_host_placeholder"))
                .validate(|s, _| s.chars().count() <= 253)
        });
        let port = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(saved.port.to_string())
                .placeholder(PC_LINK_PORT.to_string())
                .validate(|s, _| s.len() <= 5 && s.chars().all(|c| c.is_ascii_digit()))
        });
        let leaves = |ev: &InputEvent| matches!(ev, InputEvent::Blur | InputEvent::PressEnter { .. });
        let subs = vec![
            cx.observe_in(&core, window, |this, _, window, cx| {
                this.sync_fields(window, cx);
                cx.notify();
            }),
            cx.subscribe_in(&host, window, move |this, _, ev: &InputEvent, window, cx| {
                if leaves(ev) {
                    this.commit_host(window, cx);
                }
            }),
            cx.subscribe_in(&port, window, move |this, _, ev: &InputEvent, window, cx| {
                if leaves(ev) {
                    this.commit_port(window, cx);
                }
            }),
        ];
        PcLink { core, host, port, _subs: subs }
    }

    fn settings(&self, cx: &App) -> Option<Settings> {
        self.core.read(cx).snap().map(|s| s.settings.clone())
    }

    fn state(&self, cx: &App) -> Option<PcLinkState> {
        self.core.read(cx).snap().and_then(|s| s.pc_link.clone())
    }

    /// The fields not being edited show what is saved
    fn sync_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.settings(cx) else { return };
        for (input, shown) in
            [(self.host.clone(), s.pc_link.host.clone()), (self.port.clone(), s.pc_link.port.to_string())]
        {
            let focused = input.read(cx).focus_handle(cx).is_focused(window);
            if !focused && input.read(cx).value().as_ref() != shown {
                input.update(cx, |i, cx| i.set_value(shown, window, cx));
            }
        }
    }

    fn set_role(&mut self, role: &'static str, cx: &mut Context<Self>) {
        if self.settings(cx).is_some_and(|s| s.pc_link.role == role) {
            return;
        }
        app::save_settings(move |s| s.pc_link.role = role.to_owned(), cx);
    }

    /// The address as typed, trimmed
    fn commit_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.settings(cx) else { return };
        let host = commit_host(&self.host.read(cx).value());
        if self.host.read(cx).value().as_ref() != host {
            self.host.update(cx, |i, cx| i.set_value(host.clone(), window, cx));
        }
        if host != s.pc_link.host {
            app::save_settings(move |s| s.pc_link.host = host, cx);
        }
    }

    /// The port as typed when it is one (1..=65535, empty: the default);
    /// anything else shows the saved port again
    fn commit_port(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.settings(cx) else { return };
        let port = commit_port(&self.port.read(cx).value()).unwrap_or(s.pc_link.port);
        self.port.update(cx, |i, cx| i.set_value(port.to_string(), window, cx));
        if port != s.pc_link.port {
            app::save_settings(move |s| s.pc_link.port = port, cx);
        }
    }

    /// The sending PCs' lines
    fn peer_lines(s: &PcLinkState) -> Vec<PeerLine> {
        s.peers
            .iter()
            .map(|p| PeerLine {
                name: peer_name(p),
                status: peer_status(p),
                counts: t!("ui.dev.pc_link_counts", p.packets, p.lost),
            })
            .collect()
    }

    fn port_field(&self, cx: &App) -> Div {
        let input = Input::new(&self.port).aria_label(t("ui.dev.pc_link_port"));
        ui::field(
            t("ui.dev.pc_link_port"),
            Some(SharedString::from(t("ui.dev.pc_link_port_hint"))),
            None,
            div().w(px(140.)).child(input).id("pc-link-port").test_support(),
            cx,
        )
    }

    /// The link's state under the settings
    fn status(state: &PcLinkState, cx: &App) -> Vec<Div> {
        let line = |text: String| ui::setting_row(cx).child(div().child(ui::text(text)));
        let figure =
            |label: String, value: String| ui::setting_row(cx).child(div().child(label)).child(ui::mono(value));
        if state.role == "send" {
            return vec![
                line(send_status(state)),
                figure(t("quality.packets"), state.packets.to_string()),
                figure(t("receiver.row_loss"), state.lost.to_string()),
            ];
        }
        let mut out = vec![line(receive_status(state))];
        out.extend(Self::peer_lines(state).into_iter().map(|p| {
            ui::setting_row(cx)
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_baseline()
                        .gap_x(theme::S3)
                        .flex_1()
                        .min_w_0()
                        .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(p.name))
                        .child(ui::hint(p.status, cx)),
                )
                .child(ui::mono(p.counts))
        }));
        out
    }
}

impl Render for PcLink {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let role = self.settings(cx).map_or("off", |s| role(&s));
        let state = self.state(cx).filter(|_| role != "off");
        let choices = ROLES.iter().map(|&r| Choice::new(r, t(role_key(r)))).collect();
        let pick = ui::segmented(
            "pc-link-role",
            &role,
            choices,
            cx.listener(|this, r: &&'static str, _, cx| this.set_role(r, cx)),
        );
        let host = (role == "send").then(|| {
            let input = Input::new(&self.host).aria_label(t("ui.dev.pc_link_host"));
            let control = div().w(px(240.)).child(input).id("pc-link-host").test_support();
            ui::field(t("ui.dev.pc_link_host"), None, None, control, cx)
        });
        let port = (role != "off").then(|| self.port_field(cx));
        let status = state.as_ref().filter(|s| s.error.is_none()).map(|s| Self::status(s, cx)).unwrap_or_default();
        let section = ui::section(t("ui.dev.pc_link"), None, cx)
            .child(div().flex().child(pick))
            .children(host)
            .children(port)
            .children(status);
        let error = state
            .as_ref()
            .and_then(error_text)
            .map(|e| ui::banner(BannerKind::Error, Some(e.into()), None, None, None, cx));
        div()
            .flex()
            .flex_col()
            .gap(theme::S4)
            .child(ui::hint(t("ui.dev.pc_link_hint"), cx))
            .children(error)
            .child(section)
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AnyWindowHandle, TestAppContext};
    use serde_json::{Value, json};

    use super::*;
    use crate::testing::{Harness, snapshot};

    fn open(cx: &mut TestAppContext, role: &str) -> (Harness, AnyWindowHandle, Entity<PcLink>) {
        let mut s = snapshot();
        s["settings"]["developer_mode"] = json!(true);
        s["settings"]["pc_link"] = json!({"role": role, "host": "", "port": PC_LINK_PORT});
        let mut h = Harness::start(cx, s);
        let (w, link) = h.open_sized(cx, (900., 900.), |window, cx| cx.new(|cx| PcLink::new(window, cx)));
        (h, w, link)
    }

    fn saved(h: &Harness) -> Value {
        h.calls("settings.set").last().map(|p| p["settings"]["pc_link"].clone()).expect("settings were saved")
    }

    /// Types `text` over `input`, then leaves it with `key`
    fn type_into(
        h: &mut Harness,
        cx: &mut TestAppContext,
        w: AnyWindowHandle,
        input: &Entity<InputState>,
        text: &str,
        key: &str,
    ) {
        h.on(cx, w, |window, cx| {
            input.update(cx, |s, cx| s.focus(window, cx));
            window.press("ctrl-a", cx);
            window.press("backspace", cx);
            window.input(text, cx);
        });
        h.on(cx, w, |window, cx| window.press(key, cx));
        h.settle(cx);
    }

    #[gpui_kit::test]
    fn each_role_saves_its_setting(cx: &mut TestAppContext) {
        let (mut h, w, link) = open(cx, "off");
        for r in ["send", "receive", "off"] {
            h.on(cx, w, |_, cx| link.update(cx, |l, cx| l.set_role(r, cx)));
            h.settle(cx);
            assert_eq!(saved(&h)["role"], r);
        }
        // The role it has already: nothing saved
        let count = h.calls("settings.set").len();
        h.on(cx, w, |_, cx| link.update(cx, |l, cx| l.set_role("off", cx)));
        h.settle(cx);
        assert_eq!(h.calls("settings.set").len(), count);
    }

    #[gpui_kit::test]
    fn the_address_is_saved_trimmed_when_left_and_the_port_held_to_its_range(cx: &mut TestAppContext) {
        let (mut h, w, link) = open(cx, "send");
        let (host, port) = cx.read(|cx| (link.read(cx).host.clone(), link.read(cx).port.clone()));
        h.on(cx, w, |window, cx| {
            host.update(cx, |s, cx| s.focus(window, cx));
            window.input("  192.168.1.20 ", cx);
        });
        assert!(h.calls("settings.set").is_empty(), "saved while typing");
        h.on(cx, w, |window, cx| window.press("enter", cx));
        h.settle(cx);
        assert_eq!(saved(&h)["host"], "192.168.1.20");
        assert_eq!(cx.read(|cx| host.read(cx).value().to_string()), "192.168.1.20");
        // Digits only; out of range: the saved port again, nothing saved
        let count = h.calls("settings.set").len();
        type_into(&mut h, cx, w, &port, "7x0000", "enter");
        assert_eq!(cx.read(|cx| port.read(cx).value().to_string()), PC_LINK_PORT.to_string());
        type_into(&mut h, cx, w, &port, "0", "tab");
        assert_eq!(cx.read(|cx| port.read(cx).value().to_string()), PC_LINK_PORT.to_string());
        assert_eq!(h.calls("settings.set").len(), count);
        type_into(&mut h, cx, w, &port, "50000", "enter");
        assert_eq!(saved(&h)["port"], 50000);
        // Empty: the default port
        type_into(&mut h, cx, w, &port, "", "enter");
        assert_eq!(saved(&h)["port"], PC_LINK_PORT);
        assert_eq!(cx.read(|cx| port.read(cx).value().to_string()), PC_LINK_PORT.to_string());
    }

    #[gpui_kit::test]
    fn the_fields_show_for_their_role(cx: &mut TestAppContext) {
        let (mut h, w, link) = open(cx, "off");
        let shown = |h: &mut Harness, cx: &mut TestAppContext| {
            h.on(cx, w, |window, _| {
                (window.try_find("pc-link-host").is_some(), window.try_find("pc-link-port").is_some())
            })
        };
        assert_eq!(shown(&mut h, cx), (false, false));
        h.on(cx, w, |_, cx| link.update(cx, |l, cx| l.set_role("send", cx)));
        h.settle(cx);
        assert_eq!(shown(&mut h, cx), (true, true));
        h.on(cx, w, |_, cx| link.update(cx, |l, cx| l.set_role("receive", cx)));
        h.settle(cx);
        assert_eq!(shown(&mut h, cx), (false, true));
    }

    #[gpui_kit::test]
    fn the_send_status_shows_the_answer_the_figures_and_errors(cx: &mut TestAppContext) {
        let (mut h, _w, link) = open(cx, "send");
        assert_eq!(cx.read(|cx| link.read(cx).state(cx)), None);
        h.event(
            cx,
            json!({"kind": "pc_link", "value": {"role": "send", "answered": false, "packets": 120, "lost": 2}}),
        );
        let state = cx.read(|cx| link.read(cx).state(cx)).unwrap();
        assert_eq!(send_status(&state), t("ui.dev.pc_link_no_answer"));
        assert_eq!((state.packets, state.lost), (120, 2));
        h.event(cx, json!({"kind": "pc_link", "value": {"role": "send", "answered": true, "packets": 240, "lost": 2}}));
        let state = cx.read(|cx| link.read(cx).state(cx)).unwrap();
        assert_eq!(send_status(&state), "Connected to the receiving PC");
        h.event(
            cx,
            json!({"kind": "pc_link", "value": {"role": "send",
            "error": {"key": "error.pc_link_no_host", "args": []}}}),
        );
        let state = cx.read(|cx| link.read(cx).state(cx)).unwrap();
        assert_eq!(error_text(&state).as_deref(), Some("Enter the receiving PC's IP address or PC name."));
        // Off: no state
        h.event(cx, json!({"kind": "pc_link", "value": null}));
        assert_eq!(cx.read(|cx| link.read(cx).state(cx)), None);
    }

    fn peer(name: &str, playing: bool) -> Value {
        json!({"name": name, "packets": 1000, "lost": 3, "playing": playing})
    }

    #[gpui_kit::test]
    fn the_receive_status_lists_each_sending_pc(cx: &mut TestAppContext) {
        let (mut h, _w, link) = open(cx, "receive");
        let lines = |cx: &mut TestAppContext| {
            cx.read(|cx| link.read(cx).state(cx)).map(|s| (receive_status(&s), PcLink::peer_lines(&s))).unwrap()
        };
        h.edit(cx, |s| s["pc_link"] = json!({"role": "receive", "peers": []}));
        let (line, peers) = lines(cx);
        assert_eq!(line, "No PC is sending audio yet.");
        assert!(peers.is_empty());
        h.edit(cx, |s| s["pc_link"] = json!({"role": "receive", "peers": [peer("Office", true)]}));
        let (line, peers) = lines(cx);
        assert_eq!(line, t("ui.dev.pc_link_via_output"));
        assert_eq!(
            peers,
            [PeerLine { name: "Office".into(), status: "Playing".into(), counts: "Packets: 1000, lost: 3".into() }]
        );
        // Four PCs, the audio source the link: only the first plays
        h.edit(cx, |s| {
            s["pc_link"] = json!({"role": "receive", "direct": true,
                "peers": [peer("Office", true), peer("", false), peer("Den", false), peer("Attic", false)]})
        });
        let (line, peers) = lines(cx);
        assert_eq!(line, t("ui.dev.pc_link_direct"));
        let names: Vec<&str> = peers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Office", "Unknown PC", "Den", "Attic"]);
        let status: Vec<&str> = peers.iter().map(|p| p.status.as_str()).collect();
        assert_eq!(status, ["Playing", "Not playing", "Not playing", "Not playing"]);
    }
}
