//! What a sandbox's upper disk is past its file, and how its machine reads and writes it: here,
//! a file and nothing else, which libkrun reads and writes itself. An embedder that keeps more --
//! a disk whose data is fetched from elsewhere only as the guest first reads it, say -- says so
//! with [`set_disks`], once, before anything here runs: in the server's process and in each
//! machine's, which is the same binary ([`enter_machine`](crate::enter_machine)).
//!
//! The same embedder may serve a machine's root filesystem too ([`Disks::serve_root`]): its
//! layers' data fetched as the guest first reads it, each layer made whole before anything else
//! reads it ([`Disks::whole_layer`]). Here, the root filesystem is its VMDK and the layer files it
//! names, which libkrun reads itself.
//!
//! A build's own disk, made and thrown away with its step, is a file whatever is set.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

/// The crate [`DynStorage`] is of, at the version libkrun links: what an embedder writes a
/// [`MachineDisk`]'s storage with.
pub use imago;
/// The storage a machine's block device reads and writes through, in place of its file.
pub use krun::DynStorage;

/// Anything the server's process holds for a machine's disk until the machine is down.
pub type Held = Box<dyn Send + Sync>;

/// What a sandbox's upper disk is, past its file.
pub trait Disks: Send + Sync {
    /// In the server's process, as a sandbox's machine is about to boot over the disk at `disk`,
    /// grown first where it was to be ([`whole`](Disks::whole)): what the machine fetches the
    /// disk's data from while it runs -- a path it is given, such as a socket -- and what
    /// answers there, held until the machine is down. `None` for a disk all in its file.
    fn serve(&self, disk: &Path) -> io::Result<Option<(PathBuf, Held)>> {
        let _ = disk;
        Ok(None)
    }

    /// In the machine's process: the disk at `disk` opened as its block device is to read and
    /// write it, `source` being what [`serve`](Disks::serve) answered. `None` for its file as
    /// it is.
    fn open(&self, disk: &Path, source: Option<&Path>) -> io::Result<Option<Arc<dyn MachineDisk>>> {
        let _ = (disk, source);
        Ok(None)
    }

    /// In the server's process, its machine down: the disk at `disk` all in its file, about to
    /// be read whole and written again there -- grown, as a sandbox's disk is at the boot after
    /// it was resized larger. A failure leaves the disk as it was, not grown.
    fn whole(&self, disk: &Path) -> io::Result<()> {
        let _ = disk;
        Ok(())
    }

    /// In the server's process: whatever beside the disk at `disk` says what it is goes with it.
    /// For a disk removed with its sandbox, or as one left over, called once its file is gone,
    /// where there is no one to answer to: a failure is logged and nothing more, and what the
    /// embedder kept for the disk is its own to remove. For a disk grown, called once it is all
    /// in its file ([`whole`](Disks::whole)) and the grown disk is written, before that replaces
    /// it: a failure leaves the disk as it was, not grown, to be grown at a later boot.
    fn forget(&self, disk: &Path) -> io::Result<()> {
        let _ = disk;
        Ok(())
    }

    /// In the server's process, as a machine is about to boot over the root filesystem whose
    /// disk is `rootfs` ([`insert_rootfs`](crate::ImageStore::insert_rootfs)): what the machine
    /// reads it through while it runs -- a path it is given, such as a socket -- and what answers
    /// there, held until the machine is down. `None` for a root filesystem libkrun reads from
    /// its files itself.
    fn serve_root(&self, rootfs: &Path) -> io::Result<Option<(PathBuf, Held)>> {
        let _ = rootfs;
        Ok(None)
    }

    /// In the machine's process: the root filesystem whose disk is `rootfs` opened as its block
    /// device is to read it, `source` being what [`serve_root`](Disks::serve_root) answered.
    /// Read raw and read-only: the extents its descriptor names, in order, as one disk
    /// ([`root_extents`]). `None` for the descriptor as libkrun reads it.
    fn open_root(&self, rootfs: &Path, source: &Path) -> io::Result<Option<Arc<dyn MachineDisk>>> {
        let _ = (rootfs, source);
        Ok(None)
    }

    /// In the server's process: the layer file at `layer` all in its file, before anything but
    /// a machine over its root filesystem reads it -- a root filesystem made of it, an image
    /// stacked over it, the registry serving it, a copy of it.
    fn whole_layer(&self, layer: &Path) -> io::Result<()> {
        let _ = layer;
        Ok(())
    }
}

/// The root filesystem whose disk is `rootfs` as the embedder's disks serve it to a machine about
/// to boot over it, and what answers it, held until the machine is down: neither where they do
/// not, and the machine reads its VMDK.
pub(crate) fn serve_root(rootfs: &Path) -> io::Result<(Option<crate::RootDisk>, Option<Held>)> {
    let (source, held) = disks().serve_root(rootfs)?.unzip();
    Ok((source.map(|source| crate::RootDisk { source }), held))
}

/// The files the root filesystem whose disk is `rootfs` reads, in order, each with its bytes: its
/// merged metadata image, then the layers that one points into.
pub fn root_extents(rootfs: &Path) -> io::Result<Vec<(PathBuf, u64)>> {
    crate::image::vmdk::extents(&std::fs::read_to_string(rootfs)?)
}

/// What a [`RootExtents`] is told before each read: the extent read, by its place in the disk's
/// order, and the bytes of it read, from where in it and how many. A read it fails fails.
pub type BeforeRead = Arc<dyn Fn(usize, u64, u64) -> io::Result<()> + Send + Sync>;

/// A root filesystem's disk read raw and read-only: the files its descriptor names
/// ([`root_extents`]), in order, as one disk -- what an embedder's
/// [`open_root`](Disks::open_root) may read through, told of each read first.
pub struct RootExtents {
    rootfs: PathBuf,
    /// Each extent's file, and where in the disk it starts.
    extents: Vec<(imago::file::File, u64)>,
    size: u64,
    before: BeforeRead,
}

impl RootExtents {
    /// The root filesystem whose disk is `rootfs`, each read told to `before` first.
    pub fn open(rootfs: &Path, before: BeforeRead) -> io::Result<RootExtents> {
        use imago::{Storage as _, StorageOpenOptions};
        let mut extents = Vec::new();
        let mut size = 0;
        for (path, bytes) in root_extents(rootfs)? {
            let file = imago::file::File::open(StorageOpenOptions::new().filename(&path))?;
            extents.push((file, size));
            size += bytes;
        }
        if extents.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} names no extent", rootfs.display()),
            ));
        }
        Ok(RootExtents {
            rootfs: rootfs.to_owned(),
            extents,
            size,
            before,
        })
    }
}

impl std::fmt::Debug for RootExtents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RootExtents")
            .field("rootfs", &self.rootfs)
            .finish()
    }
}

impl std::fmt::Display for RootExtents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "root:{}", self.rootfs.display())
    }
}

impl imago::Storage for RootExtents {
    fn mem_align(&self) -> usize {
        self.extents
            .iter()
            .map(|(file, _)| file.mem_align())
            .max()
            .unwrap_or(1)
    }

    fn req_align(&self) -> usize {
        self.extents
            .iter()
            .map(|(file, _)| file.req_align())
            .max()
            .unwrap_or(1)
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.size)
    }

    fn get_filename(&self) -> Option<PathBuf> {
        Some(self.rootfs.clone())
    }

    unsafe fn pure_readv(
        &self,
        bufv: imago::io_buffers::IoVectorMut<'_>,
        offset: u64,
    ) -> io::Result<()> {
        if offset.saturating_add(bufv.len()) > self.size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("a read past the end of {}", self.rootfs.display()),
            ));
        }
        let (mut rest, mut at) = (bufv, offset);
        while !rest.is_empty() {
            let index = self.extents.partition_point(|(_, start)| *start <= at) - 1;
            let (file, start) = &self.extents[index];
            let end = self
                .extents
                .get(index + 1)
                .map_or(self.size, |(_, next)| *next);
            let length = rest.len().min(end - at);
            let (head, tail) = rest.split_at(length);
            (self.before)(index, at - start, length)?;
            // SAFETY: as the caller promised of this call, for this part of it.
            unsafe { file.pure_readv(head, at - start) }?;
            (rest, at) = (tail, at + length);
        }
        Ok(())
    }

    unsafe fn pure_writev(
        &self,
        _bufv: imago::io_buffers::IoVector<'_>,
        _offset: u64,
    ) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is read-only", self.rootfs.display()),
        ))
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    unsafe fn invalidate_cache(&self) -> io::Result<()> {
        for (file, _) in &self.extents {
            // SAFETY: as the caller promised of this call.
            unsafe { file.invalidate_cache() }?;
        }
        Ok(())
    }

    fn get_storage_helper(&self) -> &imago::storage::drivers::CommonStorageHelper {
        self.extents[0].0.get_storage_helper()
    }
}

/// A sandbox's upper disk, or a root filesystem, as its machine has it open ([`Disks::open`],
/// [`Disks::open_root`]).
pub trait MachineDisk: Send + Sync {
    /// What its block device reads and writes through.
    fn storage(&self) -> Box<dyn DynStorage>;

    /// What it still has to do apart from its machine's reads, done on a thread of its own:
    /// returns once there is nothing.
    fn background(&self) {}

    /// Its machine booted: the guest's agent is ready.
    fn booted(&self) {}
}

/// Disks that are files and nothing else.
struct Files;

impl Disks for Files {}

static DISKS: OnceLock<Arc<dyn Disks>> = OnceLock::new();
/// Whether they are an embedder's, [set](set_disks) before anything here asked what they are.
static EMBEDDED: AtomicBool = AtomicBool::new(false);

/// Sandboxes' upper disks are `disks` in this process, from now on: said once, before any is
/// made or opened. `false`, and nothing changed, where it was said already or comes too late:
/// a disk was made or opened as a file first.
pub fn set_disks(disks: Arc<dyn Disks>) -> bool {
    let set = DISKS.set(disks).is_ok();
    if set {
        EMBEDDED.store(true, Ordering::Relaxed);
    }
    set
}

/// Whether sandboxes' upper disks in this process are an embedder's rather than files alone.
pub(crate) fn embedded() -> bool {
    EMBEDDED.load(Ordering::Relaxed)
}

/// What sandboxes' upper disks are in this process.
pub(crate) fn disks() -> &'static dyn Disks {
    DISKS.get_or_init(|| Arc::new(Files)).as_ref()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use imago::Storage as _;
    use imago::io_buffers::IoVectorMut;

    use super::*;

    /// A root disk of three files: 4 KiB of 1s, 8 KiB of 2s, 4 KiB of 3s.
    fn root(name: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("virtx-uvm-root-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let files: Vec<PathBuf> = [(1u8, 4096usize), (2, 8192), (3, 4096)]
            .iter()
            .map(|&(byte, len)| {
                let path = dir.join(format!("{byte}.erofs"));
                std::fs::write(&path, vec![byte; len]).unwrap();
                path
            })
            .collect();
        let paths: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
        let disk = dir.join("root.vmdk");
        std::fs::write(&disk, crate::image::vmdk::descriptor(&paths).unwrap()).unwrap();
        (dir, disk)
    }

    fn read(root: &RootExtents, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; length];
        // SAFETY: nothing else reads or writes the buffer meanwhile.
        unsafe { root.pure_readv(IoVectorMut::from(&mut buf), offset) }?;
        Ok(buf)
    }

    #[test]
    fn a_root_reads_its_extents_as_one_disk_each_part_told_first() {
        let (dir, disk) = root("extents");
        let told = Arc::new(Mutex::new(Vec::new()));
        let telling = Arc::clone(&told);
        let root = RootExtents::open(
            &disk,
            Arc::new(move |extent, offset, length| {
                telling.lock().unwrap().push((extent, offset, length));
                Ok(())
            }),
        )
        .unwrap();
        assert_eq!(root.size().unwrap(), 16384);

        let read = read(&root, 2048, 12288).unwrap();
        let mut wanted = vec![1u8; 2048];
        wanted.extend(vec![2u8; 8192]);
        wanted.extend(vec![3u8; 2048]);
        assert_eq!(read, wanted);
        assert_eq!(
            *told.lock().unwrap(),
            [(0, 2048, 2048), (1, 0, 8192), (2, 0, 2048)]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_root_read_fails_as_what_it_is_told_does_and_nothing_is_written() {
        let (dir, disk) = root("refused");
        let root = RootExtents::open(
            &disk,
            Arc::new(|extent, _, _| match extent {
                1 => Err(io::Error::other("not fetched")),
                _ => Ok(()),
            }),
        )
        .unwrap();
        assert!(read(&root, 0, 4096).is_ok());
        assert!(read(&root, 4000, 200).is_err());
        assert!(read(&root, 16000, 1000).is_err(), "past its end");
        let data = vec![9u8; 512];
        // SAFETY: nothing else reads or writes the buffer meanwhile.
        let written = unsafe { root.pure_writev(imago::io_buffers::IoVector::from(&data), 0) };
        assert_eq!(written.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let _ = std::fs::remove_dir_all(dir);
    }
}
