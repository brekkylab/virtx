//! Volumes, made and removed at `/volumes/`, and the remote sources in them at
//! `/volumes/{name}/sources/`. A volume's files are reached at `/volumes/{name}/files/` with
//! WebDAV.
//!
//! A path in a volume is relative to its root, `/`-separated, as `dir/file.txt`. The server
//! refuses one that leads outside the volume.

#[cfg(feature = "client")]
pub(crate) mod client;
mod source;
mod store;

pub use source::{RemoteSource, SourceType};
pub use store::*;
