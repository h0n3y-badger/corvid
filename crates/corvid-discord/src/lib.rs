//! corvid-discord: Discord's gateway + REST API for corvid's native client.
//! Identifies as the Discord web client (same super-properties, headers and
//! gateway capabilities as the web build corvid's CEF host runs), see
//! `props`.
// SPDX-License-Identifier: MIT

pub mod auth;
pub mod client;
pub mod event;
pub mod local;
pub mod markdown;
pub mod model;
pub mod msglog_hook;
pub mod offline;
pub mod perms;
pub mod props;
pub mod proto;
pub mod store;
pub mod stream;
pub mod util;

mod dispatch;
mod gateway;
mod remote_auth;
mod rest;
mod runtime;
mod ws;

pub use auth::Token;
pub use client::{Client, ClientConfig, Error, ForumPage, Result, SendMessage, Upload};
pub use event::{ConnectionState, Event};
pub use model::Id;
pub use runtime::runtime;
pub use store::Store;

#[cfg(test)]
mod dispatch_tests;
