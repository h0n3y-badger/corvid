//! Audio I/O through PipeWire's PulseAudio server (pipewire-pulse): device
//! listing, a capture thread (mic -> Opus) and a playback thread (Opus ->
//! speakers). Each thread blocks only on its own device; everything else
//! is atomics and non-blocking queues.
//!
//! Why Pulse and not ALSA (cpal) or the native PipeWire API: it addresses
//! PipeWire nodes by name (so `set_config` can pick a device), honours
//! PULSE_SOURCE / PULSE_SINK, has explicit latency control, and its Rust
//! bindings need no bindgen/libclang.
// SPDX-License-Identifier: MIT

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use libpulse_binding as pulse;
use libpulse_simple_binding::Simple;
use pulse::callbacks::ListResult;
use pulse::context::{Context, FlagSet, State};
use pulse::def::BufferAttr;
use pulse::mainloop::standard::{IterateResult, Mainloop};
use pulse::sample::{Format, Spec};
use pulse::stream::Direction;

use corvid_discord::model::Id;

use crate::dsp::{BLOCK, SAMPLE_RATE, TxOut, TxPipeline, TxSettings};
use crate::rx::{CHANNELS, RxCtl, RxEngine, RxPacket, TICK_SAMPLES};
use crate::{AudioDevice, Shared, VoiceConfig, VoiceEvent};

const APP_NAME: &str = "corvid";
const BYTES_PER_MS_MONO: u32 = SAMPLE_RATE / 1000 * 4;
const BYTES_PER_MS_STEREO: u32 = BYTES_PER_MS_MONO * 2;

// ------------------------------------------------------------------ devices

/// (inputs, outputs) from the Pulse server; monitors are not inputs.
pub fn list_devices() -> Result<(Vec<AudioDevice>, Vec<AudioDevice>), String> {
    let mut ml = Mainloop::new().ok_or("no pulse mainloop")?;
    let mut ctx = Context::new(&ml, APP_NAME).ok_or("no pulse context")?;
    ctx.connect(None, FlagSet::NOAUTOSPAWN, None)
        .map_err(|e| format!("pulse connect: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let IterateResult::Err(e) = ml.iterate(false) {
            return Err(format!("pulse: {e}"));
        }
        match ctx.get_state() {
            State::Ready => break,
            State::Failed | State::Terminated => return Err("pulse server unavailable".into()),
            _ => {}
        }
        if Instant::now() > deadline {
            return Err("pulse server timed out".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let defaults: Rc<RefCell<(Option<String>, Option<String>)>> = Rc::default();
    let inputs: Rc<RefCell<Vec<AudioDevice>>> = Rc::default();
    let outputs: Rc<RefCell<Vec<AudioDevice>>> = Rc::default();
    let intro = ctx.introspect();
    let d = defaults.clone();
    let op1 = intro.get_server_info(move |si| {
        *d.borrow_mut() = (
            si.default_source_name.as_ref().map(|s| s.to_string()),
            si.default_sink_name.as_ref().map(|s| s.to_string()),
        );
    });
    let i = inputs.clone();
    let op2 = intro.get_source_info_list(move |r| {
        if let ListResult::Item(s) = r
            && s.monitor_of_sink.is_none()
            && let Some(name) = &s.name
        {
            i.borrow_mut().push(AudioDevice {
                name: name.to_string(),
                description: s
                    .description
                    .as_ref()
                    .map(|d| d.to_string())
                    .unwrap_or_else(|| name.to_string()),
                is_default: false,
            });
        }
    });
    let o = outputs.clone();
    let op3 = intro.get_sink_info_list(move |r| {
        if let ListResult::Item(s) = r
            && let Some(name) = &s.name
        {
            o.borrow_mut().push(AudioDevice {
                name: name.to_string(),
                description: s
                    .description
                    .as_ref()
                    .map(|d| d.to_string())
                    .unwrap_or_else(|| name.to_string()),
                is_default: false,
            });
        }
    });
    use pulse::operation::State as OpState;
    while [op1.get_state(), op2.get_state(), op3.get_state()].contains(&OpState::Running) {
        if let IterateResult::Err(e) = ml.iterate(false) {
            return Err(format!("pulse: {e}"));
        }
        if Instant::now() > deadline {
            return Err("pulse introspection timed out".into());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    ctx.disconnect();
    let (def_in, def_out) = defaults.borrow().clone();
    let mut ins = inputs.borrow().clone();
    let mut outs = outputs.borrow().clone();
    for d in ins.iter_mut() {
        d.is_default = Some(&d.name) == def_in.as_ref();
    }
    for d in outs.iter_mut() {
        d.is_default = Some(&d.name) == def_out.as_ref();
    }
    Ok((ins, outs))
}

pub(crate) fn open_record(dev: Option<&str>) -> Result<Simple, String> {
    let spec = Spec {
        format: Format::F32le,
        channels: 1,
        rate: SAMPLE_RATE,
    };
    // 10 ms fragments: capture latency stays at one RNNoise block.
    let attr = BufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: 10 * BYTES_PER_MS_MONO,
    };
    Simple::new(
        None,
        APP_NAME,
        Direction::Record,
        dev,
        "Voice chat (microphone)",
        &spec,
        None,
        Some(&attr),
    )
    .map_err(|e| e.to_string().unwrap_or_else(|| format!("{e:?}")))
}

pub(crate) fn open_playback(dev: Option<&str>) -> Result<Simple, String> {
    let spec = Spec {
        format: Format::F32le,
        channels: CHANNELS as u8,
        rate: SAMPLE_RATE,
    };
    let attr = BufferAttr {
        maxlength: u32::MAX,
        tlength: 40 * BYTES_PER_MS_STEREO,
        prebuf: 20 * BYTES_PER_MS_STEREO,
        minreq: 10 * BYTES_PER_MS_STEREO,
        fragsize: u32::MAX,
    };
    Simple::new(
        None,
        APP_NAME,
        Direction::Playback,
        dev,
        "Voice chat",
        &spec,
        None,
        Some(&attr),
    )
    .map_err(|e| e.to_string().unwrap_or_else(|| format!("{e:?}")))
}

/// With echo cancellation on and no explicit device, prefer a PipeWire
/// echo-cancel source (module-echo-cancel / libpipewire-module-echo-cancel).
fn pick_input(cfg: &VoiceConfig) -> Option<String> {
    if cfg.input_device.is_some() || !cfg.echo_cancellation {
        return cfg.input_device.clone();
    }
    list_devices().ok().and_then(|(ins, _)| {
        ins.into_iter()
            .find(|d| d.name.contains("echo-cancel") || d.name.contains("echo_cancel"))
            .map(|d| d.name)
    })
}

/// Sleep up to `d` in small steps, returning early on stop.
fn nap(shared: &Shared, d: Duration) {
    let end = Instant::now() + d;
    while Instant::now() < end && !shared.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10).min(end - Instant::now()));
    }
}

// ------------------------------------------------------------------ capture

pub fn spawn_capture(
    shared: Arc<Shared>,
    ctl: Receiver<VoiceConfig>,
    mut cfg: VoiceConfig,
    tx: tokio::sync::mpsc::Sender<TxOut>,
    events: async_channel::Sender<VoiceEvent>,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("corvid-voice-mic".into())
        .spawn(move || {
            let mut pipeline = match TxPipeline::new() {
                Ok(p) => p,
                Err(e) => {
                    let _ = events.try_send(VoiceEvent::Error(format!("opus encoder: {e}")));
                    return;
                }
            };
            let mut stream: Option<Simple> = None;
            let mut failing = false;
            let mut bytes = [0u8; BLOCK * 4];
            let mut block = [0f32; BLOCK];
            let mut outs: Vec<TxOut> = Vec::with_capacity(16);
            let flush = |outs: &mut Vec<TxOut>| {
                for o in outs.drain(..) {
                    if let TxOut::Speaking(s) = o {
                        let _ = events.try_send(VoiceEvent::SelfSpeaking(s));
                    }
                    // Never block on the network side: drop if it's backed up.
                    let _ = tx.try_send(o);
                }
            };
            while !shared.stop.load(Ordering::Relaxed) {
                while let Ok(new) = ctl.try_recv() {
                    if new.input_device != cfg.input_device
                        || new.echo_cancellation != cfg.echo_cancellation
                    {
                        stream = None;
                    }
                    cfg = new;
                }
                let muted =
                    shared.muted.load(Ordering::Relaxed) || shared.deaf.load(Ordering::Relaxed);
                if muted {
                    pipeline.stop(&mut outs);
                    flush(&mut outs);
                    // Release the mic while muted (privacy indicator off, and a
                    // Bluetooth headset can stay in its high quality profile).
                    stream = None;
                    nap(&shared, Duration::from_millis(20));
                    continue;
                }
                let Some(s) = stream.as_ref() else {
                    match open_record(pick_input(&cfg).as_deref()) {
                        Ok(s) => {
                            stream = Some(s);
                            failing = false;
                        }
                        Err(e) => {
                            if !failing {
                                let _ = events.try_send(VoiceEvent::Error(format!(
                                    "microphone unavailable: {e}"
                                )));
                                failing = true;
                            }
                            nap(&shared, Duration::from_secs(1));
                        }
                    }
                    continue;
                };
                if let Err(e) = s.read(&mut bytes) {
                    let _ = events.try_send(VoiceEvent::Error(format!(
                        "microphone lost: {}",
                        e.to_string().unwrap_or_default()
                    )));
                    stream = None;
                    failing = true;
                    pipeline.stop(&mut outs);
                    flush(&mut outs);
                    continue;
                }
                for (d, c) in block.iter_mut().zip(bytes.as_chunks::<4>().0) {
                    *d = f32::from_le_bytes(*c);
                }
                let settings = TxSettings {
                    gain: cfg.input_gain,
                    noise_suppression: cfg.noise_suppression,
                    vad_threshold_db: cfg.vad_threshold_db,
                    push_to_talk: cfg.push_to_talk,
                    ptt_pressed: shared.ptt.load(Ordering::Relaxed),
                    muted: false,
                };
                pipeline.push_block(&block, &settings, &mut outs);
                flush(&mut outs);
            }
            pipeline.stop(&mut outs);
            flush(&mut outs);
        })
}

// ------------------------------------------------------------------ playback

pub fn spawn_playback(
    shared: Arc<Shared>,
    ctl: Receiver<RxCtl>,
    mut device: Option<String>,
    output_volume: f32,
    mut packets: rtrb::Consumer<RxPacket>,
    events: async_channel::Sender<VoiceEvent>,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("corvid-voice-out".into())
        .spawn(move || {
            let mut engine = RxEngine::new();
            engine.output_volume = output_volume;
            let mut stream: Option<Simple> = None;
            let mut failing = false;
            let mut retry_at = Instant::now();
            let mut out = vec![0f32; TICK_SAMPLES];
            let mut bytes = vec![0u8; TICK_SAMPLES * 4];
            let mut speaking: Vec<(u64, bool)> = Vec::with_capacity(8);
            let mut next_tick = Instant::now();
            while !shared.stop.load(Ordering::Relaxed) {
                while let Ok(c) = ctl.try_recv() {
                    match c {
                        RxCtl::Device(d) => {
                            if d != device {
                                device = d;
                                stream = None;
                                retry_at = Instant::now();
                            }
                        }
                        other => engine.control(other, &mut speaking),
                    }
                }
                engine.deaf = shared.deaf.load(Ordering::Relaxed);
                while let Ok(p) = packets.pop() {
                    engine.push(&p);
                }
                if stream.is_none() && Instant::now() >= retry_at {
                    match open_playback(device.as_deref()) {
                        Ok(s) => {
                            stream = Some(s);
                            failing = false;
                        }
                        Err(e) => {
                            if !failing {
                                let _ = events.try_send(VoiceEvent::Error(format!(
                                    "speakers unavailable: {e}"
                                )));
                                failing = true;
                            }
                            retry_at = Instant::now() + Duration::from_secs(1);
                        }
                    }
                }
                engine.tick(&mut out, &mut speaking);
                for (user, s) in speaking.drain(..) {
                    let _ = events.try_send(VoiceEvent::Speaking {
                        user: Id(user),
                        speaking: s,
                    });
                }
                match stream.as_ref() {
                    Some(s) => {
                        for (b, x) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&out) {
                            *b = x.to_le_bytes();
                        }
                        // Blocks until the device has room: this paces the loop.
                        if let Err(e) = s.write(&bytes) {
                            let _ = events.try_send(VoiceEvent::Error(format!(
                                "speakers lost: {}",
                                e.to_string().unwrap_or_default()
                            )));
                            stream = None;
                            failing = true;
                            retry_at = Instant::now() + Duration::from_millis(500);
                        }
                        next_tick = Instant::now();
                    }
                    None => {
                        // No device: keep the 20 ms clock so speaking indicators
                        // and buffers keep moving.
                        next_tick += Duration::from_millis(20);
                        let now = Instant::now();
                        if next_tick > now {
                            std::thread::sleep(next_tick - now);
                        } else {
                            next_tick = now;
                        }
                    }
                }
            }
            if let Some(s) = stream {
                let _ = s.flush();
            }
        })
}

#[cfg(test)]
pub(crate) fn open_record_for_test(dev: &str) -> Simple {
    open_record(Some(dev)).expect("open monitor")
}

#[cfg(test)]
mod tests {
    //! Device smoke tests. Ignored by default (need a Pulse/PipeWire
    //! server). Run with e.g.
    //! `PULSE_SOURCE=resolve-no-mic PULSE_SINK=<null sink> cargo test -p corvid-voice audio_smoke -- --ignored --nocapture`.
    use super::*;
    use crate::dsp::{FRAME, level_dbfs};

    #[test]
    #[ignore]
    fn audio_smoke() {
        let (ins, outs) = list_devices().expect("pulse server");
        eprintln!("inputs:");
        for d in &ins {
            eprintln!(
                "  {}{} ({})",
                if d.is_default { "* " } else { "  " },
                d.name,
                d.description
            );
        }
        eprintln!("outputs:");
        for d in &outs {
            eprintln!(
                "  {}{} ({})",
                if d.is_default { "* " } else { "  " },
                d.name,
                d.description
            );
        }
        assert!(!outs.is_empty());

        // Capture 2 s from the default source through the real mic chain.
        let rec = open_record(None).expect("open capture");
        let mut pipeline = TxPipeline::new().unwrap();
        let settings = TxSettings {
            push_to_talk: true,
            ptt_pressed: true,
            ..Default::default()
        };
        let mut bytes = [0u8; BLOCK * 4];
        let mut block = [0f32; BLOCK];
        let mut outs_tx = vec![];
        let mut proc_max = Duration::ZERO;
        let mut proc_total = Duration::ZERO;
        let mut src_lat_max = Duration::ZERO;
        let mut level_max = -100f32;
        let t0 = Instant::now();
        for _ in 0..200 {
            rec.read(&mut bytes).expect("read");
            if let Ok(l) = rec.get_latency() {
                src_lat_max = src_lat_max.max(Duration::from_micros(l.0));
            }
            for (d, c) in block.iter_mut().zip(bytes.as_chunks::<4>().0) {
                *d = f32::from_le_bytes(*c);
            }
            level_max = level_max.max(level_dbfs(&block));
            let t = Instant::now();
            pipeline.push_block(&block, &settings, &mut outs_tx);
            let dt = t.elapsed();
            proc_max = proc_max.max(dt);
            proc_total += dt;
        }
        let wall = t0.elapsed();
        drop(rec);
        let frames = outs_tx
            .iter()
            .filter(|o| matches!(o, TxOut::Opus(_)))
            .count();
        eprintln!(
            "capture: 2 s in {wall:?}; {frames} Opus frames; peak block level {level_max:.1} dBFS; \
             source latency max {src_lat_max:?}; processing per 10 ms block avg {:?} max {proc_max:?}",
            proc_total / 200
        );
        assert!(frames >= 99, "a 20 ms frame per two blocks");
        // mic -> encoder: device/source buffering + frame accumulation (the
        // newest sample waits 0 ms, the oldest 20 ms) + processing.
        let worst = src_lat_max + Duration::from_millis(20) + proc_max;
        eprintln!(
            "mic->encoder latency: worst {worst:?} (source {src_lat_max:?} + 20 ms frame + {proc_max:?})"
        );

        // Play a quiet 1 s 440 Hz tone (amplitude 0.05, about -29 dBFS).
        let play = open_playback(None).expect("open playback");
        let tone: Vec<f32> = (0..SAMPLE_RATE as usize)
            .flat_map(|i| {
                let v = 0.05
                    * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / SAMPLE_RATE as f32).sin();
                [v, v]
            })
            .collect();
        let t = Instant::now();
        let mut lat_max = Duration::ZERO;
        for chunk in tone.chunks(FRAME * CHANNELS) {
            let mut b = Vec::with_capacity(chunk.len() * 4);
            for x in chunk {
                b.extend_from_slice(&x.to_le_bytes());
            }
            play.write(&b).expect("write");
            if let Ok(l) = play.get_latency() {
                lat_max = lat_max.max(Duration::from_micros(l.0));
            }
        }
        play.drain().expect("drain");
        eprintln!(
            "playback: 1 s tone written+drained in {:?}; sink latency max {lat_max:?}",
            t.elapsed()
        );
    }
}
