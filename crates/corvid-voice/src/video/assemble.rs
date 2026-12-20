//! Receive side, per video SSRC: collect RTP packets into frames, ask for
//! retransmission (NACK) of missing sequence numbers, give up on a frame
//! after a deadline and ask for a keyframe (PLI), and drop delta frames
//! until that keyframe arrives (they would decode to garbage).
//!
//! A frame is the run of packets from the one after the previous frame's
//! last packet up to the next marker packet (or the last packet before
//! the RTP timestamp changes, if a marker got lost).
// SPDX-License-Identifier: MIT

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::{seq_after, seq_diff};

/// Re-send a NACK for a still-missing packet after this long.
const NACK_RETRY: Duration = Duration::from_millis(50);
const NACK_TRIES: u8 = 4;
/// Give up on the oldest missing packet after this long.
const GIVE_UP: Duration = Duration::from_millis(350);
const PLI_EVERY: Duration = Duration::from_millis(500);
const MAX_PACKETS: usize = 4096;

struct Pkt {
    ts: u32,
    marker: bool,
    payload: Vec<u8>,
}

#[derive(Debug, PartialEq)]
pub enum Out {
    /// A complete frame's payloads in order.
    Frame { ts: u32, payloads: Vec<Vec<u8>> },
    Nack(Vec<u16>),
    Pli,
}

pub struct Assembler {
    pkts: HashMap<u16, Pkt>,
    /// First sequence number of the next frame (None until synced).
    next: Option<u16>,
    highest: Option<u16>,
    /// Missing seq -> (first noticed, last nacked, tries).
    missing: HashMap<u16, (Instant, Instant, u8)>,
    last_pli: Option<Instant>,
    pub need_keyframe: bool,
    pub frames_out: u64,
    pub frames_dropped: u64,
}

impl Default for Assembler {
    fn default() -> Self {
        Self::new()
    }
}

impl Assembler {
    pub fn new() -> Self {
        Self {
            pkts: HashMap::new(),
            next: None,
            highest: None,
            missing: HashMap::new(),
            last_pli: None,
            need_keyframe: true,
            frames_out: 0,
            frames_dropped: 0,
        }
    }

    /// Ask for a keyframe now (rate limited). Callers use this when the
    /// decoder failed or a frame was dropped downstream.
    pub fn request_keyframe(&mut self, now: Instant, out: &mut Vec<Out>) {
        self.need_keyframe = true;
        if self.last_pli.is_none_or(|t| now - t >= PLI_EVERY) {
            self.last_pli = Some(now);
            out.push(Out::Pli);
        }
    }

    pub fn push(&mut self, seq: u16, ts: u32, marker: bool, payload: &[u8], now: Instant, out: &mut Vec<Out>) {
        if payload.is_empty() {
            return; // padding-only (bandwidth probe)
        }
        match self.next {
            None => {
                // Assume the first packet we see starts a frame. If it was
                // mid-frame the depacketizer rejects that frame and the caller
                // asks for a keyframe; delta frames are dropped until one
                // arrives anyway. Ask for a keyframe now so we don't wait a GOP.
                if self.last_pli.is_none() {
                    self.request_keyframe(now, out);
                }
                self.next = Some(seq);
                self.highest = None;
            }
            Some(next) if seq_diff(seq, next) < 0 => return, // too old / duplicate
            _ => {}
        }
        if self.pkts.len() >= MAX_PACKETS {
            self.reset(now, out);
            return;
        }
        self.missing.remove(&seq);
        self.pkts.insert(seq, Pkt { ts, marker, payload: payload.to_vec() });
        match self.highest {
            Some(h) if !seq_after(seq, h) => {}
            Some(h) => {
                // New gap between h and seq?
                let mut s = h.wrapping_add(1);
                while s != seq {
                    if !self.pkts.contains_key(&s) {
                        self.missing.insert(s, (now, now.checked_sub(NACK_RETRY).unwrap_or(now), 0));
                    }
                    s = s.wrapping_add(1);
                }
                self.highest = Some(seq);
            }
            None => self.highest = Some(seq),
        }
        self.emit(out);
        self.poll(now, out);
    }

    fn reset(&mut self, now: Instant, out: &mut Vec<Out>) {
        self.pkts.clear();
        self.missing.clear();
        self.next = None;
        self.highest = None;
        self.request_keyframe(now, out);
    }

    /// Emit every complete frame starting at `next`.
    fn emit(&mut self, out: &mut Vec<Out>) {
        let Some(mut next) = self.next else { return };
        'frames: loop {
            let Some(first) = self.pkts.get(&next) else { break };
            let ts = first.ts;
            let mut s = next;
            let end = loop {
                match self.pkts.get(&s) {
                    None => break 'frames,
                    // marker lost; ts changed
                    Some(p) if p.ts != ts => break s.wrapping_sub(1),
                    Some(p) if p.marker => break s,
                    Some(_) => s = s.wrapping_add(1),
                }
                if seq_diff(s, next) > 4000 {
                    break 'frames;
                }
            };
            let mut payloads = Vec::with_capacity((end.wrapping_sub(next) as usize) + 1);
            let mut k = next;
            loop {
                if let Some(p) = self.pkts.remove(&k) {
                    payloads.push(p.payload);
                }
                if k == end {
                    break;
                }
                k = k.wrapping_add(1);
            }
            next = end.wrapping_add(1);
            self.frames_out += 1;
            out.push(Out::Frame { ts, payloads });
        }
        self.next = Some(next);
        self.missing.retain(|s, _| seq_diff(*s, next) >= 0);
    }

    /// Timers: NACK retries and giving up on lost packets. Call every ~20 ms.
    pub fn poll(&mut self, now: Instant, out: &mut Vec<Out>) {
        let Some(next) = self.next else { return };
        let mut nack = vec![];
        let mut give_up = false;
        for (s, (first, last, tries)) in self.missing.iter_mut() {
            if now - *first >= GIVE_UP {
                give_up = true;
                continue;
            }
            if *tries < NACK_TRIES && now - *last >= NACK_RETRY {
                *last = now;
                *tries += 1;
                nack.push(*s);
            }
        }
        if !nack.is_empty() {
            out.push(Out::Nack(nack));
        }
        if !give_up {
            return;
        }
        // Skip to the frame after the oldest hole: find the first marker at
        // or after the earliest missing packet.
        let oldest = self
            .missing
            .iter()
            .filter(|(_, (first, _, _))| now - *first >= GIVE_UP)
            .map(|(s, _)| *s)
            .min_by_key(|s| seq_diff(*s, next))
            .unwrap_or(next);
        let Some(h) = self.highest else { return };
        let mut s = oldest;
        let mut resume = None;
        while seq_diff(h, s) >= 0 {
            if self.pkts.get(&s).is_some_and(|p| p.marker) {
                resume = Some(s.wrapping_add(1));
                break;
            }
            s = s.wrapping_add(1);
        }
        let resume = resume.unwrap_or(h.wrapping_add(1));
        let mut k = next;
        while k != resume {
            self.pkts.remove(&k);
            k = k.wrapping_add(1);
        }
        self.missing.retain(|s, _| seq_diff(*s, resume) >= 0);
        self.next = Some(resume);
        self.frames_dropped += 1;
        self.request_keyframe(now, out);
        self.emit(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(out: &[Out]) -> Vec<(u32, usize)> {
        out.iter()
            .filter_map(|o| match o {
                Out::Frame { ts, payloads } => Some((*ts, payloads.len())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn in_order_reorder_nack_and_give_up() {
        let t0 = Instant::now();
        let mut a = Assembler::new();
        let mut out = vec![];
        // Sync: first marker at 65534 (wrap ahead).
        a.push(65534, 0, true, b"x", t0, &mut out);
        assert!(out.contains(&Out::Pli));
        out.clear();
        // Frame ts=3000: 65535, 0, 1(marker).
        a.push(65535, 3000, false, b"a", t0, &mut out);
        a.push(1, 3000, true, b"c", t0, &mut out);
        assert!(frames(&out).is_empty());
        assert_eq!(out, vec![Out::Nack(vec![0])]);
        out.clear();
        a.push(0, 3000, false, b"b", t0, &mut out);
        assert_eq!(frames(&out), vec![(3000, 3)]);
        out.clear();
        // Frame 6000 with seq 3 lost for good; frame 9000 complete.
        a.push(2, 6000, false, b"d", t0, &mut out);
        a.push(4, 6000, true, b"f", t0, &mut out);
        a.push(5, 9000, true, b"g", t0, &mut out);
        assert!(frames(&out).is_empty());
        out.clear();
        a.poll(t0 + Duration::from_millis(60), &mut out);
        assert_eq!(out, vec![Out::Nack(vec![3])]);
        out.clear();
        a.poll(t0 + Duration::from_millis(600), &mut out);
        assert_eq!(frames(&out), vec![(9000, 1)]);
        assert!(out.contains(&Out::Pli));
        assert_eq!(a.frames_dropped, 1);
        // Late retransmission of 3 is ignored.
        out.clear();
        a.push(3, 6000, false, b"e", t0, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn lost_marker_splits_on_timestamp() {
        let t0 = Instant::now();
        let mut a = Assembler::new();
        let mut out = vec![];
        a.push(9, 0, true, b"x", t0, &mut out);
        a.push(10, 100, false, b"a", t0, &mut out);
        a.push(11, 100, false, b"b", t0, &mut out); // marker lost
        a.push(12, 200, true, b"c", t0, &mut out);
        assert_eq!(frames(&out), vec![(0, 1), (100, 2), (200, 1)]);
    }
}
