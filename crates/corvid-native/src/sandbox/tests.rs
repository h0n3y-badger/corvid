//! Sandbox tests: the fake server on its own, then every action through the
//! real UI session (headless window), and the no-network guarantee.
// SPDX-License-Identifier: MIT

use super::chatter::{self, MsgKind};
use super::seed::{self, CH_SCROLL};
use super::server::{Server, PAGE};
use super::{persist, script, Sandbox};
use crate::backend::BackendRc;
use crate::demo::{CH_DEV, CH_GENERAL, CH_OFFTOPIC, G_MAIN};
use crate::shots::{demo, Demo};
use corvid_discord::model::*;
use corvid_discord::{Event, SendMessage, Store};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

const ALICE: Id = Id(101);
const BRAM: Id = Id(102);

fn world() -> (Store, Server) {
    let (s, _, srv) = seed::build();
    (s, srv)
}

// ---- the server alone -----------------------------------------------------

#[test]
fn server_pages_merge_like_rest() {
    let (mut s, mut srv) = world();
    // Not loaded: the newest page.
    srv.load_latest(&mut s, CH_SCROLL);
    let w = &s.messages[&CH_SCROLL];
    assert_eq!(w.messages.len(), PAGE);
    assert!(w.has_more_before && !w.has_more_after);
    assert_eq!(w.messages.back().unwrap().id, srv.nth(CH_SCROLL, seed::SCROLL_COUNT - 1).unwrap());
    // Older.
    let first = w.messages.front().unwrap().id;
    srv.load_before(&mut s, CH_SCROLL, first);
    assert_eq!(s.messages[&CH_SCROLL].messages.len(), 2 * PAGE);
    // Around an old message: a detached window.
    let target = srv.nth(CH_SCROLL, 1000).unwrap();
    srv.load_around(&mut s, CH_SCROLL, target);
    let w = &s.messages[&CH_SCROLL];
    assert!(w.has_more_after && w.has_more_before);
    assert!(w.messages.iter().any(|m| m.id == target));
    // load_newer until the present.
    let mut pages = 0;
    while s.messages[&CH_SCROLL].has_more_after {
        let after = s.messages[&CH_SCROLL].messages.back().unwrap().id;
        srv.load_after(&mut s, CH_SCROLL, after);
        pages += 1;
        assert!(pages < 200, "load_newer never reached the present");
    }
    let w = &s.messages[&CH_SCROLL];
    assert_eq!(w.messages.back().unwrap().id, srv.nth(CH_SCROLL, seed::SCROLL_COUNT - 1).unwrap());
    assert!(w.messages.len() <= corvid_discord::store::MAX_MESSAGES_PER_CHANNEL);
    assert!(w.messages.iter().zip(w.messages.iter().skip(1)).all(|(a, b)| a.id < b.id), "window stays sorted");
}

#[test]
fn server_incoming_events_go_through_the_dispatcher() {
    let (mut s, mut srv) = world();
    let me = s.me.id;
    srv.set_focused(Some(CH_DEV));
    let before = s.mention_count(CH_OFFTOPIC);
    // A mention elsewhere: badge + Mentioned event.
    let ev = chatter::inject(&mut srv, &mut s, CH_OFFTOPIC, ALICE, MsgKind::Mention, Some("look"));
    assert!(ev.iter().any(|e| matches!(e, Event::Mentioned { channel, .. } if *channel == CH_OFFTOPIC)));
    assert_eq!(s.mention_count(CH_OFFTOPIC), before + 1);
    let m = s.messages[&CH_OFFTOPIC].messages.back().unwrap().clone();
    assert!(m.mentions_user(me));
    // Typing, then the author's message clears it.
    srv.typing(&mut s, CH_OFFTOPIC, BRAM);
    assert!(s.typing[&CH_OFFTOPIC].contains_key(&BRAM));
    chatter::inject(&mut srv, &mut s, CH_OFFTOPIC, BRAM, MsgKind::Text, Some("hi"));
    assert!(!s.typing[&CH_OFFTOPIC].contains_key(&BRAM));
    // Edit + delete by someone else, with the logger on.
    srv.set_log_deletes(true);
    let id = s.messages[&CH_OFFTOPIC].messages.back().unwrap().id;
    srv.edit(&mut s, CH_OFFTOPIC, id, "hi (edited)");
    let m = s.messages[&CH_OFFTOPIC].messages.iter().find(|m| m.id == id).unwrap();
    assert_eq!(m.content, "hi (edited)");
    assert_eq!(m.local.edits.len(), 1, "MessageLogger kept the old text");
    srv.delete(&mut s, CH_OFFTOPIC, id);
    assert!(s.messages[&CH_OFFTOPIC].messages.iter().find(|m| m.id == id).unwrap().local.deleted_at.is_some());
    assert!(srv.message(CH_OFFTOPIC, id).is_none(), "gone server-side");
    // Reactions count per user.
    let tid = m_id(&s);
    srv.react(&mut s, CH_OFFTOPIC, tid, ALICE, &uni("x"), true);
    srv.react(&mut s, CH_OFFTOPIC, tid, BRAM, &uni("x"), true);
    let r = &s.messages[&CH_OFFTOPIC].messages.iter().find(|m| m.id == tid).unwrap().reactions;
    assert_eq!(r.iter().find(|r| r.emoji.name.as_deref() == Some("x")).unwrap().count, 2);
}

fn m_id(s: &Store) -> Id {
    s.messages[&CH_OFFTOPIC].messages.iter().rev().find(|m| m.local.deleted_at.is_none()).unwrap().id
}

fn uni(e: &str) -> Emoji {
    Emoji { name: Some(e.into()), ..Default::default() }
}

/// Found with the sandbox: a load_newer response that arrives after "Jump to
/// present" replaced the window must be dropped as stale, not re-detach the
/// present window (`apply_newer` checks the `after` it was asked for).
#[test]
fn stale_load_newer_redetaches() {
    let (mut s, mut srv) = world();
    let target = srv.nth(CH_SCROLL, 1000).unwrap();
    srv.load_around(&mut s, CH_SCROLL, target);
    let stale_after = s.messages[&CH_SCROLL].messages.back().unwrap().id;
    srv.load_latest(&mut s, CH_SCROLL); // Jump to present lands first
    assert!(!s.messages[&CH_SCROLL].has_more_after);
    srv.load_after(&mut s, CH_SCROLL, stale_after); // the older request lands last
    assert!(!s.messages[&CH_SCROLL].has_more_after, "a stale page re-detached the present window");
}

#[test]
fn server_disconnect_queues_and_replays() {
    let (mut s, mut srv) = world();
    let n = s.messages[&CH_DEV].messages.len();
    srv.disconnect();
    chatter::inject(&mut srv, &mut s, CH_DEV, ALICE, MsgKind::Text, Some("while away"));
    assert_eq!(s.messages[&CH_DEV].messages.len(), n, "nothing arrives while disconnected");
    assert_eq!(srv.queued(), 1);
    let ev = srv.reconnect(&mut s);
    assert!(ev.iter().any(|e| matches!(e, Event::Connection(corvid_discord::ConnectionState::Connected))));
    assert_eq!(s.messages[&CH_DEV].messages.len(), n + 1);
}

#[test]
fn server_search_covers_unloaded_history() {
    let (s, srv) = world();
    // "(older #" exists only in server-side #general history.
    let r = srv.search(&s, Some(G_MAIN), None, "(older #");
    assert!(!r.is_empty());
    assert!(r.len() <= 25);
    assert!(r.windows(2).all(|w| w[0].id > w[1].id), "newest first");
    assert!(r.iter().all(|m| !s.messages[&CH_GENERAL].messages.iter().any(|x| x.id == m.id)));
    assert!(srv.search(&s, Some(G_MAIN), None, "[#4999]").iter().any(|m| m.channel_id == CH_SCROLL));
}

#[test]
fn server_profile_has_mutuals() {
    let (s, srv) = world();
    let v = srv.profile(&s, ALICE, Some(G_MAIN));
    assert!(v["mutual_guilds"].as_array().is_some_and(|a| a.len() >= 2), "{v}");
    assert!(v["mutual_friends"].as_array().is_some_and(|a| !a.is_empty()), "{v}");
    assert!(v["user_profile"]["bio"].as_str().is_some_and(|b| !b.is_empty()));
    assert!(v["guild_member"]["roles"].is_array());
}

#[test]
fn chatter_ticks_do_things() {
    let (mut s, mut srv) = world();
    srv.chatter.on = true;
    srv.chatter.mention_pct = 50;
    let total: usize = (0..300).map(|_| chatter::tick(&mut srv, &mut s).len()).sum();
    assert!(total > 100, "chatter produced {total} events");
}

#[test]
fn persistence_round_trip() {
    let (mut s, mut srv) = world();
    let (g, _) = srv.create_guild(&mut s, "Saved Server");
    let (u, _) = srv.create_user(&mut s, "Saved User");
    let bytes = persist::to_json(&s, &srv);
    let (s2, srv2) = persist::from_json(&bytes).unwrap();
    assert_eq!(s2.guilds[&g].name, "Saved Server");
    assert_eq!(s2.users[&u].global_name.as_deref(), Some("Saved User"));
    assert_eq!(srv2.count(CH_SCROLL), seed::SCROLL_COUNT);
    assert_eq!(srv2.history[&CH_GENERAL].len(), srv.history[&CH_GENERAL].len());
    assert!(s2.messages.is_empty(), "windows load on demand after a restore");
    assert_eq!(s2.relationships.len(), s.relationships.len());
    assert_eq!(s2.read_states.len(), s.read_states.len());
    assert!(s2.members[&g].contains_key(&s2.me.id));
}

// ---- through the UI session ---------------------------------------------------

fn backend(d: &mut Demo) -> BackendRc {
    let s = d.session.clone();
    d.cx.update(|cx| s.read(cx).backend.clone())
}

fn sandbox(d: &mut Demo) -> Rc<Sandbox> {
    backend(d).sandbox_ref().cloned().expect("sandbox backend")
}

fn wait(d: &mut Demo, ms: u64) {
    d.cx.advance_clock(Duration::from_millis(ms));
    d.cx.run_until_parked();
}

fn exec(d: &mut Demo, line: &str) -> Result<String, String> {
    let s = d.session.clone();
    let r = d.cx.update(|cx| script::exec(&s, line, cx));
    d.cx.run_until_parked();
    r
}

#[test]
fn sandbox_send_reply_attachment_and_auto_reply() {
    let mut d = demo(false);
    d.select(CH_DEV);
    let b = backend(&mut d);
    let target = d.messages(CH_DEV).last().unwrap().id;
    let png = {
        let img = image::RgbaImage::from_pixel(64, 32, image::Rgba([200, 100, 50, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    };
    let msg = SendMessage {
        content: "with a file".into(),
        reply_to: Some(target),
        reply_ping: true,
        uploads: vec![corvid_discord::Upload { filename: "pic.png".into(), bytes: png.into(), content_type: Some("image/png".into()), spoiler: false, description: None }],
        ..Default::default()
    };
    d.cx.update(|cx| b.send(cx, CH_DEV, msg));
    assert!(d.messages(CH_DEV).last().unwrap().local.pending);
    wait(&mut d, 400);
    let mine = d.messages(CH_DEV).into_iter().rev().find(|m| m.content == "with a file").unwrap();
    assert!(!mine.local.pending);
    assert_eq!(mine.message_reference.as_ref().and_then(|r| r.message_id), Some(target));
    assert!(mine.referenced_message.is_some());
    assert_eq!(mine.attachments[0].width, Some(64));
    assert!(super::blobs::get(&mine.attachments[0].proxy_url).is_some(), "uploaded bytes kept for the image loader");
    assert!(sandbox(&mut d).srv.borrow().message(CH_DEV, mine.id).is_some(), "server has it");
    // Auto-reply: typing, then a message.
    wait(&mut d, 700);
    assert!(d.cx.update(|cx| d.session.read(cx).store().typing.get(&CH_DEV).is_some_and(|t| !t.is_empty())));
    wait(&mut d, 2300);
    assert_ne!(d.messages(CH_DEV).last().unwrap().author.id, mine.author.id, "someone answered");
}

#[test]
fn sandbox_edit_delete_react_pin() {
    let mut d = demo(false);
    d.cx.update(|cx| cx.global_mut::<crate::settings::UiSettings>().message_logger = true);
    d.select(CH_DEV);
    let b = backend(&mut d);
    d.cx.update(|cx| b.send(cx, CH_DEV, SendMessage { content: "original".into(), ..Default::default() }));
    wait(&mut d, 400);
    let id = d.messages(CH_DEV).into_iter().rev().find(|m| m.content == "original").unwrap().id;
    // Edit.
    d.cx.update(|cx| b.edit(cx, CH_DEV, id, "changed".into()));
    wait(&mut d, 400);
    let m = d.messages(CH_DEV).into_iter().find(|m| m.id == id).unwrap();
    assert_eq!(m.content, "changed");
    assert!(m.edited_timestamp.is_some());
    assert_eq!(m.local.edits.len(), 1);
    // React on, react off.
    let e = uni("\u{1F44D}");
    d.cx.update(|cx| b.toggle_reaction(cx, CH_DEV, id, e.clone()));
    wait(&mut d, 400);
    let r = d.messages(CH_DEV).into_iter().find(|m| m.id == id).unwrap().reactions;
    assert!(r.iter().any(|r| r.me && r.count == 1));
    d.cx.update(|cx| b.toggle_reaction(cx, CH_DEV, id, e));
    wait(&mut d, 400);
    assert!(d.messages(CH_DEV).into_iter().find(|m| m.id == id).unwrap().reactions.is_empty());
    // Pin, and the pins list sees it.
    d.cx.update(|cx| b.pin(cx, CH_DEV, id, true));
    wait(&mut d, 400);
    assert!(d.messages(CH_DEV).into_iter().find(|m| m.id == id).unwrap().pinned);
    let pins: Rc<RefCell<Option<Vec<Message>>>> = Rc::default();
    let p2 = pins.clone();
    d.cx.update(|cx| b.pinned_messages(cx, CH_DEV, Box::new(move |r, _| *p2.borrow_mut() = r.ok())));
    wait(&mut d, 400);
    assert!(pins.borrow().as_ref().unwrap().iter().any(|m| m.id == id));
    // Delete (own message, logger on: kept as deleted, like Live's dispatcher).
    d.cx.update(|cx| b.delete(cx, CH_DEV, id));
    wait(&mut d, 400);
    assert!(sandbox(&mut d).srv.borrow().message(CH_DEV, id).is_none());
    assert!(d.messages(CH_DEV).into_iter().find(|m| m.id == id).is_none_or(|m| m.local.deleted_at.is_some()));
    // Remove Message History clears the logged copy.
    d.cx.update(|cx| b.remove_history(cx, CH_DEV, id));
    assert!(!d.messages(CH_DEV).iter().any(|m| m.id == id));
}

#[test]
fn sandbox_search_profile_forward_dm() {
    let mut d = demo(false);
    d.select(CH_GENERAL);
    let b = backend(&mut d);
    // Search.
    let found: Rc<RefCell<Vec<Message>>> = Rc::default();
    let f2 = found.clone();
    d.cx.update(|cx| b.search(cx, Some(G_MAIN), None, "[#4321]".into(), Box::new(move |r, _| *f2.borrow_mut() = r.unwrap())));
    wait(&mut d, 400);
    assert!(found.borrow().iter().any(|m| m.channel_id == CH_SCROLL && m.content.starts_with("[#4321]")));
    // Profile.
    let prof: Rc<RefCell<Option<serde_json::Value>>> = Rc::default();
    let p2 = prof.clone();
    d.cx.update(|cx| b.user_profile(cx, ALICE, Some(G_MAIN), Box::new(move |r, _| *p2.borrow_mut() = r.ok())));
    wait(&mut d, 400);
    let v = prof.borrow().clone().unwrap();
    assert!(!v["mutual_guilds"].as_array().unwrap().is_empty());
    assert!(!v["mutual_friends"].as_array().unwrap().is_empty());
    // Forward a #general message to #dev with a comment.
    let src = d.messages(CH_GENERAL).iter().rev().find(|m| !m.content.is_empty() && !m.local.pending && !m.local.failed && m.local.deleted_at.is_none()).unwrap().clone();
    let done: Rc<RefCell<Option<Result<(), String>>>> = Rc::default();
    let d2 = done.clone();
    d.cx.update(|cx| b.forward(cx, vec![CH_DEV], CH_GENERAL, src.id, Some("fyi".into()), Box::new(move |r, _| *d2.borrow_mut() = Some(r))));
    wait(&mut d, 400);
    assert_eq!(*done.borrow(), Some(Ok(())));
    wait(&mut d, 400);
    let dev = d.messages(CH_DEV);
    assert!(dev.iter().any(|m| m.message_reference.as_ref().is_some_and(|r| r.kind == 1) && m.message_snapshots[0].message.content == src.content));
    assert!(dev.iter().any(|m| m.content == "fyi"));
    // A DM with someone we have none with.
    let s = d.session.clone();
    let who = d.cx.update(|cx| {
        let st = s.read(cx).store();
        st.users.keys().copied().filter(|u| u.0 > 101 && u.0 < 120).find(|u| !st.private_channels.iter().any(|c| st.channels[c].recipient_ids == [*u])).unwrap()
    });
    let opened: Rc<RefCell<Option<Id>>> = Rc::default();
    let o2 = opened.clone();
    d.cx.update(|cx| b.open_dm(cx, who, move |c, _| *o2.borrow_mut() = Some(c)));
    let c = opened.borrow().unwrap();
    assert!(d.cx.update(|cx| s.read(cx).store().channels.get(&c).is_some_and(|ch| ch.kind == ChannelKind::Dm && ch.recipient_ids == [who])));
}

#[test]
fn sandbox_history_paging_and_load_newer_in_the_ui() {
    let mut d = demo(false);
    d.select(CH_SCROLL);
    wait(&mut d, 400);
    assert_eq!(d.messages(CH_SCROLL).len(), PAGE, "newest page loaded on open");
    let b = backend(&mut d);
    // Jump far back (as a search result / reply click does).
    let target = sandbox(&mut d).srv.borrow().nth(CH_SCROLL, 300).unwrap();
    let s = d.session.clone();
    d.cx.update(|cx| s.update(cx, |s, cx| s.jump_to(CH_SCROLL, target, cx)));
    wait(&mut d, 400);
    assert!(b.is_detached(CH_SCROLL));
    assert!(d.messages(CH_SCROLL).iter().any(|m| m.id == target));
    // Scroll down: load_newer, page after page.
    let len = d.messages(CH_SCROLL).len();
    d.cx.update(|cx| b.load_newer(cx, CH_SCROLL));
    wait(&mut d, 400);
    assert!(d.messages(CH_SCROLL).len() > len, "load_newer appended");
    // Jump to present replaces the window with the newest page.
    // A load_newer that was in flight lands after the present page and
    // marks the window detached again (see stale_load_newer_redetaches);
    // the next load_newer from the tail heals it, so give it a round trip.
    d.cx.update(|cx| b.jump_to_present(cx, CH_SCROLL));
    wait(&mut d, 400);
    wait(&mut d, 400);
    wait(&mut d, 400);
    assert!(!b.is_detached(CH_SCROLL));
    assert!(d.messages(CH_SCROLL).last().unwrap().content.starts_with(&format!("[#{}]", seed::SCROLL_COUNT - 1)));
    // Older pages.
    let first = d.messages(CH_SCROLL)[0].id;
    d.cx.update(|cx| b.load_messages(cx, CH_SCROLL, Some(first)));
    wait(&mut d, 400);
    assert_eq!(d.messages(CH_SCROLL).len(), 2 * PAGE);
}

#[test]
fn sandbox_script_commands() {
    let mut d = demo(false);
    d.select(CH_GENERAL);
    assert!(exec(&mut d, "help").unwrap().contains("burst"));
    exec(&mut d, "post #off-topic alice hey @me look").unwrap();
    let last = d.messages(CH_OFFTOPIC).last().unwrap().clone();
    assert!(last.content.contains("<@100>"));
    assert_eq!(last.author.id, ALICE);
    let n = d.messages(CH_GENERAL).len();
    exec(&mut d, "burst here 40").unwrap();
    assert_eq!(d.messages(CH_GENERAL).len(), n + 40);
    for k in MsgKind::ALL {
        exec(&mut d, &format!("inject #dev bram {}", k.name())).unwrap();
    }
    exec(&mut d, "server Script Server").unwrap();
    let g = d.cx.update(|cx| d.session.read(cx).nav.guild).unwrap();
    assert!(d.cx.update(|cx| d.session.read(cx).store().guilds[&g].name == "Script Server"));
    exec(&mut d, "channel new-room text").unwrap();
    exec(&mut d, "channel hangout voice").unwrap();
    exec(&mut d, "channel questions forum").unwrap();
    exec(&mut d, "user Zed Tester").unwrap();
    exec(&mut d, "dm zedtester").unwrap();
    exec(&mut d, "thread #dev kai Scripted thread title").unwrap();
    exec(&mut d, "voice alice #lounge").unwrap();
    exec(&mut d, "presence alice dnd busy busy").unwrap();
    exec(&mut d, "typing #dev alice").unwrap();
    exec(&mut d, "react #dev alice \u{1F525}").unwrap();
    exec(&mut d, "edit #dev bram now edited").unwrap();
    exec(&mut d, "delete #dev bram").unwrap();
    exec(&mut d, "chatter on 20/s").unwrap();
    assert!(sandbox(&mut d).srv.borrow().chatter.on);
    wait(&mut d, 1000);
    exec(&mut d, "chatter off").unwrap();
    exec(&mut d, "jump #scroll-test 2500").unwrap();
    wait(&mut d, 400);
    assert!(d.messages(CH_SCROLL).iter().any(|m| m.content.starts_with("[#2500]")));
    exec(&mut d, "disconnect").unwrap();
    exec(&mut d, "post #dev alice queued").unwrap();
    assert!(!d.messages(CH_DEV).iter().any(|m| m.content == "queued"));
    exec(&mut d, "reconnect").unwrap();
    assert!(d.messages(CH_DEV).iter().any(|m| m.content == "queued"));
    assert!(exec(&mut d, "status").unwrap().contains("connected"));
    assert!(exec(&mut d, "frobnicate").is_err());
    exec(&mut d, "reset").unwrap();
    wait(&mut d, 100);
    assert!(d.cx.update(|cx| !d.session.read(cx).store().guilds.values().any(|g| g.name == "Script Server")));
}

#[test]
fn debug_panel_toggles_with_f12() {
    let mut d = demo(false);
    d.keys("f12");
    assert!(d.cx.update(|cx| d.main.read(cx).debug_panel_open()));
    d.keys("f12");
    assert!(!d.cx.update(|cx| d.main.read(cx).debug_panel_open()));
}

/// The guarantee: the sandbox never builds a Client, never touches the
/// network or the token store. `corvid_discord::offline` is entered by the
/// sandbox backend and refuses (and counts) any such attempt process-wide;
/// after driving every kind of action, nothing was even attempted.
#[test]
fn sandbox_never_reaches_discord_or_the_token_store() {
    let mut d = demo(false);
    assert!(corvid_discord::offline::active(), "the sandbox locks the process offline");
    let b = backend(&mut d);
    assert!(b.client().is_none());
    assert!(b.is_demo());
    // Exercise the paths that would talk to Discord in Live.
    d.select(CH_SCROLL);
    wait(&mut d, 400);
    let s = d.session.clone();
    d.cx.update(|cx| {
        b.send(cx, CH_DEV, SendMessage { content: "x".into(), ..Default::default() });
        b.ack(cx, CH_OFFTOPIC);
        b.ring(cx, crate::demo::DM_ALICE);
        b.start_typing(cx, CH_DEV);
        b.set_status(Status::Idle);
        b.focus_channel(Some(G_MAIN), CH_DEV);
        b.member_list_range(G_MAIN, CH_DEV, 0);
        b.request_members(G_MAIN, vec![ALICE]);
        b.user_profile(cx, BRAM, None, Box::new(|_, _| {}));
        b.forum_posts(cx, crate::demo::CH_FORUM, 0, Box::new(|_, _| {}));
        b.logout(cx);
        s.update(cx, |s, cx| s.join_voice(Some(G_MAIN), crate::demo::CH_LOUNGE, cx));
    });
    wait(&mut d, 4000);
    exec(&mut d, "chatter on 50/s").unwrap();
    wait(&mut d, 2000);
    exec(&mut d, "chatter off").unwrap();
    assert_eq!(corvid_discord::offline::violations(), 0, "something tried to reach Discord or the token store");
}

/// A sandbox app (as `--demo-login` starts it) logs in through the
/// simulated flow and lands in the sandbox, never a live client.
#[test]
fn sandbox_app_never_starts_live() {
    use gpui::AppContext as _;
    let mut d = demo(false);
    let cfg = crate::app::AppConfig { demo: true, data_dir: std::env::temp_dir().join("corvid-sandbox-test"), proxy: String::new(), backend_ready: false, demo_login: false, sandbox: None };
    let _ = d.cx.open_window(gpui::size(gpui::px(800.), gpui::px(600.)), |window, cx| {
        let v = cx.new(|cx| crate::app::CorvidApp::new(cfg, window, cx));
        cx.new(|cx| gpui_component::Root::new(v, window, cx))
    });
    d.cx.run_until_parked();
    assert_eq!(corvid_discord::offline::violations(), 0);
}

// ---- DM calls -------------------------------------------------------------------

use crate::demo::{DM_ALICE, DM_GROUP};

const ME: Id = crate::demo::ME;
const CASS: Id = Id(103);

#[test]
fn server_dm_call_lifecycle() {
    let (mut s, mut srv) = world();
    // Alice calls: the call exists with her in it, ringing us.
    let ev = srv.call_incoming(&mut s, DM_ALICE, ALICE);
    assert!(ev.contains(&Event::CallChanged { channel: DM_ALICE }));
    assert_eq!(s.incoming_calls(), vec![DM_ALICE]);
    assert_eq!(s.voice_members(DM_ALICE).len(), 1);
    // Declining is recorded and stops ringing us; the call goes on.
    srv.call_stop_ringing(&mut s, DM_ALICE, &[ME], true);
    assert_eq!(srv.stop_ringing_log, vec![(DM_ALICE, vec![ME])]);
    assert!(s.incoming_calls().is_empty());
    assert!(s.call(DM_ALICE).is_some());
    // We join after all; she leaves; we leave: the call ends.
    srv.voice(&mut s, ME, None, Some(DM_ALICE), false, false);
    srv.voice(&mut s, ALICE, None, None, false, false);
    assert!(s.calls.contains_key(&DM_ALICE), "we're still in it");
    srv.voice(&mut s, ME, None, None, false, false);
    assert!(!s.calls.contains_key(&DM_ALICE), "last one out ends the call");
    // Our own call in the group: created when we join, then rung.
    srv.voice(&mut s, ME, None, Some(DM_GROUP), false, false);
    assert!(s.calls[&DM_GROUP].ringing.is_empty());
    let (rung, _) = srv.call_ring(&mut s, DM_GROUP, None);
    assert_eq!(rung.len(), 3);
    assert_eq!(s.calls[&DM_GROUP].ringing.len(), 3);
    assert!(s.incoming_calls().is_empty(), "our own call doesn't ring us");
    // A rung user joining stops their ringing.
    srv.voice(&mut s, CASS, None, Some(DM_GROUP), false, false);
    assert!(!s.calls[&DM_GROUP].is_ringing(CASS));
    // No call, nothing to ring.
    assert!(srv.call_ring(&mut s, DM_ALICE, None).0.is_empty());
}

fn incoming(d: &mut Demo) -> Option<Id> {
    let s = d.session.clone();
    d.cx.update(|cx| s.read(cx).incoming_call())
}

fn probe(d: &mut Demo, id: &str) -> Option<gpui::Bounds<gpui::Pixels>> {
    d.settle();
    let m = d.main.clone();
    d.cx.update(|cx| m.read(cx).probe(id))
}

fn read<R>(d: &mut Demo, f: impl FnOnce(&crate::session::Session, &Store) -> R) -> R {
    let s = d.session.clone();
    d.cx.update(|cx| {
        let session = s.read(cx);
        let st = session.store();
        f(session, &st)
    })
}

/// `call alice` rings us: the popup shows; clicking Accept joins the call
/// and opens the DM call view; the popup goes away.
#[test]
fn incoming_call_popup_accept_opens_call_view() {
    let mut d = demo(false);
    exec(&mut d, "call alice").unwrap();
    assert_eq!(incoming(&mut d), Some(DM_ALICE));
    assert!(probe(&mut d, "incoming-decline").is_some());
    let accept = probe(&mut d, "incoming-accept").expect("the popup is painted");
    d.click(accept.center(), 1);
    wait(&mut d, 100);
    let (chan, open, nav, inside, ringing) = read(&mut d, |s, st| {
        (s.voice.channel, s.call.open, s.nav.channel, st.voice_members(DM_ALICE).iter().map(|v| v.user_id).collect::<Vec<_>>(), st.calls.get(&DM_ALICE).map(|c| c.ringing.clone()))
    });
    assert_eq!(chan, Some(DM_ALICE));
    assert!(open, "the call view opens");
    assert_eq!(nav, Some(DM_ALICE), "on the DM");
    assert!(inside.contains(&ME) && inside.contains(&ALICE));
    assert_eq!(ringing, Some(vec![]), "joining stopped ringing us");
    assert_eq!(incoming(&mut d), None);
    assert!(probe(&mut d, "incoming-accept").is_none(), "popup gone");
    // Hanging up ends it for us; the 1:1 call ends.
    let s = d.session.clone();
    d.cx.update(|cx| s.update(cx, |s, cx| s.leave_voice(cx)));
    wait(&mut d, 1000);
    assert!(read(&mut d, |_, st| !st.calls.contains_key(&DM_ALICE)));
}

/// Decline: the popup goes at once, stop-ringing reaches the server with
/// our id, the call goes on (Join Call); `hangup` ends it.
#[test]
fn incoming_call_decline_sends_stop_ringing() {
    let mut d = demo(false);
    exec(&mut d, "call alice").unwrap();
    let decline = probe(&mut d, "incoming-decline").expect("the popup is painted");
    d.click(decline.center(), 1);
    assert_eq!(incoming(&mut d), None, "hidden at once");
    assert!(probe(&mut d, "incoming-decline").is_none());
    wait(&mut d, 300);
    assert_eq!(sandbox(&mut d).srv.borrow().stop_ringing_log, vec![(DM_ALICE, vec![ME])]);
    assert!(read(&mut d, |s, st| st.call(DM_ALICE).is_some_and(|c| !c.is_ringing(ME)) && s.voice.channel.is_none()));
    exec(&mut d, "hangup").unwrap();
    wait(&mut d, 50);
    assert!(read(&mut d, |_, st| !st.calls.contains_key(&DM_ALICE)));
    // Unanswered, ringing stops by itself and the popup goes.
    exec(&mut d, "call alice").unwrap();
    assert!(probe(&mut d, "incoming-accept").is_some());
    wait(&mut d, super::INCOMING_RING_MS + 100);
    assert_eq!(incoming(&mut d), None);
    assert!(probe(&mut d, "incoming-accept").is_none());
    // The call itself ending hides the popup too.
    exec(&mut d, "hangup").unwrap();
    exec(&mut d, "call bram").unwrap();
    assert!(probe(&mut d, "incoming-accept").is_some());
    exec(&mut d, "hangup").unwrap();
    wait(&mut d, 50);
    assert!(probe(&mut d, "incoming-accept").is_none());
}

/// A group call ringing us: the popup names the group; accepted, the
/// others who haven't joined show as ringing.
#[test]
fn incoming_group_call() {
    let mut d = demo(false);
    exec(&mut d, &format!("call cass {DM_GROUP}")).unwrap();
    assert_eq!(incoming(&mut d), Some(DM_GROUP));
    let s = d.session.clone();
    d.cx.update(|cx| s.update(cx, |s, cx| s.accept_call(DM_GROUP, cx)));
    wait(&mut d, 100);
    let ringing = read(&mut d, |_, st| st.calls[&DM_GROUP].ringing.clone());
    assert_eq!(ringing.len(), 2, "the other two still ring: {ringing:?}");
    assert!(!ringing.contains(&ME));
}

/// Our call: it rings Alice ("Ringing…"), she picks up after 1.5 s. With
/// answering off the ringing times out and "Ring again" rings again.
#[test]
fn outgoing_call_rings_then_connects() {
    let mut d = demo(false);
    let s = d.session.clone();
    d.cx.update(|cx| s.update(cx, |s, cx| s.start_call(DM_ALICE, cx)));
    wait(&mut d, 300);
    let (open, ringing, inside) = read(&mut d, |s, st| (s.call.open, st.calls.get(&DM_ALICE).map(|c| c.ringing.clone()), st.voice_members(DM_ALICE).len()));
    assert!(open);
    assert_eq!(ringing, Some(vec![ALICE]), "ringing Alice");
    assert_eq!(inside, 1, "just us");
    d.settle(); // the call view renders the ringing tile
    wait(&mut d, super::RING_ANSWER_MS);
    let (ringing, inside) = read(&mut d, |_, st| (st.calls[&DM_ALICE].ringing.clone(), st.voice_members(DM_ALICE).len()));
    assert!(ringing.is_empty());
    assert_eq!(inside, 2, "Alice picked up");
    d.settle();
    // We hang up; she does too; the call ends.
    d.cx.update(|cx| s.update(cx, |s, cx| s.leave_voice(cx)));
    wait(&mut d, 1000);
    assert!(read(&mut d, |_, st| !st.calls.contains_key(&DM_ALICE)));
    // Nobody answers: ringing times out, then ring again.
    exec(&mut d, "answer off").unwrap();
    d.cx.update(|cx| s.update(cx, |s, cx| s.start_call(DM_ALICE, cx)));
    wait(&mut d, 300);
    assert_eq!(read(&mut d, |_, st| st.calls[&DM_ALICE].ringing.clone()), vec![ALICE]);
    wait(&mut d, super::RING_TIMEOUT_MS);
    assert!(read(&mut d, |_, st| st.calls[&DM_ALICE].ringing.is_empty()));
    d.settle(); // the Ring button tile
    d.cx.update(|cx| s.update(cx, |s, cx| s.ring_again(DM_ALICE, None, cx)));
    wait(&mut d, 300);
    assert_eq!(read(&mut d, |_, st| st.calls[&DM_ALICE].ringing.clone()), vec![ALICE]);
}
