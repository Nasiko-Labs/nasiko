//! Harness shim library: bridges a harness's ACP stdio to a WebSocket.
//!
//! Split from the binary so the integration tests can run the whole shim in-process.

mod buffer;
mod child;
mod control;
mod download;
pub mod files;
pub mod handshake;
mod inspect;
mod listing;
mod ports;
mod preview;
mod procstats;
pub mod reaper;
pub mod server;
pub mod supervisor;
mod terminal;
mod version;
pub mod workspace;
