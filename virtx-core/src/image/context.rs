//! A COPY travels as a normalized tar. Its first entry is the source file by
//! basename, or `.` for a directory whose contents follow in name order.

use cap_fs_ext::{DirExt as _, FollowSymlinks, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, OpenOptions};
use std::fs;
use std::io;
use std::path::Path;

use http::{Request, StatusCode};
use http_over_x::full;
use sha2::{Digest as _, Sha256};
use tar::{Builder, EntryType, Header};

use super::dockerignore::{Ignore, Selection};
use crate::{Client, CopyContent, Error, MAX_COPY_BYTES, Recipe, Step};
use std::sync::Arc;

pub(crate) async fn upload(
    client: &Client,
    mut recipe: Recipe,
    context: Option<(&Path, Option<&Path>)>,
) -> Result<Recipe, Error> {
    let mut rules = None;
    for step in &mut recipe.steps {
        let Step::Copy { from, to } = step else {
            continue;
        };
        let source = std::mem::take(from);
        if rules.is_none()
            && let Some((root, file)) = context
        {
            rules = Some(Arc::new(
                Ignore::read(root, file).map_err(|e| Error::Client(e.to_string()))?,
            ));
        }
        let ignore = rules.clone();
        let (digest, bytes) = tokio::task::spawn_blocking(move || {
            let bytes = pack(Path::new(&source), ignore.as_deref())
                .map_err(|e| Error::Client(format!("COPY {source}: {e}")))?;
            Ok::<_, Error>((format!("sha256:{:x}", Sha256::digest(&bytes)), bytes))
        })
        .await
        .map_err(|e| Error::Client(e.to_string()))??;
        let path = format!("/images/contexts/{digest}");
        let mut status = client
            .send(
                Request::head(&path)
                    .body(full(bytes::Bytes::new()))
                    .expect("a digest is a valid path"),
            )
            .await?
            .status();
        if status == StatusCode::NOT_FOUND {
            status = client
                .send(
                    Request::put(&path)
                        .header(http::header::CONTENT_TYPE, "application/x-tar")
                        .body(full(bytes))
                        .expect("a digest is a valid path"),
                )
                .await?
                .status();
        }
        if !status.is_success() {
            return Err(Error::Status(
                status.as_u16(),
                format!("uploading COPY {digest}: {status}"),
                Default::default(),
            ));
        }
        *step = Step::Uploaded {
            copy: CopyContent {
                digest,
                to: std::mem::take(to),
            },
        };
    }
    Ok(recipe)
}

fn pack(source: &Path, context: Option<&Ignore>) -> io::Result<Vec<u8>> {
    let mut tar = Builder::new(Vec::new());
    let local;
    let ignore = match context {
        Some(ignore) => ignore,
        None => {
            let root = if fs::symlink_metadata(source)?.is_dir() {
                source
            } else {
                source.parent().unwrap_or(Path::new(""))
            };
            local = Ignore::read(root, None)?;
            &local
        }
    };
    // Resolve one component at a time. A directory symlink must not let a COPY
    // read outside the context or reach an excluded path under another name.
    let relative = source
        .strip_prefix(&ignore.root)
        .map_err(|_| io::Error::other("outside the build context"))?;
    let base = if ignore.root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        &ignore.root
    };
    let mut parent = Dir::open_ambient_dir(base, cap_std::ambient_authority())?;
    if let Some(path) = relative.parent() {
        for component in path.components() {
            parent = parent.open_dir_nofollow(component.as_os_str())?;
        }
    }
    let leaf = relative
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("."));
    let root = if parent.symlink_metadata(leaf)?.is_dir() {
        Path::new(".")
    } else {
        Path::new(leaf)
    };
    if !append(&mut tar, &parent, source, root, ignore)? {
        return Err(io::Error::other("source excluded by .dockerignore"));
    }
    let bytes = tar.into_inner()?;
    if bytes.len() > MAX_COPY_BYTES {
        return Err(io::Error::other("COPY exceeds 128 MiB"));
    }
    Ok(bytes)
}

fn append(
    tar: &mut Builder<Vec<u8>>,
    parent: &Dir,
    file: &Path,
    name: &Path,
    ignore: &Ignore,
) -> io::Result<bool> {
    let selection = ignore.select(file);
    if selection == Selection::Exclude {
        return Ok(false);
    }
    let leaf = if file == ignore.root {
        std::ffi::OsStr::new(".")
    } else {
        file.file_name()
            .ok_or_else(|| io::Error::other("missing file name"))?
    };
    let meta = parent.symlink_metadata(leaf)?;
    if selection == Selection::CheckChildren && !meta.is_dir() {
        return Ok(false);
    }
    if name.components().count() > 257 {
        return Err(io::Error::other("COPY path too deep"));
    }
    let mut header = Header::new_gnu();
    #[cfg(unix)]
    {
        use cap_std::fs::PermissionsExt as _;
        header.set_mode(meta.permissions().mode() & 0o7777);
    }
    #[cfg(not(unix))]
    header.set_mode(0o755);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(0);
    let size = if meta.is_file() { meta.len() } else { 0 };
    if size > MAX_COPY_BYTES as u64 || tar.get_ref().len() + size as usize + 1536 > MAX_COPY_BYTES {
        return Err(io::Error::other("COPY exceeds 128 MiB"));
    }
    if meta.is_dir() {
        let start = tar.get_ref().len();
        header.set_entry_type(EntryType::Directory);
        tar.append_data(&mut header, name, io::empty())?;
        let mut included = selection == Selection::Include;
        let dir = parent.open_dir_nofollow(leaf)?;
        let mut entries = dir.entries()?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let child = file.join(entry.file_name());
            included |= append(tar, &dir, &child, &name.join(entry.file_name()), ignore)?;
        }
        if !included {
            tar.get_mut().truncate(start);
            return Ok(false);
        }
    } else if meta.is_file() {
        use io::Read as _;
        header.set_entry_type(EntryType::Regular);
        header.set_size(size);
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let mut data = parent.open_with(leaf, &options)?.take(size);
        tar.append_data(&mut header, name, &mut data)?;
        if data.limit() != 0 {
            return Err(io::Error::other("file shortened during COPY"));
        }
    } else if meta.is_symlink() {
        header.set_entry_type(EntryType::Symlink);
        tar.append_link(&mut header, name, parent.read_link_contents(leaf)?)?;
    } else {
        return Err(io::Error::other(format!(
            "unsupported file {}",
            file.display()
        )));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[cfg(unix)]
    #[test]
    fn a_directory_alias_cannot_bypass_context_rules() {
        let root = std::env::temp_dir().join(format!("virtx-alias-{}", std::process::id()));
        fs::create_dir_all(root.join("private")).unwrap();
        fs::write(root.join("private/key"), "secret").unwrap();
        fs::write(root.join(".dockerignore"), "private/").unwrap();
        std::os::unix::fs::symlink("private", root.join("alias")).unwrap();
        let rules = Ignore::read(&root, None).unwrap();
        assert!(pack(&root.join("alias/key"), Some(&rules)).is_err());
        let bytes = pack(&root, Some(&rules)).unwrap();
        assert!(!bytes.windows(6).any(|w| w == b"secret"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn excluded_bytes_never_enter_the_tar_and_a_specific_ignore_file_wins() {
        let root = std::env::temp_dir().join(format!("virtx-ignore-{}", std::process::id()));
        let source = root.join("src");
        fs::create_dir_all(source.join("cache")).unwrap();
        fs::write(root.join(".dockerignore"), "src/cache\n!src/cache/keep\n").unwrap();
        let secret = source.join("cache/secret");
        let keep = source.join("cache/keep");
        fs::write(&secret, "PRIVATE").unwrap();
        fs::write(&keep, "public").unwrap();
        let rules = Ignore::read(&root, None).unwrap();
        assert!(pack(&secret, Some(&rules)).is_err());
        let tar = pack(&source, Some(&rules)).unwrap();
        assert!(!tar.windows(7).any(|w| w == b"PRIVATE"));
        assert!(tar.windows(6).any(|w| w == b"public"));
        fs::write(&secret, "changed").unwrap();
        assert_eq!(tar, pack(&source, Some(&rules)).unwrap());
        fs::write(root.join("test.Dockerfile.dockerignore"), "src/cache/keep").unwrap();
        let specific = Ignore::read(&root, Some(&root.join("test.Dockerfile"))).unwrap();
        assert!(pack(&keep, Some(&specific)).is_err());
        assert!(pack(&secret, Some(&specific)).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn packing_keeps_modes_but_not_times_or_the_source_directory() {
        let root = std::env::temp_dir().join(format!("virtx-pack-{}", std::process::id()));
        let mut packed = Vec::new();
        for (dir, names) in [("one", ["b", "a"]), ("two", ["a", "b"])] {
            let source = root.join(dir);
            fs::create_dir_all(&source).unwrap();
            for name in names {
                let file = source.join(name);
                fs::write(&file, name).unwrap();
                if dir == "one" {
                    File::options()
                        .write(true)
                        .open(&file)
                        .unwrap()
                        .set_modified(std::time::UNIX_EPOCH)
                        .unwrap();
                }
            }
            packed.push(pack(&source, None).unwrap());
        }
        assert_eq!(packed[0], packed[1]);
        for entry in tar::Archive::new(packed[0].as_slice()).entries().unwrap() {
            let entry = entry.unwrap();
            assert_eq!(entry.header().mtime().unwrap(), 0);
            assert_eq!(entry.header().uid().unwrap(), 0);
            assert_eq!(entry.header().gid().unwrap(), 0);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(root.join("two/a"), fs::Permissions::from_mode(0o711)).unwrap();
            assert_ne!(pack(&root.join("two"), None).unwrap(), packed[0]);
        }
        fs::remove_dir_all(root).unwrap();
    }
}
