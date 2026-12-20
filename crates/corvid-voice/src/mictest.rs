//! Settings-page mic test: live input level (after gain and noise
//! suppression, the signal the VAD sees), whether the VAD gate would be
//! open, and optional loopback of the gated, processed mic to an output
//! device ("Let's check"). Also a short output test tone.
//!
//! Runs on its own thread with its own Pulse streams; independent of any
//! call. Dropping the handle stops it and releases the devices.
// SPDX-License-Identifier: MIT

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nnnoiseless::DenoiseState;

use crate::audio::{open_playback, open_record};
use crate::dsp::{BLOCK, Gate, SAMPLE_RATE, VAD_HANGOVER_MS, level_dbfs};
use crate::rx::CHANNELS;

#[derive(Debug, Clone, PartialEq)]
pub enum MicTestEvent {
    /// Every 20 ms: level in dBFS (-100..0) and whether the VAD is open.
    Level { db: f32, open: bool },
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MicTestSettings {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub input_gain: f32,
    pub noise_suppression: bool,
    pub vad_threshold_db: f32,
    /// Play the processed, gated mic back.
    pub loopback: bool,
    pub output_volume: f32,
}

impl Default for MicTestSettings {
    fn default() -> Self {
        Self { input_device: None, output_device: None, input_gain: 1.0, noise_suppression: true, vad_threshold_db: -50.0, loopback: false, output_volume: 1.0 }
    }
}

pub struct MicTest {
    stop: Arc<AtomicBool>,
    settings: Arc<Mutex<MicTestSettings>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// One 10 ms block through gain -> RNNoise -> gate; returns the level.
pub(crate) struct MicProc {
    denoise: Box<DenoiseState<'static>>,
    gate: Gate,
    scratch_in: [f32; BLOCK],
    scratch_out: [f32; BLOCK],
    pub out: [f32; BLOCK],
    acc: Vec<f32>,
    pub level_db: f32,
    pub open: bool,
}

impl MicProc {
    pub fn new() -> Self {
        Self { denoise: DenoiseState::new(), gate: Gate::new(), scratch_in: [0.0; BLOCK], scratch_out: [0.0; BLOCK], out: [0.0; BLOCK], acc: Vec::with_capacity(BLOCK * 2), level_db: -100.0, open: false }
    }

    /// Returns true every 20 ms (when `level_db`/`open` were updated).
    pub fn push(&mut self, block: &[f32], s: &MicTestSettings) -> bool {
        let gain = s.input_gain.clamp(0.0, 2.0);
        if s.noise_suppression {
            for (d, x) in self.scratch_in.iter_mut().zip(block) {
                *d = (x * gain).clamp(-1.0, 1.0) * 32767.0;
            }
            self.denoise.process_frame(&mut self.scratch_out, &self.scratch_in);
            for (d, x) in self.out.iter_mut().zip(&self.scratch_out) {
                *d = x / 32767.0;
            }
        } else {
            for (d, x) in self.out.iter_mut().zip(block) {
                *d = (x * gain).clamp(-1.0, 1.0);
            }
        }
        self.acc.extend_from_slice(&self.out);
        if self.acc.len() < BLOCK * 2 {
            return false;
        }
        self.level_db = level_dbfs(&self.acc);
        self.open = self.gate.update(self.level_db > s.vad_threshold_db, VAD_HANGOVER_MS);
        self.acc.clear();
        true
    }
}

impl MicTest {
    pub fn start(settings: MicTestSettings) -> (MicTest, async_channel::Receiver<MicTestEvent>) {
        let (tx, rx) = async_channel::bounded(64);
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(settings));
        let (st, sh) = (stop.clone(), shared.clone());
        let thread = std::thread::Builder::new().name("corvid-mictest".into()).spawn(move || run(st, sh, tx)).ok();
        (MicTest { stop, settings: shared, thread }, rx)
    }

    pub fn set(&self, settings: MicTestSettings) {
        if let Ok(mut s) = self.settings.lock() {
            *s = settings;
        }
    }

    pub fn settings(&self) -> MicTestSettings {
        self.settings.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

impl Drop for MicTest {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(stop: Arc<AtomicBool>, settings: Arc<Mutex<MicTestSettings>>, tx: async_channel::Sender<MicTestEvent>) {
    let mut proc_ = MicProc::new();
    let mut cur = settings.lock().map(|s| s.clone()).unwrap_or_default();
    let mut rec = None;
    let mut play = None;
    let mut bytes = [0u8; BLOCK * 4];
    let mut block = [0f32; BLOCK];
    let mut out_bytes = vec![0u8; BLOCK * CHANNELS * 4];
    let mut fail_reported = false;
    // Gated output fades in/out over one block to avoid clicks.
    let mut env = 0f32;
    while !stop.load(Ordering::Relaxed) {
        let new = settings.lock().map(|s| s.clone()).unwrap_or_default();
        if new.input_device != cur.input_device {
            rec = None;
        }
        if new.output_device != cur.output_device || !new.loopback {
            play = None;
        }
        cur = new;
        if rec.is_none() {
            match open_record(cur.input_device.as_deref()) {
                Ok(r) => {
                    rec = Some(r);
                    fail_reported = false;
                }
                Err(e) => {
                    if !fail_reported {
                        let _ = tx.try_send(MicTestEvent::Error(format!("microphone unavailable: {e}")));
                        fail_reported = true;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
            }
        }
        let Some(r) = rec.as_ref() else { continue };
        if r.read(&mut bytes).is_err() {
            rec = None;
            continue;
        }
        for (d, c) in block.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *d = f32::from_le_bytes(*c);
        }
        if proc_.push(&block, &cur) && tx.try_send(MicTestEvent::Level { db: proc_.level_db, open: proc_.open }).is_err() && tx.is_closed() {
            break;
        }
        if cur.loopback {
            if play.is_none() {
                match open_playback(cur.output_device.as_deref()) {
                    Ok(p) => play = Some(p),
                    Err(e) => {
                        let _ = tx.try_send(MicTestEvent::Error(format!("output unavailable: {e}")));
                        let mut s = settings.lock().unwrap_or_else(|e| e.into_inner());
                        s.loopback = false;
                        continue;
                    }
                }
            }
            let target = if proc_.open { 1.0 } else { 0.0 };
            let vol = cur.output_volume.clamp(0.0, 2.0);
            for (i, x) in proc_.out.iter().enumerate() {
                env += (target - env) / BLOCK as f32 * if i == 0 { 1.0 } else { 1.0 };
                let v = (x * env * vol).clamp(-1.0, 1.0).to_le_bytes();
                for c in 0..CHANNELS {
                    let o = (i * CHANNELS + c) * 4;
                    out_bytes[o..o + 4].copy_from_slice(&v);
                }
            }
            if let Some(p) = play.as_ref()
                && p.write(&out_bytes).is_err()
            {
                play = None;
            }
        }
    }
}

/// Play a short two-note chime on `device` (blocks ~0.8 s; call off the UI
/// thread).
pub fn play_test_tone(device: Option<&str>, volume: f32) -> Result<(), String> {
    let p = open_playback(device)?;
    let pcm = test_tone(volume);
    let mut bytes = Vec::with_capacity(pcm.len() * CHANNELS * 4);
    for x in pcm {
        for _ in 0..CHANNELS {
            bytes.extend_from_slice(&x.to_le_bytes());
        }
    }
    p.write(&bytes).map_err(|e| e.to_string().unwrap_or_default())?;
    p.drain().map_err(|e| e.to_string().unwrap_or_default())
}

/// Mono samples of the test chime (C5 then G5, 0.3 s each, faded).
pub fn test_tone(volume: f32) -> Vec<f32> {
    let n = (SAMPLE_RATE as f32 * 0.3) as usize;
    let amp = 0.25 * volume.clamp(0.0, 2.0);
    let mut v = Vec::with_capacity(n * 2);
    for f in [523.25f32, 783.99] {
        for i in 0..n {
            let t = i as f32 / SAMPLE_RATE as f32;
            let fade = (i.min(n - i) as f32 / (SAMPLE_RATE as f32 * 0.02)).min(1.0);
            v.push((t * f * std::f32::consts::TAU).sin() * amp * fade);
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_levels_and_gate() {
        let mut p = MicProc::new();
        let s = MicTestSettings { noise_suppression: false, vad_threshold_db: -30.0, ..Default::default() };
        let quiet = [0.001f32; BLOCK];
        let mut updates = 0;
        for _ in 0..10 {
            updates += p.push(&quiet, &s) as u32;
        }
        assert_eq!(updates, 5);
        assert!(p.level_db < -50.0 && !p.open);
        let loud: Vec<f32> = (0..BLOCK).map(|i| (i as f32 * 0.1).sin() * 0.5).collect();
        p.push(&loud, &s);
        p.push(&loud, &s);
        assert!(p.level_db > -10.0 && p.open);
    }

    /// Real Pulse devices: `CORVID_TEST_SOURCE` (e.g. a silent source) and
    /// `CORVID_TEST_SINK` (a null sink, so nothing is audible).
    #[test]
    #[ignore = "needs PipeWire/Pulse and CORVID_TEST_SOURCE / CORVID_TEST_SINK"]
    fn mic_test_against_pulse() {
        let src = std::env::var("CORVID_TEST_SOURCE").expect("CORVID_TEST_SOURCE");
        let sink = std::env::var("CORVID_TEST_SINK").expect("CORVID_TEST_SINK");
        let (t, rx) = MicTest::start(MicTestSettings { input_device: Some(src), output_device: Some(sink.clone()), loopback: true, ..Default::default() });
        let mut levels = 0;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while levels < 25 && std::time::Instant::now() < deadline {
            match rx.recv_blocking() {
                Ok(MicTestEvent::Level { db, .. }) => {
                    assert!((-100.0..=0.0).contains(&db));
                    levels += 1;
                }
                Ok(MicTestEvent::Error(e)) => panic!("{e}"),
                Err(_) => break,
            }
        }
        assert_eq!(levels, 25, "a level every 20 ms");
        drop(t);
        play_test_tone(Some(&sink), 0.5).unwrap();
    }

    #[test]
    fn tone_is_bounded() {
        let t = test_tone(1.0);
        assert_eq!(t.len(), 28800);
        assert!(t.iter().all(|x| x.abs() <= 0.25));
    }
}
