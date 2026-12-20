//! User profile: banner, avatar, names, pronouns, About Me, member-since
//! dates, roles, and Mutual Servers / Mutual Friends tabs (Discord's full
//! profile, from `/users/{id}/profile`).
// SPDX-License-Identifier: MIT

use crate::icons;
use crate::session::Session;
use crate::theme::pal;
use crate::ui::actions::CloseOverlay;
use crate::ui::widgets::{avatar, guild_icon, status_color, status_label};
use corvid_discord::model::{Id, User};
use gpui::{div, img, prelude::*, px, rgb, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, ObjectFit, SharedString, Window};
use gpui_component::input::Escape;
use serde_json::Value;

pub enum ProfileEvent {
    Close,
    /// Open another user's profile (a mutual friend).
    Open(Id),
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    About,
    Servers,
    Friends,
}

/// What the profile endpoint gave us (all optional: bots / blocked /
/// failed requests show the cached user only).
#[derive(Default)]
struct Profile {
    bio: Option<String>,
    pronouns: Option<String>,
    banner: Option<String>,
    accent: Option<u32>,
    /// (guild, nick in it)
    mutual_guilds: Vec<(Id, Option<String>)>,
    mutual_friends: Vec<User>,
    joined_guild: Option<String>,
    roles: Vec<Id>,
    nick: Option<String>,
    connections: Vec<(String, String)>,
}

fn parse(v: &Value) -> Profile {
    let s = |p: &str| v.pointer(p).and_then(Value::as_str).filter(|x| !x.is_empty()).map(str::to_owned);
    let id = |x: &Value| x.as_str().and_then(|s| s.parse::<u64>().ok()).map(Id);
    Profile {
        bio: s("/guild_member_profile/bio").or_else(|| s("/user_profile/bio")).or_else(|| s("/user/bio")),
        pronouns: s("/guild_member_profile/pronouns").or_else(|| s("/user_profile/pronouns")),
        banner: s("/guild_member_profile/banner").or_else(|| s("/user_profile/banner")).or_else(|| s("/user/banner")),
        accent: v.pointer("/user_profile/accent_color").or_else(|| v.pointer("/user/accent_color")).and_then(Value::as_u64).map(|c| c as u32),
        mutual_guilds: v
            .get("mutual_guilds")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|g| Some((id(g.get("id")?)?, g.get("nick").and_then(Value::as_str).map(str::to_owned)))).collect())
            .unwrap_or_default(),
        mutual_friends: v.get("mutual_friends").and_then(Value::as_array).map(|a| a.iter().filter_map(|u| serde_json::from_value(u.clone()).ok()).collect()).unwrap_or_default(),
        joined_guild: s("/guild_member/joined_at"),
        roles: v.pointer("/guild_member/roles").and_then(Value::as_array).map(|a| a.iter().filter_map(id).collect()).unwrap_or_default(),
        nick: s("/guild_member/nick"),
        connections: v
            .get("connected_accounts")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|c| Some((c.get("type")?.as_str()?.to_owned(), c.get("name")?.as_str()?.to_owned()))).collect())
            .unwrap_or_default(),
    }
}

pub struct ProfileView {
    session: Entity<Session>,
    user: Id,
    guild: Option<Id>,
    profile: Option<Profile>,
    error: Option<String>,
    tab: Tab,
    focus: FocusHandle,
}

impl EventEmitter<ProfileEvent> for ProfileView {}

impl Focusable for ProfileView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ProfileView {
    pub fn new(session: Entity<Session>, user: Id, guild: Option<Id>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let images = session.read(cx).images.clone();
        cx.observe(&images, |_, _, cx| cx.notify()).detach();
        let mut this = ProfileView { session, user, guild, profile: None, error: None, tab: Tab::About, focus };
        this.load(cx);
        this
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let backend = self.session.read(cx).backend.clone();
        let (user, guild) = (self.user, self.guild);
        let this = cx.entity().downgrade();
        backend.user_profile(
            cx,
            user,
            guild,
            Box::new(move |res, cx| {
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok(v) => this.profile = Some(parse(&v)),
                        Err(e) => {
                            this.error = Some(e);
                            this.profile = Some(Profile::default());
                        }
                    }
                    cx.notify();
                });
            }),
        );
    }

    fn message(&mut self, cx: &mut Context<Self>) {
        let backend = self.session.read(cx).backend.clone();
        let w = self.session.downgrade();
        backend.open_dm(cx, self.user, move |c, cx| {
            if let Some(s) = w.upgrade() {
                s.update(cx, |s, cx| s.select_channel(c, cx));
            }
        });
        cx.emit(ProfileEvent::Close);
    }
}

fn date(ms: i64) -> String {
    crate::fmt::day_label(ms)
}

impl Render for ProfileView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let s = session.store();
        let images = session.images.read(cx);
        let me = s.me.id;
        let user = s.users.get(&self.user).cloned().unwrap_or(User { id: self.user, ..Default::default() });
        let prof = self.profile.as_ref();
        let presence = s.presences.get(&self.user).cloned();
        let status = presence.as_ref().map(|pr| pr.status);
        let name = prof.and_then(|x| x.nick.clone()).or_else(|| self.guild.and_then(|g| s.members.get(&g).and_then(|m| m.get(&self.user)).and_then(|m| m.nick.clone()))).unwrap_or_else(|| user.display_name().to_owned());

        // Banner: image, else accent colour, else a palette tone.
        let banner_url = prof.and_then(|x| x.banner.clone()).or(user.banner.clone()).map(|h| {
            let ext = if h.starts_with("a_") { "gif" } else { "webp" };
            format!("https://cdn.discordapp.com/banners/{}/{h}.{ext}?size=600", self.user)
        });
        let accent = prof.and_then(|x| x.accent).or(user.accent_color);
        let banner = div()
            .h(px(120.))
            .w_full()
            .rounded_t(px(8.))
            .overflow_hidden()
            .bg(accent.map(|c| rgb(c).into()).unwrap_or(p.selected))
            .when_some(banner_url.and_then(|u| images.get(&u)), |d, l| d.child(img(images.frame(&l, true)).size_full().object_fit(ObjectFit::Cover)));

        let head = div()
            .relative()
            .h(px(52.))
            .child(div().absolute().left(px(16.)).top(px(-44.)).p(px(6.)).rounded_full().bg(p.panel).child(avatar(images, &p, &user, 84., status, p.panel, true)))
            .child(
                div()
                    .absolute()
                    .right(px(16.))
                    .top(px(10.))
                    .flex()
                    .flex_row()
                    .gap(px(8.))
                    .when(self.user != me, |d| {
                        d.child(
                            div()
                                .id("pf-msg")
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .px(px(12.))
                                .py(px(6.))
                                .rounded(px(4.))
                                .bg(p.accent)
                                .text_color(p.accent_fg)
                                .font_weight(FontWeight::MEDIUM)
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.9))
                                .child(icons::icon(icons::MESSAGE_CIRCLE, 16., p.accent_fg))
                                .child("Message")
                                .on_click(cx.listener(|this, _, _, cx| this.message(cx))),
                        )
                    })
                    .child({
                        let uid = self.user;
                        div()
                            .id("pf-copy")
                            .p(px(6.))
                            .rounded(px(4.))
                            .bg(p.input)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.selected))
                            .child(icons::icon(icons::COPY, 16., p.text_muted))
                            .tooltip(crate::ui::widgets::tooltip("Copy User ID"))
                            .on_click(move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(uid.to_string())))
                    }),
            );

        let mut names = div()
            .flex()
            .flex_col()
            .gap(px(2.))
            .px(px(16.))
            .child(div().text_size(px(20.)).font_weight(FontWeight::BOLD).text_color(p.header).child(SharedString::from(name)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(6.))
                    .text_size(px(14.))
                    .text_color(p.text_muted)
                    .child(SharedString::from(user.username.clone()))
                    .when_some(prof.and_then(|x| x.pronouns.clone()), |d, pr| d.child("\u{2022}").child(SharedString::from(pr)))
                    .when(user.bot, |d| d.child(div().px(px(4.)).rounded(px(3.)).bg(p.accent).text_color(p.accent_fg).text_size(px(10.)).font_weight(FontWeight::BOLD).child("BOT"))),
            );
        if let Some(pr) = &presence {
            let line = pr
                .custom_status()
                .map(str::to_owned)
                .or_else(|| pr.activities.iter().find(|a| a.kind != 4).map(|a| match a.kind {
                    0 => format!("Playing {}", a.name),
                    1 => format!("Streaming {}", a.name),
                    2 => format!("Listening to {}", a.name),
                    3 => format!("Watching {}", a.name),
                    5 => format!("Competing in {}", a.name),
                    _ => a.name.clone(),
                }));
            names = names.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .mt(px(4.))
                    .text_size(px(13.))
                    .text_color(p.text_muted)
                    .child(div().size(px(8.)).rounded_full().bg(status_color(&p, pr.status)))
                    .child(SharedString::from(line.unwrap_or_else(|| status_label(pr.status).to_owned()))),
            );
        }

        let n_servers = prof.map_or(0, |x| x.mutual_guilds.len());
        let n_friends = prof.map_or(0, |x| x.mutual_friends.len());
        let tab = |id: &'static str, label: String, t: Tab, cx: &Context<Self>| {
            let on = self.tab == t;
            div()
                .id(id)
                .pb(px(6.))
                .border_b_2()
                .border_color(if on { p.accent } else { gpui::transparent_black() })
                .text_color(if on { p.text } else { p.text_muted })
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .hover(|s| s.text_color(p.text))
                .child(SharedString::from(label))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tab = t;
                    cx.notify();
                }))
        };
        let tabs = div()
            .flex()
            .flex_row()
            .gap(px(20.))
            .px(px(16.))
            .mt(px(12.))
            .border_b_1()
            .border_color(p.divider)
            .child(tab("pf-about", "About Me".into(), Tab::About, cx))
            .when(self.user != me, |d| {
                d.child(tab("pf-servers", format!("Mutual Servers ({n_servers})"), Tab::Servers, cx)).child(tab("pf-friends", format!("Mutual Friends ({n_friends})"), Tab::Friends, cx))
            });

        let section = |title: &'static str| div().text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(p.text_muted).child(title);
        let session = self.session.read(cx);
        let s = session.store();
        let images = session.images.read(cx);
        let mut body = div().flex().flex_col().gap(px(14.)).p(px(16.));
        match (self.tab, prof) {
            (_, None) => body = body.child(div().text_color(p.text_faint).child("Loading profile\u{2026}")),
            (Tab::About, Some(pf)) => {
                if let Some(bio) = &pf.bio {
                    let parsed = session.md.text(bio);
                    let revealed = std::collections::HashSet::new();
                    let ctx = crate::md::MdCtx {
                        store: &s,
                        guild: self.guild,
                        pal: p,
                        images,
                        h24: false,
                        font_size: 14.,
                        mono: gpui_component::ActiveTheme::theme(&**cx).mono_font_family.clone(),
                        revealed: &revealed,
                        on_action: std::rc::Rc::new(|a, _, cx| {
                            if let crate::md::MdAction::OpenUrl { url, .. } = a {
                                cx.open_url(&url);
                            }
                        }),
                        counter: std::cell::Cell::new(0),
                        spoiler_counter: std::cell::Cell::new(0),
                        color: None,
                        scale: 1.0,
                        animate: true,
                        sel: None,
                    };
                    body = body.child(div().flex().flex_col().gap(px(4.)).child(section("ABOUT ME")).child(crate::md::render(&parsed.blocks, &ctx, false)));
                }
                let created = (self.user.timestamp_ms() as i64).max(1);
                let mut since = div().flex().flex_col().gap(px(4.)).child(section("MEMBER SINCE"));
                let mut row = div().flex().flex_row().items_center().gap(px(8.)).text_size(px(14.)).text_color(p.text).child(icons::icon(icons::INFO, 14., p.text_faint)).child(SharedString::from(format!("Discord: {}", date(created))));
                if let (Some(g), Some(j)) = (self.guild.and_then(|g| s.guilds.get(&g)), pf.joined_guild.as_deref().and_then(crate::fmt::parse_iso)) {
                    row = row.child(div().w(px(1.)).h(px(14.)).bg(p.divider)).child(SharedString::from(format!("{}: {}", g.name, date(j))));
                }
                since = since.child(row);
                body = body.child(since);
                if let Some(g) = self.guild.and_then(|g| s.guilds.get(&g)) {
                    let mut roles: Vec<_> = g.roles.iter().filter(|r| pf.roles.contains(&r.id)).collect();
                    roles.sort_by_key(|r| std::cmp::Reverse(r.position));
                    if !roles.is_empty() {
                        let mut wrap = div().flex().flex_row().flex_wrap().gap(px(4.));
                        for r in roles {
                            let c = if r.color != 0 { rgb(r.color).into() } else { p.text_faint };
                            wrap = wrap.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(px(4.))
                                    .bg(p.input)
                                    .text_size(px(12.))
                                    .text_color(p.text)
                                    .child(div().size(px(10.)).rounded_full().bg(c))
                                    .child(SharedString::from(r.name.clone())),
                            );
                        }
                        body = body.child(div().flex().flex_col().gap(px(4.)).child(section("ROLES")).child(wrap));
                    }
                }
                if !pf.connections.is_empty() {
                    let mut list = div().flex().flex_col().gap(px(4.));
                    for (kind, n) in &pf.connections {
                        list = list.child(div().flex().flex_row().gap(px(8.)).text_size(px(14.)).child(div().w(px(80.)).text_color(p.text_faint).child(SharedString::from(kind.clone()))).child(div().text_color(p.text).child(SharedString::from(n.clone()))));
                    }
                    body = body.child(div().flex().flex_col().gap(px(4.)).child(section("CONNECTIONS")).child(list));
                }
                if let Some(e) = &self.error {
                    body = body.child(div().text_size(px(12.)).text_color(p.text_faint).child(SharedString::from(format!("Full profile unavailable: {e}"))));
                }
            }
            (Tab::Servers, Some(pf)) => {
                if pf.mutual_guilds.is_empty() {
                    body = body.child(div().text_color(p.text_faint).child("No servers in common"));
                }
                for (g, nick) in &pf.mutual_guilds {
                    let Some(gd) = s.guilds.get(g) else { continue };
                    let gid = *g;
                    body = body.child(
                        div()
                            .id(("pf-g", gid.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.))
                            .p(px(6.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|d| d.bg(p.hover))
                            .child(guild_icon(images, &p, gd, 36., 12., false))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(div().text_color(p.text).child(SharedString::from(gd.name.clone())))
                                    .when_some(nick.clone(), |d, n| d.child(div().text_size(px(12.)).text_color(p.text_faint).child(SharedString::from(n)))),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.session.update(cx, |s, cx| s.select_guild(Some(gid), cx));
                                cx.emit(ProfileEvent::Close);
                            })),
                    );
                }
            }
            (Tab::Friends, Some(pf)) => {
                if pf.mutual_friends.is_empty() {
                    body = body.child(div().text_color(p.text_faint).child("No friends in common"));
                }
                for u in &pf.mutual_friends {
                    let uid = u.id;
                    body = body.child(
                        div()
                            .id(("pf-f", uid.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.))
                            .p(px(6.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|d| d.bg(p.hover))
                            .child(avatar(images, &p, u, 36., s.presences.get(&uid).map(|x| x.status), p.panel, false))
                            .child(div().flex().flex_col().child(div().text_color(p.text).child(SharedString::from(u.display_name().to_owned()))).child(div().text_size(px(12.)).text_color(p.text_faint).child(SharedString::from(u.username.clone()))))
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(ProfileEvent::Open(uid)))),
                    );
                }
            }
        }

        div()
            .track_focus(&self.focus)
            .key_context("Overlay")
            .on_action(cx.listener(|_, _: &CloseOverlay, _, cx| cx.emit(ProfileEvent::Close)))
            .capture_action(cx.listener(|_, _: &Escape, _, cx| {
                cx.stop_propagation();
                cx.emit(ProfileEvent::Close)
            }))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(ProfileEvent::Close)))
            .w(px(560.))
            .max_h(px(720.))
            .flex()
            .flex_col()
            .rounded(px(8.))
            .bg(p.panel)
            .border_1()
            .border_color(p.border)
            .child(banner)
            .child(head)
            .child(names)
            .child(tabs)
            .child(div().id("pf-body").flex_1().min_h(px(120.)).max_h(px(380.)).overflow_y_scroll().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_profile() {
        let v = json!({
            "user": {"id": "5", "username": "x", "bio": "user bio", "banner": "b1", "accent_color": 255},
            "user_profile": {"bio": "profile bio", "pronouns": "they/them"},
            "guild_member_profile": {"bio": "", "pronouns": ""},
            "guild_member": {"nick": "Nick", "roles": ["10", "11"], "joined_at": "2024-01-02T03:04:05+00:00"},
            "mutual_guilds": [{"id": "100", "nick": null}, {"id": "101", "nick": "n"}],
            "mutual_friends": [{"id": "7", "username": "f"}],
            "connected_accounts": [{"type": "github", "name": "gh", "verified": true}]
        });
        let p = parse(&v);
        assert_eq!(p.bio.as_deref(), Some("profile bio"));
        assert_eq!(p.pronouns.as_deref(), Some("they/them"));
        assert_eq!(p.banner.as_deref(), Some("b1"));
        assert_eq!(p.accent, Some(255));
        assert_eq!(p.mutual_guilds, vec![(Id(100), None), (Id(101), Some("n".into()))]);
        assert_eq!(p.mutual_friends.len(), 1);
        assert_eq!(p.roles, vec![Id(10), Id(11)]);
        assert_eq!(p.nick.as_deref(), Some("Nick"));
        assert_eq!(p.connections, vec![("github".into(), "gh".into())]);
    }
}
