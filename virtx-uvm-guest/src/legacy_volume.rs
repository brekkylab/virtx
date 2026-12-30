//! Validate a legacy mount point against the image that sandbox was made with.

use std::collections::VecDeque;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Component, Path, PathBuf};

#[derive(Debug)]
pub(super) enum Refusal {
    Link,
    MountPoint,
    DirectIo(io::Error),
    AliasIo(io::Error),
}

impl Refusal {
    fn obstruction(error: io::Error, alias: bool) -> Self {
        if alias {
            Self::AliasIo(error)
        } else {
            Self::DirectIo(error)
        }
    }
}

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Self {
        // An error checking the immutable image or a link leaves its target unverified.
        Self::AliasIo(error)
    }
}

/// Open a name under an already open directory, without traversing a link.
fn open(dir: &File, name: &OsStr) -> io::Result<File> {
    let name = CString::new(name.as_bytes())?;
    // SAFETY: name stays alive; the descriptor belongs to dir for this call.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Make a missing direct volume directory under its open parent. If another sandbox
/// creates the name in the meantime, the caller opens it with O_NOFOLLOW as usual.
fn make(dir: &File, name: &OsStr) -> io::Result<()> {
    let name = CString::new(name.as_bytes())?;
    // SAFETY: name stays alive; dir's descriptor selects its parent.
    if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o777) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.kind() == io::ErrorKind::AlreadyExists {
        Ok(())
    } else {
        Err(e)
    }
}

fn protected(at: &Path) -> bool {
    at.components().nth(1).is_some_and(|name| {
        matches!(
            name.as_os_str().as_bytes(),
            b"dev" | b"proc" | b"sys" | b"abin" | b"alib"
        )
    })
}

/// Read the link itself, through its O_PATH descriptor, not its name.
fn target(link: &File) -> io::Result<OsString> {
    let mut bytes = [0u8; 4096];
    // SAFETY: an empty path selects the open link; the buffer is writable for its length.
    let len = unsafe {
        libc::readlinkat(
            link.as_raw_fd(),
            c"".as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if len < 0 {
        return Err(io::Error::last_os_error());
    }
    if len == 0 || len as usize == bytes.len() {
        return Err(io::Error::other("invalid link target"));
    }
    Ok(OsString::from_vec(bytes[..len as usize].to_vec()))
}

/// The image's link at a resolved absolute path, if any. The image is read-only, and
/// no lookup may itself traverse a link or leave the image's root.
fn image_link(image: &File, at: &Path) -> io::Result<Option<OsString>> {
    let mut dir = image.try_clone()?;
    let mut parts = at.components();
    if parts.next() != Some(Component::RootDir) {
        return Err(io::Error::other("invalid image path"));
    }
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(io::Error::other("invalid image component"));
        };
        if !dir.metadata()?.is_dir() {
            return Ok(None);
        }
        dir = match open(&dir, name) {
            Ok(next) => next,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
    }
    if dir.metadata()?.is_symlink() {
        Ok(Some(target(&dir)?))
    } else {
        Ok(None)
    }
}

/// Is the descriptor the root of a mount, rather than just a directory in one?
fn mount_root(dir: &File) -> io::Result<bool> {
    let mut stat = std::mem::MaybeUninit::<libc::statx>::uninit();
    // SAFETY: selects the open directory and fills stat on success.
    if unsafe {
        libc::statx(
            dir.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_BASIC_STATS,
            stat.as_mut_ptr(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statx succeeded.
    Ok(unsafe { stat.assume_init() }.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 != 0)
}

/// Resolve a directory for an older kept sandbox, returning whether it crosses a link.
/// Direct paths keep their original mount order, and missing directories are made.
/// Every link must match the immutable image; its resolved target must exist, must
/// stay in the guest, outside system shares, and must not hide or cross a mount.
pub(super) fn resolve(
    root: &File,
    image: &File,
    at: &str,
    mounted: &[PathBuf],
) -> Result<(File, PathBuf, bool), Refusal> {
    let mut parts = Path::new(at).components();
    if parts.next() != Some(Component::RootDir) {
        return Err(Refusal::Link);
    }
    let mut rest = VecDeque::new();
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(Refusal::Link);
        };
        rest.push_back(name.to_owned());
    }
    let mut dirs = vec![root.try_clone().map_err(Refusal::DirectIo)?];
    let mut path = PathBuf::from("/");
    let mut hops = 0;
    while let Some(name) = rest.pop_front() {
        match name.as_os_str().as_bytes() {
            b"/" => {
                path = PathBuf::from("/");
                dirs.truncate(1);
                continue;
            }
            b".." => {
                if dirs.len() > 1 {
                    dirs.pop();
                    path.pop();
                }
                continue;
            }
            b"." => continue,
            _ => {}
        }
        let next = path.join(&name);
        let covered = mounted.iter().any(|mount| next.starts_with(mount));
        if hops != 0 && (covered || protected(&next)) {
            return Err(Refusal::MountPoint);
        }
        // The kernel's mounts and other volumes can hide the image's entries here.
        // No link in them is an image link that we can verify.
        let expected = if covered || protected(&next) {
            None
        } else {
            image_link(image, &next)?
        };
        let parent = dirs.last().unwrap();
        let obstruction = |e| Refusal::obstruction(e, hops != 0);
        let dir = match open(parent, &name) {
            Ok(dir) => dir,
            Err(_) if expected.is_some() => return Err(Refusal::Link),
            Err(e) if hops == 0 && e.kind() == io::ErrorKind::NotFound => {
                make(parent, &name).map_err(obstruction)?;
                open(parent, &name).map_err(obstruction)?
            }
            Err(e) => return Err(obstruction(e)),
        };
        let meta = dir.metadata()?;
        if meta.is_symlink() {
            let Some(expected) = expected else {
                return Err(Refusal::Link);
            };
            let link = target(&dir)?;
            if expected != link || hops == 40 {
                return Err(Refusal::Link);
            }
            hops += 1;
            for part in Path::new(&link).components().rev() {
                rest.push_front(part.as_os_str().to_owned());
            }
        } else {
            if expected.is_some() {
                return Err(Refusal::Link);
            }
            if !meta.is_dir() {
                return Err(obstruction(io::Error::from_raw_os_error(libc::ENOTDIR)));
            }
            dirs.push(dir);
            path = next;
        }
    }
    let dir = dirs.pop().unwrap();
    if path == Path::new("/")
        || (hops != 0
            && (mounted.iter().any(|mount| mount.starts_with(&path)) || mount_root(&dir)?))
    {
        return Err(Refusal::MountPoint);
    }
    Ok((dir, path, hops != 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt as _, symlink};

    struct Tree {
        scratch: PathBuf,
        guest: PathBuf,
        image: PathBuf,
    }

    impl Tree {
        fn new(name: &str) -> Self {
            let scratch =
                std::env::temp_dir().join(format!("virtx-legacy-{}-{name}", std::process::id()));
            fs::create_dir(&scratch).unwrap();
            let guest = scratch.join("guest");
            let image = scratch.join("image");
            for root in [&guest, &image] {
                for dir in ["var", "run/app", "run/cache", "usr/lib", "other"] {
                    fs::create_dir_all(root.join(dir)).unwrap();
                }
                symlink("../run", root.join("var/run")).unwrap();
                symlink("/usr/lib", root.join("lib")).unwrap();
            }
            Self {
                scratch,
                guest,
                image,
            }
        }

        fn resolve(&self, at: &str, mounted: &[&str]) -> Result<(File, PathBuf, bool), Refusal> {
            let mounted = mounted.iter().map(PathBuf::from).collect::<Vec<_>>();
            resolve(
                &File::open(&self.guest).unwrap(),
                &File::open(&self.image).unwrap(),
                at,
                &mounted,
            )
        }

        fn link_both(&self, name: &str, target: &str) {
            for root in [&self.guest, &self.image] {
                symlink(target, root.join(name)).unwrap();
            }
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.scratch).unwrap();
        }
    }

    #[test]
    fn old_image_aliases_keep_their_target_inside_the_guest() {
        let tree = Tree::new("legacy-alias");
        for (asked, actual) in [
            ("/var/run/app", "/run/app"),
            ("/var/run/cache", "/run/cache"),
            ("/lib", "/usr/lib"),
        ] {
            let (dir, canonical, alias) = tree.resolve(asked, &[]).unwrap();
            assert!(alias);
            assert_eq!(canonical, Path::new(actual));
            assert_eq!(
                dir.metadata().unwrap().ino(),
                fs::metadata(tree.guest.join(&actual[1..])).unwrap().ino(),
            );
        }
        // The ordinary resolver used for new sandboxes still refuses this same link.
        let out = std::sync::Arc::new(std::sync::Mutex::new(
            File::create(tree.scratch.join("control")).unwrap(),
        ));
        assert!(
            crate::volume_dir(tree.guest.join("var/run/app").to_str().unwrap(), &out, None,)
                .is_err()
        );
        tree.link_both("chain", "lib");
        assert_eq!(
            tree.resolve("/chain", &[]).unwrap().1,
            Path::new("/usr/lib")
        );
        // Parent traversals cannot escape the root the caller opened.
        tree.link_both("clamped", "../../../../run");
        assert_eq!(
            tree.resolve("/clamped/cache", &[]).unwrap().1,
            Path::new("/run/cache"),
        );
    }

    #[test]
    fn a_new_retargeted_or_removed_link_is_not_an_image_alias() {
        let tree = Tree::new("legacy-changed");
        symlink("run", tree.guest.join("new")).unwrap();
        assert!(matches!(tree.resolve("/new/app", &[]), Err(Refusal::Link)));
        fs::remove_file(tree.guest.join("var/run")).unwrap();
        symlink("../other", tree.guest.join("var/run")).unwrap();
        assert!(matches!(
            tree.resolve("/var/run/app", &[]),
            Err(Refusal::Link)
        ));
        fs::remove_file(tree.guest.join("var/run")).unwrap();
        fs::create_dir_all(tree.guest.join("var/run/app")).unwrap();
        assert!(matches!(
            tree.resolve("/var/run/app", &[]),
            Err(Refusal::Link)
        ));
        fs::remove_dir_all(tree.guest.join("var/run")).unwrap();
        assert!(matches!(
            tree.resolve("/var/run/app", &[]),
            Err(Refusal::Link)
        ));
        assert!(!tree.guest.join("var/run").exists());
    }

    #[test]
    fn legacy_aliases_cannot_cover_system_or_existing_mounts() {
        let tree = Tree::new("legacy-protected");
        for target in ["/", "/dev", "/proc/self/fd", "/sys", "/abin", "/alib"] {
            tree.link_both("alias", target);
            assert!(matches!(
                tree.resolve("/alias", &[]),
                Err(Refusal::MountPoint)
            ));
            for root in [&tree.guest, &tree.image] {
                fs::remove_file(root.join("alias")).unwrap();
            }
        }
        for mounted in ["/run/app", "/run/app/nested", "/run"] {
            assert!(matches!(
                tree.resolve("/var/run/app", &[mounted]),
                Err(Refusal::MountPoint)
            ));
        }
        // A concrete nested mount is still allowed.
        assert_eq!(
            tree.resolve("/run/app", &["/run"]).unwrap().1,
            Path::new("/run/app"),
        );
        // Being an image link is not enough once a shared volume hides it.
        assert!(matches!(
            tree.resolve("/var/run/app", &["/var"]),
            Err(Refusal::Link)
        ));
    }

    #[test]
    fn direct_legacy_paths_recreate_missing_directories_and_keep_old_mount_order() {
        let tree = Tree::new("legacy-direct");
        fs::create_dir_all(tree.guest.join("data")).unwrap();
        assert_eq!(
            tree.resolve("/data/cache", &["/data"]).unwrap().1,
            Path::new("/data/cache"),
        );
        assert!(tree.guest.join("data/cache").is_dir());
        assert_eq!(
            tree.resolve("/data", &["/data/cache"]).unwrap().1,
            Path::new("/data"),
        );
        // An older record names this system mount directly, not via an alias.
        for root in [&tree.image, &tree.guest] {
            fs::create_dir_all(root.join("dev/shm")).unwrap();
        }
        let (_, path, alias) = tree.resolve("/dev/shm", &[]).unwrap();
        assert_eq!(path, Path::new("/dev/shm"));
        assert!(!alias);
        // The direct-path compatibility does not let a link in a system mount
        // redirect a volume, even if the image has an identical link there.
        tree.link_both("dev/shm/link", "/run");
        assert!(matches!(
            tree.resolve("/dev/shm/link/app", &[]),
            Err(Refusal::Link)
        ));
    }

    #[test]
    fn validation_neither_creates_missing_alias_targets_nor_follows_loops() {
        let tree = Tree::new("legacy-missing");
        assert!(matches!(
            tree.resolve("/var/run/missing", &[]),
            Err(Refusal::AliasIo(ref e)) if e.kind() == io::ErrorKind::NotFound
        ));
        assert!(!tree.guest.join("run/missing").exists());
        tree.link_both("loop", "loop");
        assert!(matches!(tree.resolve("/loop", &[]), Err(Refusal::Link)));
    }
}
