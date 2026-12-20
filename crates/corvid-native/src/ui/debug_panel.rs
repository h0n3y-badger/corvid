//! The debug sandbox's panel (F12, sandbox mode only): simulate other users,
//! create servers / channels / users / DMs / threads, inject messages,
//! drop the gateway, reset, and a command box for the full command
//! language (`crate::sandbox::script`). Every button is a command line, so
//! what the panel does can be scripted too.
// SPDX-License-Identifier: MIT

use crate::sandbox::script;
use crate::session::{Changes, Session};
use crate::theme::pal;
use gpui::{div, prelude::*, px, App, Context, Entity, EventEmitter, FontWeight, SharedString, Window};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::Sizable;

pub struct DebugPanelClosed;

pub struct DebugPanel {
    session: Entity<Session>,
    command: Entity<InputState>,
    name: Entity<InputState>,
    seq: u32,
    _subs: Vec<gpui::Subscription>,
}

impl EventEmitter<DebugPanelClosed> for DebugPanel {}

impl DebugPanel {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let command = cx.new(|cx| InputState::new(window, cx).placeholder("command (try: help)"));
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("name for new things"));
        let subs = vec![
            cx.subscribe_in(&command, window, |this, input, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    let line = input.read(cx).value().to_string();
                    if !line.trim().is_empty() {
                        this.run(&line, cx);
                        input.update(cx, |s, cx| s.set_value("", window, cx));
                    }
                }
            }),
            // Status line + log follow the session.
            cx.subscribe(&session, |_, _, _: &Changes, cx| cx.notify()),
        ];
        DebugPanel { session, command, name, seq: 0, _subs: subs }
    }

    /// The command box (focused when the panel opens).
    pub fn command_input(&self) -> Entity<InputState> {
        self.command.clone()
    }

    fn run(&mut self, line: &str, cx: &mut Context<Self>) {
        let r = script::exec(&self.session, line, cx);
        if let Err(e) = &r {
            log::info!("sandbox: {line}: {e}");
        }
        cx.notify();
    }

    /// The name box's text, or a numbered default.
    fn name_or(&mut self, default: &str, cx: &mut Context<Self>) -> String {
        let v = self.name.read(cx).value().trim().to_owned();
        if !v.is_empty() {
            return v;
        }
        self.seq += 1;
        format!("{default}{}", self.seq)
    }

    fn create(&mut self, what: &'static str, cx: &mut Context<Self>) {
        let line = match what {
            "server" => format!("server {}", self.name_or("Sandbox Server ", cx)),
            "text" => format!("channel {} text", self.name_or("channel-", cx).replace(' ', "-")),
            "voice" => format!("channel {} voice", self.name_or("voice-", cx).replace(' ', "-")),
            "forum" => format!("channel {} forum", self.name_or("forum-", cx).replace(' ', "-")),
            "user" => format!("user {}", self.name_or("Tester ", cx)),
            "dm" => {
                let v = self.name.read(cx).value().trim().to_owned();
                format!("dm {}", if v.is_empty() { "alice".into() } else { v.replace(' ', "") })
            }
            "thread" => format!("thread here random {}", self.name_or("Sandbox thread ", cx)),
            _ => return,
        };
        self.run(&line, cx);
    }

    fn button(&self, id: &'static str, label: impl Into<SharedString>, line: impl Into<String>, cx: &mut Context<Self>) -> Button {
        let line = line.into();
        Button::new(id).label(label).small().compact().on_click(cx.listener(move |this, _, _, cx| this.run(&line, cx)))
    }

    fn create_button(&self, id: &'static str, label: &'static str, what: &'static str, cx: &mut Context<Self>) -> Button {
        Button::new(id).label(label).small().compact().on_click(cx.listener(move |this, _, _, cx| this.create(what, cx)))
    }
}

fn section(title: &'static str, cx: &App) -> gpui::Div {
    let p = pal(cx);
    div().pt(px(10.)).pb(px(4.)).text_size(px(11.)).font_weight(FontWeight::BOLD).text_color(p.text_faint).child(title)
}

fn row() -> gpui::Div {
    div().flex().flex_row().flex_wrap().gap(px(4.))
}

impl Render for DebugPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let sb = self.session.read(cx).backend.sandbox_ref().cloned();
        let Some(sb) = sb else { return div().into_any_element() };
        let (on, rate, connected, queued, latency, auto, answer) = {
            let srv = sb.srv.borrow();
            (srv.chatter.on, srv.chatter.rate, srv.connected, srv.queued(), srv.latency_ms, srv.auto_reply, srv.call_answer)
        };
        let viewing = {
            let session = self.session.read(cx);
            let s = session.store();
            session.nav.channel.map(|c| s.channel_name(c)).unwrap_or_else(|| "friends".into())
        };
        let log: Vec<String> = sb.log.borrow().iter().rev().take(12).cloned().collect();
        let slower = format!("chatter rate {}", (rate / 2.).max(0.05));
        let faster = format!("chatter rate {}", (rate * 2.).min(200.));

        let status = div()
            .text_size(px(12.))
            .text_color(p.text_muted)
            .child(SharedString::from(format!(
                "viewing #{viewing} · chatter {} {:.2}/s · gateway {}{} · latency {latency} ms · auto-reply {}",
                if on { "ON" } else { "off" },
                rate,
                if connected { "up" } else { "DOWN" },
                if queued > 0 { format!(" ({queued} queued)") } else { String::new() },
                if auto { "on" } else { "off" },
            )));

        let mut log_el = div().flex().flex_col().gap(px(6.)).text_size(px(11.)).font_family("monospace");
        for entry in log {
            let err = entry.contains("\nerror: ");
            log_el = log_el.child(div().text_color(if err { p.danger } else { p.text_muted }).child(SharedString::from(entry)));
        }

        div()
            .id("debug-panel")
            .w(px(360.))
            .h_full()
            .flex()
            .flex_col()
            .bg(p.panel)
            .border_l_1()
            .border_color(p.border)
            .shadow_lg()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .h(px(48.))
                    .flex_none()
                    .px(px(12.))
                    .border_b_1()
                    .border_color(p.rail)
                    .child(div().flex_1().font_weight(FontWeight::BOLD).text_color(p.header).child("Debug sandbox"))
                    .child(div().text_size(px(11.)).text_color(p.warning).mr(px(8.)).child("offline"))
                    .child(Button::new("dbg-close").label("Close").small().ghost().on_click(cx.listener(|_, _, _, cx| cx.emit(DebugPanelClosed)))),
            )
            .child(
                div()
                    .id("debug-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(12.))
                    .pb(px(12.))
                    .child(div().pt(px(8.)).child(status))
                    .child(section("OTHER USERS", cx))
                    .child(
                        row()
                            .child(self.button("dbg-chatter", if on { "Chatter: on" } else { "Chatter: off" }, "chatter toggle", cx).when(on, |b| b.primary()))
                            .child(self.button("dbg-slower", "Slower", slower, cx))
                            .child(self.button("dbg-faster", "Faster", faster, cx))
                            .child(self.button("dbg-here", "Here only", "chatter here", cx))
                            .child(self.button("dbg-every", "Everywhere", "chatter everywhere", cx)),
                    )
                    .child(
                        row()
                            .pt(px(4.))
                            .child(self.button("dbg-b10", "Burst 10", "burst here 10", cx))
                            .child(self.button("dbg-b100", "Burst 100", "burst here 100", cx))
                            .child(self.button("dbg-b1000", "Burst 1000", "burst here 1000", cx))
                            .child(self.button("dbg-typing", "Typing", "typing here random", cx))
                            .child(self.button("dbg-react", "React", "react here random \u{1F44D}", cx)),
                    )
                    .child(section("INJECT INTO THIS CHANNEL (random user)", cx))
                    .child(
                        row()
                            .child(self.button("dbg-mention", "Mention me", "inject here random mention", cx))
                            .child(self.button("dbg-text", "Text", "inject here random text", cx))
                            .child(self.button("dbg-image", "Image", "inject here random image", cx))
                            .child(self.button("dbg-embed", "Embed", "inject here random embed", cx))
                            .child(self.button("dbg-reply", "Reply", "inject here random reply", cx))
                            .child(self.button("dbg-forward", "Forward", "inject here random forward", cx))
                            .child(self.button("dbg-code", "Code", "inject here random code", cx))
                            .child(self.button("dbg-long", "Long", "inject here random long", cx))
                            .child(self.button("dbg-sticker", "Sticker", "inject here random sticker", cx))
                            .child(self.button("dbg-emoji", "Emoji", "inject here random emoji", cx))
                            .child(self.button("dbg-edit", "Edit last", "edit here random edited from the sandbox", cx))
                            .child(self.button("dbg-delete", "Delete last", "delete here", cx)),
                    )
                    .child(section("CREATE", cx))
                    .child(Input::new(&self.name).small())
                    .child(
                        row()
                            .pt(px(4.))
                            .child(self.create_button("dbg-c-server", "Server", "server", cx))
                            .child(self.create_button("dbg-c-text", "Text channel", "text", cx))
                            .child(self.create_button("dbg-c-voice", "Voice channel", "voice", cx))
                            .child(self.create_button("dbg-c-forum", "Forum", "forum", cx))
                            .child(self.create_button("dbg-c-user", "User", "user", cx))
                            .child(self.create_button("dbg-c-dm", "DM (name = user)", "dm", cx))
                            .child(self.create_button("dbg-c-thread", "Thread here", "thread", cx)),
                    )
                    .child(section("CALLS (DMs)", cx))
                    .child(
                        row()
                            .child(self.button("dbg-call-alice", "Alice calls me", "call alice", cx))
                            .child(self.button("dbg-call-group", "Group call (Cass)", format!("call cass {}", crate::demo::DM_GROUP), cx))
                            .child(self.button("dbg-hangup", "Hang up", "hangup", cx))
                            .child(self.button("dbg-answer", if answer { "Answer: on" } else { "Answer: off" }, if answer { "answer off" } else { "answer on" }, cx))
                            .child(self.button("dbg-calls", "Call state", "calls", cx)),
                    )
                    .child(section("SCROLLING", cx))
                    .child(
                        row()
                            .child(self.button("dbg-scroll", "#scroll-test", "select #scroll-test", cx))
                            .child(self.button("dbg-j0", "Jump #0", "jump #scroll-test 0", cx))
                            .child(self.button("dbg-j2500", "Jump #2500", "jump #scroll-test 2500", cx))
                            .child(self.button("dbg-j4900", "Jump #4900", "jump #scroll-test 4900", cx))
                            .child(self.button("dbg-older", "+1000 older here", "history here 1000", cx)),
                    )
                    .child(section("CONNECTION AND STATE", cx))
                    .child(
                        row()
                            .child(if connected { self.button("dbg-disc", "Disconnect", "disconnect", cx) } else { self.button("dbg-disc", "Reconnect", "reconnect", cx).primary() })
                            .child(self.button("dbg-lat0", "Latency 0", "latency 0", cx))
                            .child(self.button("dbg-lat1s", "Latency 1 s", "latency 1000", cx))
                            .child(self.button("dbg-auto", if auto { "Auto-reply: on" } else { "Auto-reply: off" }, if auto { "autoreply off" } else { "autoreply on" }, cx))
                            .child(self.button("dbg-save", "Save", "save", cx))
                            .child(self.button("dbg-reset", "Reset", "reset", cx).danger()),
                    )
                    .child(section("COMMAND", cx))
                    .child(Input::new(&self.command).small())
                    .child(div().pt(px(8.)).child(log_el)),
            )
            .into_any_element()
    }
}
