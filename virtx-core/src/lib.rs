//! A virtx client behind a C ABI.
//!
//! The client is an opaque handle: C holds only the pointer `virtx_client_spawn` or
//! `virtx_client_connect` writes, shared by `virtx_client_retain` and `virtx_client_release`. What
//! follows is the same over every transport, so only those two name one. `include/virtx.h`
//! declares these functions, and changes with them.
//!
//! The types every request takes and answers are always built; the wire's client end, and
//! [`Client`] over it, is the `client` feature, its server end the `server` feature, and the C
//! ABI over a client the `ffi` feature, on by default with `client`. The `virtx` command,
//! [`cli`], is the `cli` feature, also on by default so that `libvirtx_core` carries it. A crate
//! that reaches the library through the C ABI takes the types alone, with
//! `default-features = false`; a server takes `server`.

mod auth;
#[cfg(feature = "cli")]
pub mod cli;
#[cfg(feature = "client")]
mod client;
#[cfg(all(feature = "client", not(target_arch = "wasm32")))]
mod ensure;
mod error;
#[cfg(feature = "ffi")]
mod ffi;
mod files;
mod image;
mod log_entry;
mod package;
#[cfg(all(feature = "client", not(target_arch = "wasm32")))]
mod port_forward;
mod project;
mod sandbox;
mod unknown;
mod volume;
#[cfg(all(feature = "client", not(target_arch = "wasm32")))]
mod warning;

pub use auth::Auth;
#[cfg(feature = "client")]
pub use client::Client;
#[cfg(all(feature = "client", not(target_arch = "wasm32")))]
pub use ensure::{cache_root, ensure_virtx};
pub use error::Source;
#[cfg(feature = "client")]
pub use error::{Error, Failure, Members};
pub use files::*;
pub use image::*;
pub use log_entry::{LogEntry, UnknownEntry};
pub use package::*;
#[cfg(all(feature = "client", not(target_arch = "wasm32")))]
pub use port_forward::{ForwardError, PortForwarder, PortForwarderArgs};
pub use project::*;
pub use sandbox::*;
pub use unknown::unknown_member;
pub use volume::*;
