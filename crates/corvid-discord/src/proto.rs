//! A tiny protobuf reader/writer for the few fields corvid needs from the
//! user settings proto (`user_settings_proto` in READY,
//! USER_SETTINGS_PROTO_UPDATE, PATCH /users/@me/settings-proto/1).
//!
//! Field numbers, from `discord_protos.discord_users.v1` as embedded in the
//! web build (protobuf-ts descriptors, 2026-12-18; same as the public
//! discord-protos repo):
//!
//! ```text
//! PreloadedUserSettings
//!   11 status         StatusSettings
//!   14 guild_folders  GuildFolders
//! StatusSettings
//!    1 status         google.protobuf.StringValue  ("online", "idle", "dnd", "invisible")
//!    2 custom_status  CustomStatus
//! CustomStatus
//!    1 text (string)  2 emoji_id (fixed64)  3 emoji_name (string)  4 expires_at_ms (fixed64)
//! GuildFolders
//!    1 folders        repeated GuildFolder
//!    2 guild_positions repeated fixed64 (packed)
//! GuildFolder
//!    1 guild_ids      repeated fixed64 (packed)
//!    2 id             google.protobuf.Int64Value  (1: int64)
//!    3 name           google.protobuf.StringValue (1: string)
//!    4 color          google.protobuf.UInt64Value (1: uint64)
//! ```
// SPDX-License-Identifier: MIT

use crate::model::{GuildFolder, Id, Status};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Wire<'a> {
    Varint(u64),
    Fixed64(u64),
    Bytes(&'a [u8]),
    Fixed32(u32),
}

pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    fn varint(&mut self) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = *self.buf.get(self.pos)?;
            self.pos += 1;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }

    /// Next (field number, value); None at the end or on malformed input.
    pub fn field(&mut self) -> Option<(u32, Wire<'a>)> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let key = self.varint()?;
        let no = u32::try_from(key >> 3).ok()?;
        let w = match key & 7 {
            0 => Wire::Varint(self.varint()?),
            1 => Wire::Fixed64(u64::from_le_bytes(self.take(8)?.try_into().ok()?)),
            2 => {
                let n = usize::try_from(self.varint()?).ok()?;
                Wire::Bytes(self.take(n)?)
            }
            5 => Wire::Fixed32(u32::from_le_bytes(self.take(4)?.try_into().ok()?)),
            _ => return None,
        };
        Some((no, w))
    }
}

impl<'a> Iterator for Reader<'a> {
    type Item = (u32, Wire<'a>);
    fn next(&mut self) -> Option<Self::Item> {
        self.field()
    }
}

/// Field 1 of a wrapper message (StringValue etc.).
fn wrapper(b: &[u8]) -> Option<Wire<'_>> {
    Reader::new(b).find(|(n, _)| *n == 1).map(|(_, w)| w)
}

fn wrapper_str(b: &[u8]) -> Option<String> {
    match wrapper(b)? {
        Wire::Bytes(s) => std::str::from_utf8(s).ok().map(str::to_owned),
        _ => None,
    }
}

fn wrapper_u64(b: &[u8]) -> Option<u64> {
    match wrapper(b)? {
        Wire::Varint(v) | Wire::Fixed64(v) => Some(v),
        Wire::Fixed32(v) => Some(v.into()),
        _ => None,
    }
}

/// Repeated fixed64, packed or not.
fn push_fixed64s(w: Wire<'_>, out: &mut Vec<u64>) {
    match w {
        Wire::Fixed64(v) => out.push(v),
        Wire::Bytes(b) => out.extend(b.as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c))),
        Wire::Varint(v) => out.push(v),
        Wire::Fixed32(_) => {}
    }
}

/// What corvid reads from PreloadedUserSettings. `None` = field absent
/// (matters for partial updates).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UserSettings {
    pub status: Option<Status>,
    pub custom_status: Option<Option<String>>,
    pub guild_folders: Option<Vec<GuildFolder>>,
    pub guild_positions: Option<Vec<Id>>,
}

pub fn parse_status(s: &str) -> Status {
    match s {
        "online" => Status::Online,
        "idle" => Status::Idle,
        "dnd" => Status::Dnd,
        "invisible" => Status::Invisible,
        _ => Status::Offline,
    }
}

pub fn status_str(s: Status) -> &'static str {
    match s {
        Status::Online => "online",
        Status::Idle => "idle",
        Status::Dnd => "dnd",
        Status::Invisible => "invisible",
        Status::Offline => "offline",
    }
}

pub fn decode_user_settings(buf: &[u8]) -> UserSettings {
    let mut out = UserSettings::default();
    for (no, w) in Reader::new(buf) {
        match (no, w) {
            (11, Wire::Bytes(b)) => {
                for (n, w) in Reader::new(b) {
                    match (n, w) {
                        (1, Wire::Bytes(s)) => out.status = wrapper_str(s).map(|s| parse_status(&s)),
                        (2, Wire::Bytes(cs)) => {
                            let text = Reader::new(cs).find_map(|(n, w)| match (n, w) {
                                (1, Wire::Bytes(t)) => std::str::from_utf8(t).ok().map(str::to_owned),
                                _ => None,
                            });
                            out.custom_status = Some(text.filter(|t| !t.is_empty()));
                        }
                        _ => {}
                    }
                }
            }
            (14, Wire::Bytes(b)) => {
                let mut folders = Vec::new();
                let mut positions = Vec::new();
                for (n, w) in Reader::new(b) {
                    match (n, w) {
                        (1, Wire::Bytes(f)) => folders.push(decode_folder(f)),
                        (2, w) => push_fixed64s(w, &mut positions),
                        _ => {}
                    }
                }
                out.guild_folders = Some(folders);
                out.guild_positions = Some(positions.into_iter().map(Id).collect());
            }
            _ => {}
        }
    }
    out
}

fn decode_folder(b: &[u8]) -> GuildFolder {
    let mut f = GuildFolder::default();
    let mut ids = Vec::new();
    for (n, w) in Reader::new(b) {
        match (n, w) {
            (1, w) => push_fixed64s(w, &mut ids),
            (2, Wire::Bytes(v)) => f.id = wrapper_u64(v).map(|v| v as i64),
            (3, Wire::Bytes(v)) => f.name = wrapper_str(v).filter(|s| !s.is_empty()),
            (4, Wire::Bytes(v)) => f.color = wrapper_u64(v).map(|c| c as u32),
            _ => {}
        }
    }
    f.guild_ids = ids.into_iter().map(Id).collect();
    f
}

// ---- writer -----------------------------------------------------------

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_bytes(out: &mut Vec<u8>, field: u32, b: &[u8]) {
    put_varint(out, (u64::from(field) << 3) | 2);
    put_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

/// A partial PreloadedUserSettings that only sets status.status (the web
/// client PATCHes settings-proto/1 with the changed fields).
pub fn encode_status(status: Status) -> Vec<u8> {
    let mut sv = Vec::new();
    put_bytes(&mut sv, 1, status_str(status).as_bytes());
    let mut ss = Vec::new();
    put_bytes(&mut ss, 1, &sv);
    let mut root = Vec::new();
    put_bytes(&mut root, 11, &ss);
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_fixed64_packed(out: &mut Vec<u8>, field: u32, vals: &[u64]) {
        let mut b = Vec::new();
        for v in vals {
            b.extend_from_slice(&v.to_le_bytes());
        }
        put_bytes(out, field, &b);
    }

    #[test]
    fn folders_and_status() {
        // folder 1: id 7 "Games" color 0xff0000 guilds [10, 11]; folder 2: single guild 12, no id
        let mut f1 = Vec::new();
        put_fixed64_packed(&mut f1, 1, &[10, 11]);
        let mut idw = Vec::new();
        idw.push(0x08);
        put_varint(&mut idw, 7);
        put_bytes(&mut f1, 2, &idw);
        let mut namew = Vec::new();
        put_bytes(&mut namew, 1, b"Games");
        put_bytes(&mut f1, 3, &namew);
        let mut colw = vec![0x08];
        put_varint(&mut colw, 0xff0000);
        put_bytes(&mut f1, 4, &colw);
        let mut f2 = Vec::new();
        // unpacked fixed64 form
        put_varint(&mut f2, (1 << 3) | 1);
        f2.extend_from_slice(&12u64.to_le_bytes());
        let mut gf = Vec::new();
        put_bytes(&mut gf, 1, &f1);
        put_bytes(&mut gf, 1, &f2);
        put_fixed64_packed(&mut gf, 2, &[12, 10, 11]);
        let mut root = encode_status(Status::Dnd);
        put_bytes(&mut root, 14, &gf);
        // unknown field with fixed32 + varint should be skipped
        root.extend_from_slice(&[(5 << 3) | 5, 1, 2, 3, 4, (6 << 3), 0x96, 0x01]);

        let s = decode_user_settings(&root);
        assert_eq!(s.status, Some(Status::Dnd));
        let folders = s.guild_folders.unwrap();
        assert_eq!(folders.len(), 2);
        assert_eq!(folders[0].id, Some(7));
        assert_eq!(folders[0].name.as_deref(), Some("Games"));
        assert_eq!(folders[0].color, Some(0xff0000));
        assert_eq!(folders[0].guild_ids, vec![Id(10), Id(11)]);
        assert_eq!(folders[1].id, None);
        assert_eq!(folders[1].guild_ids, vec![Id(12)]);
        assert_eq!(s.guild_positions.unwrap(), vec![Id(12), Id(10), Id(11)]);
    }

    #[test]
    fn malformed_is_harmless() {
        let s = decode_user_settings(&[0xff, 0xff, 0xff]);
        assert_eq!(s, UserSettings::default());
        let s = decode_user_settings(&[(14 << 3) | 2, 50, 1]);
        assert_eq!(s.guild_folders, None);
    }
}
