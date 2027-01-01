//! The typed client: the server's endpoints over [`http_over_x::Client`], which only opening
//! tells apart, and the project every request names on it; and each request the protocol lists,
//! as a call made by the module of what it names: [`project`](crate::project), [`image`](crate::image),
//! [`volume`](crate::volume) and [`sandbox`](crate::sandbox), and the files of a volume or a
//! sandbox over WebDAV.
//!
//! Each call is also one by name, taking and answering JSON ([`call`]): what the C ABI
//! ([`ffi`]) and a package with none, as in a browser, call.

mod call;
#[cfg(feature = "ffi")]
pub(crate) mod ffi;
mod request;
mod typed;

#[cfg(feature = "ffi")]
pub(crate) use call::read;
pub use typed::Client;
