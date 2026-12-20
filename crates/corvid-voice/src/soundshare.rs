//! Go Live stream audio ("soundshare"): what every other application plays,
//! mixed, encoded as stereo music-quality Opus for the stream connection.
//!
//! The screen-cast portal only hands out video, so audio comes from the
//! Pulse server (pipewire-pulse): one monitor stream per playback stream
//! (sink input) via `pa_stream_set_monitor_stream`, the way pavucontrol
//! meters a single application. corvid's own playback is skipped, so
//! viewers never hear the call (or themselves) echoed back through the
//! stream, and nothing in the user's audio graph is changed or rerouted.
// SPDX-License-Identifier: MIT

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use libpulse_binding as pulse;
use opus2::{Application, Bitrate, Channels, Encoder, Signal};
use pulse::callbacks::ListResult;
use pulse::context::subscribe::{Facility, InterestMaskSet};
use pulse::context::{Context, FlagSet, State};
use pulse::def::BufferAttr;
use pulse::mainloop::standard::{IterateResult, Mainloop};
use pulse::sample::{Format, Spec};
use pulse::stream::{FlagSet as StreamFlags, PeekResult, Stream};

use crate::crypto::OPUS_SILENCE;
use crate::dsp::{FRAME, SAMPLE_RATE, TxOut};
use crate::{Shared, VoiceEvent};

/// Stereo music bitrate (what Discord's own stream audio sounds like).
pub const BITRATE: i32 = 128_000;
const CHANNELS: usize = 2;
/// Interleaved samples in one 20 ms frame.
const FRAME_SAMPLES: usize = FRAME * CHANNELS;
/// Per-application backlog cap: beyond this the oldest audio is dropped so
/// a stalled stream can't drift out of sync with the picture.
const MAX_BACKLOG: usize = FRAME_SAMPLES * 5;
/// Frames of encoded silence sent when everything goes quiet, so the
/// receivers' decoders fade out instead of cutting mid-waveform.
const TRAILING_SILENCE: usize = 5;
/// Below this peak a frame counts as silent.
const SILENT_PEAK: f32 = 1.0e-4;

type Buf = Rc<RefCell<VecDeque<f32>>>;

struct Tap {
    stream: Rc<RefCell<Stream>>,
    buf: Buf,
}

impl Drop for Tap {
    fn drop(&mut self) {
        if let Ok(mut s) = self.stream.try_borrow_mut() {
            s.set_read_callback(None);
            let _ = s.disconnect();
        }
    }
}

/// A playback stream worth capturing.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Candidate {
    pub index: u32,
    pub monitor_source: u32,
    pub app: String,
}

/// Which sink inputs to tap: everything but our own process.
pub(crate) fn wanted(own_pid: u32, inputs: &[(u32, u32, Option<u32>, String)], monitors: &HashMap<u32, u32>) -> Vec<Candidate> {
    inputs
        .iter()
        .filter(|(_, _, pid, _)| *pid != Some(own_pid))
        .filter_map(|(index, sink, _, app)| {
            monitors.get(sink).map(|&monitor_source| Candidate { index: *index, monitor_source, app: app.clone() })
        })
        .collect()
}

/// Mix one frame from every tap: sum, clamped to full scale so several loud
/// apps can never wrap around. Taps short of a frame contribute what they have.
pub(crate) fn mix_frame<'a>(bufs: impl Iterator<Item = &'a mut VecDeque<f32>>, out: &mut [f32; FRAME_SAMPLES]) -> f32 {
    out.fill(0.0);
    for b in bufs {
        while b.len() > MAX_BACKLOG {
            b.drain(..FRAME_SAMPLES);
        }
        for (o, s) in out.iter_mut().zip(b.drain(..b.len().min(FRAME_SAMPLES))) {
            *o += s;
        }
    }
    let mut peak = 0f32;
    for o in out.iter_mut() {
        *o = o.clamp(-1.0, 1.0);
        peak = peak.max(o.abs());
    }
    peak
}

fn connect(ml: &mut Mainloop, ctx: &mut Context) -> Result<(), String> {
    ctx.connect(None, FlagSet::NOAUTOSPAWN, None).map_err(|e| format!("pulse connect: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let IterateResult::Err(e) = ml.iterate(false) {
            return Err(format!("pulse: {e}"));
        }
        match ctx.get_state() {
            State::Ready => return Ok(()),
            State::Failed | State::Terminated => return Err("pulse server unavailable".into()),
            _ => {}
        }
        if Instant::now() > deadline {
            return Err("pulse server timed out".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn open_tap(ctx: &mut Context, c: &Candidate) -> Option<Tap> {
    let spec = Spec { format: Format::F32le, channels: CHANNELS as u8, rate: SAMPLE_RATE };
    let stream = Rc::new(RefCell::new(Stream::new(ctx, "Go Live stream audio", &spec, None)?));
    let buf: Buf = Rc::default();
    {
        let mut s = stream.borrow_mut();
        if let Err(e) = s.set_monitor_stream(c.index) {
            log::debug!("soundshare: monitor {} ({}): {e}", c.index, c.app);
            return None;
        }
        let weak = Rc::downgrade(&stream);
        let b = buf.clone();
        s.set_read_callback(Some(Box::new(move |_| {
            let Some(st) = weak.upgrade() else { return };
            let Ok(mut st) = st.try_borrow_mut() else { return };
            loop {
                match st.peek() {
                    Ok(PeekResult::Data(d)) => {
                        let mut q = b.borrow_mut();
                        q.extend(d.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)));
                        let _ = st.discard();
                    }
                    Ok(PeekResult::Hole(_)) => {
                        let _ = st.discard();
                    }
                    Ok(PeekResult::Empty) | Err(_) => break,
                }
            }
        })));
        // 10 ms fragments, like the microphone.
        let attr = BufferAttr { maxlength: u32::MAX, tlength: u32::MAX, prebuf: u32::MAX, minreq: u32::MAX, fragsize: SAMPLE_RATE / 100 * 4 * CHANNELS as u32 };
        let dev = c.monitor_source.to_string();
        if let Err(e) = s.connect_record(Some(&dev), Some(&attr), StreamFlags::ADJUST_LATENCY | StreamFlags::DONT_MOVE) {
            log::debug!("soundshare: record {} ({}): {e}", c.index, c.app);
            return None;
        }
    }
    log::info!("soundshare: capturing {} (stream {})", c.app, c.index);
    Some(Tap { stream, buf })
}

/// Run until `shared.stop`: tap other applications' playback, mix, encode
/// and hand Opus frames to the stream connection.
pub fn spawn(shared: Arc<Shared>, tx: tokio::sync::mpsc::Sender<TxOut>, events: async_channel::Sender<VoiceEvent>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name("corvid-voice-soundshare".into()).spawn(move || {
        if let Err(e) = run(&shared, &tx) {
            log::warn!("soundshare: {e}");
            let _ = events.try_send(VoiceEvent::Error(format!("stream audio unavailable: {e}")));
        }
    })
}

fn run(shared: &Shared, tx: &tokio::sync::mpsc::Sender<TxOut>) -> Result<(), String> {
    let mut encoder = Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::Audio).map_err(|e| format!("opus: {e}"))?;
    let _ = encoder.set_bitrate(Bitrate::Bits(BITRATE));
    let _ = encoder.set_signal(Signal::Music);
    let mut ml = Mainloop::new().ok_or("no pulse mainloop")?;
    let mut ctx = Context::new(&ml, "corvid").ok_or("no pulse context")?;
    connect(&mut ml, &mut ctx)?;

    let dirty = Rc::new(RefCell::new(true));
    {
        let d = dirty.clone();
        ctx.set_subscribe_callback(Some(Box::new(move |fac, _, _| {
            if matches!(fac, Some(Facility::SinkInput) | Some(Facility::Sink)) {
                *d.borrow_mut() = true;
            }
        })));
        let _ = ctx.subscribe(InterestMaskSet::SINK_INPUT | InterestMaskSet::SINK, |_| {});
    }

    let own_pid = std::process::id();
    let mut taps: HashMap<u32, Tap> = HashMap::new();
    let inputs: Rc<RefCell<Vec<(u32, u32, Option<u32>, String)>>> = Rc::default();
    let monitors: Rc<RefCell<HashMap<u32, u32>>> = Rc::default();
    let mut listing: Option<(pulse::operation::Operation<dyn FnMut(ListResult<&pulse::context::introspect::SinkInputInfo>)>, pulse::operation::Operation<dyn FnMut(ListResult<&pulse::context::introspect::SinkInfo>)>)> = None;

    let mut frame = [0f32; FRAME_SAMPLES];
    let mut opus = vec![0u8; 4000];
    let mut next = Instant::now() + Duration::from_millis(20);
    let mut silent_run = TRAILING_SILENCE;

    while !shared.stop.load(Ordering::Relaxed) {
        if let IterateResult::Err(e) = ml.iterate(false) {
            return Err(format!("pulse: {e}"));
        }
        if !matches!(ctx.get_state(), State::Ready) {
            return Err("pulse server went away".into());
        }

        // Refresh the set of playback streams after any change.
        if listing.is_none() && std::mem::take(&mut *dirty.borrow_mut()) {
            inputs.borrow_mut().clear();
            monitors.borrow_mut().clear();
            let intro = ctx.introspect();
            let i = inputs.clone();
            let op1 = intro.get_sink_input_info_list(move |r| {
                if let ListResult::Item(si) = r {
                    let pid = si.proplist.get_str("application.process.id").and_then(|p| p.parse().ok());
                    let app = si
                        .proplist
                        .get_str("application.name")
                        .or_else(|| si.name.as_ref().map(|n| n.to_string()))
                        .unwrap_or_else(|| format!("stream {}", si.index));
                    i.borrow_mut().push((si.index, si.sink, pid, app));
                }
            });
            let m = monitors.clone();
            let op2 = intro.get_sink_info_list(move |r| {
                if let ListResult::Item(s) = r {
                    m.borrow_mut().insert(s.index, s.monitor_source);
                }
            });
            listing = Some((op1, op2));
        }
        if let Some((a, b)) = &listing {
            use pulse::operation::State as Op;
            if a.get_state() != Op::Running && b.get_state() != Op::Running {
                listing = None;
                let want = wanted(own_pid, &inputs.borrow(), &monitors.borrow());
                let keep: HashSet<u32> = want.iter().map(|c| c.index).collect();
                taps.retain(|idx, _| keep.contains(idx));
                for c in want {
                    if !taps.contains_key(&c.index)
                        && let Some(t) = open_tap(&mut ctx, &c)
                    {
                        taps.insert(c.index, t);
                    }
                }
            }
        }

        let now = Instant::now();
        if now < next {
            std::thread::sleep((next - now).min(Duration::from_millis(2)));
            continue;
        }
        // A long stall (suspend, debugger): restart the clock, don't burst.
        next = if now - next > Duration::from_millis(200) { now + Duration::from_millis(20) } else { next + Duration::from_millis(20) };

        let mut bufs: Vec<_> = taps.values().map(|t| t.buf.clone()).collect();
        let mut guards: Vec<_> = bufs.iter_mut().map(|b| b.borrow_mut()).collect();
        let peak = mix_frame(guards.iter_mut().map(|g| &mut **g), &mut frame);
        drop(guards);
        if peak < SILENT_PEAK || shared.stream_audio_off.load(Ordering::Relaxed) {
            if silent_run < TRAILING_SILENCE {
                silent_run += 1;
                let _ = tx.try_send(TxOut::Opus(OPUS_SILENCE.to_vec()));
            }
            continue;
        }
        silent_run = 0;
        match encoder.encode_float(&frame, &mut opus) {
            Ok(n) => {
                // Never block: if the network side is backed up, drop.
                let _ = tx.try_send(TxOut::Opus(opus[..n].to_vec()));
            }
            Err(e) => log::warn!("soundshare: opus encode failed: {e}"),
        }
    }
    taps.clear();
    ctx.disconnect();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_playback_is_never_captured() {
        let monitors = HashMap::from([(1, 101), (2, 102)]);
        let inputs = vec![
            (10, 1, Some(4242), "corvid".to_owned()),
            (11, 1, Some(7), "Firefox".to_owned()),
            (12, 2, None, "mpv".to_owned()),
            (13, 9, Some(8), "orphan".to_owned()),
        ];
        let w = wanted(4242, &inputs, &monitors);
        assert_eq!(
            w,
            vec![
                Candidate { index: 11, monitor_source: 101, app: "Firefox".into() },
                Candidate { index: 12, monitor_source: 102, app: "mpv".into() },
            ]
        );
    }

    #[test]
    fn mixing_sums_limits_and_bounds_backlog() {
        let mut a: VecDeque<f32> = std::iter::repeat_n(0.75, FRAME_SAMPLES).collect();
        let mut b: VecDeque<f32> = std::iter::repeat_n(0.75, FRAME_SAMPLES / 2).collect();
        let mut out = [0f32; FRAME_SAMPLES];
        let peak = mix_frame([&mut a, &mut b].into_iter(), &mut out);
        assert!(peak <= 1.0, "never clips past full scale: {peak}");
        assert!((out[0] - 1.0).abs() < 1e-6 && (out[FRAME_SAMPLES - 1] - 0.75).abs() < 1e-6);
        assert!(a.is_empty() && b.is_empty());
        // A stalled tap's backlog is trimmed to the cap, oldest first.
        let mut c: VecDeque<f32> = (0..MAX_BACKLOG + 3 * FRAME_SAMPLES).map(|i| i as f32 * 1e-9).collect();
        mix_frame(std::iter::once(&mut c), &mut out);
        assert!(c.len() <= MAX_BACKLOG);
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Against the real Pulse server: something must be playing (the test
    /// script plays a tone into a null sink). Asserts non-silent stereo
    /// Opus comes out and that a decoder gets a tone back.
    #[test]
    #[ignore]
    fn captures_other_apps_playback() {
        let shared = Arc::new(Shared::default());
        let (tx, mut rx) = tokio::sync::mpsc::channel(512);
        let (ev, evr) = async_channel::unbounded();
        let h = spawn(shared.clone(), tx, ev).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        shared.stop.store(true, Ordering::Relaxed);
        h.join().unwrap();
        assert!(evr.try_recv().is_err(), "no error events");
        let mut pkts = vec![];
        while let Ok(TxOut::Opus(p)) = rx.try_recv() {
            pkts.push(p);
        }
        let real: Vec<_> = pkts.iter().filter(|p| p.as_slice() != OPUS_SILENCE).collect();
        eprintln!("{} packets, {} non-silent", pkts.len(), real.len());
        assert!(real.len() > 50, "about 2 s of 20 ms frames: {}", real.len());
        let mut dec = opus2::Decoder::new(SAMPLE_RATE, Channels::Stereo).unwrap();
        let mut pcm = vec![0f32; FRAME_SAMPLES];
        let mut peak = 0f32;
        for p in real.iter().skip(10) {
            let n = dec.decode_float(p, &mut pcm, false).unwrap();
            assert_eq!(n, FRAME);
            peak = pcm.iter().fold(peak, |m, s| m.max(s.abs()));
        }
        eprintln!("decoded peak {peak:.3}");
        assert!(peak > 0.05);
    }
}
