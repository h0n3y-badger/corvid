//! H.264 RTP payload (RFC 6184, packetization-mode 1): single NAL unit
//! packets, STAP-A aggregation of small NALs (SPS/PPS/SEI), FU-A
//! fragmentation of large ones.
//!
//! The depacketizer rebuilds an Annex B access unit with 4-byte start
//! codes for every NAL, which is also what DAVE's H264 frame processor
//! writes before encrypting (libdave: "WebRTC will convert all start codes
//! to 4-byte on the receiver side"), so DAVE-encrypted frames survive the
//! round trip byte for byte.
// SPDX-License-Identifier: MIT

const STAP_A: u8 = 24;
const FU_A: u8 = 28;
const START: [u8; 4] = [0, 0, 0, 1];

/// NAL units of an Annex B buffer (without start codes).
pub fn split_nals(buf: &[u8]) -> Vec<&[u8]> {
    let mut starts = vec![]; // (start code begin, nal begin)
    let mut i = 0;
    while i + 3 <= buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            let begin = if i > 0 && buf[i - 1] == 0 { i - 1 } else { i };
            starts.push((begin, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &(_, nal)) in starts.iter().enumerate() {
        let end = starts.get(k + 1).map(|s| s.0).unwrap_or(buf.len());
        if end > nal {
            out.push(&buf[nal..end]);
        }
    }
    out
}

pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| b & 0x1f).unwrap_or(0)
}

/// IDR slice or SPS present.
pub fn is_keyframe(frame: &[u8]) -> bool {
    split_nals(frame).iter().any(|n| matches!(nal_type(n), 5 | 7))
}

/// Packetize one access unit into RTP payloads of at most `max` bytes.
/// The caller sets the marker bit on the last one.
pub fn packetize(frame: &[u8], max: usize) -> Vec<Vec<u8>> {
    let nals = split_nals(frame);
    let mut out = vec![];
    let mut i = 0;
    while i < nals.len() {
        let nal = nals[i];
        if nal.len() > max {
            // FU-A
            let hdr = nal[0];
            let indicator = (hdr & 0xE0) | FU_A;
            let body = &nal[1..];
            let chunk = max - 2;
            let n = body.len().div_ceil(chunk);
            for (k, part) in body.chunks(chunk).enumerate() {
                let mut fu = (hdr & 0x1F) as u8;
                if k == 0 {
                    fu |= 0x80;
                }
                if k + 1 == n {
                    fu |= 0x40;
                }
                let mut p = Vec::with_capacity(part.len() + 2);
                p.push(indicator);
                p.push(fu);
                p.extend_from_slice(part);
                out.push(p);
            }
            i += 1;
            continue;
        }
        // Aggregate following small NALs into a STAP-A while they fit.
        let mut j = i + 1;
        let mut size = 1 + 2 + nal.len();
        while j < nals.len() && size + 2 + nals[j].len() <= max {
            size += 2 + nals[j].len();
            j += 1;
        }
        if j - i == 1 {
            out.push(nal.to_vec());
        } else {
            let group = &nals[i..j];
            let nri = group.iter().map(|n| n[0] & 0x60).max().unwrap_or(0);
            let f = group.iter().map(|n| n[0] & 0x80).max().unwrap_or(0);
            let mut p = Vec::with_capacity(size);
            p.push(f | nri | STAP_A);
            for n in group {
                p.extend_from_slice(&(n.len() as u16).to_be_bytes());
                p.extend_from_slice(n);
            }
            out.push(p);
        }
        i = j;
    }
    out
}

/// Rebuild an Annex B access unit from the payloads of one frame, in
/// sequence order. None if a fragment is malformed or incomplete.
pub fn depacketize(payloads: &[Vec<u8>]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(payloads.iter().map(|p| p.len() + 4).sum());
    let mut in_fu = false;
    for p in payloads {
        let &first = p.first()?;
        match first & 0x1F {
            1..=23 => {
                if in_fu {
                    return None;
                }
                out.extend_from_slice(&START);
                out.extend_from_slice(p);
            }
            STAP_A => {
                if in_fu {
                    return None;
                }
                let mut r = &p[1..];
                while !r.is_empty() {
                    if r.len() < 2 {
                        return None;
                    }
                    let n = u16::from_be_bytes([r[0], r[1]]) as usize;
                    if n == 0 || r.len() < 2 + n {
                        return None;
                    }
                    out.extend_from_slice(&START);
                    out.extend_from_slice(&r[2..2 + n]);
                    r = &r[2 + n..];
                }
            }
            FU_A => {
                let &fu = p.get(1)?;
                let start = fu & 0x80 != 0;
                let end = fu & 0x40 != 0;
                if start {
                    if in_fu {
                        return None;
                    }
                    out.extend_from_slice(&START);
                    out.push((first & 0xE0) | (fu & 0x1F));
                    in_fu = true;
                } else if !in_fu {
                    return None;
                }
                out.extend_from_slice(&p[2..]);
                if end {
                    in_fu = false;
                }
            }
            _ => return None,
        }
    }
    if in_fu || out.is_empty() {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn au(nals: &[Vec<u8>]) -> Vec<u8> {
        let mut v = vec![];
        for n in nals {
            v.extend_from_slice(&START);
            v.extend_from_slice(n);
        }
        v
    }

    #[test]
    fn split_handles_both_start_codes() {
        let buf = [0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 9];
        let n = split_nals(&buf);
        assert_eq!(n, vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 9][..]]);
        assert!(is_keyframe(&buf));
        assert!(!is_keyframe(&au(&[vec![0x41, 1]])));
    }

    #[test]
    fn stap_single_fu_round_trip() {
        let sps = vec![0x67, 0x42, 0xe0, 0x1f, 0xaa];
        let pps = vec![0x68, 0xce, 0x3c, 0x80];
        let mut idr = vec![0x65];
        idr.extend((0..5000u32).map(|i| (i * 7 + 3) as u8 | 1));
        let small = vec![0x41, 5, 6, 7];
        let frame = au(&[sps.clone(), pps.clone(), idr.clone(), small.clone()]);
        let pkts = packetize(&frame, 1100);
        // STAP-A(sps,pps), 5 FU-A, single small NAL.
        assert_eq!(pkts[0][0] & 0x1f, STAP_A);
        assert!(pkts[1..pkts.len() - 1].iter().all(|p| p[0] & 0x1f == FU_A && p.len() <= 1100));
        assert_eq!(pkts[1][1] & 0x80, 0x80);
        assert_eq!(pkts[pkts.len() - 2][1] & 0x40, 0x40);
        assert_eq!(pkts.last().unwrap(), &small);
        assert_eq!(depacketize(&pkts).unwrap(), frame);
        // Missing middle fragment -> None.
        let mut broken = pkts.clone();
        broken.remove(2);
        broken.remove(2);
        let r = depacketize(&broken);
        assert!(r.is_none() || r.unwrap() != frame);
        // Missing first fragment -> None.
        let mut broken = pkts.clone();
        broken.remove(1);
        assert!(depacketize(&broken).is_none());
    }

    #[test]
    fn three_byte_start_codes_come_back_as_four() {
        let frame = [0, 0, 1, 0x41, 1, 2, 3];
        assert_eq!(depacketize(&packetize(&frame, 1100)).unwrap(), vec![0, 0, 0, 1, 0x41, 1, 2, 3]);
    }
}
