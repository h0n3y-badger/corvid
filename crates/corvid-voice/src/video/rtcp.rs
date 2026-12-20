//! RTCP for video: sender/receiver reports (RFC 3550), generic NACK
//! (RFC 4585, RTPFB FMT 1), PLI (PSFB FMT 1) and FIR (RFC 5104, PSFB
//! FMT 4). Plain packets; transport encryption is in `crypto`.
// SPDX-License-Identifier: MIT

pub const PT_SR: u8 = 200;
pub const PT_RR: u8 = 201;
pub const PT_RTPFB: u8 = 205;
pub const PT_PSFB: u8 = 206;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportBlock {
    pub ssrc: u32,
    pub fraction_lost: u8,
    pub cumulative_lost: u32,
    pub highest_seq: u32,
    pub jitter: u32,
    pub lsr: u32,
    pub dlsr: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rtcp {
    Sr { ssrc: u32, ntp: u64, rtp_ts: u32, packets: u32, octets: u32, reports: Vec<ReportBlock> },
    Rr { ssrc: u32, reports: Vec<ReportBlock> },
    Nack { sender: u32, media: u32, lost: Vec<u16> },
    Pli { sender: u32, media: u32 },
    Fir { sender: u32, media: Vec<u32> },
    Other(u8),
}

fn header(out: &mut Vec<u8>, count: u8, pt: u8, words_after: usize) {
    out.push(0x80 | (count & 0x1f));
    out.push(pt);
    out.extend_from_slice(&(words_after as u16).to_be_bytes());
}

fn block(out: &mut Vec<u8>, b: &ReportBlock) {
    out.extend_from_slice(&b.ssrc.to_be_bytes());
    out.push(b.fraction_lost);
    out.extend_from_slice(&b.cumulative_lost.to_be_bytes()[1..]);
    out.extend_from_slice(&b.highest_seq.to_be_bytes());
    out.extend_from_slice(&b.jitter.to_be_bytes());
    out.extend_from_slice(&b.lsr.to_be_bytes());
    out.extend_from_slice(&b.dlsr.to_be_bytes());
}

/// NTP timestamp (64-bit, seconds since 1900 << 32 | fraction) for now.
pub fn ntp_now() -> u64 {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() + 2_208_988_800;
    let frac = ((d.subsec_nanos() as u64) << 32) / 1_000_000_000;
    (secs << 32) | frac
}

pub fn sender_report(ssrc: u32, ntp: u64, rtp_ts: u32, packets: u32, octets: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(28);
    header(&mut out, 0, PT_SR, 6);
    out.extend_from_slice(&ssrc.to_be_bytes());
    out.extend_from_slice(&ntp.to_be_bytes());
    out.extend_from_slice(&rtp_ts.to_be_bytes());
    out.extend_from_slice(&packets.to_be_bytes());
    out.extend_from_slice(&octets.to_be_bytes());
    out
}

pub fn receiver_report(ssrc: u32, reports: &[ReportBlock]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + 24 * reports.len());
    header(&mut out, reports.len() as u8, PT_RR, 1 + 6 * reports.len());
    out.extend_from_slice(&ssrc.to_be_bytes());
    for b in reports {
        block(&mut out, b);
    }
    out
}

/// Generic NACK; `lost` may be in any order, it is packed into PID/BLP pairs.
pub fn nack(sender: u32, media: u32, lost: &[u16]) -> Vec<u8> {
    let mut lost = lost.to_vec();
    lost.sort_by(|a, b| super::seq_diff(*a, *b).cmp(&0));
    lost.dedup();
    let mut fci: Vec<(u16, u16)> = vec![];
    for s in lost {
        if let Some((pid, blp)) = fci.last_mut() {
            let d = s.wrapping_sub(*pid);
            if (1..=16).contains(&d) {
                *blp |= 1 << (d - 1);
                continue;
            }
        }
        fci.push((s, 0));
    }
    let mut out = Vec::with_capacity(12 + 4 * fci.len());
    header(&mut out, 1, PT_RTPFB, 2 + fci.len());
    out.extend_from_slice(&sender.to_be_bytes());
    out.extend_from_slice(&media.to_be_bytes());
    for (pid, blp) in fci {
        out.extend_from_slice(&pid.to_be_bytes());
        out.extend_from_slice(&blp.to_be_bytes());
    }
    out
}

pub fn pli(sender: u32, media: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    header(&mut out, 1, PT_PSFB, 2);
    out.extend_from_slice(&sender.to_be_bytes());
    out.extend_from_slice(&media.to_be_bytes());
    out
}

pub fn fir(sender: u32, media: u32, seq: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(20);
    header(&mut out, 4, PT_PSFB, 4);
    out.extend_from_slice(&sender.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&media.to_be_bytes());
    out.extend_from_slice(&[seq, 0, 0, 0]);
    out
}

fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

fn blocks(b: &[u8], count: usize) -> Vec<ReportBlock> {
    (0..count)
        .filter_map(|k| {
            let o = k * 24;
            let s = b.get(o..o + 24)?;
            Some(ReportBlock {
                ssrc: u32_at(s, 0)?,
                fraction_lost: s[4],
                cumulative_lost: u32::from_be_bytes([0, s[5], s[6], s[7]]),
                highest_seq: u32_at(s, 8)?,
                jitter: u32_at(s, 12)?,
                lsr: u32_at(s, 16)?,
                dlsr: u32_at(s, 20)?,
            })
        })
        .collect()
}

/// Parse a (compound) RTCP packet. Unknown parts become `Other`.
pub fn parse(mut buf: &[u8]) -> Vec<Rtcp> {
    let mut out = vec![];
    while buf.len() >= 4 {
        if buf[0] >> 6 != 2 {
            break;
        }
        let count = (buf[0] & 0x1f) as usize;
        let pt = buf[1];
        let len = (u16::from_be_bytes([buf[2], buf[3]]) as usize + 1) * 4;
        let Some(p) = buf.get(..len) else { break };
        buf = &buf[len..];
        let body = &p[4..];
        let item = match pt {
            PT_SR if body.len() >= 24 => Rtcp::Sr {
                ssrc: u32_at(body, 0).unwrap_or(0),
                ntp: (u64::from(u32_at(body, 4).unwrap_or(0)) << 32) | u64::from(u32_at(body, 8).unwrap_or(0)),
                rtp_ts: u32_at(body, 12).unwrap_or(0),
                packets: u32_at(body, 16).unwrap_or(0),
                octets: u32_at(body, 20).unwrap_or(0),
                reports: blocks(&body[24..], count),
            },
            PT_RR if body.len() >= 4 => Rtcp::Rr { ssrc: u32_at(body, 0).unwrap_or(0), reports: blocks(&body[4..], count) },
            PT_RTPFB if count == 1 && body.len() >= 8 => {
                let mut lost = vec![];
                for f in body[8..].chunks_exact(4) {
                    let pid = u16::from_be_bytes([f[0], f[1]]);
                    let blp = u16::from_be_bytes([f[2], f[3]]);
                    lost.push(pid);
                    for b in 0..16 {
                        if blp & (1 << b) != 0 {
                            lost.push(pid.wrapping_add(b + 1));
                        }
                    }
                }
                Rtcp::Nack { sender: u32_at(body, 0).unwrap_or(0), media: u32_at(body, 4).unwrap_or(0), lost }
            }
            PT_PSFB if count == 1 && body.len() >= 8 => Rtcp::Pli { sender: u32_at(body, 0).unwrap_or(0), media: u32_at(body, 4).unwrap_or(0) },
            PT_PSFB if count == 4 && body.len() >= 8 => Rtcp::Fir {
                sender: u32_at(body, 0).unwrap_or(0),
                media: body[8..].chunks_exact(8).filter_map(|c| u32_at(c, 0)).collect(),
            },
            other => Rtcp::Other(other),
        };
        out.push(item);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nack_packs_and_parses() {
        let lost = [100u16, 101, 103, 116, 117, 200, 65535, 0];
        let p = nack(1, 2, &lost);
        let parsed = parse(&p);
        let Rtcp::Nack { sender, media, lost: mut got } = parsed[0].clone() else { panic!("{parsed:?}") };
        assert_eq!((sender, media), (1, 2));
        got.sort();
        let mut want = lost.to_vec();
        want.sort();
        assert_eq!(got, want);
        // 100 + 101,103,116 in one FCI; 117 starts a new one (d=17).
        assert_eq!(p.len(), 12 + 4 * 4);
    }

    #[test]
    fn compound_sr_pli_fir() {
        let mut c = sender_report(7, 0x0102_0304_0506_0708, 9000, 10, 12345);
        c.extend(pli(5, 7));
        c.extend(fir(5, 7, 3));
        c.extend(receiver_report(5, &[ReportBlock { ssrc: 7, fraction_lost: 3, cumulative_lost: 70000, highest_seq: 5, jitter: 1, lsr: 2, dlsr: 3 }]));
        let p = parse(&c);
        assert_eq!(p[0], Rtcp::Sr { ssrc: 7, ntp: 0x0102_0304_0506_0708, rtp_ts: 9000, packets: 10, octets: 12345, reports: vec![] });
        assert_eq!(p[1], Rtcp::Pli { sender: 5, media: 7 });
        assert_eq!(p[2], Rtcp::Fir { sender: 5, media: vec![7] });
        let Rtcp::Rr { reports, .. } = &p[3] else { panic!() };
        assert_eq!(reports[0].cumulative_lost, 70000);
        assert_eq!(reports[0].fraction_lost, 3);
    }
}
