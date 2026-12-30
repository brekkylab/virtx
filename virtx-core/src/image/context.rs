//! A COPY travels as a normalized tar. Its first entry is the source file by
//! basename, or `.` for a directory whose contents follow in name order.

use cap_fs_ext::{DirExt as _, FollowSymlinks, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, OpenOptions};
use std::fs;
use std::io::{self, Seek as _};
use std::path::Path;
use std::sync::Arc;

use http::{Request, StatusCode};
use http_body::Frame;
use http_body_util::{BodyExt as _, StreamBody};
use http_over_x::full;
use sha2::{Digest as _, Sha256};
use tar::{Builder, EntryType, Header};
use tokio::io::AsyncReadExt as _;

use super::dockerignore::{Ignore, Selection};
use crate::{Client, CopyContent, Error, MAX_COPY_BYTES, MAX_COPY_ENTRIES, Recipe, Step};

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
        let source = std::path::absolute(&*from).map_err(|e| Error::Client(e.to_string()))?;
        if rules.is_none()
            && let Some((root, file)) = context
        {
            rules = Some(Arc::new(
                Ignore::read(root, file).map_err(|e| Error::Client(e.to_string()))?,
            ));
        }
        let ignore = rules.clone();
        let (digest, file, filtered) = tokio::task::spawn_blocking(move || {
            let (mut file, filtered) = archive(&source, ignore.as_deref())
                .map_err(|e| Error::Client(format!("COPY {}: {e}", source.display())))?;
            let mut hash = Sha256::new();
            let failure = |e| Error::Client(format!("reading COPY archive: {e}"));
            io::copy(&mut file, &mut hash).map_err(failure)?;
            file.rewind().map_err(failure)?;
            Ok::<_, Error>((format!("sha256:{:x}", hash.finalize()), file, filtered))
        })
        .await
        .map_err(|e| Error::Client(e.to_string()))??;
        let path = format!("/images/contexts/{digest}");
        let mut response = client
            .send(
                Request::head(&path)
                    .body(full(bytes::Bytes::new()))
                    .unwrap(),
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            let chunks = async_stream::try_stream! {
                let mut file = tokio::fs::File::from_std(file);
                let mut buffer = vec![0; 64 * 1024];
                loop {
                    let n = file.read(&mut buffer).await?;
                    if n == 0 { break; }
                    yield Frame::data(bytes::Bytes::copy_from_slice(&buffer[..n]));
                }
            };
            response = client
                .send(
                    Request::put(&path)
                        .header(http::header::CONTENT_TYPE, "application/x-tar")
                        .body(StreamBody::new(chunks).boxed())
                        .unwrap(),
                )
                .await?;
            // Only a local stdio server can read a path. Never bypass the
            // client's exclusions by asking an older server to copy unfiltered.
            if response.status() == StatusCode::NOT_FOUND && !client.wire().reconnects() {
                if filtered {
                    return Err(Error::Client(
                        "COPY with .dockerignore needs a newer virtx-stdio".into(),
                    ));
                }
                *from = std::path::absolute(&*from)
                    .map_err(|e| Error::Client(e.to_string()))?
                    .to_str()
                    .ok_or_else(|| Error::Client("COPY path is not UTF-8".into()))?
                    .to_owned();
                continue;
            }
        }
        if !response.status().is_success() {
            return Err(http_over_x::refused(response).await.into());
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

fn archive(source: &Path, context: Option<&Ignore>) -> io::Result<(fs::File, bool)> {
    let mut tar = Builder::new(tempfile::tempfile()?);
    // A trailing slash makes symlink_metadata follow a directory link on Unix.
    let normalized = source.components().collect::<std::path::PathBuf>();
    let source = normalized.as_path();
    let original = source;
    let resolved;
    // Only the selected source is followed. Links below a copied directory
    // are entries in the image. Reopen the target under the same context.
    let source = if fs::symlink_metadata(source)?.is_symlink() {
        resolved = match context {
            Some(rules) => {
                let root = rules.root.canonicalize()?;
                let target = source.canonicalize()?;
                rules.root.join(
                    target
                        .strip_prefix(root)
                        .map_err(|_| io::Error::other("outside the build context"))?,
                )
            }
            None => source.canonicalize()?,
        };
        resolved.as_path()
    } else {
        source
    };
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
        Path::new(original.file_name().unwrap_or(leaf))
    };
    // A rule can name the link or its target. Neither spelling may restore
    // something that the other would leave out.
    let beside;
    let alias = if source == original {
        None
    } else if let Some(rules) = context {
        Some((rules, original))
    } else if root != Path::new(".") {
        beside = Ignore::read(original.parent().unwrap_or(Path::new(".")), None)?;
        Some((&beside, original))
    } else {
        None
    };
    if !append(&mut tar, &parent, source, root, ignore, alias, &mut 0)? {
        return Err(io::Error::other("source excluded by .dockerignore"));
    }
    let mut file = tar.into_inner()?;
    if file.stream_position()? > MAX_COPY_BYTES as u64 {
        return Err(too_large());
    }
    file.rewind()?;
    Ok((
        file,
        ignore.filtered() || alias.is_some_and(|(rules, _)| rules.filtered()),
    ))
}

fn too_large() -> io::Error {
    io::Error::other("COPY exceeds 512 MiB, split the source into smaller COPY steps")
}

fn append(
    tar: &mut Builder<fs::File>,
    parent: &Dir,
    file: &Path,
    name: &Path,
    ignore: &Ignore,
    alias: Option<(&Ignore, &Path)>,
    entries: &mut usize,
) -> io::Result<bool> {
    let mut selection = ignore.select(file);
    if let Some((rules, path)) = alias {
        selection = selection.max(rules.select(path));
    }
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
    let before = *entries;
    *entries += 1;
    if *entries > MAX_COPY_ENTRIES {
        return Err(io::Error::other(
            "COPY exceeds 250,000 entries, split the source into smaller COPY steps",
        ));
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
    let start = tar.get_mut().stream_position()?;
    if size > MAX_COPY_BYTES as u64 || start + size + 1536 > MAX_COPY_BYTES as u64 {
        return Err(too_large());
    }
    if meta.is_dir() {
        header.set_entry_type(EntryType::Directory);
        tar.append_data(&mut header, name, io::empty())?;
        let mut included = selection == Selection::Include;
        let dir = parent.open_dir_nofollow(leaf)?;
        let mut children = dir.entries()?.collect::<io::Result<Vec<_>>>()?;
        children.sort_by_key(|e| e.file_name());
        for entry in children {
            let child = file.join(entry.file_name());
            let alias = alias.map(|(rules, path)| (rules, path.join(entry.file_name())));
            included |= append(
                tar,
                &dir,
                &child,
                &name.join(entry.file_name()),
                ignore,
                alias.as_ref().map(|(rules, path)| (*rules, path.as_path())),
                entries,
            )?;
        }
        if !included {
            *entries = before;
            tar.get_mut().set_len(start)?;
            tar.get_mut().seek(io::SeekFrom::Start(start))?;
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
    use std::io::Read as _;

    fn pack(source: &Path, context: Option<&Ignore>) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        archive(source, context)?.0.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_follows_its_source_but_keeps_links_below_it() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ctx");
        let target = root.join("cellar");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("tool"), "content").unwrap();
        symlink("tool", target.join("nested")).unwrap();
        symlink("cellar/tool", root.join("alias")).unwrap();
        symlink("cellar", root.join("current")).unwrap();
        symlink("..", root.join("outside")).unwrap();
        let rules = Ignore::read(&root, None).unwrap();
        assert_eq!(
            pack(&root.join("current/"), Some(&rules)).unwrap(),
            pack(&target, Some(&rules)).unwrap()
        );
        let bytes = pack(&root.join("alias"), Some(&rules)).unwrap();
        let mut tar = tar::Archive::new(bytes.as_slice());
        let mut entry = tar.entries().unwrap().next().unwrap().unwrap();
        assert_eq!(entry.path_bytes(), &b"alias"[..]);
        assert!(entry.header().entry_type().is_file());
        let mut text = String::new();
        entry.read_to_string(&mut text).unwrap();
        assert_eq!(text, "content");
        assert_eq!(
            pack(&root.join("current"), Some(&rules)).unwrap(),
            pack(&target, Some(&rules)).unwrap()
        );
        assert!(pack(&root.join("outside"), Some(&rules)).is_err());
        fs::write(root.join(".dockerignore"), "cellar/tool").unwrap();
        let rules = Ignore::read(&root, None).unwrap();
        assert!(pack(&root.join("alias"), Some(&rules)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_exclusion_on_either_name_of_a_linked_directory_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = root.join("cellar");
        fs::create_dir(&target).unwrap();
        fs::write(target.join(".env"), "PRIVATE").unwrap();
        fs::write(target.join("keep"), "PUBLIC").unwrap();
        let link = root.join("current");
        std::os::unix::fs::symlink("cellar", &link).unwrap();
        for pattern in ["current/.env", "cellar/.env", "current\n!current/keep"] {
            fs::write(root.join(".dockerignore"), pattern).unwrap();
            let rules = Ignore::read(root, None).unwrap();
            let tar = pack(&link, Some(&rules)).unwrap();
            assert!(!tar.windows(7).any(|w| w == b"PRIVATE"), "{pattern}");
            assert!(tar.windows(6).any(|w| w == b"PUBLIC"), "{pattern}");
        }
    }

    #[test]
    fn copy_limits_are_checked_before_reading_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("large");
        File::create(&file)
            .unwrap()
            .set_len(MAX_COPY_BYTES as u64)
            .unwrap();
        let rules = Ignore::read(root, None).unwrap();
        assert!(
            archive(&file, Some(&rules))
                .unwrap_err()
                .to_string()
                .contains("512 MiB")
        );
        let parent = Dir::open_ambient_dir(root, cap_std::ambient_authority()).unwrap();
        let mut tar = Builder::new(tempfile::tempfile().unwrap());
        let mut entries = MAX_COPY_ENTRIES;
        let error = append(
            &mut tar,
            &parent,
            &file,
            Path::new("large"),
            &rules,
            None,
            &mut entries,
        )
        .unwrap_err();
        assert!(error.to_string().contains("250,000 entries"));
        assert_eq!(tar.get_mut().stream_position().unwrap(), 0);
    }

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
