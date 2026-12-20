//! Small shared pieces: avatars, presence dots, badges, icon buttons.
// SPDX-License-Identifier: MIT

use crate::icons;
use crate::images::Images;
use crate::theme::Pal;
use corvid_discord::model::{Status, User};
use gpui::{div, img, prelude::*, px, AnyElement, App, ElementId, Hsla, ObjectFit, SharedString, Window};
use gpui_component::tooltip::Tooltip;

pub fn status_color(p: &Pal, s: Status) -> Hsla {
    match s {
        Status::Online => p.online,
        Status::Idle => p.idle,
        Status::Dnd => p.dnd,
        Status::Invisible | Status::Offline => p.offline,
    }
}

pub fn status_label(s: Status) -> &'static str {
    match s {
        Status::Online => "Online",
        Status::Idle => "Idle",
        Status::Dnd => "Do Not Disturb",
        Status::Invisible => "Invisible",
        Status::Offline => "Offline",
    }
}

/// A round image from the CDN (or a placeholder while it loads).
pub fn round_image(images: &Images, url: &str, size: f32, animate: bool, fallback: Hsla) -> AnyElement {
    match images.get(url) {
        Some(l) => {
            let src = images.frame(&l, animate);
            img(src).size(px(size)).rounded_full().flex_none().object_fit(ObjectFit::Cover).into_any_element()
        }
        None => div().size(px(size)).rounded_full().flex_none().bg(fallback).into_any_element(),
    }
}

pub fn avatar_url(user: &User, size: u32) -> String {
    user.avatar_url(size)
}

/// Avatar with an optional presence dot (bottom right, ringed in `ring`).
pub fn avatar(
    images: &Images,
    p: &Pal,
    user: &User,
    size: f32,
    status: Option<Status>,
    ring: Hsla,
    animate: bool,
) -> AnyElement {
    let px_size = if size <= 32. { 64 } else { 128 };
    let base = round_image(images, &avatar_url(user, px_size), size, animate, p.input);
    let Some(st) = status else { return base };
    let dot = (size * 0.3).max(10.);
    div()
        .relative()
        .size(px(size))
        .flex_none()
        .child(base)
        .child(
            div()
                .absolute()
                .right(px(-2.))
                .bottom(px(-2.))
                .size(px(dot + 4.))
                .rounded_full()
                .bg(ring)
                .flex()
                .items_center()
                .justify_center()
                .child(presence_dot(p, st, dot)),
        )
        .into_any_element()
}

pub fn presence_dot(p: &Pal, st: Status, size: f32) -> AnyElement {
    let c = status_color(p, st);
    let d = div().size(px(size)).rounded_full();
    match st {
        Status::Offline | Status::Invisible => d.border(px((size / 4.).max(2.))).border_color(c).into_any_element(),
        Status::Dnd => d.bg(c).flex().items_center().justify_center().child(div().w(px(size * 0.6)).h(px(size * 0.2)).rounded_full().bg(p.panel)).into_any_element(),
        Status::Idle => d.bg(c).relative().child(div().absolute().top(px(-1.)).left(px(-1.)).size(px(size * 0.6)).rounded_full().bg(p.panel)).into_any_element(),
        Status::Online => d.bg(c).into_any_element(),
    }
}

/// Red pill with a count.
pub fn badge(p: &Pal, n: u32) -> AnyElement {
    let s: SharedString = if n > 99 { "99+".into() } else { n.to_string().into() };
    div()
        .min_w(px(16.))
        .h(px(16.))
        .px(px(4.))
        .rounded_full()
        .bg(p.badge)
        .text_color(p.badge_fg)
        .text_size(px(11.))
        .font_weight(gpui::FontWeight::BOLD)
        .flex()
        .items_center()
        .justify_center()
        .child(s)
        .into_any_element()
}

/// A square icon button with hover state and tooltip.
pub fn icon_button(
    id: impl Into<ElementId>,
    icon: &'static str,
    size: f32,
    color: Hsla,
    hover_bg: Hsla,
    tooltip: impl Into<SharedString>,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let tip: SharedString = tooltip.into();
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(size + 12.))
        .rounded(px(4.))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .child(icons::icon(icon, size, color))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_click(on_click)
}

pub fn tooltip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView + 'static {
    let t: SharedString = text.into();
    move |window, cx| Tooltip::new(t.clone()).build(window, cx)
}

/// Guild icon: image or acronym on a tinted square.
pub fn guild_icon(images: &Images, p: &Pal, g: &corvid_discord::model::Guild, size: f32, radius: f32, animate: bool) -> AnyElement {
    if let Some(url) = g.icon_url(if size > 48. { 128 } else { 96 })
        && let Some(l) = images.get(&url)
    {
        let src = images.frame(&l, animate);
        return img(src).size(px(size)).rounded(px(radius)).flex_none().object_fit(ObjectFit::Cover).into_any_element();
    }
    let acr = g.acronym();
    let fs = if acr.chars().count() > 3 { size * 0.25 } else { size * 0.33 };
    div()
        .size(px(size))
        .flex_none()
        .rounded(px(radius))
        .bg(p.chat)
        .text_color(p.text)
        .text_size(px(fs))
        .font_weight(gpui::FontWeight::MEDIUM)
        .flex()
        .items_center()
        .justify_center()
        .child(SharedString::from(acr))
        .into_any_element()
}

pub fn channel_icon(kind: corvid_discord::model::ChannelKind) -> &'static str {
    use corvid_discord::model::ChannelKind::*;
    match kind {
        Voice => icons::VOLUME,
        Stage => icons::RADIO,
        Announcement | AnnouncementThread => icons::MEGAPHONE,
        Forum | Media => icons::MESSAGES,
        PublicThread | PrivateThread => icons::MESSAGE,
        Dm | GroupDm => icons::AT,
        _ => icons::HASH,
    }
}
