//! DAVE (Discord Audio/Video End-to-End Encryption) session manager on
//! top of `davey` 0.2. Mirrors libdave's TypeScript `DaveSessionManager`
//! sample: opcode handling, transitions, passthrough and downgrades.
//!
//! Pure state machine: callers feed it voice gateway messages and send the
//! `Outgoing` messages it returns. No I/O, no locks (the net task owns it).
// SPDX-License-Identifier: MIT

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU16;

use davey::{DaveSession, MediaType, ProposalsOperationType};

use crate::crypto::OPUS_SILENCE;
use crate::proto::{self, Outgoing, op};

/// Seconds unencrypted frames stay accepted after upgrading from
/// transport-only to E2EE (libdave's kTransitionExpiry).
const UPGRADE_PASSTHROUGH_EXPIRY_S: u32 = 10;
/// Consecutive decrypt failures (outside transitions) before we assume our
/// MLS state is broken and ask the server to re-add us (discord.js uses 36,
/// ~0.7 s of one speaker).
const FAILURE_TOLERANCE: u32 = 36;
/// DAVE frame trailer magic: encrypted frames end in 0xFAFA.
const MAGIC_MARKER: [u8; 2] = [0xFA, 0xFA];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum E2eeState {
    /// Transport encryption only (protocol version 0).
    Off,
    /// Protocol version > 0 but no group key yet: outgoing audio is held
    /// back rather than sent without E2EE.
    Pending(u16),
    Active(u16),
}

pub struct Dave {
    user_id: u64,
    channel_id: u64,
    /// Version currently applied to media (changes on transition execute).
    protocol_version: u16,
    /// Version the MLS session was last (re)initialised for.
    session_version: u16,
    session: Option<DaveSession>,
    pending: HashMap<u16, u16>,
    recognized: HashSet<u64>,
    reinitializing: bool,
    last_transition_id: Option<u16>,
    consecutive_failures: u32,
    /// Bumped whenever the E2EE state may have changed.
    state_dirty: bool,
    /// Set when the key we encrypt with changed (a transition executed):
    /// receivers can only decode from a keyframe sealed with the new key.
    key_changed: bool,
}

impl Dave {
    pub fn new(user_id: u64, channel_id: u64) -> Self {
        let mut recognized = HashSet::new();
        recognized.insert(user_id);
        Self {
            user_id,
            channel_id,
            protocol_version: 0,
            session_version: 0,
            session: None,
            pending: HashMap::new(),
            recognized,
            reinitializing: false,
            last_transition_id: None,
            consecutive_failures: 0,
            state_dirty: false,
            key_changed: false,
        }
    }

    pub fn state(&self) -> E2eeState {
        if self.protocol_version == 0 {
            E2eeState::Off
        } else if self.session.as_ref().is_some_and(DaveSession::can_encrypt) {
            E2eeState::Active(self.protocol_version)
        } else {
            E2eeState::Pending(self.protocol_version)
        }
    }

    /// True once since the last call if the E2EE state may have changed.
    pub fn take_state_changed(&mut self) -> bool {
        std::mem::take(&mut self.state_dirty)
    }

    /// True once after the encryption key changed.
    pub fn take_key_changed(&mut self) -> bool {
        std::mem::take(&mut self.key_changed)
    }

    /// The voice privacy code for the current epoch, if any.
    pub fn privacy_code(&self) -> Option<String> {
        self.session
            .as_ref()
            .and_then(|s| s.voice_privacy_code().map(str::to_owned))
            .filter(|c| !c.is_empty())
    }

    // ---- roster (op 11 / op 13) ----

    pub fn clients_connect(&mut self, users: &[u64]) {
        self.recognized.extend(users.iter().copied());
    }

    pub fn client_disconnect(&mut self, user: u64) {
        if user != self.user_id {
            self.recognized.remove(&user);
        }
    }

    fn recognized_vec(&self) -> Vec<u64> {
        self.recognized.iter().copied().collect()
    }

    // ---- session lifecycle ----

    /// op 4: the server picked `version` for this call.
    pub fn on_session_description(&mut self, version: u16) -> Vec<Outgoing> {
        self.protocol_version = version;
        self.state_dirty = true;
        self.init(version)
    }

    /// libdave handleDaveProtocolInit: (re)create the MLS session and send
    /// a fresh key package, or drop to passthrough for version 0.
    fn init(&mut self, version: u16) -> Vec<Outgoing> {
        self.session_version = version;
        match NonZeroU16::new(version) {
            Some(v) => {
                let result = match self.session.as_mut() {
                    Some(s) => s
                        .reinit(v, self.user_id, self.channel_id, None)
                        .map_err(|e| e.to_string()),
                    None => DaveSession::new(v, self.user_id, self.channel_id, None)
                        .map(|s| {
                            self.session = Some(s);
                        })
                        .map_err(|e| e.to_string()),
                };
                if let Err(e) = result {
                    log::warn!("DAVE init failed: {e}");
                    return vec![];
                }
                match self.session.as_mut().map(DaveSession::create_key_package) {
                    Some(Ok(kp)) => vec![Outgoing::Binary(op::DAVE_MLS_KEY_PACKAGE, kp)],
                    Some(Err(e)) => {
                        log::warn!("DAVE key package failed: {e}");
                        vec![]
                    }
                    None => vec![],
                }
            }
            None => {
                if let Some(s) = self.session.as_mut() {
                    let _ = s.reset();
                    s.set_passthrough_mode(true, None);
                }
                vec![]
            }
        }
    }

    /// op 25.
    pub fn on_external_sender(&mut self, data: &[u8]) {
        log::info!("DAVE: external sender ({} bytes)", data.len());
        if let Some(s) = self.session.as_mut()
            && let Err(e) = s.set_external_sender(data)
        {
            log::warn!("DAVE external sender rejected: {e}");
        }
    }

    /// op 24.
    pub fn on_prepare_epoch(&mut self, epoch: u64, version: u16) -> Vec<Outgoing> {
        log::info!("DAVE: prepare epoch {epoch} (protocol v{version})");
        // Epoch 1 = a new MLS group is expected (call start or upgrade).
        if epoch == 1 {
            self.init(version)
        } else {
            vec![]
        }
    }

    /// op 27.
    pub fn on_proposals(&mut self, payload: &[u8]) -> Vec<Outgoing> {
        let Some((&optype, proposals)) = payload.split_first() else {
            return vec![];
        };
        let optype = if optype == 0 {
            ProposalsOperationType::APPEND
        } else {
            ProposalsOperationType::REVOKE
        };
        let recognized = self.recognized_vec();
        let Some(s) = self.session.as_mut() else {
            return vec![];
        };
        match s.process_proposals(optype, proposals, Some(&recognized)) {
            Ok(Some(cw)) => {
                log::info!("DAVE: proposals ({optype:?}), sending commit{}", if cw.welcome.is_some() { " + welcome" } else { "" });
                let mut out = cw.commit;
                if let Some(w) = cw.welcome {
                    out.extend_from_slice(&w);
                }
                vec![Outgoing::Binary(op::DAVE_MLS_COMMIT_WELCOME, out)]
            }
            Ok(None) => {
                log::info!("DAVE: proposals ({optype:?}), nothing to commit");
                vec![]
            }
            Err(e) => {
                log::warn!("DAVE proposals rejected: {e}");
                vec![]
            }
        }
    }

    /// op 29.
    pub fn on_announce_commit(&mut self, transition_id: u16, commit: &[u8]) -> Vec<Outgoing> {
        let Some(s) = self.session.as_mut() else {
            return vec![];
        };
        match s.process_commit(commit) {
            Ok(true) => {
                log::info!("DAVE: commit for transition {transition_id} applied, epoch {:?}", s.epoch().map(|e| e.as_u64()));
                self.prepare_after_group_change(transition_id)
            }
            Ok(false) => {
                log::warn!("DAVE: commit for transition {transition_id} ignored ({})", self.describe());
                vec![]
            }
            Err(e) => {
                log::warn!("DAVE commit rejected: {e}");
                self.recover(transition_id)
            }
        }
    }

    /// op 30.
    pub fn on_welcome(&mut self, transition_id: u16, welcome: &[u8]) -> Vec<Outgoing> {
        let recognized = self.recognized_vec();
        let Some(s) = self.session.as_mut() else {
            return vec![];
        };
        match s.process_welcome(welcome, Some(&recognized)) {
            Ok(()) => {
                log::info!("DAVE: welcome for transition {transition_id} applied, epoch {:?}", s.epoch().map(|e| e.as_u64()));
                self.prepare_after_group_change(transition_id)
            }
            Err(e) => {
                log::warn!("DAVE welcome rejected: {e}");
                self.recover(transition_id)
            }
        }
    }

    fn prepare_after_group_change(&mut self, transition_id: u16) -> Vec<Outgoing> {
        let version = self.session_version;
        self.prepare(transition_id, version)
    }

    /// op 21.
    pub fn on_prepare_transition(&mut self, transition_id: u16, version: u16) -> Vec<Outgoing> {
        if version == 0
            && let Some(s) = self.session.as_mut()
        {
            // Pending downgrade: start accepting unencrypted frames now.
            s.set_passthrough_mode(true, None);
        }
        self.prepare(transition_id, version)
    }

    fn prepare(&mut self, transition_id: u16, version: u16) -> Vec<Outgoing> {
        if let Some(s) = self.session.as_mut() {
            if self.protocol_version == 0 && version != 0 {
                // Upgrade from transport-only: decryptors created now must
                // still accept plaintext until everyone has switched.
                s.set_passthrough_mode(true, None);
            }
            if let Err(e) = s.prepare_transition(transition_id, version) {
                log::warn!("DAVE prepare transition {transition_id} failed: {e}");
            }
        }
        self.pending.insert(transition_id, version);
        if transition_id == 0 {
            // Initial/solo transition: apply right away, no ready message.
            self.execute(0);
            vec![]
        } else {
            vec![proto::dave_transition_ready(transition_id)]
        }
    }

    /// op 22.
    pub fn on_execute_transition(&mut self, transition_id: u16) {
        log::info!("DAVE: execute transition {transition_id}");
        self.execute(transition_id);
    }

    fn execute(&mut self, transition_id: u16) {
        let Some(new_version) = self.pending.remove(&transition_id) else {
            log::warn!("DAVE execute for unknown transition {transition_id}");
            return;
        };
        let old_version = self.protocol_version;
        if let Some(s) = self.session.as_mut() {
            match s.execute_transition(transition_id) {
                Ok(true) => self.key_changed = true,
                // Transition 0 was applied by prepare_transition itself.
                Ok(false) if transition_id == 0 => self.key_changed = true,
                Ok(false) => log::warn!("DAVE: transition {transition_id} was never prepared by the session"),
                Err(e) => log::warn!("DAVE execute transition {transition_id} failed: {e}"),
            }
        }
        self.protocol_version = new_version;
        if old_version == 0 && new_version != 0 {
            // Upgrade executed: accept unencrypted frames for a short grace
            // period (reordering), then require E2EE.
            if let Some(s) = self.session.as_mut() {
                s.set_passthrough_mode(false, Some(UPGRADE_PASSTHROUGH_EXPIRY_S));
            }
        }
        self.reinitializing = false;
        self.consecutive_failures = 0;
        self.last_transition_id = Some(transition_id);
        self.state_dirty = true;
    }

    /// Commit/welcome failed, or decryption keeps failing: tell the server
    /// (op 31) and rejoin the group with a fresh key package.
    fn recover(&mut self, transition_id: u16) -> Vec<Outgoing> {
        if self.reinitializing {
            return vec![];
        }
        log::warn!("DAVE: recovering (transition {transition_id}): {}", self.describe());
        self.reinitializing = true;
        self.consecutive_failures = 0;
        let mut out = vec![proto::dave_invalid_commit_welcome(transition_id)];
        out.extend(self.init(self.session_version));
        self.state_dirty = true;
        out
    }

    // ---- media ----

    /// E2EE-encrypt an outgoing Opus frame. `None` = drop it: the call is
    /// E2EE but we have no key yet, and we never fall back to sending
    /// audio the call promised would be end-to-end encrypted.
    pub fn encrypt<'a>(&mut self, opus: &'a [u8]) -> Option<Cow<'a, [u8]>> {
        if self.protocol_version == 0 {
            return Some(Cow::Borrowed(opus));
        }
        if opus == OPUS_SILENCE {
            return Some(Cow::Borrowed(opus));
        }
        let s = self.session.as_mut()?;
        if !s.can_encrypt() {
            return None;
        }
        match s.encrypt_opus(opus) {
            Ok(c) => Some(c),
            Err(e) => {
                log::debug!("DAVE encrypt failed: {e}");
                None
            }
        }
    }

    /// One-line E2EE state for diagnostics (no key material).
    pub fn describe(&self) -> String {
        match &self.session {
            None => format!("protocol v{}, no MLS session (session v{}, reinitializing {})", self.protocol_version, self.session_version, self.reinitializing),
            Some(s) => format!(
                "protocol v{}, session v{} status {:?} epoch {:?} can_encrypt {}, pending transitions {:?}, reinitializing {}",
                self.protocol_version,
                self.session_version,
                s.status(),
                s.epoch(),
                s.can_encrypt(),
                self.pending,
                self.reinitializing
            ),
        }
    }

    /// E2EE-encrypt an outgoing video frame (codec-aware: davey leaves the
    /// NAL/OBU headers the packetizer needs in the clear). `None` = drop
    /// (E2EE call without a key yet).
    pub fn encrypt_video<'a>(&mut self, codec: davey::Codec, frame: &'a [u8]) -> Option<Cow<'a, [u8]>> {
        if self.protocol_version == 0 {
            return Some(Cow::Borrowed(frame));
        }
        let s = self.session.as_mut()?;
        if !s.can_encrypt() {
            return None;
        }
        match s.encrypt(MediaType::VIDEO, codec, frame) {
            Ok(c) => Some(c),
            Err(e) => {
                log::debug!("DAVE video encrypt failed: {e}");
                None
            }
        }
    }

    /// Decrypt an incoming frame from `user` (None = SSRC not mapped yet).
    /// Returns `(frame, outgoing messages)`; frame None = drop.
    pub fn decrypt(&mut self, user: Option<u64>, frame: &[u8]) -> (Option<Vec<u8>>, Vec<Outgoing>) {
        self.decrypt_media(user, MediaType::AUDIO, frame)
    }

    pub fn decrypt_media(&mut self, user: Option<u64>, media: MediaType, frame: &[u8]) -> (Option<Vec<u8>>, Vec<Outgoing>) {
        if media == MediaType::AUDIO && frame == OPUS_SILENCE {
            return (Some(frame.to_vec()), vec![]);
        }
        let looks_encrypted = frame.len() >= 11 && frame.ends_with(&MAGIC_MARKER);
        if self.protocol_version == 0 && !looks_encrypted {
            // Transport-only call (or an upgrade not executed yet):
            // plaintext is what peers send.
            return (Some(frame.to_vec()), vec![]);
        }
        let Some(s) = self.session.as_mut() else {
            // Never had DAVE in this call: transport encryption only.
            return if looks_encrypted && self.protocol_version != 0 {
                (None, vec![])
            } else {
                (Some(frame.to_vec()), vec![])
            };
        };
        let Some(user) = user else {
            // Can't pick a decryptor without the user; plaintext is fine only
            // while the call is transport-only.
            return if self.protocol_version == 0 && !looks_encrypted {
                (Some(frame.to_vec()), vec![])
            } else {
                (None, vec![])
            };
        };
        match s.decrypt(user, media, frame) {
            Ok(plain) => {
                self.consecutive_failures = 0;
                (Some(plain), vec![])
            }
            Err(davey::errors::DecryptError::NoDecryptorForUser) => {
                if self.protocol_version == 0 && !looks_encrypted {
                    (Some(frame.to_vec()), vec![])
                } else {
                    (None, vec![])
                }
            }
            Err(e) => {
                log::trace!("DAVE decrypt failed for {user}: {e}");
                let mut out = vec![];
                // Only real ciphertext that fails counts: a malformed or
                // tiny frame (keepalive, padding) says nothing about our keys.
                if looks_encrypted && !self.reinitializing && self.pending.is_empty() {
                    self.consecutive_failures += 1;
                    if self.consecutive_failures > FAILURE_TOLERANCE
                        && let Some(tid) = self.last_transition_id
                    {
                        out = self.recover(tid);
                    }
                }
                (None, out)
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    //! Two of our `Dave` managers driven through the real opcode flow by a
    //! test stand-in for the voice server's MLS external sender (ported
    //! from davey's/libdave's session tests).
    use super::*;
    use openmls::prelude::{tls_codec::Deserialize as _, tls_codec::Serialize, *};
    use openmls_basic_credential::SignatureKeyPair;
    use openmls_rust_crypto::OpenMlsRustCrypto;

    pub const CHANNEL: u64 = 1_234_567_890;
    pub const USER_A: u64 = 1_234_123_412_341_234;
    pub const USER_B: u64 = 5_678_567_856_785_678;

    pub struct TestExternalSender {
        provider: OpenMlsRustCrypto,
        group_id: GroupId,
        signer: SignatureKeyPair,
        external_sender: ExternalSender,
    }

    impl TestExternalSender {
        pub fn new(group_id: u64) -> Self {
            let ciphersuite = Ciphersuite::MLS_128_DHKEMP256_AES128GCM_SHA256_P256;
            let signer = SignatureKeyPair::new(ciphersuite.signature_algorithm()).unwrap();
            let external_sender = ExternalSender::new(
                signer.public().into(),
                BasicCredential::new(vec![0x00, 0x01, 0x01, 0x00]).into(),
            );
            Self {
                provider: OpenMlsRustCrypto::default(),
                group_id: GroupId::from_slice(&group_id.to_be_bytes()),
                signer,
                external_sender,
            }
        }

        pub fn marshalled(&self) -> Vec<u8> {
            self.external_sender.tls_serialize_detached().unwrap()
        }

        /// op 27 payload (with the leading operation type byte) proposing
        /// to add the owner of `key_package` at `epoch`.
        pub fn propose_add(&self, epoch: u64, key_package: &[u8]) -> Vec<u8> {
            let key_package = KeyPackageIn::tls_deserialize_exact_bytes(key_package)
                .unwrap()
                .validate(self.provider.crypto(), ProtocolVersion::Mls10)
                .unwrap();
            let message = ExternalProposal::new_add::<OpenMlsRustCrypto>(
                key_package,
                self.group_id.clone(),
                GroupEpoch::from(epoch),
                &self.signer,
                SenderExtensionIndex::new(0),
            )
            .unwrap();
            let mut out = vec![0u8]; // APPEND
            out.extend(
                VLBytes::new(message.tls_serialize_detached().unwrap())
                    .tls_serialize_detached()
                    .unwrap(),
            );
            out
        }
    }

    fn binary(out: &[Outgoing], opcode: u8) -> Vec<u8> {
        out.iter()
            .find_map(|o| match o {
                Outgoing::Binary(op, p) if *op == opcode => Some(p.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no binary op {opcode} in {out:?}"))
    }

    fn json_ops(out: &[Outgoing]) -> Vec<u64> {
        out.iter()
            .filter_map(|o| match o {
                Outgoing::Json(v) => v["op"].as_u64(),
                _ => None,
            })
            .collect()
    }

    /// Run the server side of "A starts a DAVE call, B joins" and return
    /// both managers with E2EE active. The commit is split from the
    /// welcome the way the voice server does: it knows the commit length
    /// from parsing; here we re-derive it by asking openmls.
    pub fn establish() -> (Dave, Dave, TestExternalSender) {
        let es = TestExternalSender::new(CHANNEL);
        let mut a = Dave::new(USER_A, CHANNEL);
        let mut b = Dave::new(USER_B, CHANNEL);
        a.clients_connect(&[USER_B]);
        b.clients_connect(&[USER_A]);

        // op 4 with dave_protocol_version 1 -> each sends a key package.
        let _kp_a = binary(&a.on_session_description(1), op::DAVE_MLS_KEY_PACKAGE);
        let kp_b = binary(&b.on_session_description(1), op::DAVE_MLS_KEY_PACKAGE);
        assert_eq!(a.state(), E2eeState::Pending(1));

        // op 25 to both.
        a.on_external_sender(&es.marshalled());
        b.on_external_sender(&es.marshalled());

        // op 27 to A: add B. A answers with op 28 commit(+welcome).
        let cw = binary(
            &a.on_proposals(&es.propose_add(0, &kp_b)),
            op::DAVE_MLS_COMMIT_WELCOME,
        );
        let commit_len = {
            let mut rest: &[u8] = &cw;
            let _ = MlsMessageIn::tls_deserialize(&mut rest).unwrap();
            cw.len() - rest.len()
        };
        let (commit, welcome) = cw.split_at(commit_len);
        assert!(!welcome.is_empty());

        // op 29 to A (its own commit), op 30 to B, transition 7.
        let out_a = a.on_announce_commit(7, commit);
        assert_eq!(json_ops(&out_a), vec![op::DAVE_TRANSITION_READY as u64]);
        let out_b = b.on_welcome(7, welcome);
        assert_eq!(json_ops(&out_b), vec![op::DAVE_TRANSITION_READY as u64]);
        // Not executed yet: still pending.
        assert_eq!(a.state(), E2eeState::Pending(1));

        // op 22 execute.
        a.on_execute_transition(7);
        b.on_execute_transition(7);
        assert_eq!(a.state(), E2eeState::Active(1));
        assert_eq!(b.state(), E2eeState::Active(1));
        assert_eq!(a.privacy_code(), b.privacy_code());
        (a, b, es)
    }

    #[test]
    fn key_change_flag_and_junk_frames_never_trigger_recovery() {
        let (mut a, mut b, _es) = establish();
        // Executing the transition that gave us the key is a key change.
        assert!(a.take_key_changed());
        assert!(!a.take_key_changed());
        assert!(b.take_key_changed());
        // Tiny or unsealed frames from a peer (keepalives, padding) are
        // dropped but are no evidence of a broken group: no op 31.
        for i in 0..200u32 {
            let junk = [0xF8u8, (i % 7) as u8];
            let (f, out) = a.decrypt(Some(USER_B), &junk);
            assert!(f.is_none());
            assert!(out.is_empty(), "junk frame {i} triggered recovery");
        }
        assert_eq!(a.state(), E2eeState::Active(1));
        // Real ciphertext that keeps failing still recovers.
        let frame = b"\x78\x01\x02\x03 pretend opus frame".to_vec();
        let mut enc = b.encrypt(&frame).unwrap().into_owned();
        enc[2] ^= 0xFF;
        let recovered = (0..=FAILURE_TOLERANCE + 1).any(|_| !a.decrypt(Some(USER_B), &enc).1.is_empty());
        assert!(recovered, "corrupt ciphertext should eventually recover");
    }

    #[test]
    fn two_sessions_encrypt_decrypt_both_ways() {
        let (mut a, mut b, _es) = establish();
        let frame = b"\x78\x01\x02\x03 pretend opus frame".to_vec();
        let enc = a.encrypt(&frame).unwrap().into_owned();
        assert_ne!(enc, frame);
        assert!(enc.ends_with(&MAGIC_MARKER));
        let (dec, out) = b.decrypt(Some(USER_A), &enc);
        assert_eq!(dec.unwrap(), frame);
        assert!(out.is_empty());

        let enc = b.encrypt(&frame).unwrap().into_owned();
        assert_eq!(a.decrypt(Some(USER_B), &enc).0.unwrap(), frame);

        // Wrong sender id -> no plaintext.
        assert!(a.decrypt(Some(USER_A), &enc).0.is_none());
        // Unmapped SSRC -> dropped, never "passed through".
        assert!(a.decrypt(None, &enc).0.is_none());
        // Plaintext from a peer is refused once E2EE is on (no passthrough
        // window after a transition-0-less join).
        assert!(a.decrypt(Some(USER_B), &frame).0.is_none());
        // Silence passes untouched both ways.
        assert_eq!(a.encrypt(&OPUS_SILENCE).unwrap().as_ref(), &OPUS_SILENCE);
        assert_eq!(
            a.decrypt(Some(USER_B), &OPUS_SILENCE).0.unwrap(),
            OPUS_SILENCE
        );
    }

    #[test]
    fn no_audio_leaves_before_key() {
        let mut a = Dave::new(USER_A, CHANNEL);
        a.on_session_description(1);
        assert!(a.encrypt(b"secret voice").is_none());
        // Transport-only calls send as-is.
        let mut c = Dave::new(USER_A, CHANNEL);
        assert!(c.on_session_description(0).is_empty());
        assert_eq!(c.encrypt(b"x").unwrap().as_ref(), b"x");
        assert_eq!(c.state(), E2eeState::Off);
        assert_eq!(c.decrypt(Some(5), b"plain").0.unwrap(), b"plain");
    }

    #[test]
    fn downgrade_then_plaintext() {
        let (mut a, mut b, _es) = establish();
        // A participant without DAVE joins: server downgrades (op 21 v0).
        let out = a.on_prepare_transition(9, 0);
        assert_eq!(json_ops(&out), vec![op::DAVE_TRANSITION_READY as u64]);
        b.on_prepare_transition(9, 0);
        // Until execute, A still encrypts.
        let frame = b"hello there frame".to_vec();
        let enc = a.encrypt(&frame).unwrap().into_owned();
        assert_ne!(enc, frame);
        // B accepts both encrypted (old keys) and plaintext (passthrough).
        assert_eq!(b.decrypt(Some(USER_A), &enc).0.unwrap(), frame);
        assert_eq!(b.decrypt(Some(USER_A), &frame).0.unwrap(), frame);
        a.on_execute_transition(9);
        b.on_execute_transition(9);
        assert_eq!(a.state(), E2eeState::Off);
        assert!(a.take_state_changed());
        assert_eq!(a.encrypt(&frame).unwrap().as_ref(), &frame[..]);
        assert_eq!(b.decrypt(Some(USER_A), &frame).0.unwrap(), frame);
    }

    #[test]
    fn upgrade_from_transport_only() {
        let es = TestExternalSender::new(CHANNEL);
        let mut a = Dave::new(USER_A, CHANNEL);
        let mut b = Dave::new(USER_B, CHANNEL);
        a.clients_connect(&[USER_B]);
        b.clients_connect(&[USER_A]);
        assert!(a.on_session_description(0).is_empty());
        assert!(b.on_session_description(0).is_empty());
        let plain = b"plain opus frame".to_vec();
        assert_eq!(a.decrypt(Some(USER_B), &plain).0.unwrap(), plain);

        // op 24: epoch 1 -> both create MLS sessions and key packages.
        let _ = binary(&a.on_prepare_epoch(1, 1), op::DAVE_MLS_KEY_PACKAGE);
        let kp_b = binary(&b.on_prepare_epoch(1, 1), op::DAVE_MLS_KEY_PACKAGE);
        a.on_external_sender(&es.marshalled());
        b.on_external_sender(&es.marshalled());
        let cw = binary(
            &a.on_proposals(&es.propose_add(0, &kp_b)),
            op::DAVE_MLS_COMMIT_WELCOME,
        );
        let commit_len = {
            let mut rest: &[u8] = &cw;
            let _ = MlsMessageIn::tls_deserialize(&mut rest).unwrap();
            cw.len() - rest.len()
        };
        let (commit, welcome) = cw.split_at(commit_len);
        assert_eq!(
            json_ops(&a.on_announce_commit(5, commit)),
            vec![op::DAVE_TRANSITION_READY as u64]
        );
        assert_eq!(
            json_ops(&b.on_welcome(5, welcome)),
            vec![op::DAVE_TRANSITION_READY as u64]
        );
        // Prepared, not executed: still transport-only, plaintext flows.
        assert_eq!(a.state(), E2eeState::Off);
        assert_eq!(a.encrypt(&plain).unwrap().as_ref(), &plain[..]);
        assert_eq!(b.decrypt(Some(USER_A), &plain).0.unwrap(), plain);

        a.on_execute_transition(5);
        b.on_execute_transition(5);
        assert_eq!(a.state(), E2eeState::Active(1));
        let enc = a.encrypt(&plain).unwrap().into_owned();
        assert_ne!(enc, plain);
        assert_eq!(b.decrypt(Some(USER_A), &enc).0.unwrap(), plain);
        // Grace period right after the upgrade: late plaintext still plays.
        assert_eq!(b.decrypt(Some(USER_A), &plain).0.unwrap(), plain);
    }

    #[test]
    fn bad_commit_triggers_recovery() {
        let (mut a, _b, _es) = establish();
        let out = a.on_announce_commit(11, b"not an mls message");
        // op 31 invalid commit + a fresh key package (op 26).
        assert_eq!(
            json_ops(&out),
            vec![op::DAVE_MLS_INVALID_COMMIT_WELCOME as u64]
        );
        binary(&out, op::DAVE_MLS_KEY_PACKAGE);
        // Second failure while reinitialising doesn't spam.
        assert!(a.on_announce_commit(12, b"junk").is_empty());
    }

    /// Real encoder output, DAVE-encrypted with the codec-aware frame
    /// processor, through our packetizer/depacketizer, decrypted by the
    /// other member: byte-identical, and the server never sees plaintext.
    #[test]
    fn video_frames_survive_packetization_encrypted() {
        use crate::video::encode::{Encoder, EncoderSettings};
        use crate::video::source::test_pattern;
        use crate::video::{MAX_PAYLOAD, VideoCodec};
        let (mut a, mut b, _es) = establish();
        for (codec, hw) in [(VideoCodec::H264, false), (VideoCodec::Av1, true)] {
            let s = EncoderSettings { codec, width: 640, height: 360, fps: 30, bitrate: 2_000_000, hardware: hw };
            let Ok(mut enc) = Encoder::new(&s) else {
                eprintln!("{codec:?}: no encoder, skipped");
                continue;
            };
            for i in 0..5 {
                for p in enc.encode(&test_pattern(640, 360, i), false, i as i64 * 3000).unwrap() {
                    let sealed = a.encrypt_video(codec.dave(), &p.data).unwrap().into_owned();
                    assert_ne!(sealed, p.data);
                    assert!(sealed.ends_with(&MAGIC_MARKER));
                    // NAL/OBU structure still visible to the packetizer.
                    assert_eq!(codec.is_keyframe(&sealed), p.keyframe, "{codec:?} frame {i}");
                    let rtp = codec.packetize(&sealed, MAX_PAYLOAD);
                    let back = codec.depacketize(&rtp).unwrap();
                    let (plain, _) = b.decrypt_media(Some(USER_A), MediaType::VIDEO, &back);
                    let plain = plain.unwrap_or_else(|| panic!("{codec:?} frame {i} decrypts"));
                    match codec {
                        VideoCodec::H264 => assert_eq!(crate::video::h264::split_nals(&plain), crate::video::h264::split_nals(&p.data)),
                        VideoCodec::Av1 => {
                            // Temporal delimiters are dropped; OBU payloads match.
                            let o1: Vec<_> = crate::video::av1::parse_obus(&plain).unwrap().into_iter().map(|o| o.payload.to_vec()).collect();
                            let o2: Vec<_> = crate::video::av1::parse_obus(&p.data).unwrap().into_iter().filter(|o| o.kind() != 2).map(|o| o.payload.to_vec()).collect();
                            assert_eq!(o1, o2);
                        }
                    }
                }
            }
        }
    }
}
