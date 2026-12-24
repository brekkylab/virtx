//! A file's Linux owner, mode and xattrs on a Windows host, where libkrun's virtio-fs keeps
//! them: in NTFS extended attributes, `$LXUID`, `$LXGID` and `$LXMOD` as WSL does,
//! `security.capability` in `$KRUNCAP`, and every other xattr packed in `$KRUNXATTR`.
//!
//! Before 2.0.0 libkrun kept them in streams of the file instead: `uid:gid:mode` in
//! `user.containers.override_stat`, and each xattr in one of its own name. [`carry_over`] brings
//! those of a volume made then to where they are read now.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _};
use std::os::windows::{fs::OpenOptionsExt as _, io::AsRawHandle as _};
use std::path::Path;

use windows_sys::Wdk::Storage::FileSystem::{NtQueryEaFile, NtSetEaFile};
use windows_sys::Win32::Foundation::{
    ERROR_HANDLE_EOF, ERROR_MORE_DATA, NTSTATUS, RtlNtStatusToDosError, STATUS_NO_EAS_ON_FILE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_READ_EA,
    FILE_WRITE_EA, FileStreamInfo, GetFileInformationByHandleEx,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

const UID: &str = "$LXUID";
const GID: &str = "$LXGID";
const MODE: &str = "$LXMOD";
const XATTRS: &str = "$KRUNXATTR";
const CAPABILITY: &str = "$KRUNCAP";

/// What this module's records are logged under.
pub(crate) const LOG_TARGET: &str = module_path!();

const OWNER_AND_MODE_STREAM: &str = "user.containers.override_stat";
const CAPABILITY_XATTR: &str = "security.capability";
/// What a Linux xattr's name starts with: another stream is the host's, as a download's
/// `Zone.Identifier` is.
const NAMESPACES: [&str; 4] = ["user.", "trusted.", "security.", "system."];

/// More than every extended attribute of a file takes, which NTFS holds to 64 KiB.
const MOST_ATTRIBUTES: usize = 128 << 10;

type Attribute = (&'static str, Vec<u8>);

/// Have the file at `path` be `uid`'s and `gid`'s, with `mode`, in the guest.
pub(crate) fn set_owner_and_mode(path: &Path, uid: u32, gid: u32, mode: u32) -> io::Result<()> {
    let attributes = [(UID, uid), (GID, gid), (MODE, mode)];
    set(
        &open(path, FILE_WRITE_EA)?,
        &attributes.map(|(name, value)| (name, value.to_le_bytes().to_vec())),
    )
}

/// Bring the owner, mode and xattrs of `root` and of everything under it from their streams to
/// their extended attributes, no link followed. The streams stay. A file that has them in its
/// extended attributes keeps those, so it may be done again. Answers how many files it failed
/// on, each logged.
pub(crate) fn carry_over(root: &Path) -> io::Result<usize> {
    // As `\\?\`, under which a name may be any the guest gave, and a path as long as it is.
    let root = fs::canonicalize(root)?;
    let mut failed = 0;
    let mut said = |path: &Path, carried: io::Result<()>| {
        if let Err(e) = carried {
            log::warn!(
                "{} is shown to the guest without the owner, mode and xattrs it had: {e}",
                path.display()
            );
            failed += 1;
        }
    };
    said(&root, carry_over_one(&root));
    let mut dirs = vec![root];
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                said(&dir, Err(e));
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    said(&dir, Err(e));
                    break;
                }
            };
            let path = entry.path();
            said(&path, carry_over_one(&path));
            // Not so for a link or a junction to a directory.
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                dirs.push(path);
            }
        }
    }
    Ok(failed)
}

fn carry_over_one(path: &Path) -> io::Result<()> {
    let file = open(path, FILE_READ_ATTRIBUTES)?;
    let mut owner_and_mode = Vec::new();
    let mut others = Vec::new();
    let mut packed = Vec::new();
    for name in streams(&file)? {
        if !NAMESPACES.iter().any(|space| name.starts_with(space)) {
            continue;
        }
        let mut stream = path.as_os_str().to_owned();
        stream.push(":");
        stream.push(&name);
        let mut value = Vec::new();
        OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&stream)?
            .read_to_end(&mut value)?;
        if name.eq_ignore_ascii_case(OWNER_AND_MODE_STREAM) {
            owner_and_mode = parse_owner_and_mode(&value);
        } else if name.eq_ignore_ascii_case(CAPABILITY_XATTR) {
            others.push((CAPABILITY, value));
        } else {
            packed.push((name, value));
        }
    }
    if owner_and_mode.is_empty() && others.is_empty() && packed.is_empty() {
        return Ok(());
    }

    let file = open(path, FILE_READ_EA | FILE_WRITE_EA)?;
    if names(&file)?
        .iter()
        .any(|name| [UID, GID, MODE, XATTRS, CAPABILITY].contains(&name.as_str()))
    {
        return Ok(());
    }
    let kept = [owner_and_mode, others].concat();
    // In one call, so that a file has all of them or none.
    let whole = pack(&packed).and_then(|xattrs| {
        let xattrs = (!packed.is_empty()).then_some((XATTRS, xattrs));
        set(
            &file,
            &kept.iter().cloned().chain(xattrs).collect::<Vec<_>>(),
        )
    });
    match whole {
        // More than NTFS holds in extended attributes, as it does not in streams: the rest at
        // least.
        Err(e) if !packed.is_empty() => {
            if !kept.is_empty() {
                set(&file, &kept)?;
            }
            log::warn!("{} is left without its xattrs: {e}", path.display());
            Ok(())
        }
        whole => whole,
    }
}

/// `uid:gid:mode`, the mode in octal, each `x` where it was never set.
fn parse_owner_and_mode(stream: &[u8]) -> Vec<Attribute> {
    let text = String::from_utf8_lossy(stream);
    [(UID, 10), (GID, 10), (MODE, 8)]
        .into_iter()
        .zip(text.split(':'))
        .filter_map(|((name, radix), value)| {
            let value = u32::from_str_radix(value, radix).ok()?;
            Some((name, value.to_le_bytes().to_vec()))
        })
        .collect()
}

/// `xattrs` as `$KRUNXATTR` holds them: each one's name's length in a byte, its value's in two,
/// its name and its value.
fn pack(xattrs: &[(String, Vec<u8>)]) -> io::Result<Vec<u8>> {
    let mut packed = Vec::new();
    for (name, value) in xattrs {
        packed.push(u8::try_from(name.len()).map_err(io::Error::other)?);
        packed.extend(
            u16::try_from(value.len())
                .map_err(io::Error::other)?
                .to_le_bytes(),
        );
        packed.extend(name.as_bytes());
        packed.extend(value);
    }
    Ok(packed)
}

/// What is at `path`, a link itself and not what it names.
fn open(path: &Path, access: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// The names of `file`'s streams, but for its contents'.
fn streams(file: &File) -> io::Result<Vec<String>> {
    // `FILE_STREAM_INFO`s, which are aligned to eight bytes.
    let mut buffer = vec![0u64; 512];
    loop {
        // SAFETY: `buffer` is as long as it is said to be.
        let answered = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileStreamInfo,
                buffer.as_mut_ptr().cast(),
                size_of_val(buffer.as_slice()) as u32,
            )
        };
        if answered != 0 {
            break;
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error().map(|code| code as u32) {
            // A directory with none.
            Some(ERROR_HANDLE_EOF) => return Ok(Vec::new()),
            Some(ERROR_MORE_DATA) => buffer.resize(buffer.len() * 2, 0),
            _ => return Err(e),
        }
    }
    let bytes: Vec<u8> = buffer.iter().flat_map(|word| word.to_le_bytes()).collect();
    let mut names = Vec::new();
    let mut at = 0;
    loop {
        // The next one's offset, the name's length in bytes, two sizes, and the name.
        let length = u32_at(&bytes, at + 4) as usize;
        let name: Vec<u16> = bytes[at + 24..at + 24 + length]
            .as_chunks()
            .0
            .iter()
            .map(|unit| u16::from_le_bytes(*unit))
            .collect();
        // `:<name>:$DATA`, the contents' with no name.
        let name = String::from_utf16_lossy(&name);
        if let Some(name) = name
            .strip_prefix(':')
            .and_then(|name| name.strip_suffix(":$DATA"))
            && !name.is_empty()
        {
            names.push(name.to_owned());
        }
        match u32_at(&bytes, at) {
            0 => return Ok(names),
            next => at += next as usize,
        }
    }
}

/// The names of `file`'s extended attributes.
fn names(file: &File) -> io::Result<Vec<String>> {
    // `FILE_FULL_EA_INFORMATION`s, which are aligned to four bytes.
    let mut buffer = vec![0u32; MOST_ATTRIBUTES / 4];
    let mut answered = IO_STATUS_BLOCK::default();
    // SAFETY: `buffer` is as long as it is said to be, and no list or index is given.
    let status = unsafe {
        NtQueryEaFile(
            file.as_raw_handle(),
            &mut answered,
            buffer.as_mut_ptr().cast(),
            MOST_ATTRIBUTES as u32,
            false,
            std::ptr::null(),
            0,
            std::ptr::null(),
            true,
        )
    };
    if status == STATUS_NO_EAS_ON_FILE {
        return Ok(Vec::new());
    }
    done(status)?;
    let bytes: Vec<u8> = buffer.iter().flat_map(|word| word.to_le_bytes()).collect();
    let mut names = Vec::new();
    let mut at = 0;
    loop {
        // The next one's offset, flags, the name's length, the value's in two bytes, the name.
        let name = &bytes[at + 8..at + 8 + bytes[at + 5] as usize];
        names.push(String::from_utf8_lossy(name).into_owned());
        match u32_at(&bytes, at) {
            0 => return Ok(names),
            next => at += next as usize,
        }
    }
}

/// Set `attributes` of `file`, in one call.
fn set(file: &File, attributes: &[Attribute]) -> io::Result<()> {
    let mut bytes: Vec<u8> = Vec::new();
    for (i, (name, value)) in attributes.iter().enumerate() {
        let start = bytes.len();
        bytes.extend([0; 5]);
        bytes.push(name.len() as u8);
        bytes.extend(
            u16::try_from(value.len())
                .map_err(io::Error::other)?
                .to_le_bytes(),
        );
        bytes.extend(name.as_bytes());
        bytes.push(0);
        bytes.extend(value);
        if i + 1 < attributes.len() {
            bytes.resize(bytes.len().next_multiple_of(4), 0);
            let next = (bytes.len() - start) as u32;
            bytes[start..start + 4].copy_from_slice(&next.to_le_bytes());
        }
    }
    let length = bytes.len() as u32;
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    // `FILE_FULL_EA_INFORMATION`s, which are aligned to four bytes.
    let buffer: Vec<u32> = bytes
        .as_chunks()
        .0
        .iter()
        .map(|word| u32::from_ne_bytes(*word))
        .collect();
    let mut answered = IO_STATUS_BLOCK::default();
    // SAFETY: `buffer` holds `length` bytes, and both outlive the call.
    done(unsafe {
        NtSetEaFile(
            file.as_raw_handle(),
            &mut answered,
            buffer.as_ptr().cast(),
            length,
        )
    })
}

fn done(status: NTSTATUS) -> io::Result<()> {
    match status {
        0.. => Ok(()),
        // SAFETY: it takes any status.
        _ => Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        )),
    }
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(path: &Path, name: &str, value: &[u8]) {
        fs::write(format!("{}:{name}", path.display()), value).unwrap();
    }

    fn sorted(path: &Path) -> Vec<String> {
        let mut names = names(&open(path, FILE_READ_EA).unwrap()).unwrap();
        names.sort();
        names
    }

    #[test]
    fn what_streams_held_is_carried_over_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        for name in ["whole", "part", "plain", "new", "big", "one", "bare"] {
            fs::write(at(name), "contents").unwrap();
        }
        fs::create_dir(at("sub")).unwrap();
        stream(&at("sub"), OWNER_AND_MODE_STREAM, b"1000:1000:040700");
        stream(&at("whole"), OWNER_AND_MODE_STREAM, b"1000:1000:0100755");
        stream(&at("whole"), "user.note", b"kept");
        stream(&at("whole"), CAPABILITY_XATTR, b"capability");
        stream(&at("part"), OWNER_AND_MODE_STREAM, b"x:x:0100600");
        stream(&at("plain"), "Zone.Identifier", b"[ZoneTransfer]");
        stream(&at("new"), OWNER_AND_MODE_STREAM, b"1:1:0100600");
        set(
            &open(&at("new"), FILE_WRITE_EA).unwrap(),
            &[(UID, vec![7, 0, 0, 0])],
        )
        .unwrap();
        stream(&at("big"), OWNER_AND_MODE_STREAM, b"1000:1000:0100755");
        stream(&at("big"), "user.a", &[1; 40 << 10]);
        stream(&at("big"), "user.b", &[2; 40 << 10]);
        stream(&at("one"), OWNER_AND_MODE_STREAM, b"1000:1000:0100755");
        stream(&at("one"), CAPABILITY_XATTR, b"capability");
        stream(&at("one"), "user.a", &[1; 64 << 10]);
        stream(&at("bare"), "user.a", &[1; 40 << 10]);
        stream(&at("bare"), "user.b", &[2; 40 << 10]);

        // Twice, as after a file it failed on.
        for _ in 0..2 {
            assert_eq!(carry_over(dir.path()).unwrap(), 0);
            assert_eq!(sorted(&at("sub")), [GID, MODE, UID]);
            assert_eq!(sorted(&at("whole")), [CAPABILITY, XATTRS, GID, MODE, UID]);
            assert_eq!(sorted(&at("part")), [MODE]);
            assert_eq!(sorted(&at("plain")), [""; 0]);
            assert_eq!(sorted(&at("new")), [UID]);
            assert_eq!(sorted(&at("big")), [GID, MODE, UID]);
            assert_eq!(sorted(&at("one")), [CAPABILITY, GID, MODE, UID]);
            assert_eq!(sorted(&at("bare")), [""; 0]);
        }
        assert_eq!(fs::read(at("whole")).unwrap(), b"contents");
    }
}
