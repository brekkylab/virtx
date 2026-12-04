//! The X server `display` runs, for `xvfb.rs` to build in: what `xtask/scripts/build-xvfb.sh`
//! built into `build/xvfb-out` of this repository, which `cargo xtask build abin` has it do
//! first. `Xvfb` and `xkbcomp` are copied into `OUT_DIR` as they are; the keymaps, `xkb/`, a
//! tree of small text files, into one deflated file, `xkb.pack`, which `xvfb.rs` unpacks where
//! the server reads them.
//!
//! `xkb.pack` is each file in turn, by its path under `xkb/`: the path's length in bytes, the
//! path, the content's length and the content, each length four bytes little-endian.

use std::{
    env, fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use flate2::{Compression, write::DeflateEncoder};

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("cargo names the crate"));
    let built = manifest.join("../../build/xvfb-out");
    // Each build of it records the tree it was built from, so this is built again with it.
    println!(
        "cargo:rerun-if-changed={}",
        built.join(".virtx-tree").display()
    );
    println!("cargo:rerun-if-changed=build.rs");

    let arch = env::var("CARGO_CFG_TARGET_ARCH").expect("cargo names the target's architecture");
    let host = env::var("HOST").expect("cargo names the host");
    assert!(
        built.join(".virtx-tree").is_file(),
        "no X server in {} -- `cargo xtask build abin` builds it there",
        built.display()
    );
    // build-xvfb.sh builds for the architecture it runs on, which the guest's is.
    assert!(
        host.starts_with(&format!("{arch}-")),
        "the X server in {} is {host}'s, not {arch}'s",
        built.display()
    );

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo names OUT_DIR"));
    for program in ["Xvfb", "xkbcomp"] {
        fs::copy(built.join(program), out.join(program))
            .unwrap_or_else(|e| panic!("copying {program} from {}: {e}", built.display()));
    }

    let mut files = Vec::new();
    walk(&built.join("xkb"), "", &mut files);
    files.sort();
    let mut pack = DeflateEncoder::new(Vec::new(), Compression::best());
    for (path, file) in &files {
        let content = fs::read(file).unwrap_or_else(|e| panic!("reading {}: {e}", file.display()));
        for field in [path.as_bytes(), &content] {
            let len = u32::try_from(field.len()).expect("a keymap file under 4 GiB");
            pack.write_all(&len.to_le_bytes())
                .expect("packing the keymaps");
            pack.write_all(field).expect("packing the keymaps");
        }
    }
    let pack = pack.finish().expect("packing the keymaps");
    fs::write(out.join("xkb.pack"), pack).expect("writing xkb.pack");
}

/// Every file under `dir`, by its path under the top one, `/`-separated.
fn walk(dir: &Path, prefix: &str, files: &mut Vec<(String, PathBuf)>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()));
    for entry in entries {
        let entry = entry.expect("a directory entry");
        let name = entry
            .file_name()
            .into_string()
            .expect("a keymap's name is UTF-8");
        let path = format!("{prefix}{name}");
        let kind = entry.file_type().expect("a directory entry's type");
        if kind.is_dir() {
            walk(&entry.path(), &format!("{path}/"), files);
        } else {
            files.push((path, entry.path()));
        }
    }
}
