//! The typed client: the server's endpoints over [`http_over_x::Client`], which only opening
//! tells apart, and the project every request names on it; and each request the protocol lists,
//! as a call made by the module of what it names: [`project`](crate::project), [`image`](crate::image),
//! [`volume`](crate::volume) and [`sandbox`](crate::sandbox), and the files of a volume or a
//! sandbox over WebDAV.
//!
//! Each call is also one by name behind the C ABI ([`ffi`]), taking and answering JSON.

#[cfg(feature = "ffi")]
pub(crate) mod ffi;
mod typed;

pub use typed::Client;
