//! Images: what the server keeps in its OCI registry at `/images/oci/v2/`, the recipes it
//! builds them from, and the jobs at `/images/jobs/` that build them or copy them between it and
//! other registries.

#[cfg(feature = "client")]
pub(crate) mod client;
mod content;
#[cfg(all(feature = "client", not(target_arch = "wasm32")))]
mod context;
#[cfg(all(feature = "client", not(target_arch = "wasm32")))]
mod dockerignore;
mod image_name;
#[cfg(feature = "client")]
pub(crate) mod oci;
mod recipe;
mod registry_auth;
mod store;

pub use content::*;
pub use image_name::ImageName;
#[cfg(feature = "client")]
pub(crate) use image_name::is_digest;
pub use recipe::{CopyContent, Recipe, SecretMount, Step};

/// Largest uncompressed tar accepted for one COPY.
/// cbindgen:ignore
pub const MAX_COPY_BYTES: usize = 512 * 1024 * 1024;

/// Largest number of entries in one COPY, including its root.
/// cbindgen:ignore
pub const MAX_COPY_ENTRIES: usize = 250_000;
pub use registry_auth::RegistryAuth;
pub use store::*;
