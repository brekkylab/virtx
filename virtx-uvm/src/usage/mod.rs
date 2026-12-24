//! What each sandbox's machine uses of its host, as its own process measures it, for an embedder
//! that shows a sandbox's CPU and memory over time.
//!
//! A server that [`watch`]es has each sandbox's machine measure itself once it is up: every
//! [`TICK`], the time its vCPUs ran, the time they waited for a host CPU and the memory it holds,
//! and every window the server chose a [`Sample`] of it -- the time they ran in it, the most they
//! ran in any one second of it, the time they waited in it, the memory held as it ended and the
//! most held at once in it -- which, while the machine is up, the server hears on its [`Watch`]
//! with the sandbox it came from ([`Measured`]), and the sandbox keeps the last of
//! ([`Sandbox::usage`](crate::Sandbox::usage)). Once it has read its host a first time, a second
//! it cannot read it in, as one out of file descriptors cannot, is counted with the next it can,
//! and a window ends only at one it can, so a machine that reads nothing says nothing, not zero. A
//! server that never watches boots its machines as before: nothing is measured, and no thread
//! wakes for it.
//!
//! The time is the vCPUs' alone, the threads libkrun names `fc_vcpu`: the process's other
//! threads -- the network's, the disks', the VMM's -- are its host's work for the guest, not the
//! guest's, and a guest that only moves bytes would read as busy with them. The time they waited
//! is time they were ready to run and had no CPU, kept from them by the host's other threads, the
//! machine's own and its other vCPUs among them, or by a CPU limit: a sandbox slow for want of a
//! CPU shows it there, not as time run. The memory is what the host counts the process as
//! holding, which holds the guest's memory as the guest touched it, less what its balloon
//! reported free and gave back, and libkrun's own beside it. That is what the sandbox costs its
//! host, not what its programs use: a guest's page cache is in it. So each sample also carries the
//! memory the guest used ([`GuestMemory`]), as its agent says it every second once asked, which
//! leaves the caches out; it is the guest's word, for showing, not for metering.
//!
//! Measured on Linux, from `/proc/self` (`linux`), and on macOS, from libproc (`macos`), which
//! gives no time waited; a machine on Windows says nothing, and asks its agent for nothing.

#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod measure;
mod sampled;

pub use crate::machine::wire::{GuestMemory, Sample};
pub(crate) use measure::{Said, start};
pub use sampled::{Measured, TICK, Watch, watch};
pub(crate) use sampled::{sampled, wanted};
