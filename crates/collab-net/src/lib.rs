//! DeckCraft live editing over the network: the client side of a session (a [`Driver`] over a
//! WebSocket, natively with tungstenite and in the browser with the page's WebSocket) and the
//! media stores pictures travel through by content hash ([`store`]). It carries
//! `deckcraft_collab`'s binary messages; the session it drives is the engine's (an app adapts its
//! `Session` as a [`Peer`]). The session server is `apps/deckcraft-server`.
//!
//! Adapted from FigCraft's `crates/collab-net` (storytold/figcraft, MIT OR Apache-2.0); files
//! say what they were adapted from.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

pub mod driver;
pub mod store;

#[cfg(not(target_arch = "wasm32"))]
pub mod native;
#[cfg(target_arch = "wasm32")]
pub mod web;

pub use driver::{Config, Driver, Job, PRESENCE_INTERVAL, Peer, Socket, State, Status, Throttle};
#[cfg(not(target_arch = "wasm32"))]
pub use native::NativeLink;
#[cfg(not(target_arch = "wasm32"))]
pub use store::HttpStore;
pub use store::{DirStore, MediaStore, MemoryStore};
#[cfg(target_arch = "wasm32")]
pub use web::WebLink;

#[cfg(test)]
mod driver_tests;
