//! Encoder -> packetizer -> depacketizer -> decoder, end to end on a
//! synthetic test pattern, for every encoder this machine has.
// SPDX-License-Identifier: MIT

use std::time::Instant;

use super::decode::Decoder;
use super::encode::{Encoder, EncoderSettings};
use super::source::test_pattern;
use super::{MAX_PAYLOAD, VideoCodec};

/// Mean absolute difference per channel between the source pattern and a
/// decoded BGRA picture of the same size.
fn mad(src: &super::source::RawFrame, pic: &super::decode::Picture) -> f64 {
    assert_eq!((src.width, src.height), (pic.width, pic.height));
    let mut sum = 0u64;
    let mut n = 0u64;
    for y in (0..src.height as usize).step_by(7) {
        for x in (0..src.width as usize).step_by(5) {
            for c in 0..3 {
                let a = src.data[y * src.stride + x * 4 + c] as i64;
                let b = pic.bgra[(y * pic.width as usize + x) * 4 + c] as i64;
                sum += (a - b).unsigned_abs();
                n += 1;
            }
        }
    }
    sum as f64 / n as f64
}

fn run(name: &str, codec: VideoCodec, hardware: bool, w: u32, h: u32, frames: u32) -> Option<(f64, std::time::Duration)> {
    let s = EncoderSettings { codec, width: w, height: h, fps: 30, bitrate: 4_000_000, hardware };
    let mut enc = match Encoder::new(&s) {
        Ok(e) if hardware || !e.name().contains("nvenc") => e,
        Ok(_) => return None,
        Err(e) => {
            eprintln!("{name}: skipped ({e})");
            return None;
        }
    };
    if hardware && !enc.name().contains("nvenc") {
        eprintln!("{name}: no hardware encoder, skipped");
        return None;
    }
    let mut dec = Decoder::new(codec, false, 4096).expect("decoder");
    let mut worst = 0f64;
    let mut decoded = 0;
    let mut enc_time = std::time::Duration::ZERO;
    for i in 0..frames {
        let raw = test_pattern(w, h, i);
        let t = Instant::now();
        let pkts = enc.encode(&raw, i == 10, i as i64 * 3000).unwrap();
        enc_time += t.elapsed();
        for p in pkts {
            if i == 0 || i == 10 {
                assert!(p.keyframe, "{name}: frame {i} must be a keyframe");
                assert!(codec.is_keyframe(&p.data), "{name}: keyframe detection");
            }
            let rtp = codec.packetize(&p.data, MAX_PAYLOAD);
            assert!(rtp.iter().all(|r| r.len() <= MAX_PAYLOAD));
            let back = codec.depacketize(&rtp).expect("depacketize");
            for pic in dec.decode(&back).unwrap_or_else(|e| panic!("{name}: decode {e}")) {
                decoded += 1;
                // The decoded frame lags by codec delay (0 with our settings).
                let src = test_pattern(w, h, i);
                worst = worst.max(mad(&src, &pic));
            }
        }
    }
    eprintln!("{name}: {}, {decoded}/{frames} decoded, worst MAD {worst:.2}, encode avg {:?}", enc.name(), enc_time / frames);
    assert!(decoded >= frames - 1, "{name}: zero-latency settings decode every frame ({decoded})");
    Some((worst, enc_time / frames))
}

#[test]
fn h264_software_round_trip() {
    let (mad, _) = run("h264/x264", VideoCodec::H264, false, 640, 360, 30).expect("libx264 is part of the ffmpeg build");
    assert!(mad < 12.0, "MAD {mad}");
}

#[test]
fn h264_nvenc_round_trip() {
    if let Some((mad, _)) = run("h264/nvenc", VideoCodec::H264, true, 1280, 720, 30) {
        assert!(mad < 12.0, "MAD {mad}");
    }
}

#[test]
fn av1_nvenc_round_trip() {
    if let Some((mad, _)) = run("av1/nvenc", VideoCodec::Av1, true, 1280, 720, 30) {
        assert!(mad < 12.0, "MAD {mad}");
    }
}

/// 1080p60 NVENC cost per frame, release only (prints numbers for docs).
#[test]
#[ignore = "benchmark: cargo test --release -p corvid-voice nvenc_1080p60_cost -- --ignored --nocapture"]
fn nvenc_1080p60_cost() {
    let s = EncoderSettings { codec: VideoCodec::H264, width: 1920, height: 1080, fps: 60, bitrate: 6_000_000, hardware: true };
    let mut enc = Encoder::new(&s).expect("nvenc");
    let frames: Vec<_> = (0..120).map(|i| test_pattern(1920, 1080, i)).collect();
    let t = Instant::now();
    let mut lat_max = std::time::Duration::ZERO;
    let mut bytes = 0;
    for (i, f) in frames.iter().enumerate() {
        let t1 = Instant::now();
        for p in enc.encode(f, false, i as i64 * 1500).unwrap() {
            bytes += p.data.len();
        }
        lat_max = lat_max.max(t1.elapsed());
    }
    let el = t.elapsed();
    eprintln!("{}: 120 frames 1080p in {el:?} ({:?}/frame, worst {lat_max:?}); {} kbit/s", enc.name(), el / 120, bytes * 8 / 2 / 1000);
}

/// A viewer that joins mid-stream (or after the frames sent before the
/// E2EE key existed were dropped) starts decoding at a requested keyframe:
/// that keyframe alone must be enough for a fresh decoder. Encode, drop the
/// first frames, force a keyframe, and decode only from there.
fn late_joiner(name: &str, codec: VideoCodec, hardware: bool) {
    let (w, h) = (1280, 720);
    let s = EncoderSettings { codec, width: w, height: h, fps: 30, bitrate: 4_000_000, hardware };
    let mut enc = match Encoder::new(&s) {
        Ok(e) if hardware == e.name().contains("nvenc") => e,
        Ok(e) => {
            eprintln!("{name}: got {} instead, skipped", e.name());
            return;
        }
        Err(e) => {
            eprintln!("{name}: skipped ({e})");
            return;
        }
    };
    // Frames 0..20 never reach the viewer.
    for i in 0..20 {
        enc.encode(&test_pattern(w, h, i), false, i as i64 * 3000).unwrap();
    }
    let mut dec = Decoder::new(codec, false, 4096).expect("decoder");
    let mut decoded = 0;
    let mut worst = 0f64;
    for i in 20..30 {
        for p in enc.encode(&test_pattern(w, h, i), i == 20, i as i64 * 3000).unwrap() {
            if i == 20 {
                assert!(p.keyframe && codec.is_keyframe(&p.data), "{name}: forced keyframe");
                if codec == VideoCodec::H264 {
                    let types = nal_types(&p.data);
                    assert!(types.contains(&7) && types.contains(&8) && types.contains(&5), "{name}: forced keyframe NAL types {types:?} (need SPS 7, PPS 8, IDR 5)");
                }
            }
            let back = codec.depacketize(&codec.packetize(&p.data, MAX_PAYLOAD)).expect("depacketize");
            for pic in dec.decode(&back).unwrap_or_else(|e| panic!("{name}: late joiner decode {e}")) {
                decoded += 1;
                worst = worst.max(mad(&test_pattern(w, h, i), &pic));
            }
        }
    }
    eprintln!("{name}: {}, late joiner decoded {decoded}/10, worst MAD {worst:.2}", enc.name());
    assert!(decoded >= 9, "{name}: a decoder starting at the forced keyframe decodes ({decoded}/10)");
    assert!(worst < 12.0, "{name}: picture correct (MAD {worst})");
}

/// H.264 Annex B NAL unit types in one access unit.
fn nal_types(au: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    let mut i = 0;
    while i + 3 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            out.push(au[i + 3] & 0x1f);
            i += 3;
        } else {
            i += 1;
        }
    }
    out
}

#[test]
fn h264_nvenc_late_joiner() {
    late_joiner("h264/nvenc", VideoCodec::H264, true);
}

#[test]
fn h264_software_late_joiner() {
    late_joiner("h264/x264", VideoCodec::H264, false);
}

#[test]
fn av1_nvenc_late_joiner() {
    late_joiner("av1/nvenc", VideoCodec::Av1, true);
}
