//! Mic side signal chain: gain -> RNNoise -> VAD/PTT gate -> Opus.
//! Pure and allocation-light; runs on the capture thread.
// SPDX-License-Identifier: MIT

use nnnoiseless::DenoiseState;
use opus2::{Application, Bitrate, Channels, Encoder, Signal};

use crate::crypto::{MAX_OPUS, OPUS_SILENCE};

pub const SAMPLE_RATE: u32 = 48_000;
/// 10 ms capture block (RNNoise's frame size).
pub const BLOCK: usize = 480;
/// 20 ms Opus frame.
pub const FRAME: usize = 960;
pub const FRAME_MS: u32 = 20;
pub const BITRATE: i32 = 64_000;
/// VAD hangover after the level drops below the threshold.
pub const VAD_HANGOVER_MS: u32 = 300;
/// PTT release tail (Discord's default release delay).
pub const PTT_RELEASE_MS: u32 = 20;
/// Silence frames sent when a talk spurt ends.
pub const TRAILING_SILENCE_FRAMES: usize = 5;

/// RMS level in dBFS (full scale = 1.0). Silence -> -100.
pub fn level_dbfs(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return -100.0;
    }
    let ms = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
    if ms <= 1e-10 {
        -100.0
    } else {
        (10.0 * ms.log10()).max(-100.0)
    }
}

/// Voice activity / push-to-talk gate, decided per 20 ms frame.
#[derive(Debug, Clone)]
pub struct Gate {
    open: bool,
    /// Frames left before closing.
    hold: u32,
}

impl Default for Gate {
    fn default() -> Self {
        Self::new()
    }
}

impl Gate {
    pub fn new() -> Self {
        Self {
            open: false,
            hold: 0,
        }
    }

    pub fn reset(&mut self) {
        self.open = false;
        self.hold = 0;
    }

    /// Feed one frame. `active` = level above threshold (VAD) or key held
    /// (PTT); `tail_ms` = how long to stay open after it stops.
    pub fn update(&mut self, active: bool, tail_ms: u32) -> bool {
        if active {
            self.open = true;
            self.hold = tail_ms.div_ceil(FRAME_MS);
        } else if self.open {
            if self.hold == 0 {
                self.open = false;
            } else {
                self.hold -= 1;
                if self.hold == 0 {
                    self.open = false;
                }
            }
        }
        self.open
    }
}

/// What the mic pipeline hands the network side.
#[derive(Debug, Clone, PartialEq)]
pub enum TxOut {
    /// Gate opened (send op 5 speaking before the next frame).
    Speaking(bool),
    /// One 20 ms Opus frame (or the 3-byte silence frame).
    Opus(Vec<u8>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TxSettings {
    pub gain: f32,
    pub noise_suppression: bool,
    pub vad_threshold_db: f32,
    pub push_to_talk: bool,
    pub ptt_pressed: bool,
    /// Muted or deafened.
    pub muted: bool,
}

impl Default for TxSettings {
    fn default() -> Self {
        Self {
            gain: 1.0,
            noise_suppression: true,
            vad_threshold_db: -50.0,
            push_to_talk: false,
            ptt_pressed: false,
            muted: false,
        }
    }
}

pub struct TxPipeline {
    encoder: Encoder,
    denoise: Box<DenoiseState<'static>>,
    gate: Gate,
    frame: Vec<f32>,
    /// Previous frame, sent as pre-roll when the gate opens so word onsets
    /// aren't clipped.
    preroll: Vec<f32>,
    have_preroll: bool,
    transmitting: bool,
    scratch_in: [f32; BLOCK],
    scratch_out: [f32; BLOCK],
    opus_buf: Vec<u8>,
    /// Level of the last frame (after gain/NS), dBFS.
    pub last_level_db: f32,
}

impl TxPipeline {
    pub fn new() -> Result<Self, String> {
        let mut encoder = Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Voip)
            .map_err(|e| e.to_string())?;
        encoder
            .set_bitrate(Bitrate::Bits(BITRATE))
            .map_err(|e| e.to_string())?;
        encoder
            .set_signal(Signal::Voice)
            .map_err(|e| e.to_string())?;
        encoder.set_inband_fec(true).map_err(|e| e.to_string())?;
        encoder.set_packet_loss_perc(5).map_err(|e| e.to_string())?;
        encoder.set_complexity(10).map_err(|e| e.to_string())?;
        Ok(Self {
            encoder,
            denoise: DenoiseState::new(),
            gate: Gate::new(),
            frame: Vec::with_capacity(FRAME),
            preroll: vec![0.0; FRAME],
            have_preroll: false,
            transmitting: false,
            scratch_in: [0.0; BLOCK],
            scratch_out: [0.0; BLOCK],
            opus_buf: vec![0u8; MAX_OPUS],
            last_level_db: -100.0,
        })
    }

    #[cfg(test)]
    pub fn is_transmitting(&self) -> bool {
        self.transmitting
    }

    /// End any talk spurt now (mute, device loss): trailing silence +
    /// speaking off.
    pub fn stop(&mut self, out: &mut Vec<TxOut>) {
        if self.transmitting {
            for _ in 0..TRAILING_SILENCE_FRAMES {
                out.push(TxOut::Opus(OPUS_SILENCE.to_vec()));
            }
            out.push(TxOut::Speaking(false));
            self.transmitting = false;
        }
        self.gate.reset();
        self.frame.clear();
        self.have_preroll = false;
    }

    /// Feed one 10 ms mono block (full scale 1.0).
    pub fn push_block(&mut self, block: &[f32], s: &TxSettings, out: &mut Vec<TxOut>) {
        debug_assert_eq!(block.len(), BLOCK);
        if s.muted {
            self.stop(out);
            return;
        }
        let gain = s.gain.clamp(0.0, 2.0);
        if s.noise_suppression {
            // RNNoise works in 16-bit scale.
            for (d, x) in self.scratch_in.iter_mut().zip(block) {
                *d = (x * gain).clamp(-1.0, 1.0) * 32767.0;
            }
            self.denoise
                .process_frame(&mut self.scratch_out, &self.scratch_in);
            self.frame
                .extend(self.scratch_out.iter().map(|x| x / 32767.0));
        } else {
            self.frame
                .extend(block.iter().map(|x| (x * gain).clamp(-1.0, 1.0)));
        }
        if self.frame.len() < FRAME {
            return;
        }
        let level = level_dbfs(&self.frame);
        self.last_level_db = level;
        let open = if s.push_to_talk {
            self.gate.update(s.ptt_pressed, PTT_RELEASE_MS)
        } else {
            self.gate
                .update(level > s.vad_threshold_db, VAD_HANGOVER_MS)
        };
        if open && !self.transmitting {
            self.transmitting = true;
            let _ = self.encoder.reset_state();
            out.push(TxOut::Speaking(true));
            if self.have_preroll && !s.push_to_talk {
                let pre = std::mem::take(&mut self.preroll);
                self.encode(&pre, out);
                self.preroll = pre;
            }
        }
        if open {
            let frame = std::mem::take(&mut self.frame);
            self.encode(&frame, out);
            self.frame = frame;
        } else if self.transmitting {
            self.stop(out);
        }
        std::mem::swap(&mut self.preroll, &mut self.frame);
        self.have_preroll = true;
        self.frame.clear();
    }

    fn encode(&mut self, pcm: &[f32], out: &mut Vec<TxOut>) {
        match self.encoder.encode_float(pcm, &mut self.opus_buf) {
            Ok(n) => out.push(TxOut::Opus(self.opus_buf[..n].to_vec())),
            Err(e) => log::warn!("opus encode failed: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn tone(freq: f32, amp: f32, n: usize, offset: usize) -> Vec<f32> {
        (0..n)
            .map(|i| {
                amp * (2.0 * std::f32::consts::PI * freq * (i + offset) as f32 / SAMPLE_RATE as f32)
                    .sin()
            })
            .collect()
    }

    #[test]
    fn dbfs() {
        assert_eq!(level_dbfs(&[0.0; 480]), -100.0);
        let full = tone(1000.0, 1.0, 4800, 0);
        assert!(
            (level_dbfs(&full) + 3.01).abs() < 0.1,
            "{}",
            level_dbfs(&full)
        );
        let quiet = tone(1000.0, 0.01, 4800, 0);
        assert!((level_dbfs(&quiet) + 43.0).abs() < 0.2);
    }

    #[test]
    fn vad_hangover() {
        let mut g = Gate::new();
        assert!(!g.update(false, VAD_HANGOVER_MS));
        assert!(g.update(true, VAD_HANGOVER_MS));
        // 300 ms hangover = 15 frames of staying open after activity stops.
        let mut open_frames = 0;
        while g.update(false, VAD_HANGOVER_MS) {
            open_frames += 1;
            assert!(open_frames < 100);
        }
        assert_eq!(open_frames, 14); // closes on the 15th quiet frame
        // Activity mid-hangover re-arms.
        g.update(true, VAD_HANGOVER_MS);
        for _ in 0..10 {
            g.update(false, VAD_HANGOVER_MS);
        }
        assert!(g.update(true, VAD_HANGOVER_MS));
        for _ in 0..14 {
            assert!(g.update(false, VAD_HANGOVER_MS));
        }
        assert!(!g.update(false, VAD_HANGOVER_MS));
        // PTT: 20 ms tail = 1 frame.
        let mut p = Gate::new();
        assert!(p.update(true, PTT_RELEASE_MS));
        assert!(!p.update(false, PTT_RELEASE_MS));
    }

    fn run(p: &mut TxPipeline, s: &TxSettings, samples: &[f32]) -> Vec<TxOut> {
        let mut out = vec![];
        for b in samples.as_chunks::<BLOCK>().0 {
            p.push_block(b, s, &mut out);
        }
        out
    }

    #[test]
    fn pipeline_vad_open_close_and_silence_tail() {
        let mut p = TxPipeline::new().unwrap();
        let s = TxSettings {
            noise_suppression: false,
            vad_threshold_db: -40.0,
            ..Default::default()
        };
        // 200 ms of near silence: nothing sent.
        assert!(run(&mut p, &s, &vec![0.0001; 9600]).is_empty());
        // 200 ms of tone: speaking + pre-roll + 10 frames.
        let out = run(&mut p, &s, &tone(440.0, 0.3, 9600, 0));
        assert_eq!(out[0], TxOut::Speaking(true));
        let frames = out.iter().filter(|o| matches!(o, TxOut::Opus(_))).count();
        assert_eq!(frames, 11);
        // 600 ms quiet: 15 hangover frames sent, then 5 silence + speaking off.
        let out = run(&mut p, &s, &vec![0.0; 28800]);
        let opus: Vec<_> = out
            .iter()
            .filter_map(|o| {
                if let TxOut::Opus(b) = o {
                    Some(b)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(opus.len(), 14 + 5);
        assert!(
            opus[opus.len() - 5..]
                .iter()
                .all(|b| b.as_slice() == OPUS_SILENCE)
        );
        assert_eq!(out.last(), Some(&TxOut::Speaking(false)));
        assert!(!p.is_transmitting());
    }

    #[test]
    fn pipeline_mute_and_ptt() {
        let mut p = TxPipeline::new().unwrap();
        let mut s = TxSettings {
            noise_suppression: true,
            push_to_talk: true,
            ..Default::default()
        };
        let loud = tone(300.0, 0.5, 4800, 0);
        // PTT not pressed: loud input sends nothing.
        assert!(run(&mut p, &s, &loud).is_empty());
        s.ptt_pressed = true;
        let out = run(&mut p, &s, &loud);
        assert_eq!(out[0], TxOut::Speaking(true));
        assert_eq!(out.len(), 1 + 5); // no pre-roll under PTT
        // Mute mid-spurt: 5 silence frames + speaking off, then nothing.
        s.muted = true;
        let out = run(&mut p, &s, &loud);
        assert_eq!(out.len(), 6);
        assert_eq!(out[5], TxOut::Speaking(false));
        assert!(run(&mut p, &s, &loud).is_empty());
    }

    #[test]
    fn opus_round_trip() {
        use opus2::Decoder;
        let mut p = TxPipeline::new().unwrap();
        let s = TxSettings {
            noise_suppression: false,
            vad_threshold_db: -60.0,
            ..Default::default()
        };
        let input = tone(440.0, 0.25, 48000, 0);
        let out = run(&mut p, &s, &input);
        let mut dec = Decoder::new(SAMPLE_RATE, Channels::Stereo).unwrap();
        let mut pcm = vec![0f32; FRAME * 2];
        let mut decoded = vec![];
        let mut bytes = 0;
        for o in out {
            if let TxOut::Opus(pkt) = o {
                bytes += pkt.len();
                let n = dec.decode_float(&pkt, &mut pcm, false).unwrap();
                assert_eq!(n, FRAME);
                decoded.extend(pcm.chunks(2).map(|c| c[0]));
            }
        }
        // ~64 kbit/s: 160 B per 20 ms frame, VBR.
        let frames = decoded.len() / FRAME;
        let avg = bytes / frames;
        assert!((100..=220).contains(&avg), "avg packet {avg} B");
        // Decoded tone has the same level (skip codec warm-up).
        let lvl_in = level_dbfs(&input[9600..]);
        let lvl_out = level_dbfs(&decoded[9600..]);
        assert!((lvl_in - lvl_out).abs() < 1.0, "{lvl_in} vs {lvl_out}");
        // And the same pitch: count zero crossings over 0.5 s.
        let zc = decoded[9600..33600]
            .windows(2)
            .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
            .count();
        assert!((215..=225).contains(&zc), "zero crossings {zc}");
    }

    #[test]
    fn noise_suppression_reduces_noise() {
        let mut p = TxPipeline::new().unwrap();
        let s = TxSettings {
            noise_suppression: true,
            vad_threshold_db: -100.0,
            ..Default::default()
        };
        // White-ish noise (LCG) at -30 dBFS.
        let mut x = 12345u32;
        let noise: Vec<f32> = (0..48000 * 3)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                ((x >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.035
            })
            .collect();
        let mut levels = vec![];
        let mut out = vec![];
        for b in noise.as_chunks::<BLOCK>().0 {
            p.push_block(b, &s, &mut out);
            levels.push(p.last_level_db);
        }
        let before = level_dbfs(&noise);
        let after = levels[levels.len() - 10..].iter().sum::<f32>() / 10.0;
        eprintln!(
            "NS levels: {:?}",
            levels.iter().step_by(25).collect::<Vec<_>>()
        );
        assert!(after < before - 10.0, "NS: {before} -> {after}");
    }

    /// RNNoise's algorithmic delay (overlap-add): measured with a tone onset.
    #[test]
    fn rnnoise_delay_is_one_block() {
        let mut d = DenoiseState::new();
        let mut input = vec![0f32; BLOCK * 10];
        input.extend(tone(300.0, 16000.0, BLOCK * 20, 0));
        let mut out = vec![];
        let mut o = [0f32; BLOCK];
        for b in input.as_chunks::<BLOCK>().0 {
            d.process_frame(&mut o, b);
            out.extend_from_slice(&o);
        }
        let onset_in = input.iter().position(|x| x.abs() > 1000.0).unwrap();
        let onset_out = out.iter().position(|x| x.abs() > 1000.0).unwrap();
        let delay = onset_out - onset_in;
        eprintln!("RNNoise delay: {delay} samples");
        assert!(delay <= BLOCK + 32, "{delay}");
    }

    /// Mic -> encoder processing cost per 20 ms frame (the algorithmic part
    /// of the latency is the frame itself: see the report in lib docs).
    #[test]
    fn pipeline_cost_is_small() {
        let mut p = TxPipeline::new().unwrap();
        let s = TxSettings {
            noise_suppression: true,
            vad_threshold_db: -60.0,
            ..Default::default()
        };
        let input = tone(440.0, 0.25, 48000 * 2, 0);
        let mut out = vec![];
        let t = std::time::Instant::now();
        for b in input.as_chunks::<BLOCK>().0 {
            p.push_block(b, &s, &mut out);
        }
        let per_frame = t.elapsed() / 100;
        eprintln!("mic pipeline cost per 20 ms frame (gain+RNNoise+VAD+Opus): {per_frame:?}");
        // Generous bound so debug builds pass; release is ~0.3 ms.
        assert!(per_frame < std::time::Duration::from_millis(15));
    }
}
