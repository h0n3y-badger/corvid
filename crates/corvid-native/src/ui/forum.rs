//! Forum / media channels: the post list (title, tags, opening message,
//! replies, last activity), newest activity first, with tag filters. A post
//! opens as a thread in the chat view.
// SPDX-License-Identifier: MIT

use crate::session::Session;
use crate::theme::pal;
use crate::ui::widgets::avatar;
use corvid_discord::model::{Id, Message};
use gpui::{div, img, prelude::*, px, Context, Entity, FontWeight, ObjectFit, ScrollHandle, SharedString, Window};
use std::collections::{HashMap, HashSet};

pub struct ForumView {
    session: Entity<Session>,
    channel: Option<Id>,
    posts: Vec<Id>,
    firsts: HashMap<Id, Message>,
    has_more: bool,
    loading: bool,
    error: Option<String>,
    tags: HashSet<Id>,
    /// "Post Guidelines" (the channel topic) expanded.
    guidelines: bool,
    scroll: ScrollHandle,
    _subs: Vec<gpui::Subscription>,
}

impl ForumView {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        let images = session.read(cx).images.clone();
        let subs = vec![cx.observe(&images, |_, _, cx| cx.notify()), cx.observe(&session, |_, _, cx| cx.notify())];
        ForumView { session, channel: None, posts: vec![], firsts: HashMap::new(), has_more: false, loading: false, error: None, tags: HashSet::new(), guidelines: false, scroll: ScrollHandle::new(), _subs: subs }
    }

    pub fn channel(&self) -> Option<Id> {
        self.channel
    }

    pub fn set_channel(&mut self, channel: Id, cx: &mut Context<Self>) {
        if self.channel == Some(channel) {
            return;
        }
        self.channel = Some(channel);
        self.posts.clear();
        self.firsts.clear();
        self.tags.clear();
        self.error = None;
        self.has_more = false;
        self.scroll = ScrollHandle::new();
        self.load(cx);
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(ch) = self.channel else { return };
        if self.loading {
            return;
        }
        let backend = self.session.read(cx).backend.clone();
        self.loading = true;
        let offset = self.posts.len() as u32;
        let this = cx.entity().downgrade();
        backend.forum_posts(cx, ch, offset, Box::new(move |res, cx| {
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                if this.channel != Some(ch) {
                    return;
                }
                match res {
                    Ok(page) => {
                        // Active posts (from the gateway) the search may not
                        // have returned yet go first on the first page.
                        if offset == 0 {
                            let active = this.session.read(cx).store().active_threads(ch);
                            for a in active {
                                if !page.posts.contains(&a) {
                                    this.posts.push(a);
                                }
                            }
                        }
                        for p in page.posts {
                            if !this.posts.contains(&p) {
                                this.posts.push(p);
                            }
                        }
                        this.firsts.extend(page.first_messages);
                        this.has_more = page.has_more;
                    }
                    Err(e) => this.error = Some(e.to_string()),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn open(&mut self, post: Id, cx: &mut Context<Self>) {
        self.session.update(cx, |s, cx| s.select_channel(post, cx));
    }
}

/// One line of the opening message: markdown markers and newlines flattened.
fn preview(m: &Message) -> String {
    let flat: String = m.content.split_whitespace().collect::<Vec<_>>().join(" ");
    let flat = flat.replace(['*', '_', '`', '~'], "").replace("||", "");
    let mut out: String = flat.chars().take(180).collect();
    if flat.chars().count() > 180 {
        out.push('…');
    }
    out
}

fn thumb(m: &Message) -> Option<String> {
    let a = m.attachments.iter().find(|a| a.content_type.as_deref().is_some_and(|t| t.starts_with("image/")))?;
    let sep = if a.proxy_url.contains('?') { '&' } else { '?' };
    Some(format!("{}{sep}width=144&height=144", a.proxy_url))
}

impl Render for ForumView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mono = gpui_component::ActiveTheme::theme(&**cx).mono_font_family.clone();
        let p = pal(cx);
        let Some(ch) = self.channel else { return div().size_full().into_any_element() };
        let session = self.session.read(cx);
        let s = session.store();
        let Some(chan) = s.channels.get(&ch).cloned() else { return div().size_full().into_any_element() };
        let guild = chan.guild_id;
        let now = crate::fmt::now_ms();
        let images = session.images.read(cx);

        // Header: the topic's first line; the whole thing (forum rules,
        // usually) as a collapsible "Post Guidelines" box.
        let topic = chan.topic.clone().filter(|t| !t.trim().is_empty());
        let topic_line = topic.as_ref().map(|t| SharedString::from(t.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_owned()));
        let guidelines = topic.filter(|_| self.guidelines).map(|t| {
            let parsed = session.md.text(&t);
            let revealed = HashSet::new();
            let ctx = crate::md::MdCtx {
                store: &s,
                guild,
                pal: p,
                images,
                h24: false,
                font_size: 14.,
                mono: mono.clone(),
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
                animate: false,
                sel: None,
            };
            div()
                .mx(px(16.))
                .mb(px(12.))
                .p(px(12.))
                .rounded(px(8.))
                .bg(p.panel)
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(div().text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(p.text_muted).child("POST GUIDELINES"))
                .child(crate::md::render(&parsed.blocks, &ctx, false))
        });

        let tag_bar = (!chan.available_tags.is_empty()).then(|| {
            let mut row = div().flex().flex_row().flex_wrap().gap(px(6.)).px(px(16.)).pb(px(8.));
            for t in &chan.available_tags {
                let on = self.tags.contains(&t.id);
                let id = t.id;
                let label: SharedString = match &t.emoji_name {
                    Some(e) if t.emoji_id.is_none() => format!("{e} {}", t.name).into(),
                    _ => t.name.clone().into(),
                };
                row = row.child(
                    div()
                        .id(SharedString::from(format!("tag-{id}")))
                        .px(px(10.))
                        .py(px(3.))
                        .rounded_full()
                        .text_size(px(12.))
                        .border_1()
                        .border_color(if on { p.accent } else { p.divider })
                        .bg(if on { p.accent.opacity(0.2) } else { p.input })
                        .text_color(if on { p.text } else { p.text_muted })
                        .cursor_pointer()
                        .hover(|d| d.bg(p.hover))
                        .child(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.tags.remove(&id) {
                                this.tags.insert(id);
                            }
                            cx.notify();
                        })),
                );
            }
            row
        });

        let mut list = div().flex().flex_col().gap(px(8.)).px(px(16.)).pb(px(16.));
        let mut shown = 0;
        for &post in &self.posts {
            let Some(c) = s.channels.get(&post) else { continue };
            if !self.tags.is_empty() && !c.applied_tags.iter().any(|t| self.tags.contains(t)) {
                continue;
            }
            shown += 1;
            let first = self.firsts.get(&post);
            let author = c.owner_id.or(first.map(|m| m.author.id));
            // The member list may not have the author: fall back to the
            // opening message's author, never a raw id.
            let author_user = author.and_then(|a| s.users.get(&a).cloned()).or_else(|| first.map(|m| m.author.clone()));
            let author_name = match author {
                Some(a) if s.users.contains_key(&a) => s.display_name(guild, a),
                _ => author_user.as_ref().map(|u| u.display_name().to_owned()).unwrap_or_default(),
            };
            let replies = c.message_count.unwrap_or(0);
            let last = c.last_message_id.unwrap_or(c.id).timestamp_ms() as i64;
            let archived = c.thread_metadata.as_ref().is_some_and(|m| m.archived);
            let locked = c.thread_metadata.as_ref().is_some_and(|m| m.locked);
            let tags: Vec<SharedString> =
                c.applied_tags.iter().filter_map(|t| chan.available_tags.iter().find(|x| x.id == *t)).map(|t| SharedString::from(t.name.clone())).collect();
            let thumb_el = first.and_then(thumb).and_then(|u| images.get(&u)).map(|l| {
                img(images.frame(&l, false)).size(px(72.)).rounded(px(6.)).flex_none().object_fit(ObjectFit::Cover).into_any_element()
            });
            let unread = s.is_unread(post);
            list = list.child(
                div()
                    .id(SharedString::from(format!("post-{post}")))
                    .flex()
                    .flex_row()
                    .gap(px(12.))
                    .p(px(12.))
                    .rounded(px(8.))
                    .bg(p.panel)
                    .cursor_pointer()
                    .hover(|d| d.bg(p.hover))
                    .on_click(cx.listener(move |this, _, _, cx| this.open(post, cx)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap(px(4.))
                            .when(!tags.is_empty(), |d| {
                                d.child(div().flex().flex_row().flex_wrap().gap(px(4.)).children(tags.into_iter().map(|t| {
                                    div().px(px(6.)).py(px(1.)).rounded(px(4.)).bg(p.input).text_size(px(11.)).text_color(p.text_muted).child(t)
                                })))
                            })
                            .child(
                                div()
                                    .text_size(px(16.))
                                    .font_weight(if unread { FontWeight::BOLD } else { FontWeight::SEMIBOLD })
                                    .text_color(p.text)
                                    .truncate()
                                    .child(SharedString::from(c.name.clone().unwrap_or_default())),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .min_w_0()
                                    .text_size(px(13.))
                                    .text_color(p.text_muted)
                                    .when_some(author_user.as_ref(), |d, u| d.child(avatar(images, &p, u, 16., None, p.panel, false)))
                                    .when(!author_name.is_empty(), |d| d.child(div().flex_none().font_weight(FontWeight::MEDIUM).text_color(p.text).child(SharedString::from(format!("{author_name}:")))))
                                    .child(div().flex_1().min_w_0().truncate().child(SharedString::from(first.map(preview).unwrap_or_default()))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(10.))
                                    .text_size(px(12.))
                                    .text_color(p.text_faint)
                                    .child(SharedString::from(format!("{replies} {}", if replies == 1 { "message" } else { "messages" })))
                                    .child(SharedString::from(crate::fmt::relative(last, now)))
                                    .when(archived, |d| d.child("archived"))
                                    .when(locked, |d| d.child("locked")),
                            ),
                    )
                    .children(thumb_el),
            );
        }
        if shown == 0 && !self.loading {
            let msg = if let Some(e) = &self.error {
                format!("Couldn't load posts: {e}")
            } else if self.tags.is_empty() {
                "No posts yet.".into()
            } else {
                "No posts with these tags.".into()
            };
            list = list.child(div().py(px(40.)).flex().justify_center().text_color(p.text_muted).child(SharedString::from(msg)));
        }
        if self.loading {
            list = list.child(div().py(px(16.)).flex().justify_center().text_color(p.text_faint).child("Loading posts…"));
        } else if self.has_more {
            list = list.child(
                div()
                    .id("forum-more")
                    .py(px(10.))
                    .flex()
                    .justify_center()
                    .rounded(px(8.))
                    .text_color(p.accent)
                    .cursor_pointer()
                    .hover(|d| d.bg(p.hover))
                    .child("Load more posts")
                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
            );
        }

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(p.chat)
            .child(
                div()
                    .h(px(48.))
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .px(px(16.))
                    .border_b_1()
                    .border_color(p.divider)
                    .child(crate::icons::icon(crate::ui::widgets::channel_icon(chan.kind), 20., p.text_faint))
                    .child(div().font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(SharedString::from(chan.name.clone().unwrap_or_default())))
                    .when_some(topic_line, |d, t| {
                        d.child(div().w(px(1.)).h(px(20.)).bg(p.divider)).child(
                            div()
                                .id("forum-topic")
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.))
                                .text_color(p.text_muted)
                                .cursor_pointer()
                                .hover(|d| d.text_color(p.text))
                                .child(t)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.guidelines = !this.guidelines;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .id("forum-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .pt(px(12.))
                    .children(guidelines)
                    .children(tag_bar)
                    .child(list),
            )
            .into_any_element()
    }
}
