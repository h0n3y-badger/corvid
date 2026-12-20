//! The sandbox's background life, owned by the session: the chatter loop,
//! autosave (and save on quit), the `--debug-script` runner and the control
//! socket (`<sandbox dir>/control.sock`, one command per line; each reply
//! ends with a line holding a single `.`).
// SPDX-License-Identifier: MIT

use super::{chatter, script, Sandbox};
use crate::session::Session;
use gpui::{AppContext as _, AsyncApp, Context, Subscription, Task, WeakEntity};
use std::io::{BufRead, BufReader, Write};
use std::rc::Rc;
use std::time::Duration;

pub struct Life {
    sb: Rc<Sandbox>,
    _tasks: Vec<Task<()>>,
    _subs: Vec<Subscription>,
}

impl Drop for Life {
    /// The session ends (logout, window closed): keep what changed.
    fn drop(&mut self) {
        if self.sb.srv.borrow().dirty
            && let Some(Err(e)) = self.sb.save()
        {
            log::warn!("sandbox: save failed: {e}");
        }
    }
}

pub fn start(sb: Rc<Sandbox>, cx: &mut Context<Session>) -> Life {
    let mut tasks = vec![chatter_loop(sb.clone(), cx)];
    let mut subs = vec![];
    if let Some(o) = sb.opts.clone() {
        if o.persist {
            tasks.push(autosave(sb.clone(), cx));
            let sb2 = sb.clone();
            subs.push(cx.on_app_quit(move |_, _| {
                if let Some(Err(e)) = sb2.save() {
                    log::warn!("sandbox: save on quit failed: {e}");
                }
                async {}
            }));
        }
        if let Some(path) = o.script.clone() {
            tasks.push(cx.spawn(async move |this, cx| {
                let text = match std::fs::read_to_string(&path) {
                    Ok(t) => t,
                    Err(e) => {
                        log::error!("sandbox: --debug-script {}: {e}", path.display());
                        return;
                    }
                };
                // Let the first frame happen.
                cx.background_executor().timer(Duration::from_millis(300)).await;
                for line in text.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with("//") || line.starts_with(';') {
                        continue;
                    }
                    match run_line(&this, line, cx).await {
                        Ok(out) => log::info!("sandbox script: {line} -> {out}"),
                        Err(e) => log::warn!("sandbox script: {line} -> error: {e}"),
                    }
                    if this.upgrade().is_none() {
                        return;
                    }
                }
            }));
        }
        if o.socket {
            if let Some(t) = socket(o.socket_path(), cx) {
                tasks.push(t);
            }
        }
    }
    Life { sb, _tasks: tasks, _subs: subs }
}

/// One command, `wait` included.
async fn run_line(session: &WeakEntity<Session>, line: &str, cx: &mut AsyncApp) -> Result<String, String> {
    if let Some(ms) = script::wait_ms(line) {
        cx.background_executor().timer(Duration::from_millis(ms)).await;
        return Ok(format!("waited {ms} ms"));
    }
    let Some(s) = session.upgrade() else { return Err("session closed".into()) };
    cx.update(|cx| script::exec(&s, line, cx))
}

fn chatter_loop(sb: Rc<Sandbox>, cx: &mut Context<Session>) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            let (on, rate) = {
                let c = &sb.srv.borrow().chatter;
                (c.on, c.rate)
            };
            if !on {
                if sb.wake.1.recv().await.is_err() {
                    return;
                }
                continue;
            }
            let ms = (1000.0 / rate.max(0.001)).clamp(2.0, 3_600_000.0) as u64;
            cx.background_executor().timer(Duration::from_millis(ms)).await;
            let ok = this.update(cx, |_, cx| {
                sb.set_log_deletes(cx.global::<crate::settings::UiSettings>().message_logger);
                sb.act(|srv, s| if srv.chatter.on { chatter::tick(srv, s) } else { vec![] });
            });
            if ok.is_err() {
                return;
            }
        }
    })
}

fn autosave(sb: Rc<Sandbox>, cx: &mut Context<Session>) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(Duration::from_secs(10)).await;
            if this.upgrade().is_none() {
                return;
            }
            let job = {
                let srv = sb.srv.borrow();
                match (&sb.opts, srv.dirty) {
                    (Some(o), true) => Some((o.dir.clone(), super::persist::to_json(&sb.store.read(), &srv))),
                    _ => None,
                }
            };
            let Some((dir, bytes)) = job else { continue };
            sb.srv.borrow_mut().dirty = false;
            let res = cx.background_spawn(async move { super::persist::save(&dir, &bytes) }).await;
            if let Err(e) = res {
                log::warn!("sandbox: autosave failed: {e}");
            }
        }
    })
}

/// Listen on `path`; commands run on the UI thread.
fn socket(path: std::path::PathBuf, cx: &mut Context<Session>) -> Option<Task<()>> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::os::unix::net::UnixListener;
    // A stale socket from an earlier run (only ever a socket file).
    if let Ok(m) = std::fs::symlink_metadata(&path)
        && m.file_type().is_socket()
    {
        let _ = std::fs::remove_file(&path);
    }
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            log::warn!("sandbox: control socket {}: {e}", path.display());
            return None;
        }
    };
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    log::info!("sandbox: control socket at {}", path.display());
    let (tx, rx) = async_channel::unbounded::<(String, async_channel::Sender<String>)>();
    std::thread::Builder::new()
        .name("sandbox-socket".into())
        .spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                let tx = tx.clone();
                let _ = std::thread::Builder::new().name("sandbox-conn".into()).spawn(move || {
                    let Ok(mut out) = conn.try_clone() else { return };
                    for line in BufReader::new(conn).lines() {
                        let Ok(line) = line else { break };
                        if line.trim().is_empty() {
                            continue;
                        }
                        let (rtx, rrx) = async_channel::bounded(1);
                        if tx.send_blocking((line, rtx)).is_err() {
                            return;
                        }
                        let reply = rrx.recv_blocking().unwrap_or_else(|_| "error: closed".into());
                        if out.write_all(format!("{reply}\n.\n").as_bytes()).is_err() {
                            break;
                        }
                    }
                });
            }
        })
        .ok()?;
    let task = cx.spawn(async move |this, cx| {
        while let Ok((line, reply)) = rx.recv().await {
            let out = match run_line(&this, &line, cx).await {
                Ok(s) => s,
                Err(e) => format!("error: {e}"),
            };
            let _ = reply.send(out).await;
            if this.upgrade().is_none() {
                break;
            }
        }
    });
    Some(task)
}

/// `corvid-native --debug-cmd LINE`: send one command to a running sandbox.
pub fn send_command(socket: &std::path::Path, line: &str) -> Result<String, String> {
    let mut s = std::os::unix::net::UnixStream::connect(socket).map_err(|e| format!("{}: {e} (is corvid-native --debug running?)", socket.display()))?;
    s.write_all(format!("{}\n", line.trim()).as_bytes()).map_err(|e| e.to_string())?;
    let mut out = String::new();
    for l in BufReader::new(s).lines() {
        let l = l.map_err(|e| e.to_string())?;
        if l == "." {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&l);
    }
    Ok(out)
}
