//! The virtio-gpu device a session gets when it asks for one.
//!
//! Only built for the `gpu` feature. A session that asks for a GPU without it is a
//! session that runs without one -- see [`Machine::gpu`](super::Machine::gpu).
//!
//! # What reaches the guest
//!
//! Vulkan, through [venus](https://docs.mesa3d.org/drivers/venus.html): the guest runs
//! Mesa's venus driver, virglrenderer serves it on the host, and the host's own driver --
//! MoltenVK on macOS, the vendor's on Windows -- does the work. The guest half, the loader
//! and venus, is `/alib`'s, which the agent points the guest's programs at.
//!
//! # No display
//!
//! venus carries Vulkan traffic and never scans anything out, and a session is a command on
//! a console, not a window: the device is libkrun's headless one, a display backend that
//! refuses every scanout call and declares no scanout.
//!
//! # Venus alone
//!
//! The device is asked for the venus capset and nothing else, and libkrun and rutabaga take
//! the rest from that: no virgl/virgl2 capsets, which the build has no vrend behind
//! (`-Dvrend=false`), so rutabaga handles 2D resources and global fences itself; and
//! virglrenderer's render server, which upstream virglrenderer serves venus through and
//! which the macOS and Linux builds run as a thread of this process
//! (`render-server-mode=thread`, in `3rdparty/_scripts/build-virglrenderer.sh`). The Windows
//! build has no render server and carries an in-process venus context instead, which
//! answers to venus alone; libkrun leaves the server off there (`0001-gpu.patch`).
//!
//! # How much memory the GPU holds
//!
//! Every host-visible allocation the guest maps -- on a GPU that shares the host's memory,
//! nearly all of them -- is mapped through one window of guest-physical addresses, so the
//! window is what the guest's GPU can hold at once: a mapping past it fails `vkMapMemory`
//! with `VK_ERROR_OUT_OF_DEVICE_MEMORY`. It is libkrun's 8 GiB unless the session names a
//! size ([`Machine::gpu_memory_mib`](super::Machine::gpu_memory_mib)).
//!
//! The device the guest enumerates reports the same size: venus caps every heap, and
//! `VK_EXT_memory_budget`'s budgets, at `VKR_HEAP_SIZE_MAX` (see
//! virglrenderer's `heap-limit` patch), which is set here from the
//! window. Otherwise the guest sees the host device's whole heap -- 19 GB on an 18 GB Mac
//! -- sizes itself to that, and learns the truth from a mapping that fails; ncnn copies
//! out of the null pointer it gets back.
//!
//! What the window costs is the host's. On macOS and Linux libkrun reserves it without
//! committing it, and a blob's memory is mapped into it when the guest maps that blob; on
//! Windows vm-memory commits the whole window with the rest of guest memory, so it is charged
//! against the commit limit from boot whether or not the guest ever maps anything.

use krun::{GpuCapset, GpuDevice};

use super::{Error, Result};

/// The window, and the heaps, when a session names no size: libkrun's own default.
const DEFAULT_WINDOW: u64 = 8 << 30;

/// A headless virtio-gpu device carrying venus, whose memory is `memory_mib` or
/// [`DEFAULT_WINDOW`] -- see the module doc.
pub(crate) fn device(memory_mib: Option<u32>) -> Result<GpuDevice> {
    let window = memory_mib.map_or(DEFAULT_WINDOW, |mib| u64::from(mib) << 20);
    // SAFETY: nothing else runs yet -- libkrun starts its threads, and virglrenderer its
    // render server, only once the machine is built from this device.
    unsafe { std::env::set_var("VKR_HEAP_SIZE_MAX", window.to_string()) };
    #[cfg(windows)]
    crt_setenv("VKR_HEAP_SIZE_MAX", &window.to_string());

    let mut device =
        GpuDevice::new(GpuCapset::VENUS).map_err(|e| Error::vmm("making the guest's GPU", e))?;
    device.set_shm_size(window);
    Ok(device)
}

/// `name=value` in the C runtime's own environment, which is where virglrenderer's `getenv`
/// reads.
///
/// On Windows that is not the process's. `std::env::set_var` sets the Win32 environment
/// block (`SetEnvironmentVariableW`), and the UCRT keeps a copy of its own, taken when it
/// started and changed only by its own `_putenv`; its `getenv` reads the copy. So the window
/// went to libkrun and never reached venus, and the guest's device reported the host's whole
/// heap -- 32 GiB on a 5090, for a 2 GiB window -- until a mapping past the window failed.
/// Setting it here is setting it there only because there is one C runtime: this binary links
/// it statically (`+crt-static`, `.cargo/config.toml`), and virglrenderer is a static library
/// built to match (`-Db_vscrt=mt`, `3rdparty/_scripts/build-virglrenderer.ps1`), linked into it. Were
/// virglrenderer a DLL with a C runtime of its own, the cap would stop reaching it again.
#[cfg(windows)]
fn crt_setenv(name: &str, value: &str) {
    use std::ffi::{CString, c_char, c_int};
    unsafe extern "C" {
        fn _putenv_s(name: *const c_char, value: *const c_char) -> c_int;
    }
    let (name, value) = (CString::new(name).unwrap(), CString::new(value).unwrap());
    // SAFETY: both are NUL-terminated and live through the call, which copies them; nothing
    // else runs yet, as for `set_var` above.
    let failed = unsafe { _putenv_s(name.as_ptr(), value.as_ptr()) };
    if failed != 0 {
        log::warn!("the C runtime refused {name:?}: errno {failed}");
    }
}
