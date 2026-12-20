//! The sandbox command language: one command per line, shared by the debug
//! panel's command box, the control socket and `--debug-script` files.
//!
//! Channels: `#name` (current server first, then any; spaces in thread
//! names may be written as `-`), `here` (the open channel), `@user` (the DM
//! with that user, created if needed) or a numeric id. Users: a username or
//! display name, `me`, `random`, or a numeric id. In message text, `@name`
//! and `@me` become real mentions.
// SPDX-License-Identifier: MIT

use super::chatter::{self, MsgKind};
use super::server::Server;
use super::Sandbox;
use crate::session::Session;
use corvid_discord::model::*;
use corvid_discord::Store;
use gpui::{App, Entity};
use std::rc::Rc;

pub const HELP: &str = "\
sandbox commands (debug panel, control socket, --debug-script):
  help                                this list
  status                              summary of the sandbox
  select CHAN                         open a channel (CHAN: #name, here, @user, id)
  open SERVER...                      open a server by name
  post CHAN USER TEXT...              message as USER (@name / @me in TEXT mention)
  inject CHAN USER KIND [TEXT...]     KIND: text mention image embed code long reply forward sticker emoji
  burst CHAN N                        N random messages from random users
  history CHAN N                      add N older messages before a channel's history
  typing CHAN USER                    USER starts typing
  react CHAN USER EMOJI               USER reacts to the newest message
  edit CHAN USER TEXT...              USER edits their newest message
  delete CHAN [USER]                  delete the newest message (by USER)
  presence USER STATUS [TEXT...]      STATUS: online idle dnd offline invisible
  chatter on [RATE] | off             simulated users; RATE like 2/s, 30/m or 0.5
  chatter rate RATE | mentions PCT | here | everywhere
  server NAME...                      create a server and open it
  channel NAME [text|voice|forum] [in SERVER...]   create a channel (current server)
  user NAME                           create a fake user (friend, in every server)
  dm USER[,USER...]                   open or create a DM / group DM
  thread CHAN USER TITLE...           create a thread (a post in a forum)
  voice USER CHAN | voice USER leave  a fake user joins / leaves voice
  call USER [CHAN]                    USER calls you (CHAN: a group DM; default the DM with USER)
  hangup [CHAN]                       everyone else leaves the call (default: the one ringing you)
  answer on|off                       people you ring pick up (off: ringing times out)
  calls                               ongoing calls, who rings, stop-ringing requests received
  jump CHAN N                         jump to the Nth message (0 = oldest)
  latency MS                          simulated REST round trip
  autoreply on|off                    someone answers what you send
  disconnect | reconnect              gateway drop: events queue, replay on reconnect
  save | reset                        save now / back to the seed
  wait MS                             pause (scripts and socket only)";

type R = Result<String, String>;

fn sandbox(session: &Entity<Session>, cx: &App) -> Result<Rc<Sandbox>, String> {
    session.read(cx).backend.sandbox_ref().cloned().ok_or_else(|| "not in sandbox mode".to_owned())
}

fn norm(s: &str) -> String {
    s.trim().to_lowercase().replace(' ', "-")
}

pub fn find_user(s: &Store, arg: &str) -> Option<Id> {
    let a = arg.trim_start_matches('@');
    if a == "me" {
        return Some(s.me.id);
    }
    if let Ok(n) = a.parse::<u64>()
        && s.users.contains_key(&Id(n))
    {
        return Some(Id(n));
    }
    let a = a.to_lowercase();
    let mut us: Vec<&User> = s.users.values().collect();
    us.sort_by_key(|u| u.id);
    us.iter().find(|u| u.username.to_lowercase() == a).or_else(|| us.iter().find(|u| u.global_name.as_deref().is_some_and(|g| g.to_lowercase() == a))).map(|u| u.id)
}

fn user(s: &Store, srv: &mut Server, arg: &str, ch: Option<Id>) -> Result<Id, String> {
    if matches!(arg, "random" | "*" | "any") {
        let who = ch.map(|c| chatter::speakers(s, c)).filter(|w| !w.is_empty()).unwrap_or_else(|| {
            let mut v: Vec<Id> = s.users.keys().copied().filter(|u| *u != s.me.id).collect();
            v.sort();
            v
        });
        return who.get(srv.below(who.len())).copied().ok_or_else(|| "no users".to_owned());
    }
    find_user(s, arg).ok_or_else(|| format!("no user {arg:?}"))
}

/// Resolve a channel argument. `@user` creates the DM if needed.
fn channel(sb: &Sandbox, nav: (Option<Id>, Option<Id>), arg: &str) -> Result<Id, String> {
    let (guild, current) = nav;
    if matches!(arg, "here" | ".") {
        return current.ok_or_else(|| "no channel open".to_owned());
    }
    if let Some(u) = arg.strip_prefix('@') {
        let uid = find_user(&sb.store.read(), u).ok_or_else(|| format!("no user {u:?}"))?;
        return Ok(sb.run(|srv, s| srv.dm(s, &[uid])));
    }
    let s = sb.store.read();
    if let Ok(n) = arg.parse::<u64>() {
        return s.channels.contains_key(&Id(n)).then_some(Id(n)).ok_or_else(|| format!("no channel {n}"));
    }
    let name = norm(arg.trim_start_matches('#'));
    let mut hits: Vec<&Channel> = s.channels.values().filter(|c| c.name.as_deref().is_some_and(|n| norm(n) == name) && c.kind != ChannelKind::Category).collect();
    hits.sort_by_key(|c| (c.guild_id != guild, c.guild_id, c.id));
    hits.first().map(|c| c.id).ok_or_else(|| format!("no channel {arg:?}"))
}

/// `@name` / `@me` in message text -> `<@id>`.
pub fn expand_mentions(s: &Store, text: &str) -> String {
    text.split(' ')
        .map(|w| match w.strip_prefix('@') {
            Some(n) if !n.is_empty() && n != "everyone" && n != "here" => {
                let core: String = n.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '.').collect();
                match find_user(s, &core) {
                    Some(id) => format!("<@{id}>{}", &n[core.len()..]),
                    None => w.to_owned(),
                }
            }
            _ => w.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// "2/s", "30/m", "0.5" -> events per second.
pub fn parse_rate(s: &str) -> Option<f64> {
    let (n, per) = match s.split_once('/') {
        Some((n, u)) => (n, u),
        None => (s, "s"),
    };
    let n: f64 = n.parse().ok()?;
    let r = match per {
        "s" | "sec" => n,
        "m" | "min" => n / 60.,
        "h" => n / 3600.,
        _ => return None,
    };
    (r > 0. && r <= 500.).then_some(r)
}

fn status_of(s: &str) -> Option<Status> {
    Some(match s {
        "online" => Status::Online,
        "idle" => Status::Idle,
        "dnd" => Status::Dnd,
        "offline" => Status::Offline,
        "invisible" => Status::Invisible,
        _ => return None,
    })
}

fn name_of(s: &Store, ch: Id) -> String {
    match s.channels.get(&ch) {
        Some(c) if c.kind.is_private() => s.channel_name(ch),
        Some(_) => format!("#{}", s.channel_name(ch)),
        None => ch.to_string(),
    }
}

fn rest(words: &[&str], from: usize) -> String {
    words.get(from..).map(|w| w.join(" ")).unwrap_or_default()
}

/// Run one command line. `wait` is handled by the callers that can pause.
pub fn exec(session: &Entity<Session>, line: &str, cx: &mut App) -> R {
    let line = line.trim();
    let words: Vec<&str> = line.split_whitespace().collect();
    let Some(&cmd) = words.first() else { return Ok(String::new()) };
    if cmd == "help" {
        return Ok(HELP.to_owned());
    }
    let sb = sandbox(session, cx)?;
    sb.set_log_deletes(cx.global::<crate::settings::UiSettings>().message_logger);
    let nav = {
        let s = session.read(cx);
        (s.nav.guild, s.nav.channel)
    };
    let arg = |i: usize| words.get(i).copied().ok_or_else(|| format!("{cmd}: missing argument {i}; see help"));
    let r = match cmd {
        "status" => {
            let srv = sb.srv.borrow();
            let s = sb.store.read();
            let c = &srv.chatter;
            let msgs: usize = srv.history.values().map(Vec::len).sum();
            Ok(format!(
                "{} servers, {} channels, {} users, {msgs} messages | chatter {} at {:.2}/s ({}% mentions{}) | latency {} ms | auto-reply {} | gateway {}{} | viewing {}",
                s.guilds.len(),
                s.channels.len(),
                s.users.len(),
                if c.on { "on" } else { "off" },
                c.rate,
                c.mention_pct,
                if c.here_only { ", here only" } else { "" },
                srv.latency_ms,
                if srv.auto_reply { "on" } else { "off" },
                if srv.connected { "connected" } else { "disconnected" },
                if srv.queued() > 0 { format!(" ({} queued)", srv.queued()) } else { String::new() },
                nav.1.map(|c| name_of(&s, c)).unwrap_or_else(|| "friends".into()),
            ))
        }
        "select" => {
            let ch = channel(&sb, nav, arg(1)?)?;
            session.update(cx, |s, cx| s.select_channel(ch, cx));
            Ok(format!("opened {}", name_of(&sb.store.read(), ch)))
        }
        "open" => {
            let name = rest(&words, 1).to_lowercase();
            let g = {
                let s = sb.store.read();
                s.guilds.values().find(|g| g.name.to_lowercase() == name).or_else(|| s.guilds.values().find(|g| g.name.to_lowercase().contains(&name))).map(|g| g.id)
            };
            let g = g.ok_or_else(|| format!("no server {name:?}"))?;
            session.update(cx, |s, cx| s.select_guild(Some(g), cx));
            Ok(format!("opened server {g}"))
        }
        "post" | "inject" | "mention" => {
            let ch = channel(&sb, nav, arg(1)?)?;
            let (kind, text_from) = match cmd {
                "post" => (MsgKind::Text, 3),
                "mention" => (MsgKind::Mention, 3),
                _ => (MsgKind::parse(arg(3)?).ok_or_else(|| format!("unknown kind {:?}", words[3]))?, 4),
            };
            let who = arg(2)?;
            let text = rest(&words, text_from);
            sb.run(|srv, s| {
                let u = match user(s, srv, who, Some(ch)) {
                    Ok(u) => u,
                    Err(e) => return (Err(e), vec![]),
                };
                let text = (!text.is_empty()).then(|| expand_mentions(s, &text));
                let ev = chatter::inject(srv, s, ch, u, kind, text.as_deref());
                (Ok(format!("{} by {} in {}", kind.name(), s.display_name(None, u), name_of(s, ch))), ev)
            })
        }
        "burst" => {
            let ch = channel(&sb, nav, arg(1)?)?;
            let n: usize = arg(2)?.parse().map_err(|_| "burst: N must be a number".to_owned())?;
            let n = n.min(20_000);
            sb.run(|srv, s| {
                let ev = chatter::burst(srv, s, ch, n);
                (Ok(format!("{n} messages in {}", name_of(s, ch))), ev)
            })
        }
        "history" => {
            let ch = channel(&sb, nav, arg(1)?)?;
            let n: usize = arg(2)?.parse().map_err(|_| "history: N must be a number".to_owned())?;
            sb.run(|srv, s| {
                let first = srv.history.get(&ch).and_then(|h| h.first()).map(|m| m.created_ms() as i64).unwrap_or_else(crate::fmt::now_ms);
                let mut older = super::seed::big_history(s, ch, n.min(50_000), first - 60_000);
                let h = srv.history.entry(ch).or_default();
                older.retain(|m| h.first().is_none_or(|f| m.id < f.id));
                let added = older.len();
                older.append(h);
                *h = older;
                srv.dirty = true;
                if let Some(w) = s.messages.get_mut(&ch) {
                    w.has_more_before = true;
                }
                (Ok(format!("{added} older messages in {}", name_of(s, ch))), vec![corvid_discord::Event::MessagesChanged { channel: ch }])
            })
        }
        "typing" => {
            let ch = channel(&sb, nav, arg(1)?)?;
            let who = arg(2)?;
            sb.run(|srv, s| match user(s, srv, who, Some(ch)) {
                Ok(u) => {
                    let ev = srv.typing(s, ch, u);
                    (Ok(format!("{} is typing in {}", s.display_name(None, u), name_of(s, ch))), ev)
                }
                Err(e) => (Err(e), vec![]),
            })
        }
        "react" => {
            let ch = channel(&sb, nav, arg(1)?)?;
            let who = arg(2)?;
            let e = arg(3)?.to_owned();
            sb.run(|srv, s| {
                let u = match user(s, srv, who, Some(ch)) {
                    Ok(u) => u,
                    Err(e) => return (Err(e), vec![]),
                };
                let Some(id) = srv.latest_where(ch, |m| !m.is_system()).map(|m| m.id) else { return (Err("no message to react to".into()), vec![]) };
                // "name:id" for a custom emoji, else unicode.
                let emoji = match e.split_once(':').and_then(|(n, i)| Some((n, i.parse::<u64>().ok()?))) {
                    Some((n, i)) => Emoji { id: Some(Id(i)), name: Some(n.into()), ..Default::default() },
                    None => Emoji { name: Some(e.clone()), ..Default::default() },
                };
                let ev = srv.react(s, ch, id, u, &emoji, true);
                (Ok(format!("{} reacted {e}", s.display_name(None, u))), ev)
            })
        }
        "edit" => {
            let ch = channel(&sb, nav, arg(1)?)?;
            let who = arg(2)?;
            let text = rest(&words, 3);
            sb.run(|srv, s| {
                let u = match user(s, srv, who, Some(ch)) {
                    Ok(u) => u,
                    Err(e) => return (Err(e), vec![]),
                };
                let Some(id) = srv.latest_where(ch, |m| m.author.id == u && !m.is_system()).map(|m| m.id) else { return (Err("they have no message there".into()), vec![]) };
                let text = expand_mentions(s, &text);
                let ev = srv.edit(s, ch, id, &text);
                (Ok(format!("edited {id}")), ev)
            })
        }
        "delete" => {
            let ch = channel(&sb, nav, arg(1)?)?;
            let who = words.get(2).copied();
            sb.run(|srv, s| {
                let u = match who.map(|w| user(s, srv, w, Some(ch))).transpose() {
                    Ok(u) => u,
                    Err(e) => return (Err(e), vec![]),
                };
                let Some(id) = srv.latest_where(ch, |m| u.is_none_or(|u| m.author.id == u)).map(|m| m.id) else { return (Err("nothing to delete".into()), vec![]) };
                let ev = srv.delete(s, ch, id);
                (Ok(format!("deleted {id}")), ev)
            })
        }
        "presence" => {
            let who = arg(1)?;
            let st = status_of(arg(2)?).ok_or_else(|| "presence: online idle dnd offline invisible".to_owned())?;
            let text = rest(&words, 3);
            sb.run(|srv, s| match user(s, srv, who, None) {
                Ok(u) => {
                    let ev = srv.presence(s, u, st, Some(text));
                    (Ok(format!("{} is now {:?}", s.display_name(None, u), st)), ev)
                }
                Err(e) => (Err(e), vec![]),
            })
        }
        "chatter" => {
            let sub = arg(1)?;
            let mut srv = sb.srv.borrow_mut();
            let c = &mut srv.chatter;
            match sub {
                "on" => {
                    if let Some(r) = words.get(2) {
                        c.rate = parse_rate(r).ok_or_else(|| format!("bad rate {r:?} (try 2/s, 30/m, 0.5)"))?;
                    }
                    c.on = true;
                }
                "off" => c.on = false,
                "toggle" => c.on = !c.on,
                "rate" => c.rate = parse_rate(arg(2)?).ok_or_else(|| "bad rate (try 2/s, 30/m, 0.5)".to_owned())?,
                "mentions" => c.mention_pct = arg(2)?.trim_end_matches('%').parse::<u32>().map_err(|_| "mentions: a percentage".to_owned())?.min(100),
                "here" => c.here_only = true,
                "everywhere" => c.here_only = false,
                _ => return Err("chatter on [RATE] | off | toggle | rate RATE | mentions PCT | here | everywhere".into()),
            }
            let msg = format!("chatter {} at {:.2}/s, {}% mentions{}", if c.on { "on" } else { "off" }, c.rate, c.mention_pct, if c.here_only { ", here only" } else { "" });
            srv.dirty = true;
            drop(srv);
            let _ = sb.wake.0.try_send(());
            Ok(msg)
        }
        "server" => {
            let name = rest(&words, 1);
            if name.is_empty() {
                return Err("server NAME".into());
            }
            let g = sb.run(|srv, s| srv.create_guild(s, &name));
            session.update(cx, |s, cx| s.select_guild(Some(g), cx));
            Ok(format!("created server {name:?} ({g})"))
        }
        "channel" => {
            let name = arg(1)?.trim_start_matches('#').to_owned();
            let mut kind = ChannelKind::Text;
            let mut i = 2;
            if let Some(k) = words.get(2) {
                match *k {
                    "text" => kind = ChannelKind::Text,
                    "voice" => kind = ChannelKind::Voice,
                    "forum" => kind = ChannelKind::Forum,
                    "announcement" => kind = ChannelKind::Announcement,
                    "stage" => kind = ChannelKind::Stage,
                    _ => i = 1,
                }
                i += 1;
            }
            let guild = if words.get(i) == Some(&"in") {
                let gname = rest(&words, i + 1).to_lowercase();
                let s = sb.store.read();
                s.guilds.values().find(|g| g.name.to_lowercase() == gname).map(|g| g.id).ok_or_else(|| format!("no server {gname:?}"))?
            } else {
                nav.0.ok_or_else(|| "open a server first (or add: in SERVER)".to_owned())?
            };
            let c = sb.run(|srv, s| srv.create_channel(s, guild, &name, kind, None));
            if !kind.is_voice() && kind != ChannelKind::Forum {
                session.update(cx, |s, cx| s.select_channel(c, cx));
            }
            Ok(format!("created {kind:?} channel #{name} ({c})"))
        }
        "user" => {
            let name = rest(&words, 1);
            if name.is_empty() {
                return Err("user NAME".into());
            }
            let u = sb.run(|srv, s| srv.create_user(s, &name));
            let uname = sb.store.read().users.get(&u).map(|u| u.username.clone()).unwrap_or_default();
            Ok(format!("created user {name:?} (@{uname}, {u})"))
        }
        "dm" => {
            let list = arg(1)?;
            let s = sb.store.read();
            let ids: Result<Vec<Id>, String> = list.split(',').filter(|x| !x.is_empty()).map(|u| find_user(&s, u).ok_or_else(|| format!("no user {u:?}"))).collect();
            drop(s);
            let ids = ids?;
            if ids.is_empty() {
                return Err("dm USER[,USER...]".into());
            }
            let c = sb.run(|srv, s| srv.dm(s, &ids));
            session.update(cx, |s, cx| s.select_channel(c, cx));
            Ok(format!("opened DM {c}"))
        }
        "thread" => {
            let parent = channel(&sb, nav, arg(1)?)?;
            let who = arg(2)?;
            let title = rest(&words, 3);
            if title.is_empty() {
                return Err("thread CHAN USER TITLE...".into());
            }
            let r = sb.run(|srv, s| match user(s, srv, who, Some(parent)) {
                Ok(u) => {
                    let (id, ev) = srv.create_thread(s, parent, &title, u, &format!("{title}\n\nOpened from the sandbox."));
                    (Ok(id), ev)
                }
                Err(e) => (Err(e), vec![]),
            })?;
            Ok(format!("created thread {title:?} ({r})"))
        }
        "voice" => {
            let who = arg(1)?;
            let target = arg(2)?;
            let ch = if target == "leave" { None } else { Some(channel(&sb, nav, target)?) };
            sb.run(|srv, s| match user(s, srv, who, None) {
                Ok(u) => {
                    let guild = ch.and_then(|c| s.channels.get(&c)).and_then(|c| c.guild_id);
                    let ev = srv.voice(s, u, guild, ch, false, false);
                    (Ok(format!("{} {}", s.display_name(None, u), if ch.is_some() { "joined voice" } else { "left voice" })), ev)
                }
                Err(e) => (Err(e), vec![]),
            })
        }
        "call" => {
            let who = arg(1)?;
            let caller = {
                let s = sb.store.read();
                find_user(&s, who).filter(|u| *u != s.me.id)
            }
            .ok_or_else(|| format!("no other user {who:?}"))?;
            let ch = match words.get(2) {
                Some(c) => channel(&sb, nav, c)?,
                None => sb.run(|srv, s| srv.dm(s, &[caller])),
            };
            {
                let s = sb.store.read();
                let c = s.channels.get(&ch).ok_or("no such channel")?;
                if !c.kind.is_private() {
                    return Err("call: CHAN must be a DM or group DM".into());
                }
                if c.kind == ChannelKind::GroupDm && !c.recipient_ids.contains(&caller) {
                    return Err(format!("call: {} isn't in that group", s.display_name(None, caller)));
                }
            }
            sb.incoming_call(cx, ch, caller);
            let s = sb.store.read();
            Ok(format!("{} is calling you in {}", s.display_name(None, caller), name_of(&s, ch)))
        }
        "hangup" => {
            let ch = match words.get(1) {
                Some(c) => channel(&sb, nav, c)?,
                None => {
                    let s = sb.store.read();
                    let mine = s.my_voice_state().and_then(|v| v.channel_id).filter(|c| s.calls.contains_key(c));
                    let mut any: Vec<Id> = s.calls.keys().copied().collect();
                    any.sort();
                    s.incoming_calls().first().copied().or(mine).or(any.first().copied()).ok_or("no call going on")?
                }
            };
            sb.act(|srv, s| srv.call_hangup(s, ch));
            Ok(format!("hung up in {}", name_of(&sb.store.read(), ch)))
        }
        "answer" => {
            let on = matches!(arg(1)?, "on" | "1" | "true");
            sb.srv.borrow_mut().call_answer = on;
            Ok(format!("rung users {}", if on { "pick up" } else { "don't answer" }))
        }
        "calls" => {
            let s = sb.store.read();
            let srv = sb.srv.borrow();
            let mut ids: Vec<Id> = s.calls.keys().copied().collect();
            ids.sort();
            let mut out: Vec<String> = ids
                .iter()
                .map(|c| {
                    let call = &s.calls[c];
                    let names = |v: Vec<Id>| v.iter().map(|u| s.display_name(None, *u)).collect::<Vec<_>>().join(", ");
                    let inside = names(s.voice_members(*c).iter().map(|v| v.user_id).collect());
                    format!("{}: in [{inside}] ringing [{}]", name_of(&s, *c), names(call.ringing.clone()))
                })
                .collect();
            if out.is_empty() {
                out.push("no calls".into());
            }
            out.push(format!("answer {} | stop-ringing requests: {}", if srv.call_answer { "on" } else { "off" }, srv.stop_ringing_log.len()));
            for (c, us) in srv.stop_ringing_log.iter().rev().take(5) {
                out.push(format!("  stop-ringing {} [{}]", name_of(&s, *c), us.iter().map(|u| s.display_name(None, *u)).collect::<Vec<_>>().join(", ")));
            }
            Ok(out.join("\n"))
        }
        "jump" => {
            let ch = channel(&sb, nav, arg(1)?)?;
            let n: usize = arg(2)?.parse().map_err(|_| "jump: N must be a number".to_owned())?;
            let (id, count) = {
                let srv = sb.srv.borrow();
                (srv.nth(ch, n), srv.count(ch))
            };
            let id = id.ok_or_else(|| format!("only {count} messages there"))?;
            session.update(cx, |s, cx| s.jump_to(ch, id, cx));
            Ok(format!("jumped to message {n} ({id})"))
        }
        "latency" => {
            let ms: u64 = arg(1)?.parse().map_err(|_| "latency MS".to_owned())?;
            sb.srv.borrow_mut().latency_ms = ms.min(30_000);
            Ok(format!("latency {ms} ms"))
        }
        "autoreply" => {
            let on = matches!(arg(1)?, "on" | "1" | "true");
            sb.srv.borrow_mut().auto_reply = on;
            Ok(format!("auto-reply {}", if on { "on" } else { "off" }))
        }
        "disconnect" => {
            sb.act(|srv, _| srv.disconnect());
            Ok("gateway disconnected (events queue up)".into())
        }
        "reconnect" => {
            let n = sb.srv.borrow().queued();
            sb.act(|srv, s| srv.reconnect(s));
            Ok(format!("gateway reconnected, replayed {n} events"))
        }
        "save" => match sb.save() {
            Some(Ok(p)) => Ok(format!("saved {}", p.display())),
            Some(Err(e)) => Err(format!("save failed: {e}")),
            None => Err("this sandbox doesn't persist (--demo); use --debug".into()),
        },
        "reset" => {
            sb.reset();
            session.update(cx, |s, cx| s.select_guild(Some(crate::demo::G_MAIN), cx));
            Ok("sandbox reset to the seed".into())
        }
        "wait" => Err("wait only works in scripts and on the control socket".into()),
        _ => Err(format!("unknown command {cmd:?}; try help")),
    };
    let entry = match &r {
        Ok(s) => format!("> {line}\n{s}"),
        Err(e) => format!("> {line}\nerror: {e}"),
    };
    sb.note(entry);
    r
}

/// `wait MS` lines: the pause, if this is one.
pub fn wait_ms(line: &str) -> Option<u64> {
    let mut w = line.split_whitespace();
    (w.next() == Some("wait")).then(|| w.next().and_then(|n| n.parse().ok()).unwrap_or(0).min(600_000))
}
