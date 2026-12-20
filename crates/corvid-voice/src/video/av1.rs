//! AV1 RTP payload (AOMedia "RTP Payload Format For AV1" v1.0, as used by
//! libwebrtc): a one-byte aggregation header `Z Y W W N 0 0 0`, then OBU
//! elements. OBU elements carry the OBU without its `obu_size` field; we
//! write W = 0 (every element LEB128 length-prefixed). Temporal
//! delimiter, tile list and padding OBUs are not sent.
//!
//! The depacketizer writes `obu_size` back for every OBU except the last
//! one of the frame, which keeps `obu_has_size_field = 0`. That is the
//! exact layout DAVE's AV1 frame processor encrypts (libdave clears the
//! size flag on the last OBU so the trailer can follow it), so encrypted
//! frames reassemble byte for byte, and decoders accept it (the last OBU
//! extends to the end of the buffer).
// SPDX-License-Identifier: MIT

use super::{leb128_read, leb128_write};

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;
const OBU_TILE_LIST: u8 = 8;
const OBU_PADDING: u8 = 15;
const HAS_EXT: u8 = 0b0000_0100;
const HAS_SIZE: u8 = 0b0000_0010;

/// One OBU: header byte(s) and payload.
#[derive(Debug, Clone, PartialEq)]
pub struct Obu<'a> {
    pub header: u8,
    pub ext: Option<u8>,
    pub payload: &'a [u8],
}

impl Obu<'_> {
    pub fn kind(&self) -> u8 {
        (self.header >> 3) & 0x0f
    }
}

/// Parse a low-overhead bitstream temporal unit. An OBU without a size
/// field extends to the end of the buffer.
pub fn parse_obus(buf: &[u8]) -> Option<Vec<Obu<'_>>> {
    let mut out = vec![];
    let mut i = 0;
    while i < buf.len() {
        let header = buf[i];
        i += 1;
        let ext = if header & HAS_EXT != 0 {
            let e = *buf.get(i)?;
            i += 1;
            Some(e)
        } else {
            None
        };
        let size = if header & HAS_SIZE != 0 {
            let (s, n) = leb128_read(buf.get(i..)?)?;
            i += n;
            s as usize
        } else {
            buf.len() - i
        };
        let payload = buf.get(i..i.checked_add(size)?)?;
        i += size;
        out.push(Obu { header, ext, payload });
    }
    Some(out)
}

/// A sequence header OBU is present (sent with every keyframe by the
/// encoders we use).
pub fn is_keyframe(frame: &[u8]) -> bool {
    parse_obus(frame).is_some_and(|o| o.iter().any(|o| o.kind() == OBU_SEQUENCE_HEADER))
}

fn element(o: &Obu) -> Vec<u8> {
    let mut e = Vec::with_capacity(o.payload.len() + 2);
    e.push(o.header & !HAS_SIZE);
    if let Some(x) = o.ext {
        e.push(x);
    }
    e.extend_from_slice(o.payload);
    e
}

fn leb_len(v: usize) -> usize {
    let mut b = vec![];
    leb128_write(v as u64, &mut b);
    b.len()
}

/// Packetize one temporal unit into payloads of at most `max` bytes.
pub fn packetize(frame: &[u8], max: usize) -> Vec<Vec<u8>> {
    let Some(obus) = parse_obus(frame) else {
        log::debug!("av1: unparsable temporal unit, not sent");
        return vec![];
    };
    let keyframe = obus.iter().any(|o| o.kind() == OBU_SEQUENCE_HEADER);
    let elements: Vec<Vec<u8>> = obus
        .iter()
        .filter(|o| !matches!(o.kind(), OBU_TEMPORAL_DELIMITER | OBU_TILE_LIST | OBU_PADDING))
        .map(element)
        .collect();
    let mut out: Vec<Vec<u8>> = vec![];
    let mut cur: Vec<u8> = vec![0];
    let mut z = false; // current packet starts with a continuation
    for e in &elements {
        let mut rest: &[u8] = e;
        loop {
            let room = max.saturating_sub(cur.len());
            // Whole remaining element fits (with its length prefix)?
            if leb_len(rest.len()) + rest.len() <= room {
                leb128_write(rest.len() as u64, &mut cur);
                cur.extend_from_slice(rest);
                break;
            }
            // Fragment: fill this packet, continue in the next one.
            let mut take = room.saturating_sub(leb_len(room));
            while take > 0 && leb_len(take) + take > room {
                take -= 1;
            }
            if take > 0 {
                leb128_write(take as u64, &mut cur);
                cur.extend_from_slice(&rest[..take]);
                rest = &rest[take..];
                cur[0] |= 0x40; // Y: last element continues
            }
            if z {
                cur[0] |= 0x80;
            }
            out.push(std::mem::replace(&mut cur, vec![0]));
            z = take > 0;
        }
    }
    if cur.len() > 1 {
        if z {
            cur[0] |= 0x80;
        }
        out.push(cur);
    }
    if keyframe && let Some(p) = out.first_mut() {
        p[0] |= 0x08; // N: new coded video sequence
    }
    out
}

/// Rebuild a temporal unit from one frame's payloads (sequence order).
pub fn depacketize(payloads: &[Vec<u8>]) -> Option<Vec<u8>> {
    let mut obus: Vec<Vec<u8>> = vec![];
    let mut pending: Option<Vec<u8>> = None;
    for p in payloads {
        let (&agg, mut r) = p.split_first()?;
        let z = agg & 0x80 != 0;
        let y = agg & 0x40 != 0;
        let w = ((agg >> 4) & 0x03) as usize;
        let mut elems: Vec<&[u8]> = vec![];
        let mut k = 0;
        while !r.is_empty() {
            k += 1;
            let len = if w != 0 && k == w {
                r.len()
            } else {
                let (l, n) = leb128_read(r)?;
                r = &r[n..];
                l as usize
            };
            elems.push(r.get(..len)?);
            r = &r[len..];
        }
        let n = elems.len();
        for (i, e) in elems.into_iter().enumerate() {
            let cont = i == 0 && z;
            let last_open = i + 1 == n && y;
            let mut buf = if cont {
                let mut b = pending.take()?;
                b.extend_from_slice(e);
                b
            } else {
                if pending.is_some() {
                    return None; // fragment never finished
                }
                e.to_vec()
            };
            if last_open {
                pending = Some(std::mem::take(&mut buf));
            } else if !buf.is_empty() {
                obus.push(buf);
            }
        }
        if z && n == 0 {
            return None;
        }
    }
    if pending.is_some() || obus.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(obus.iter().map(|o| o.len() + 4).sum());
    let count = obus.len();
    for (i, o) in obus.iter().enumerate() {
        let header = o[0];
        let hlen = if header & HAS_EXT != 0 { 2 } else { 1 };
        if o.len() < hlen {
            return None;
        }
        if i + 1 == count {
            out.push(header & !HAS_SIZE);
            out.extend_from_slice(&o[1..]);
        } else {
            out.push(header | HAS_SIZE);
            out.extend_from_slice(&o[1..hlen]);
            leb128_write((o.len() - hlen) as u64, &mut out);
            out.extend_from_slice(&o[hlen..]);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obu(kind: u8, ext: Option<u8>, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![(kind << 3) | HAS_SIZE | if ext.is_some() { HAS_EXT } else { 0 }];
        if let Some(e) = ext {
            v.push(e);
        }
        leb128_write(payload.len() as u64, &mut v);
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn round_trip_with_fragments() {
        let td = obu(OBU_TEMPORAL_DELIMITER, None, &[]);
        let seq = obu(OBU_SEQUENCE_HEADER, None, &[0, 0, 0, 0x42, 0xab]);
        let big: Vec<u8> = (0..7000u32).map(|i| (i * 31) as u8).collect();
        let frame_obu = obu(6, Some(0x18), &big);
        let small = obu(6, None, &[1, 2, 3]);
        let mut tu = td.clone();
        tu.extend(&seq);
        tu.extend(&frame_obu);
        tu.extend(&small);
        assert!(is_keyframe(&tu));
        let pkts = packetize(&tu, 1100);
        assert!(pkts.len() >= 7);
        assert!(pkts.iter().all(|p| p.len() <= 1100));
        assert_eq!(pkts[0][0] & 0x08, 0x08, "N on keyframe");
        assert_eq!(pkts[1][0] & 0x80, 0x80, "Z on continuation");
        let back = depacketize(&pkts).unwrap();
        // TD dropped, sizes on all but the last OBU.
        let mut expect = seq.clone();
        expect.extend(&frame_obu);
        expect.push((6 << 3) & !HAS_SIZE);
        expect.extend([1, 2, 3]);
        assert_eq!(back, expect);
        let parsed = parse_obus(&back).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[1].payload, &big[..]);
        assert_eq!(parsed[1].ext, Some(0x18));
        // Truncated (last packet missing) -> not the frame.
        assert_ne!(depacketize(&pkts[..pkts.len() - 1]), Some(expect));
    }

    #[test]
    fn dave_style_last_obu_without_size() {
        // libdave layout: last OBU has no size field and carries a trailer.
        let seq = obu(OBU_SEQUENCE_HEADER, None, &[9, 9]);
        let mut tu = seq.clone();
        tu.push(6 << 3);
        tu.extend([7u8; 2500]);
        tu.extend([0xFA, 0xFA]);
        let back = depacketize(&packetize(&tu, 1100)).unwrap();
        assert_eq!(back, tu);
    }

    #[test]
    fn depacketize_accepts_w_count() {
        // W = 2: first element length-prefixed, second takes the rest.
        let p = vec![0x20, 2, (6 << 3), 5, (6 << 3), 7, 8];
        let back = depacketize(&[p]).unwrap();
        assert_eq!(back, vec![(6 << 3) | HAS_SIZE, 1, 5, 6 << 3, 7, 8]);
    }
}
