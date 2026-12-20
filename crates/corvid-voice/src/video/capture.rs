//! Capture sources: the screen through the xdg-desktop-portal ScreenCast
//! interface (the compositor's picker dialog, then a PipeWire stream on
//! the fd the portal hands us), cameras as PipeWire `Video/Source` nodes,
//! and a synthetic test pattern.
//!
//! Frames are negotiated as shared memory (MemFd/MemPtr) in packed RGB
//! formats, copied once into a [`RawFrame`] and put on a [`FrameSlot`];
//! NVENC converts RGB to YUV on the GPU. DMA-BUF import into CUDA is not
//! done (it needs EGL/Vulkan interop): one 1080p copy is ~1 ms.
//!
//! Each capture runs on its own thread that owns the portal session (the
//! D-Bus connection must outlive the stream) and the PipeWire main loop.
// SPDX-License-Identifier: MIT

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::{Object, Pod, Property, PropertyFlags, Value};

use super::source::{FrameSlot, PixFmt, RawFrame, spawn_test_pattern};

#[derive(Debug, Clone, PartialEq)]
pub enum CaptureKind {
    /// Monitor or window, picked in the portal dialog.
    Screen,
    /// PipeWire camera node id (None = the first camera).
    Camera(Option<u32>),
    TestPattern { width: u32, height: u32, fps: u32 },
}

/// A running capture. Dropping it stops the stream and closes the portal
/// session.
pub struct Capture {
    slot: Arc<FrameSlot>,
    stop: Arc<AtomicBool>,
    quit: Option<pw::channel::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub kind: CaptureKind,
    /// What was picked ("DP-1 2560x1440", camera name), for the UI.
    pub description: String,
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Capture({:?}, {})", self.kind, self.description)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(q) = self.quit.take() {
            let _ = q.send(());
        }
        self.slot.close(None);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A camera PipeWire offers.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraDevice {
    pub node_id: u32,
    pub name: String,
}

impl Capture {
    pub fn slot(&self) -> Arc<FrameSlot> {
        self.slot.clone()
    }

    pub fn is_running(&self) -> bool {
        !self.slot.is_closed()
    }

    /// Synthetic moving colour bars.
    pub fn test_pattern(width: u32, height: u32, fps: u32) -> Capture {
        let slot = FrameSlot::new();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = spawn_test_pattern(slot.clone(), width, height, fps, stop.clone());
        Capture { slot, stop, quit: None, thread: Some(thread), kind: CaptureKind::TestPattern { width, height, fps }, description: format!("Test pattern {width}x{height}") }
    }

    /// Ask the user what to share (portal dialog) and start capturing.
    /// Blocks until the dialog is answered: call it off the UI thread.
    /// `Err` with "cancelled" when the user dismissed the picker.
    pub fn screen(cursor: bool, max_fps: u32) -> Result<Capture, String> {
        let slot = FrameSlot::new();
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(pw::channel::Sender<()>, String), String>>();
        let (s2, st2) = (slot.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("corvid-screencast".into())
            .spawn(move || screen_thread(s2, st2, cursor, max_fps, ready_tx))
            .map_err(|e| e.to_string())?;
        match ready_rx.recv_timeout(Duration::from_secs(300)) {
            Ok(Ok((quit, description))) => Ok(Capture { slot, stop, quit: Some(quit), thread: Some(thread), kind: CaptureKind::Screen, description }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                Err("screen share picker timed out".into())
            }
        }
    }

    /// Capture from a camera node (see [`cameras`]). Blocks until the
    /// stream is set up (a few hundred ms).
    pub fn camera(node: Option<u32>) -> Result<Capture, String> {
        let node = match node {
            Some(n) => n,
            None => cameras().first().map(|c| c.node_id).ok_or("no camera found")?,
        };
        let name = cameras().into_iter().find(|c| c.node_id == node).map(|c| c.name).unwrap_or_else(|| format!("camera {node}"));
        let slot = FrameSlot::new();
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel();
        let (s2, st2) = (slot.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("corvid-camera".into())
            .spawn(move || {
                pw::init();
                let r = run_stream(None, Some(node), StreamKind::Camera, 30, s2.clone(), st2, |q| {
                    let _ = ready_tx.send(Ok(q));
                });
                if let Err(e) = r {
                    let _ = ready_tx.send(Err(e.clone()));
                    s2.close(Some(e));
                }
            })
            .map_err(|e| e.to_string())?;
        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(quit)) => Ok(Capture { slot, stop, quit: Some(quit), thread: Some(thread), kind: CaptureKind::Camera(Some(node)), description: name }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("camera did not start".into()),
        }
    }
}

fn screen_thread(slot: Arc<FrameSlot>, stop: Arc<AtomicBool>, cursor: bool, max_fps: u32, ready: mpsc::Sender<Result<(pw::channel::Sender<()>, String), String>>) {
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready.send(Err(e.to_string()));
            return;
        }
    };
    let portal = rt.block_on(open_portal(cursor));
    let (proxy, session, fd, node, desc) = match portal {
        Ok(p) => p,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    pw::init();
    let ready2 = ready.clone();
    let r = run_stream(Some(fd), Some(node), StreamKind::Screen, max_fps, slot.clone(), stop, move |q| {
        let _ = ready2.send(Ok((q, desc)));
    });
    if let Err(e) = &r {
        let _ = ready.send(Err(e.clone()));
        slot.close(Some(e.clone()));
    } else {
        slot.close(Some("screen share ended".into()));
    }
    let _ = rt.block_on(session.close());
    drop(proxy);
}

type PortalParts = (ashpd::desktop::screencast::Screencast, ashpd::desktop::Session<ashpd::desktop::screencast::Screencast>, std::os::fd::OwnedFd, u32, String);

async fn open_portal(cursor: bool) -> Result<PortalParts, String> {
    use ashpd::desktop::PersistMode;
    use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
    let err = |e: ashpd::Error| match e {
        ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => "cancelled".to_owned(),
        e => format!("screen share portal: {e}"),
    };
    let proxy = Screencast::new().await.map_err(err)?;
    let modes = proxy.available_cursor_modes().await.unwrap_or(CursorMode::HIDDEN);
    let cursor_mode = if cursor && modes.contains(CursorMode::EMBEDDED) { CursorMode::EMBEDDED } else { CursorMode::HIDDEN };
    // The portal identifies us on the first request of a connection through
    // /proc/self/root, which our non-dumpable hardening forbids: open it for
    // this one round trip (the portal caches the answer per connection),
    // closed again before the picker waits on the user.
    let session = {
        let _w = corvid_discord::auth::PortalWindow::open();
        proxy.create_session(Default::default()).await.map_err(err)?
    };
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(cursor_mode)
                .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                .set_multiple(false)
                .set_persist_mode(PersistMode::DoNot),
        )
        .await
        .map_err(err)?
        .response()
        .map_err(err)?;
    let streams = proxy.start(&session, None, Default::default()).await.map_err(err)?.response().map_err(err)?;
    let s = streams.streams().first().ok_or("the portal returned no stream")?;
    let node = s.pipe_wire_node_id();
    let desc = match (s.source_type(), s.size()) {
        (Some(t), Some((w, h))) => format!("{t:?} {w}x{h}"),
        (_, Some((w, h))) => format!("{w}x{h}"),
        _ => "Screen".to_owned(),
    };
    let fd = proxy.open_pipe_wire_remote(&session, Default::default()).await.map_err(err)?;
    Ok((proxy, session, fd, node, desc))
}

#[derive(Clone, Copy, PartialEq)]
enum StreamKind {
    Screen,
    Camera,
}

fn spa_fmt(f: VideoFormat) -> Option<PixFmt> {
    Some(match f {
        VideoFormat::BGRx => PixFmt::Bgrx,
        VideoFormat::BGRA => PixFmt::Bgra,
        VideoFormat::RGBx => PixFmt::Rgbx,
        VideoFormat::RGBA => PixFmt::Rgba,
        VideoFormat::xBGR => PixFmt::Xbgr,
        VideoFormat::xRGB => PixFmt::Xrgb,
        VideoFormat::YUY2 => PixFmt::Yuy2,
        VideoFormat::NV12 => PixFmt::Nv12,
        VideoFormat::I420 => PixFmt::I420,
        _ => return None,
    })
}

fn serialize(obj: Object) -> Vec<u8> {
    spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj)).map(|r| r.0.into_inner()).unwrap_or_default()
}

fn enum_format(kind: StreamKind, max_fps: u32) -> Vec<u8> {
    let formats: &[VideoFormat] = match kind {
        StreamKind::Screen => &[VideoFormat::BGRx, VideoFormat::BGRA, VideoFormat::RGBx, VideoFormat::RGBA, VideoFormat::xBGR, VideoFormat::xRGB],
        StreamKind::Camera => &[VideoFormat::YUY2, VideoFormat::NV12, VideoFormat::I420, VideoFormat::BGRx, VideoFormat::RGBx],
    };
    let default_size = if kind == StreamKind::Screen { spa::utils::Rectangle { width: 1920, height: 1080 } } else { spa::utils::Rectangle { width: 1280, height: 720 } };
    let obj = Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: vec![
            Property { key: FormatProperties::MediaType.as_raw(), flags: PropertyFlags::empty(), value: Value::Id(spa::utils::Id(MediaType::Video.as_raw())) },
            Property { key: FormatProperties::MediaSubtype.as_raw(), flags: PropertyFlags::empty(), value: Value::Id(spa::utils::Id(MediaSubtype::Raw.as_raw())) },
            Property {
                key: FormatProperties::VideoFormat.as_raw(),
                flags: PropertyFlags::empty(),
                value: Value::Choice(spa::pod::ChoiceValue::Id(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Enum { default: spa::utils::Id(formats[0].as_raw()), alternatives: formats.iter().map(|f| spa::utils::Id(f.as_raw())).collect() },
                ))),
            },
            Property {
                key: FormatProperties::VideoSize.as_raw(),
                flags: PropertyFlags::empty(),
                value: Value::Choice(spa::pod::ChoiceValue::Rectangle(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range { default: default_size, min: spa::utils::Rectangle { width: 1, height: 1 }, max: spa::utils::Rectangle { width: 8192, height: 8192 } },
                ))),
            },
            Property {
                key: FormatProperties::VideoFramerate.as_raw(),
                flags: PropertyFlags::empty(),
                value: Value::Choice(spa::pod::ChoiceValue::Fraction(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range {
                        default: spa::utils::Fraction { num: max_fps.clamp(1, 240), denom: 1 },
                        min: spa::utils::Fraction { num: 0, denom: 1 },
                        max: spa::utils::Fraction { num: 240, denom: 1 },
                    },
                ))),
            },
        ],
    };
    serialize(obj)
}

/// Ask for shared-memory buffers (MemFd / MemPtr): mappable without GPU
/// interop.
fn buffers_param() -> Vec<u8> {
    let mask = (1i32 << spa::sys::SPA_DATA_MemFd) | (1i32 << spa::sys::SPA_DATA_MemPtr);
    serialize(Object {
        type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![Property { key: spa::sys::SPA_PARAM_BUFFERS_dataType, flags: PropertyFlags::empty(), value: Value::Int(mask) }],
    })
}

struct StreamState {
    format: Option<(PixFmt, u32, u32)>,
}

/// Connect a PipeWire input stream (to `node`, over `fd` if the portal
/// gave one) and copy frames into `slot` until `quit` or the stream ends.
fn run_stream(
    fd: Option<std::os::fd::OwnedFd>,
    node: Option<u32>,
    kind: StreamKind,
    max_fps: u32,
    slot: Arc<FrameSlot>,
    stop: Arc<AtomicBool>,
    on_ready: impl FnOnce(pw::channel::Sender<()>),
) -> Result<(), String> {
    let e = |e: pw::Error| e.to_string();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(e)?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(e)?;
    let core = match fd {
        Some(fd) => context.connect_fd_rc(fd, None).map_err(e)?,
        None => context.connect_rc(None).map_err(e)?,
    };
    let (quit_tx, quit_rx) = pw::channel::channel::<()>();
    let ml = mainloop.clone();
    let _quit = quit_rx.attach(mainloop.loop_(), move |_| ml.quit());
    let failed: Rc<Cell<Option<String>>> = Rc::new(Cell::new(None));
    let role = if kind == StreamKind::Screen { "Screen" } else { "Camera" };
    let stream = pw::stream::StreamBox::new(
        &core,
        "corvid-video",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => role,
        },
    )
    .map_err(e)?;
    let ml2 = mainloop.clone();
    let failed2 = failed.clone();
    let slot2 = slot.clone();
    let stop2 = stop.clone();
    let _listener = stream
        .add_local_listener_with_user_data(StreamState { format: None })
        .state_changed(move |_, _, _, new| match new {
            pw::stream::StreamState::Error(msg) => {
                failed2.set(Some(format!("PipeWire stream error: {msg}")));
                ml2.quit();
            }
            pw::stream::StreamState::Unconnected => ml2.quit(),
            _ => {}
        })
        .param_changed(move |stream, st, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((mt, ms)) = spa::param::format_utils::parse_format(param) else { return };
            if mt != MediaType::Video || ms != MediaSubtype::Raw {
                return;
            }
            let mut info = VideoInfoRaw::default();
            if info.parse(param).is_err() {
                return;
            }
            let size = info.size();
            st.format = spa_fmt(info.format()).map(|f| (f, size.width, size.height));
            log::info!("capture format {:?} {}x{} @ {}/{}", info.format(), size.width, size.height, info.framerate().num, info.framerate().denom);
            let bytes = buffers_param();
            if let Some(pod) = Pod::from_bytes(&bytes) {
                let _ = stream.update_params(&mut [pod]);
            }
        })
        .process(move |stream, st| {
            if stop2.load(Ordering::Relaxed) {
                return;
            }
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let Some((fmt, w, h)) = st.format else { return };
            let datas = buffer.datas_mut();
            let Some(d) = datas.first_mut() else { return };
            let chunk = d.chunk();
            let (offset, size, stride) = (chunk.offset() as usize, chunk.size() as usize, chunk.stride());
            if size == 0 {
                return; // no new content (cursor-only update) or corrupted
            }
            let Some(mem) = d.data() else { return };
            let Some(bytes) = mem.get(offset..(offset + size).min(mem.len())) else { return };
            let frame = match fmt.packed_bpp() {
                Some(bpp) => {
                    let row = w as usize * bpp;
                    let stride = if stride > 0 { stride as usize } else { row };
                    if bytes.len() < stride * (h as usize - 1) + row {
                        return;
                    }
                    let mut data = Vec::with_capacity(row * h as usize);
                    for y in 0..h as usize {
                        data.extend_from_slice(&bytes[y * stride..y * stride + row]);
                    }
                    RawFrame { width: w, height: h, stride: row, format: fmt, data, captured: Instant::now() }
                }
                None => RawFrame { width: w, height: h, stride: w as usize, format: fmt, data: bytes.to_vec(), captured: Instant::now() },
            };
            slot2.put(frame);
        })
        .register()
        .map_err(e)?;
    let fmt = enum_format(kind, max_fps);
    let mut params = [Pod::from_bytes(&fmt).ok_or("bad format pod")?];
    stream
        .connect(spa::utils::Direction::Input, node, pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS, &mut params)
        .map_err(e)?;
    on_ready(quit_tx);
    if !stop.load(Ordering::Relaxed) {
        mainloop.run();
    }
    let _ = stream.disconnect();
    match failed.take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Cameras PipeWire knows about (`Video/Source` nodes from v4l2 or
/// libcamera; screencast nodes excluded). Empty when there is none.
pub fn cameras() -> Vec<CameraDevice> {
    pw::init();
    let run = || -> Result<Vec<CameraDevice>, pw::Error> {
        let mainloop = pw::main_loop::MainLoopRc::new(None)?;
        let context = pw::context::ContextRc::new(&mainloop, None)?;
        let core = context.connect_rc(None)?;
        let registry = core.get_registry()?;
        let found: Rc<std::cell::RefCell<Vec<CameraDevice>>> = Rc::default();
        let done = Rc::new(Cell::new(false));
        let pending = core.sync(0)?;
        let (d2, ml2) = (done.clone(), mainloop.clone());
        let _core_l = core
            .add_listener_local()
            .done(move |id, seq| {
                if id == pw::core::PW_ID_CORE && seq == pending {
                    d2.set(true);
                    ml2.quit();
                }
            })
            .register();
        let f2 = found.clone();
        let _reg_l = registry
            .add_listener_local()
            .global(move |g| {
                if g.type_ != pw::types::ObjectType::Node {
                    return;
                }
                let Some(props) = g.props else { return };
                let class = props.get("media.class").unwrap_or("");
                let api = props.get("device.api").unwrap_or("");
                let role = props.get("media.role").unwrap_or("");
                let is_cam = class == "Video/Source" && (api == "v4l2" || api == "libcamera" || role == "Camera");
                if is_cam {
                    let name = props.get("node.description").or(props.get("node.nick")).or(props.get("node.name")).unwrap_or("Camera").to_owned();
                    f2.borrow_mut().push(CameraDevice { node_id: g.id, name });
                }
            })
            .register();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !done.get() && Instant::now() < deadline {
            mainloop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)));
        }
        let v = found.borrow().clone();
        Ok(v)
    };
    run().unwrap_or_else(|e| {
        log::debug!("camera list: {e}");
        vec![]
    })
}

#[cfg(test)]
mod portal_tests {
    use ashpd::desktop::screencast::{Screencast, SelectSourcesOptions, SourceType};
    use corvid_discord::auth::{harden_process, is_dumpable, PortalWindow};

    /// The hardened (non-dumpable) process is refused by xdg-desktop-portal;
    /// a PortalWindow over the first request fixes it, and later requests on
    /// the same connection work after it closes (the portal caches the app).
    /// SelectSources shows no dialog; Start (the picker) is not called.
    #[test]
    #[ignore = "talks to the session's xdg-desktop-portal; run alone (hardens the test process)"]
    fn portal_window_over_first_request() {
        harden_process();
        assert!(!is_dumpable());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let proxy = Screencast::new().await.expect("portal proxy");
            let denied = proxy.create_session(Default::default()).await;
            eprintln!("hardened create_session: {:?}", denied.as_ref().err());
            let session = {
                let _w = PortalWindow::open();
                assert!(is_dumpable());
                proxy.create_session(Default::default()).await.expect("create_session in a portal window")
            };
            assert!(!is_dumpable(), "hardening restored");
            proxy
                .select_sources(&session, SelectSourcesOptions::default().set_sources(SourceType::MONITOR))
                .await
                .expect("select_sources after the window closed")
                .response()
                .expect("select_sources response");
            let _ = session.close().await;
        });
    }
}
