//! Shared client connection, handshake, routing, and synchronization.
//!
//! This crate translates shared protocol traffic without owning project,
//! tab, pane, UI, or desktop update policy. Local startup launches an explicit executable.
//! Servers on other computers are reached through a bridge, `atur-term stdio`,
//! which ssh runs there.

mod async_request;
mod asynchronous;
pub use async_request::Request;
pub mod bridge;
mod client;
mod error;
mod events;
mod grid;
mod handshake;
mod predict;
mod pull_requests;
mod requests;
mod routes;
mod screen;
mod ssh;
mod thread;
mod udp;

pub use bridge::Start;
pub use client::{Attachment, Client, Transport};
pub use error::{ClientError, RemoteReason};
pub use events::{ClientEvent, ClipboardWrite};
pub use grid::{RunGrid, ScreenLinks, ScreenPrompts};
pub use predict::{PredictMode, PredictStats, PredictedCell, Predictor, UNDERLINE_AFTER};
pub use screen::{ScreenEvent, ScreenLink};
pub use ssh::{Askpass, SshTarget};
pub use thread::{ThreadLink, ThreadStreamEvent};
pub use udp::{UdpRelay, UdpSettings, parse_ports};

mod catalog;

pub mod local;

pub mod race;
pub use race::{Route, RouteKind};

mod remote;
pub use remote::RemoteEndpoint;
