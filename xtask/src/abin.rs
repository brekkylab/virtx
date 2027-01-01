//! `/abin`: the programs every guest carries, cross-compiled for its musl target from
//! `virtx-abins/`. Apart from the rest of xtask because CI keeps what this builds by what it is
//! built from -- `virtx-abins/`, the toolchain, the musl scripts and this file -- so a change to
//! the rest of xtask builds nothing again.

use std::{
    collections::HashMap,
    env, fs,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, bail, ensure};

use crate::{Options, cargo, guest_target, place, place_dir, root_path, target_path};

/// Each program's package in `virtx-abins/`, and the name it has in the guest.
const ABINS: &[(&str, &str)] = &[
    ("virtx-exec-index", "index"),
    ("virtx-exec-docread", "docread"),
    ("virtx-exec-display", "display"),
    ("virtx-exec-browser", "browser"),
];

fn build_command(options: &Options, crate_dir: &Path, target: &str) -> Command {
    let mut cargo = cross_cargo(crate_dir, "build", options.locked);
    cargo.args(["--target", target]);
    if !options.debug {
        cargo.arg("--release");
    }
    for (package, _) in ABINS {
        cargo.args(["-p", package]);
    }
    cargo
}

/// Build the guest programs and place them, their skills and what they install in `abin/`
/// beside the servers.
pub(crate) fn build(options: &Options) -> anyhow::Result<()> {
    let target = cross_ready()?;
    let crate_dir = root_path().join("virtx-abins");
    let out = options.out().join("abin");
    let mut cargo = build_command(options, &crate_dir, target);
    // The messages, for where each package's build script wrote: what one puts in
    // `OUT_DIR/install` is what its program installs beside itself. Diagnostics and build
    // scripts' output still reach the terminal, on stderr.
    cargo
        .arg("--message-format=json-render-diagnostics")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let built = cargo
        .output()
        .with_context(|| format!("running cargo for abin for {target}"))?;
    ensure!(built.status.success(), "building abin for {target} failed");

    // A message names its package by id, whose spelling is cargo's own: the workspace's
    // metadata says which id is which package.
    let metadata = cross_cargo(&crate_dir, "metadata", options.locked)
        .args(["--format-version", "1", "--no-deps"])
        .stderr(Stdio::inherit())
        .output()
        .context("running cargo metadata for abin")?;
    ensure!(metadata.status.success(), "cargo metadata for abin failed");
    let metadata: serde_json::Value =
        serde_json::from_slice(&metadata.stdout).context("reading cargo metadata")?;
    let names: HashMap<&str, &str> = metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|package| Some((package["id"].as_str()?, package["name"].as_str()?)))
        .collect();

    let mut out_dirs = HashMap::new();
    for line in String::from_utf8_lossy(&built.stdout).lines() {
        let Ok(message) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if message["reason"] != "build-script-executed" {
            continue;
        }
        let package = message["package_id"].as_str().and_then(|id| names.get(id));
        if let (Some(package), Some(dir)) = (package, message["out_dir"].as_str()) {
            out_dirs.insert(package.to_string(), Path::new(dir).join("install"));
        }
    }

    let profile = options.profile();
    fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    let built = target_path().join(format!("{target}/{profile}"));
    for (package, program) in ABINS {
        place(&built.join(program), &out.join(program))?;

        // Under `install/<program>/`, at the paths it has in `/abin`; replaced whole, so that
        // what a program stopped installing goes.
        let at = out.join("install").join(program);
        if at.exists() {
            fs::remove_dir_all(&at).with_context(|| format!("removing {}", at.display()))?;
        }
        // A package with a build script has its `OUT_DIR` in the messages, or what it installs
        // would be missing from `/abin` with nothing said.
        match out_dirs.get(*package) {
            Some(from) if from.is_dir() => place_dir(from, &at)?,
            Some(_) => {}
            None => ensure!(
                !crate_dir.join(program).join("build.rs").is_file(),
                "cargo's messages name no OUT_DIR for {package}'s build script"
            ),
        }

        let skill = crate_dir.join(program).join("SKILL.md");
        let at = out.join("skills").join(program);
        if skill.is_file() {
            fs::create_dir_all(&at).with_context(|| format!("creating {}", at.display()))?;
            place(&skill, &at.join("SKILL.md"))?;
        } else {
            let _ = fs::remove_file(at.join("SKILL.md"));
            let _ = fs::remove_dir(&at);
        }
    }

    Ok(())
}

/// The guest's target, with what cross-compiling `virtx-abins/` for it needs: the musl sysroot,
/// fetched when there is none, and the compiler and archiver, asked for when they are missing.
fn cross_ready() -> anyhow::Result<&'static str> {
    let root = root_path();
    let target = guest_target()?;
    let arch = target.split('-').next().unwrap_or_default();
    let sysroot = root.join(format!("build/musl-sysroot/{arch}/usr/include/stdio.h"));
    if !sysroot.exists() {
        let status = Command::new("sh")
            .arg(root.join("xtask/scripts/fetch-musl-sysroot.sh"))
            .status()
            .context("running fetch-musl-sysroot.sh")?;
        ensure!(status.success(), "fetching the musl sysroot failed");
        ensure!(sysroot.exists(), "no musl sysroot at {}", sysroot.display());
    }

    // What `musl-cc.sh` and `musl-ar.sh` run, asked for here rather than failing deep in
    // cc-rs's output. Not where `CC_<triple>` names a compiler of the caller's own, which
    // `virtx-abins/.cargo/config.toml` leaves to win.
    let own_cc = env::var_os(format!("CC_{}", target.replace('-', "_"))).is_some();
    let llvm_ar = [
        "llvm-ar",
        "/opt/homebrew/opt/llvm/bin/llvm-ar",
        "/usr/local/opt/llvm/bin/llvm-ar",
    ];
    let on_path = |name: &str| Command::new(name).arg("--version").output().is_ok();
    if !own_cc && (!Path::new("/usr/bin/clang").is_file() || !llvm_ar.iter().any(|ar| on_path(ar)))
    {
        bail!(
            "building abin needs /usr/bin/clang and llvm-ar -- {}",
            if cfg!(target_os = "macos") {
                "xcode-select --install, and brew install lld llvm"
            } else {
                "install the clang, lld and llvm packages (apt-get install clang lld llvm)"
            }
        );
    }
    Ok(target)
}

/// The tests of `virtx-abins/`, for the guest's target in the release profile `build` compiles
/// their dependencies in: run on a Linux host, whose kernel runs the static musl binaries, and
/// compiled alone on any other.
pub(crate) fn test(locked: bool) -> anyhow::Result<()> {
    let target = cross_ready()?;
    let mut cargo = test_command(target, locked);
    let status = cargo.status().context("running cargo test for abin")?;
    ensure!(status.success(), "the tests of abin failed");
    if !cfg!(target_os = "linux") {
        eprintln!("xtask: compiled the tests of abin, which run on a Linux host");
    }
    Ok(())
}

fn test_command(target: &str, locked: bool) -> Command {
    let mut cargo = cross_cargo(&root_path().join("virtx-abins"), "test", locked);
    cargo.args(["--release", "--target", target]);
    if !cfg!(target_os = "linux") {
        cargo.arg("--no-run");
    }
    cargo
}

fn cross_cargo(crate_dir: &Path, task: &str, locked: bool) -> Command {
    let mut cargo = cargo();
    cargo.arg(task);
    if locked {
        cargo.arg("--locked");
    }
    cargo
        .current_dir(crate_dir)
        .env("CARGO_TARGET_DIR", target_path())
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_BUILD_TARGET")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER");
    cargo
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abin_tests_are_locked_only_when_asked() {
        for locked in [false, true] {
            let test = test_command("aarch64-unknown-linux-musl", locked);
            assert_eq!(test.get_args().next().unwrap(), "test");
            assert_eq!(test.get_args().any(|arg| arg == "--locked"), locked);
        }
    }

    #[test]
    fn abin_builds_locked_only_when_asked() {
        let dir = Path::new("virtx-abins");
        let target = "x86_64-unknown-linux-musl";
        for (args, locked) in [
            (&["abin"][..], false),
            (&["abin", "--locked"][..], true),
            (&["abin", "--debug", "--locked"][..], true),
        ] {
            let options = crate::parse(args.iter().map(Into::into)).unwrap();
            let build = build_command(&options, dir, target);
            let args = build.get_args().collect::<Vec<_>>();
            assert_eq!(args[0], "build");
            assert_eq!(args.contains(&"--locked".as_ref()), locked);
            assert_eq!(args.contains(&"--release".as_ref()), !options.debug);
            assert!(args.windows(2).any(|pair| pair == ["--target", target]));
        }
    }
}
