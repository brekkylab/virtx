//! The server's own state on its disk -- a project's record, a sandbox's, a package, a grant, a
//! volume's sources, an image store's files -- each file replaced whole and synced ([`replace`]):
//! what a crash or a power loss leaves of one is what it was or what it was to be, never part of
//! either.

use std::{
    fs::{self, File},
    io,
    path::Path,
};

/// `path` replaced by what `write` writes to `part`, a file beside it: `part` synced, renamed
/// over `path`, and their directory synced, so that the rename is on the disk too. One whose
/// write fails is not left.
pub fn replace(
    path: &Path,
    part: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    // Closed before it is renamed: Windows renames nothing that is still open.
    let written = File::create(part).and_then(|mut file| {
        write(&mut file)?;
        file.sync_all()
    });
    if let Err(e) = written {
        let _ = fs::remove_file(part);
        return Err(e);
    }
    if let Err(e) = fs::rename(part, path) {
        let _ = fs::remove_file(part);
        return Err(e);
    }
    sync_dir(path)
}

/// The directory `path` is in synced, so that a rename into it is on the disk. Windows opens no
/// directory to sync it, and its renames are its filesystem's to keep.
pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn a_file_replaced_is_what_was_written_and_leaves_nothing_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let (path, part) = (
            dir.path().join("state.json"),
            dir.path().join("state.json.part"),
        );
        replace(&path, &part, |file| file.write_all(b"one")).unwrap();
        replace(&path, &part, |file| file.write_all(b"two")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_write_that_fails_leaves_the_file_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let (path, part) = (
            dir.path().join("state.json"),
            dir.path().join("state.json.part"),
        );
        replace(&path, &part, |file| file.write_all(b"one")).unwrap();
        let failed = replace(&path, &part, |_| Err(io::Error::other("cut short")));
        assert!(failed.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"one");
        assert!(!part.exists());
    }
}
