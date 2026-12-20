//! The real dispatcher and history merging, driven by a local source
//! instead of the gateway / REST: corvid-native's debug sandbox feeds it
//! gateway-shaped payloads (MESSAGE_CREATE, TYPING_START, ...) and REST-shaped
//! history pages, so the sandbox exercises the exact store code Live uses.
//! Nothing here touches the network.
// SPDX-License-Identifier: MIT

use crate::dispatch::{self, Dispatcher};
use crate::event::Event;
use crate::model::{Id, Message};
use crate::store::Store;
use parking_lot::Mutex;
use serde_json::Value;
use std::sync::Arc;

pub struct LocalGateway {
    d: Dispatcher,
}

impl LocalGateway {
    /// `log_deletes`: MessageLogger keeps deleted / edited messages (in
    /// memory only: no log hooks).
    pub fn new(log_deletes: bool) -> Self {
        LocalGateway { d: Dispatcher::new(log_deletes, Arc::new(Mutex::new(None))) }
    }

    pub fn set_log_deletes(&mut self, on: bool) {
        self.d.log_deletes = on;
    }

    /// The channel the UI is looking at (no mention badge increments there),
    /// as `Client::focus_channel` sets it.
    pub fn set_focused(&mut self, channel: Option<Id>) {
        *self.d.focused.lock() = channel;
    }

    pub fn focused(&self) -> Option<Id> {
        *self.d.focused.lock()
    }

    /// Apply one gateway dispatch (`t` = event name, `d` = its payload).
    pub fn apply(&mut self, s: &mut Store, t: &str, d: &Value) -> Vec<Event> {
        let ev = self.d.apply(s, t, d);
        self.d.log_ops.clear();
        ev
    }
}

/// A REST history page (any order) merged like `Client::load_messages`.
pub fn apply_history(s: &mut Store, channel: Id, page: Vec<Message>, before: Option<Id>, limit: usize) {
    dispatch::absorb_rest_messages(s, &page);
    dispatch::apply_history(s, channel, page, before, limit);
}

/// A page of newer messages merged like `Client::load_newer`.
pub fn apply_newer(s: &mut Store, channel: Id, page: Vec<Message>, after: Id, limit: usize) {
    dispatch::absorb_rest_messages(s, &page);
    dispatch::apply_newer(s, channel, page, after, limit);
}

/// The page around `target` merged like `Client::load_around`.
pub fn apply_around(s: &mut Store, channel: Id, page: Vec<Message>, target: Id, limit: usize) {
    dispatch::absorb_rest_messages(s, &page);
    dispatch::apply_around(s, channel, page, target, limit);
}

/// A REST send response (or any message) inserted like
/// `Client::send_message` does on success: replaces the pending echo with
/// the same nonce.
pub fn insert_sent(s: &mut Store, msg: Message, nonce: Option<&str>) {
    let c = msg.channel_id;
    let id = msg.id;
    if let Some(w) = s.messages.get_mut(&c) {
        dispatch::insert_live(w, msg, nonce);
    }
    s.read_states.insert(c, crate::model::ReadState { last_message_id: Some(id), mention_count: 0 });
}
