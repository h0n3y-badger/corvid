//! UDP transport: RTP headers (discortp), Discord's "rtpsize" AEAD modes,
//! IP discovery and keepalives.
//!
//! rtpsize layout (both modes):
//! `[RTP header + CSRCs + 4-byte extension preamble (AAD)] [ciphertext of
//! extension body + Opus] [16-byte tag] [4-byte big-endian nonce counter]`.
//! The AEAD nonce is the counter in the first 4 bytes, zero padded to 12
//! (AES-256-GCM) or 24 (XChaCha20-Poly1305) bytes.
// SPDX-License-Identifier: MIT

use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce as AesNonce};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use discortp::MutablePacket;
use discortp::demux::{Demuxed, demux};
use discortp::discord::{IpDiscoveryPacket, IpDiscoveryType, MutableIpDiscoveryPacket};
use discortp::rtp::{MutableRtpPacket, RtpType};
use std::net::IpAddr;

use crate::proto::{MODE_AES256_GCM, MODE_XCHACHA20};

pub const RTP_HEADER_LEN: usize = 12;
pub const TAG_LEN: usize = 16;
pub const NONCE_LEN: usize = 4;
pub const OPUS_PAYLOAD_TYPE: u8 = 120;
/// Largest Opus packet (RFC 6716).
pub const MAX_OPUS: usize = 1275;
/// Opus "silence" frame Discord expects after a talk spurt.
pub const OPUS_SILENCE: [u8; 3] = [0xF8, 0xFF, 0xFE];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Aes256Gcm,
    XChaCha20Poly1305,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Aes256Gcm => MODE_AES256_GCM,
            Mode::XChaCha20Poly1305 => MODE_XCHACHA20,
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            MODE_AES256_GCM => Some(Mode::Aes256Gcm),
            MODE_XCHACHA20 => Some(Mode::XChaCha20Poly1305),
            _ => None,
        }
    }

    /// AES-256-GCM if offered (hardware accelerated, Discord's preference),
    /// else XChaCha20-Poly1305 (mandatory for servers to support).
    pub fn negotiate<S: AsRef<str>>(offered: &[S]) -> Option<Mode> {
        let has = |m: Mode| offered.iter().any(|s| s.as_ref() == m.as_str());
        if has(Mode::Aes256Gcm) {
            Some(Mode::Aes256Gcm)
        } else if has(Mode::XChaCha20Poly1305) {
            Some(Mode::XChaCha20Poly1305)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CryptoError {
    BadKey,
    Malformed,
    Auth,
}

enum Inner {
    Aes(Box<Aes256Gcm>),
    XChaCha(Box<XChaCha20Poly1305>),
}

pub struct TransportCipher {
    mode: Mode,
    inner: Inner,
}

impl std::fmt::Debug for TransportCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TransportCipher({:?})", self.mode)
    }
}

/// A received RTP packet after transport decryption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpIn {
    pub ssrc: u32,
    pub sequence: u16,
    pub timestamp: u32,
    pub payload_type: u8,
    pub marker: bool,
    /// Opus payload (DAVE-encrypted if DAVE is on), extension body and
    /// padding removed.
    pub payload: Vec<u8>,
}

impl TransportCipher {
    pub fn new(mode: Mode, key: &[u8]) -> Result<Self, CryptoError> {
        let inner = match mode {
            Mode::Aes256Gcm => Inner::Aes(Box::new(
                Aes256Gcm::new_from_slice(key).map_err(|_| CryptoError::BadKey)?,
            )),
            Mode::XChaCha20Poly1305 => Inner::XChaCha(Box::new(
                XChaCha20Poly1305::new_from_slice(key).map_err(|_| CryptoError::BadKey)?,
            )),
        };
        Ok(Self { mode, inner })
    }

    fn seal_in_place(
        &self,
        aad: &[u8],
        body: &mut [u8],
        nonce: u32,
    ) -> Result<[u8; TAG_LEN], CryptoError> {
        let tag = match &self.inner {
            Inner::Aes(c) => {
                let mut n = AesNonce::default();
                n[..4].copy_from_slice(&nonce.to_be_bytes());
                c.encrypt_in_place_detached(&n, aad, body)
            }
            Inner::XChaCha(c) => {
                let mut n = XNonce::default();
                n[..4].copy_from_slice(&nonce.to_be_bytes());
                c.encrypt_in_place_detached(&n, aad, body)
            }
        }
        .map_err(|_| CryptoError::Auth)?;
        let mut out = [0u8; TAG_LEN];
        out.copy_from_slice(&tag);
        Ok(out)
    }

    fn open_in_place(
        &self,
        aad: &[u8],
        body: &mut [u8],
        tag: &[u8],
        nonce: [u8; 4],
    ) -> Result<(), CryptoError> {
        match &self.inner {
            Inner::Aes(c) => {
                let mut n = AesNonce::default();
                n[..4].copy_from_slice(&nonce);
                c.decrypt_in_place_detached(&n, aad, body, tag.into())
            }
            Inner::XChaCha(c) => {
                let mut n = XNonce::default();
                n[..4].copy_from_slice(&nonce);
                c.decrypt_in_place_detached(&n, aad, body, tag.into())
            }
        }
        .map_err(|_| CryptoError::Auth)
    }

    /// Build an encrypted RTP packet (no extension) into `out`.
    pub fn seal_rtp(
        &self,
        header: &RtpHeader,
        payload: &[u8],
        nonce: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), CryptoError> {
        out.clear();
        out.resize(RTP_HEADER_LEN, 0);
        header.write(&mut out[..RTP_HEADER_LEN]);
        out.extend_from_slice(payload);
        let (aad, body) = out.split_at_mut(RTP_HEADER_LEN);
        let tag = self.seal_in_place(aad, body, nonce)?;
        out.extend_from_slice(&tag);
        out.extend_from_slice(&nonce.to_be_bytes());
        Ok(())
    }

    /// Decrypt an rtpsize RTP packet. Handles CSRCs, the (encrypted)
    /// header extension body and RTP padding.
    pub fn open_rtp(&self, packet: &[u8]) -> Result<RtpIn, CryptoError> {
        let rtp = discortp::rtp::RtpPacket::new(packet).ok_or(CryptoError::Malformed)?;
        if rtp.get_version() != 2 {
            return Err(CryptoError::Malformed);
        }
        let has_ext = rtp.get_extension() != 0;
        let has_padding = rtp.get_padding() != 0;
        let mut aad_len = RTP_HEADER_LEN + 4 * rtp.get_csrc_count() as usize;
        let mut ext_body_len = 0usize;
        if has_ext {
            if packet.len() < aad_len + 4 {
                return Err(CryptoError::Malformed);
            }
            ext_body_len =
                4 * u16::from_be_bytes([packet[aad_len + 2], packet[aad_len + 3]]) as usize;
            aad_len += 4;
        }
        if packet.len() < aad_len + TAG_LEN + NONCE_LEN {
            return Err(CryptoError::Malformed);
        }
        let n = packet.len();
        let nonce: [u8; 4] = packet[n - NONCE_LEN..].try_into().expect("4 bytes");
        let tag = &packet[n - NONCE_LEN - TAG_LEN..n - NONCE_LEN];
        let mut body = packet[aad_len..n - NONCE_LEN - TAG_LEN].to_vec();
        self.open_in_place(&packet[..aad_len], &mut body, tag, nonce)?;
        if ext_body_len > body.len() {
            return Err(CryptoError::Malformed);
        }
        let mut payload = body.split_off(ext_body_len);
        if has_padding {
            let pad = *payload.last().ok_or(CryptoError::Malformed)? as usize;
            if pad == 0 || pad > payload.len() {
                return Err(CryptoError::Malformed);
            }
            payload.truncate(payload.len() - pad);
        }
        let pt = packet[1] & 0x7F;
        Ok(RtpIn {
            ssrc: rtp.get_ssrc(),
            sequence: rtp.get_sequence().0.0,
            timestamp: rtp.get_timestamp().0.0,
            payload_type: pt,
            marker: packet[1] & 0x80 != 0,
            payload,
        })
    }
}

/// Unencrypted RTCP prefix in rtpsize modes (V/P/RC, PT, length, SSRC),
/// the same split SRTCP uses.
pub const RTCP_HEADER_LEN: usize = 8;

impl TransportCipher {
    /// Video RTP: any payload type, marker bit, and a one-byte-header
    /// (0xBEDE) extension whose body (`ext`, padded to 4 bytes here) is
    /// encrypted with the payload; the 4-byte preamble is AAD.
    pub fn seal_rtp_ext(
        &self,
        h: &RtpHeaderV,
        ext: &[u8],
        payload: &[u8],
        nonce: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), CryptoError> {
        out.clear();
        let words = ext.len().div_ceil(4);
        out.push(0x80 | if words > 0 { 0x10 } else { 0 });
        out.push((h.payload_type & 0x7f) | if h.marker { 0x80 } else { 0 });
        out.extend_from_slice(&h.sequence.to_be_bytes());
        out.extend_from_slice(&h.timestamp.to_be_bytes());
        out.extend_from_slice(&h.ssrc.to_be_bytes());
        if words > 0 {
            out.extend_from_slice(&[0xBE, 0xDE]);
            out.extend_from_slice(&(words as u16).to_be_bytes());
        }
        let aad_len = out.len();
        out.extend_from_slice(ext);
        out.resize(aad_len + words * 4, 0);
        out.extend_from_slice(payload);
        let (aad, body) = out.split_at_mut(aad_len);
        let tag = self.seal_in_place(aad, body, nonce)?;
        out.extend_from_slice(&tag);
        out.extend_from_slice(&nonce.to_be_bytes());
        Ok(())
    }

    /// Encrypt an RTCP (compound) packet: first 8 bytes in clear as AAD,
    /// the rest encrypted, then tag and nonce.
    pub fn seal_rtcp(&self, rtcp: &[u8], nonce: u32, out: &mut Vec<u8>) -> Result<(), CryptoError> {
        if rtcp.len() < RTCP_HEADER_LEN {
            return Err(CryptoError::Malformed);
        }
        out.clear();
        out.extend_from_slice(rtcp);
        let (aad, body) = out.split_at_mut(RTCP_HEADER_LEN);
        let tag = self.seal_in_place(aad, body, nonce)?;
        out.extend_from_slice(&tag);
        out.extend_from_slice(&nonce.to_be_bytes());
        Ok(())
    }

    pub fn open_rtcp(&self, packet: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let n = packet.len();
        if n < RTCP_HEADER_LEN + TAG_LEN + NONCE_LEN {
            return Err(CryptoError::Malformed);
        }
        let nonce: [u8; 4] = packet[n - NONCE_LEN..].try_into().expect("4 bytes");
        let tag = &packet[n - NONCE_LEN - TAG_LEN..n - NONCE_LEN];
        let mut body = packet[RTCP_HEADER_LEN..n - NONCE_LEN - TAG_LEN].to_vec();
        self.open_in_place(&packet[..RTCP_HEADER_LEN], &mut body, tag, nonce)?;
        let mut out = packet[..RTCP_HEADER_LEN].to_vec();
        out.extend_from_slice(&body);
        Ok(out)
    }
}

/// Video RTP header fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeaderV {
    pub payload_type: u8,
    pub marker: bool,
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

/// Discord's video header extension body (one-byte form, IDs per
/// docs.discord.food): playout-delay (ID 6, min = max = 0: render as soon
/// as possible, like screen share in the official clients).
pub fn video_ext() -> [u8; 4] {
    [(6 << 4) | 2, 0, 0, 0]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

impl RtpHeader {
    pub fn write(&self, buf: &mut [u8]) {
        let mut p = MutableRtpPacket::new(buf).expect("12-byte RTP header buffer");
        p.set_version(2);
        p.set_padding(0);
        p.set_extension(0);
        p.set_csrc_count(0);
        p.set_marker(0);
        p.set_payload_type(RtpType::Dynamic(OPUS_PAYLOAD_TYPE));
        p.set_sequence(self.sequence.into());
        p.set_timestamp(self.timestamp.into());
        p.set_ssrc(self.ssrc);
        let _ = p.payload_mut();
    }
}

/// What a datagram from the voice server is.
pub enum Datagram {
    Rtp,
    /// RTCP (receiver/sender reports): not needed for playback.
    Rtcp,
    Other,
}

pub fn classify(pkt: &[u8]) -> Datagram {
    match demux(pkt) {
        Demuxed::Rtp(_) => Datagram::Rtp,
        Demuxed::Rtcp(_) => Datagram::Rtcp,
        _ => Datagram::Other,
    }
}

pub const IP_DISCOVERY_LEN: usize = 74;

pub fn ip_discovery_request(ssrc: u32) -> [u8; IP_DISCOVERY_LEN] {
    let mut bytes = [0u8; IP_DISCOVERY_LEN];
    let mut view = MutableIpDiscoveryPacket::new(&mut bytes[..]).expect("74-byte discovery packet");
    view.set_pkt_type(IpDiscoveryType::Request);
    view.set_length(70);
    view.set_ssrc(ssrc);
    bytes
}

/// Build a discovery reply (used by tests standing in for the server).
#[cfg(test)]
pub fn ip_discovery_response(ssrc: u32, ip: &str, port: u16) -> [u8; IP_DISCOVERY_LEN] {
    let mut bytes = [0u8; IP_DISCOVERY_LEN];
    {
        let mut view =
            MutableIpDiscoveryPacket::new(&mut bytes[..]).expect("74-byte discovery packet");
        view.set_pkt_type(IpDiscoveryType::Response);
        view.set_length(70);
        view.set_ssrc(ssrc);
        view.set_port(port);
    }
    // address: 64 bytes, NUL terminated, at offset 8.
    let ip = ip.as_bytes();
    let n = ip.len().min(63);
    bytes[8..8 + n].copy_from_slice(&ip[..n]);
    // port lives after the address field: offset 72.
    bytes[72..74].copy_from_slice(&port.to_be_bytes());
    bytes
}

/// Parse a discovery reply into our external (address, port).
pub fn parse_ip_discovery(pkt: &[u8]) -> Option<(IpAddr, u16)> {
    let view = IpDiscoveryPacket::new(pkt)?;
    if view.get_pkt_type() != IpDiscoveryType::Response {
        return None;
    }
    let raw = view.get_address_raw();
    let end = raw.iter().position(|&b| b == 0)?;
    let ip: IpAddr = std::str::from_utf8(&raw[..end]).ok()?.parse().ok()?;
    Some((ip, view.get_port()))
}

/// UDP keepalive: the 4-byte SSRC, every 5 s while connected, so NAT
/// mappings survive long silences.
pub fn keepalive(ssrc: u32) -> [u8; 4] {
    ssrc.to_be_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// AES-256-GCM primitive, McGrew & Viega GCM spec test case 16
    /// (256-bit key, AAD, 60-byte plaintext). Confirms the crate and key
    /// size are wired right before we test our packet layout around it.
    #[test]
    fn aes256gcm_known_vector() {
        let key = hex("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308");
        let iv = hex("cafebabefacedbaddecaf888");
        let pt = hex(
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
        );
        let aad = hex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let ct = hex(
            "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662",
        );
        let tag = hex("76fc6ece0f4e1768cddf8853bb2d551b");
        let c = Aes256Gcm::new_from_slice(&key).unwrap();
        let mut buf = pt.clone();
        let t = c
            .encrypt_in_place_detached(AesNonce::from_slice(&iv), &aad, &mut buf)
            .unwrap();
        assert_eq!(buf, ct);
        assert_eq!(t.as_slice(), &tag[..]);
    }

    /// XChaCha20-Poly1305 primitive, draft-irtf-cfrg-xchacha-03 A.3.1.
    #[test]
    fn xchacha20poly1305_known_vector() {
        let key = hex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f");
        let nonce = hex("404142434445464748494a4b4c4d4e4f5051525354555657");
        let aad = hex("50515253c0c1c2c3c4c5c6c7");
        let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let ct = hex(
            "bd6d179d3e83d43b9576579493c0e939572a1700252bfaccbed2902c21396cbb731c7f1b0b4aa6440bf3a82f4eda7e39ae64c6708c54c216cb96b72e1213b4522f8c9ba40db5d945b11b69b982c1bb9e3f3fac2bc369488f76b2383565d3fff921f9664c97637da9768812f615c68b13b52e",
        );
        let tag = hex("c0875924c1c7987947deafd8780acf49");
        let c = XChaCha20Poly1305::new_from_slice(&key).unwrap();
        let mut buf = pt.to_vec();
        let t = c
            .encrypt_in_place_detached(XNonce::from_slice(&nonce), &aad, &mut buf)
            .unwrap();
        assert_eq!(buf, ct);
        assert_eq!(t.as_slice(), &tag[..]);
    }

    /// Cross-check our AES rtpsize packets against an independent AES-GCM
    /// implementation (ring), built by hand from the documented layout.
    #[test]
    fn aes_rtpsize_matches_reference() {
        use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
        let key = [7u8; 32];
        let cipher = TransportCipher::new(Mode::Aes256Gcm, &key).unwrap();
        let hdr = RtpHeader {
            sequence: 0xBEEF,
            timestamp: 0x01020304,
            ssrc: 0xCAFEBABE,
        };
        let payload = b"opus frame bytes";
        let nonce = 0x0000_0102u32;
        let mut pkt = Vec::new();
        cipher.seal_rtp(&hdr, payload, nonce, &mut pkt).unwrap();

        // Reference: header bytes by hand.
        let header = [
            0x80, 120, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04, 0xCA, 0xFE, 0xBA, 0xBE,
        ];
        assert_eq!(&pkt[..12], &header);
        let rk = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).unwrap());
        let mut n = [0u8; 12];
        n[..4].copy_from_slice(&nonce.to_be_bytes());
        let mut body = payload.to_vec();
        rk.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(n),
            Aad::from(&header),
            &mut body,
        )
        .unwrap();
        let mut expect = header.to_vec();
        expect.extend_from_slice(&body);
        expect.extend_from_slice(&nonce.to_be_bytes());
        assert_eq!(pkt, expect);

        let rin = cipher.open_rtp(&pkt).unwrap();
        assert_eq!(rin.payload, payload);
        assert_eq!(
            (rin.ssrc, rin.sequence, rin.timestamp, rin.payload_type),
            (0xCAFEBABE, 0xBEEF, 0x01020304, 120)
        );
    }

    #[test]
    fn xchacha_rtpsize_round_trip_and_layout() {
        let key = [9u8; 32];
        let cipher = TransportCipher::new(Mode::XChaCha20Poly1305, &key).unwrap();
        let hdr = RtpHeader {
            sequence: 1,
            timestamp: 960,
            ssrc: 42,
        };
        let mut pkt = Vec::new();
        cipher
            .seal_rtp(&hdr, &[1, 2, 3, 4, 5], 77, &mut pkt)
            .unwrap();
        assert_eq!(pkt.len(), 12 + 5 + TAG_LEN + NONCE_LEN);
        assert_eq!(&pkt[pkt.len() - 4..], &77u32.to_be_bytes());
        // Manual reference with the primitive.
        let c = XChaCha20Poly1305::new_from_slice(&key).unwrap();
        let mut n = XNonce::default();
        n[..4].copy_from_slice(&77u32.to_be_bytes());
        let mut body = vec![1, 2, 3, 4, 5];
        let tag = c
            .encrypt_in_place_detached(&n, &pkt[..12], &mut body)
            .unwrap();
        assert_eq!(&pkt[12..17], &body[..]);
        assert_eq!(&pkt[17..33], tag.as_slice());
        assert_eq!(cipher.open_rtp(&pkt).unwrap().payload, vec![1, 2, 3, 4, 5]);
    }

    /// Discord's packets carry a one-byte-header extension (0xBEDE): the
    /// 4-byte preamble is AAD, the extension body is encrypted with the
    /// payload. Also CSRCs and padding.
    fn seal_with_extension(
        mode: Mode,
        csrcs: &[u32],
        ext_words: &[[u8; 4]],
        payload: &[u8],
        pad: u8,
    ) -> Vec<u8> {
        let key = [3u8; 32];
        let mut pkt = vec![
            0x80 | if pad > 0 { 0x20 } else { 0 } | 0x10 | csrcs.len() as u8,
            120,
            0,
            5,
            0,
            0,
            0,
            9,
            0,
            0,
            0,
            11,
        ];
        for c in csrcs {
            pkt.extend_from_slice(&c.to_be_bytes());
        }
        pkt.extend_from_slice(&[0xBE, 0xDE]);
        pkt.extend_from_slice(&(ext_words.len() as u16).to_be_bytes());
        let aad_len = pkt.len();
        for w in ext_words {
            pkt.extend_from_slice(w);
        }
        pkt.extend_from_slice(payload);
        if pad > 0 {
            pkt.extend(std::iter::repeat_n(0u8, pad as usize - 1));
            pkt.push(pad);
        }
        let cipher = TransportCipher::new(mode, &key).unwrap();
        let (aad, body) = pkt.split_at_mut(aad_len);
        let tag = cipher.seal_in_place(aad, body, 5).unwrap();
        pkt.extend_from_slice(&tag);
        pkt.extend_from_slice(&5u32.to_be_bytes());
        pkt
    }

    #[test]
    fn open_handles_extension_csrc_padding() {
        for mode in [Mode::Aes256Gcm, Mode::XChaCha20Poly1305] {
            let cipher = TransportCipher::new(mode, &[3u8; 32]).unwrap();
            let pkt = seal_with_extension(mode, &[], &[[0x10, 0xAA, 0, 0]], b"hello", 0);
            let rin = cipher.open_rtp(&pkt).unwrap();
            assert_eq!(rin.payload, b"hello");
            assert_eq!((rin.ssrc, rin.sequence, rin.timestamp), (11, 5, 9));
            let pkt = seal_with_extension(mode, &[1, 2], &[[1, 2, 3, 4], [5, 6, 7, 8]], b"opus", 3);
            assert_eq!(cipher.open_rtp(&pkt).unwrap().payload, b"opus");
            // Tamper with the AAD (extension preamble) -> auth failure.
            let mut bad = seal_with_extension(mode, &[], &[[0, 0, 0, 0]], b"x", 0);
            bad[13] ^= 1;
            assert_eq!(cipher.open_rtp(&bad), Err(CryptoError::Auth));
        }
    }

    #[test]
    fn open_rejects_garbage() {
        let cipher = TransportCipher::new(Mode::Aes256Gcm, &[0u8; 32]).unwrap();
        assert!(cipher.open_rtp(&[0x80, 120, 0, 0]).is_err());
        assert!(cipher.open_rtp(&[0u8; 40]).is_err());
        assert!(TransportCipher::new(Mode::Aes256Gcm, &[0u8; 16]).is_err());
    }

    #[test]
    fn negotiate_prefers_aes() {
        assert_eq!(
            Mode::negotiate(&[MODE_XCHACHA20, MODE_AES256_GCM]),
            Some(Mode::Aes256Gcm)
        );
        assert_eq!(
            Mode::negotiate(&[MODE_XCHACHA20, "xsalsa20_poly1305"]),
            Some(Mode::XChaCha20Poly1305)
        );
        assert_eq!(Mode::negotiate(&["xsalsa20_poly1305"]), None);
    }

    #[test]
    fn ip_discovery_round_trip() {
        let req = ip_discovery_request(1234);
        assert_eq!(&req[..8], &[0, 1, 0, 70, 0, 0, 4, 210]);
        let resp = ip_discovery_response(1234, "203.0.113.5", 50123);
        assert_eq!(
            parse_ip_discovery(&resp),
            Some(("203.0.113.5".parse().unwrap(), 50123))
        );
        assert_eq!(parse_ip_discovery(&req), None);
    }

    #[test]
    fn classify_rtcp_vs_rtp() {
        let mut pkt = Vec::new();
        TransportCipher::new(Mode::Aes256Gcm, &[0; 32])
            .unwrap()
            .seal_rtp(
                &RtpHeader {
                    sequence: 1,
                    timestamp: 1,
                    ssrc: 1,
                },
                b"abc",
                0,
                &mut pkt,
            )
            .unwrap();
        assert!(matches!(classify(&pkt), Datagram::Rtp));
        let rtcp = [
            0x81, 201, 0, 7, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0,
        ];
        assert!(matches!(classify(&rtcp), Datagram::Rtcp));
    }

    #[test]
    fn video_rtp_with_extension_and_rtcp_round_trip() {
        for mode in [Mode::Aes256Gcm, Mode::XChaCha20Poly1305] {
            let c = TransportCipher::new(mode, &[5u8; 32]).unwrap();
            let h = RtpHeaderV { payload_type: 103, marker: true, sequence: 7, timestamp: 90_000, ssrc: 0xABCD };
            let mut pkt = vec![];
            c.seal_rtp_ext(&h, &video_ext(), b"nal bytes", 9, &mut pkt).unwrap();
            assert_eq!(&pkt[..2], &[0x90, 0x80 | 103]);
            assert_eq!(&pkt[12..16], &[0xBE, 0xDE, 0, 1]);
            assert!(matches!(classify(&pkt), Datagram::Rtp));
            let r = c.open_rtp(&pkt).unwrap();
            assert_eq!((r.payload_type, r.marker, r.sequence, r.timestamp, r.ssrc), (103, true, 7, 90_000, 0xABCD));
            assert_eq!(r.payload, b"nal bytes");

            let rr = crate::video::rtcp::pli(1, 2);
            let mut enc = vec![];
            c.seal_rtcp(&rr, 10, &mut enc).unwrap();
            assert!(matches!(classify(&enc), Datagram::Rtcp));
            assert_eq!(&enc[..8], &rr[..8]);
            assert_eq!(c.open_rtcp(&enc).unwrap(), rr);
            enc[9] ^= 1;
            assert!(c.open_rtcp(&enc).is_err());
        }
    }
}
