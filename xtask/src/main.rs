use std::sync::{LazyLock, OnceLock, atomic::Ordering};
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, bail, ensure};

mod abin;

const USAGE: &str = "\
usage: cargo xtask init     [--force]
       cargo xtask build    <component>... [--debug] [--target <triple>] [--locked]
       cargo xtask install  [--prefix <dir>] [--debug]
       cargo xtask check    [--client]
       cargo xtask clippy   [--gpu]
       cargo xtask archive  [<server>...] [--with-abin]
       cargo xtask run      <cargo run args>... [-- <program args>...]
       cargo xtask test     [<cargo test args>... [-- <test harness args>...]]
       cargo xtask test     --no-run
       cargo xtask test     abin [--locked]
       cargo xtask fixture  -- <command>...
       cargo xtask fixture  --serve

  init      checks out missing submodules and moves clean detached trees from earlier pins,
            applies 3rdparty/_patches to libkrun, rutabaga_gfx and smoltcp, and adds the
            guest's musl target -- ready to build the servers
  build     builds the components from source
  install   installs what was built into <prefix>/bin
  check     what a change has to pass before it is pushed: the format, clippy and the tests,
            of the client always and of the servers once `init` has run; and the bindings'
            lint -- ruff, biome and tsc -- where uv and npm are on PATH
  clippy    check's clippy alone, but for the browser's: the client's, and the servers' once
            `init` has run. With --gpu, the servers' with the `gpu` feature a release builds
            them with, the GPU libraries built first as `build` builds them; for this host's
            own code, the `cfg`s a Linux check never sees
  archive   archives each <server> named (server-stdio, server-tcp; both when none is) with
            the guest kernel, for this platform, as a release carries them:
            target/release/dist/virtx-stdio-<os>-<arch>.tar.gz and
            virtx-server-tcp-<os>-<arch>.tar.gz
  run       cargo run, with what a binary needs to boot a VM on this machine
  test      every test: the crates' own, then the packages' against the fixture, each
            suite summed up at the end. With arguments, cargo test, the way run is, against
            the fixture where they name virtx or virtx-cli. With --no-run alone, compiles
            and installs everything `test` would -- the crates' tests, the agent's on Linux,
            the servers, abin, the packages' cargo tests, the library they open and the
            bindings' packages -- and runs none, which needs no guest kernel. With XTASK_TESTS_COMPILED set after it,
            `test` fails if cargo compiles anything. With abin alone, the tests of virtx-abins/,
            built for the guest's musl target and run on a Linux host; on any other, compiled
            and not run
  fixture   runs any <command> against the servers, built and signed, over a home of its own:
            VIRTX_TEST_STDIO names virtx-stdio for it to spawn, and VIRTX_TEST_URL,
            VIRTX_TEST_TOKEN and VIRTX_TEST_PROJECT virtx-server-tcp, served for it on the
            loopback; VIRTX_TEST_USERS a token of each of alice and carol, of its project
            `demo`, and of bob, of `other`, and VIRTX_TEST_REFUSED tokens it lets no one in
            with, both as JSON; all and the home are gone once it ends, and its exit is
            this one's.
            Where the environment names them already, <command> runs as it is. With --serve,
            it writes each of those as NAME=value on stdout, then `ready`, and serves until
            its stdin closes, for a test runner to start it the way pytest's conftest does

components:
  client        libvirtx_core, the library the Python, Node and Rust packages load
  server-stdio  the server a client spawns, as the `virtx-stdio` binary; also the VM process
  server-tcp   the server over HTTP, as the `virtx-server-tcp` binary
  kernel        the guest kernel, as libkrunfw -- see 3rdparty/_scripts/build-libkrunfw.sh
  abin          the executables a sandbox gets at /abin, those it names
  alib          the libraries every machine gets at /alib, into virtx's cache -- see
                xtask/scripts/build-alib.sh

  --force         (init) resets every submodule to its pinned commit first, discarding
                  any local changes in it
  --prefix <dir>  where to install (default: $VIRTX_HOME, else virtx under
                  ~/Library/Caches on macOS, %LOCALAPPDATA% on Windows, $XDG_CACHE_HOME or
                  ~/.cache otherwise)
  --debug         builds unoptimized
  --target <triple>   (build) cross-compiles the client to <triple>; the servers and abin are
                      built for this host and its guest only
  --locked        (build, test abin) passes --locked to cargo
  --client        (check) checks the client only, even where the servers could be checked
  --gpu           (clippy) the servers with their `gpu` feature, the GPU libraries built first
  --with-abin     (archive) puts the abin and alib that were built in the archives too;
                  without it the archives have neither, and sessions from the release no
                  /abin and no /alib";

/// The client's packages, which `check` checks before `init` has run.
const CLIENT_PACKAGES: &[&str] = &["virtx-core", "virtx-cabi", "virtx", "virtx-cli"];
/// The client's crate, whose own tests `test` runs first.
const CLIENT_PACKAGE: &str = "virtx-core";
/// The package the client library, `libvirtx_core`, is built from.
const LIBRARY_PACKAGE: &str = "virtx-cabi";
/// The packages that link libkrun, and `xtask`, which `check` checks once `init` has run.
const SERVER_PACKAGES: &[&str] = &[
    "virtx-uvm",
    "virtx-server-stdio",
    "virtx-server-tcp",
    "xtask",
];
/// Each server: its component, the package it is built from, and the binary it builds, which
/// also names its release archive. The stdio server's binary is `virtx-stdio`, which a client
/// spawns.
const SERVERS: &[(Component, &str, &str)] = &[
    (Component::ServerStdio, "virtx-server-stdio", "virtx-stdio"),
    (Component::ServerTcp, "virtx-server-tcp", "virtx-server-tcp"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Component {
    Client,
    ServerStdio,
    ServerTcp,
    Kernel,
    Abin,
    Alib,
}

struct Options {
    components: Vec<Component>,
    prefix: Option<PathBuf>,
    debug: bool,
    target: Option<String>,
    locked: bool,
}

impl Options {
    fn has(&self, component: Component) -> bool {
        self.components.contains(&component)
    }

    fn profile(&self) -> &'static str {
        if self.debug { "debug" } else { "release" }
    }

    /// Where cargo builds this profile for this host. A client cross-compiled with `--target`
    /// is under the triple's own directory instead, as cargo puts it.
    fn out(&self) -> PathBuf {
        target_path().join(self.profile())
    }

    fn servers(&self) -> impl Iterator<Item = &(Component, &'static str, &'static str)> {
        SERVERS
            .iter()
            .filter(|(component, _, _)| self.has(*component))
    }
}

fn main() -> anyhow::Result<()> {
    let mut args = env::args_os().skip(1);
    let task = args.next();
    match task.as_deref().and_then(|a| a.to_str()) {
        Some("init") => {
            let force = match args.next() {
                None => false,
                Some(arg) if arg == "--force" => true,
                Some(arg) => bail!("unknown argument {}\n\n{USAGE}", arg.to_string_lossy()),
            };
            ensure!(args.next().is_none(), "init takes only --force\n\n{USAGE}");
            init(force)
        }
        Some("build") => {
            let options = parse(args)?;
            ensure!(
                options.prefix.is_none(),
                "--prefix is for install\n\n{USAGE}"
            );
            ensure!(
                !options.components.is_empty(),
                "name what to build\n\n{USAGE}"
            );
            ensure!(
                options.target.is_none() || options.components == [Component::Client],
                "--target cross-compiles the client alone\n\n{USAGE}"
            );
            build(&options)
        }
        Some("install") => {
            let options = parse(args)?;
            ensure!(
                options.components.is_empty() && options.target.is_none(),
                "install copies what build left; it takes only --prefix and --debug\n\n{USAGE}"
            );
            install(&options)
        }
        Some("check") => {
            let client_only = match args.next() {
                None => false,
                Some(arg) if arg == "--client" => true,
                Some(arg) => bail!("unknown argument {}\n\n{USAGE}", arg.to_string_lossy()),
            };
            ensure!(
                args.next().is_none(),
                "check takes only --client\n\n{USAGE}"
            );
            check(client_only)
        }
        Some("clippy") => {
            let gpu = match args.next() {
                None => false,
                Some(arg) if arg == "--gpu" => true,
                Some(arg) => bail!("unknown argument {}\n\n{USAGE}", arg.to_string_lossy()),
            };
            ensure!(args.next().is_none(), "clippy takes only --gpu\n\n{USAGE}");
            clippy(gpu)
        }
        Some("archive") => {
            let mut abin = false;
            let mut servers = Vec::new();
            for arg in args {
                match arg.to_str() {
                    Some("--with-abin") => abin = true,
                    Some("server-stdio") => servers.push(Component::ServerStdio),
                    Some("server-tcp") => servers.push(Component::ServerTcp),
                    _ => bail!("unknown argument {}\n\n{USAGE}", arg.to_string_lossy()),
                }
            }
            archive(abin, &servers)
        }
        Some("run") => run_target(args.collect(), false, &[]),
        Some("test") => {
            let args: Vec<OsString> = args.collect();
            if matches!(args.as_slice(), [no_run] if no_run == "--no-run") {
                return compile_tests();
            }
            let started = std::time::SystemTime::now();
            let tested = test(args);
            // CI compiles everything first (`test --no-run`): a unit compiled here is one that
            // step built some other way.
            if env::var_os(TESTS_COMPILED).is_some() {
                let compiled = compiled_since(started);
                if !compiled.is_empty() {
                    eprintln!(
                        "xtask: cargo compiled {} during the tests, which {TESTS_COMPILED} says \
                         `cargo xtask test --no-run` built: {}",
                        compiled.len(),
                        compiled.join(", ")
                    );
                }
                tested?;
                ensure!(
                    compiled.is_empty(),
                    "cargo compiled during the tests what `cargo xtask test --no-run` did not build"
                );
                return Ok(());
            }
            tested
        }
        Some("fixture") => {
            let rest: Vec<OsString> = args.collect();
            match rest.split_first() {
                Some((dashes, command)) if dashes == "--" && !command.is_empty() => {
                    fixture(command)
                }
                Some((serve, [])) if serve == "--serve" => serve_fixture(),
                _ => bail!("fixture takes -- and the command to run, or --serve\n\n{USAGE}"),
            }
        }
        Some("-h" | "--help") | None => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => bail!("unknown task `{other}`\n\n{USAGE}"),
    }
}

fn parse(mut args: impl Iterator<Item = OsString>) -> anyhow::Result<Options> {
    let mut options = Options {
        components: Vec::new(),
        prefix: None,
        debug: false,
        target: None,
        locked: false,
    };
    while let Some(arg) = args.next() {
        let component = match arg.to_str() {
            Some("client") => Component::Client,
            Some("server-stdio") => Component::ServerStdio,
            Some("server-tcp") => Component::ServerTcp,
            Some("kernel") => Component::Kernel,
            Some("abin") => Component::Abin,
            Some("alib") => Component::Alib,
            Some("--prefix") => {
                options.prefix = Some(args.next().context("--prefix needs a directory")?.into());
                continue;
            }
            Some("--debug") => {
                options.debug = true;
                continue;
            }
            Some("--target") => {
                let target = args.next().and_then(|t| t.into_string().ok());
                options.target = Some(target.context("--target needs a triple")?);
                continue;
            }
            Some("--locked") => {
                options.locked = true;
                continue;
            }
            _ => bail!("unknown argument {}\n\n{USAGE}", arg.to_string_lossy()),
        };
        if !options.has(component) {
            options.components.push(component);
        }
    }
    Ok(options)
}

struct Workspace {
    root: PathBuf,
    target: PathBuf,
}

static WORKSPACE: LazyLock<Workspace> = LazyLock::new(|| {
    workspace().unwrap_or_else(|error| {
        eprintln!("xtask: {error:#}");
        std::process::exit(1);
    })
});

// Checkouts sharing a target directory can run the same xtask binary. Ask cargo in the
// current checkout for both paths, including a target set in .cargo/config.toml.
fn workspace() -> anyhow::Result<Workspace> {
    let out = cargo()
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .stderr(std::process::Stdio::inherit())
        .output()
        .context("running cargo metadata")?;
    ensure!(out.status.success(), "cargo metadata failed");
    let metadata: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let path = |key: &str| {
        metadata[key]
            .as_str()
            .map(PathBuf::from)
            .with_context(|| format!("no {key} in cargo metadata"))
    };
    let root = path("workspace_root")?;
    ensure!(
        root.join("xtask/Cargo.toml").is_file(),
        "run xtask from a virtx checkout"
    );
    Ok(Workspace {
        root,
        target: path("target_directory")?,
    })
}

fn root_path() -> PathBuf {
    WORKSPACE.root.clone()
}

fn target_path() -> PathBuf {
    WORKSPACE.target.clone()
}

fn guest_target() -> anyhow::Result<&'static str> {
    match env::consts::ARCH {
        "aarch64" => Ok("aarch64-unknown-linux-musl"),
        "x86_64" => Ok("x86_64-unknown-linux-musl"),
        other => bail!("no guest target for a {other} host"),
    }
}

fn cargo() -> Command {
    Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

fn run(mut command: Command, what: &str) -> anyhow::Result<()> {
    let status = command
        .status()
        .with_context(|| format!("running cargo for {what}"))?;
    ensure!(status.success(), "building {what} failed");
    Ok(())
}

/// The submodules' paths, as `.gitmodules` lists them.
fn submodules() -> anyhow::Result<Vec<String>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root_path())
        .args([
            "config",
            "--file",
            ".gitmodules",
            "--get-regexp",
            r"\.path$",
        ])
        .output()
        .context("running git")?;
    ensure!(out.status.success(), "reading .gitmodules failed");
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1).map(str::to_string))
        .collect())
}

/// The options to give git for a `submodule update` of `paths` in `root` to take each from the URL
/// `.gitmodules` has. `.git/config` keeps the URL a submodule was first set up with, and is left as
/// it is, since every worktree of the clone shares it. Where a submodule has a git directory, the
/// one its tree names or one left in the root's after the tree is gone, git fetches from that
/// directory's `origin` whatever the options say, so that is set to the URL too.
fn submodule_urls(root: &Path, paths: &[&str]) -> anyhow::Result<Vec<String>> {
    let gitmodules = root.join(".gitmodules");
    let gitmodules = gitmodules.to_str().context("the root is not UTF-8")?;
    let listed = git(
        root,
        &["config", "--file", gitmodules, "--get-regexp", r"\.path$"],
    )?;
    let mut options = Vec::new();
    for line in String::from_utf8_lossy(&listed).lines() {
        let Some((key, path)) = line.split_once(' ') else {
            continue;
        };
        if !paths.contains(&path) {
            continue;
        }
        let section = key.strip_suffix(".path").unwrap_or(key);
        let name = section.strip_prefix("submodule.").unwrap_or(section);
        let key = format!("{section}.url");
        let url = git(root, &["config", "--file", gitmodules, "--get", &key])?;
        let url = String::from_utf8_lossy(&url).trim().to_string();
        // One with no URL in `.git/config` yet is set up there from `.gitmodules`, by git itself.
        if configured(root, &[], &key)?.is_some_and(|was| was != url) {
            options.extend(["-c".to_string(), format!("{key}={url}")]);
        }
        let tree = root.join(path);
        let dir = if tree.join(".git").exists() {
            git(&tree, &["rev-parse", "--absolute-git-dir"])?
        } else {
            git(
                root,
                &["rev-parse", "--git-path", &format!("modules/{name}")],
            )?
        };
        // The git directory's config file, read and written as a file: given the directory with
        // `--git-dir`, git goes to the tree its `core.worktree` names, and stops where that is gone.
        let config = root
            .join(String::from_utf8_lossy(&dir).trim())
            .join("config");
        let config = config.to_str().context("a git directory is not UTF-8")?;
        if configured(root, &["--file", config], "remote.origin.url")?.is_some_and(|was| was != url)
        {
            git(
                root,
                &["config", "--file", config, "remote.origin.url", &url],
            )?;
        }
    }
    Ok(options)
}

/// What `git config` in `dir`, given `options` such as `--file`, has for `key`, if it has it.
fn configured(dir: &Path, options: &[&str], key: &str) -> anyhow::Result<Option<String>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("config")
        .args(options)
        .args(["--get", key])
        .output()
        .context("running git")?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

/// Whether rustup has the guest's target for the toolchain this repository pins. `None` where
/// there is no rustup to ask, and the build is left to say.
fn has_guest_target() -> anyhow::Result<Option<bool>> {
    let Ok(out) = Command::new("rustup")
        .current_dir(root_path())
        .args(["target", "list", "--installed"])
        .output()
    else {
        return Ok(None);
    };
    let target = guest_target()?;
    Ok(Some(
        out.status.success()
            && String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|t| t == target),
    ))
}

/// A detached commit can be local work too. Look for it in this path's pin history,
/// which also works when the new pin comes from a different fork.
fn old_pin(root: &Path, path: &str) -> anyhow::Result<bool> {
    let tree = root.join(path);
    let head = git(&tree, &["rev-parse", "HEAD"])?;
    if head == git(root, &["rev-parse", &format!(":{path}")])? {
        return Ok(false);
    }
    let head = str::from_utf8(&head)?.trim();
    let dir = git(&tree, &["rev-parse", "--absolute-git-dir"])?;
    let dir = Path::new(str::from_utf8(&dir)?.trim());
    let busy = [
        "BISECT_START",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
    ];
    // Even a checkout without --force can overwrite an ignored file.
    let status = [
        "status",
        "--porcelain",
        "-unormal",
        "--ignored",
        "--ignore-submodules=none",
    ];
    let find = format!("--find-object={head}");
    if busy.iter().any(|name| dir.join(name).exists())
        || !git(&tree, &["branch", "--show-current"])?.is_empty()
        || !git(&tree, &status)?.is_empty()
        || git(root, &["log", "-1", "--format=%H", &find, "--", path])?.is_empty()
    {
        eprintln!(
            "xtask: leaving {path} at {head}, off its pin (local work or no earlier pin in this checkout).\n\
             To move it to its pin, save any local work first, then run `git submodule update --checkout -- {path}`"
        );
        return Ok(false);
    }
    Ok(true)
}

fn checkout_submodules(root: &Path, submodules: &[String], force: bool) -> anyhow::Result<()> {
    let mut names = Vec::new();
    for path in submodules {
        // apply_patches owns the trees it patches in place.
        if force
            || !root.join(path).join(".git").exists()
            || (!PATCHED.iter().any(|(tree, _)| *tree == path) && old_pin(root, path)?)
        {
            names.push(path.as_str());
        }
    }
    if !names.is_empty() {
        let what = if force { "Resetting" } else { "Checking out" };
        eprintln!("{what} {}", names.join(", "));
        let mut git = Command::new("git");
        git.arg("-C")
            .arg(root)
            .args(submodule_urls(root, &names)?)
            .args(["submodule", "update", "--init", "--checkout"]);
        if force {
            git.arg("--force");
        }
        let status = git.arg("--").args(&names).status().context("running git")?;
        ensure!(status.success(), "git submodule update failed");
        if force {
            for path in &names {
                let status = Command::new("git")
                    .arg("-C")
                    .arg(root.join(path))
                    .args(["clean", "-fdq"])
                    .status()
                    .context("running git")?;
                ensure!(status.success(), "{path}: git clean failed");
            }
        }
    }

    Ok(())
}

fn init(force: bool) -> anyhow::Result<()> {
    let root = root_path();
    checkout_submodules(&root, &submodules()?, force)?;
    for (tree, patches) in PATCHED {
        apply_patches(tree, patches, force)?;
    }

    // The agent every machine runs is built for it, by `virtx-uvm`'s build script.
    let target = guest_target()?;
    if has_guest_target()? == Some(false) {
        eprintln!("Adding {target}");
        let status = Command::new("rustup")
            .current_dir(&root)
            .args(["target", "add", target])
            .status()
            .context("running rustup")?;
        ensure!(status.success(), "rustup target add {target} failed");
    }
    Ok(())
}

/// The submodules cargo takes crates from by path, each with its patches: a submodule's tree is
/// the commit this repository pins with each patch applied to it in order. libkrun is
/// `virtx-uvm`'s dependency, rutabaga_gfx is patched in for libkrun's, and smoltcp for
/// `virtx-uvm`'s.
const PATCHED: &[(&str, &str)] = &[
    ("3rdparty/libkrun", "3rdparty/_patches/libkrun"),
    ("3rdparty/rutabaga_gfx", "3rdparty/_patches/rutabaga_gfx"),
    ("3rdparty/smoltcp", "3rdparty/_patches/smoltcp"),
];

/// What `git` in `dir` prints for `args`.
fn git(dir: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .context("running git")?;
    ensure!(
        out.status.success(),
        "git {} failed in {}: {}",
        args.join(" "),
        dir.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}

/// The patches of `patches` in the order they apply, and what `tree` is to be made of: the
/// commit this repository's index pins, and every byte of them.
fn patches_of(tree: &str, patches: &str) -> anyhow::Result<(Vec<PathBuf>, Vec<u8>)> {
    let root = root_path();
    let mut files: Vec<PathBuf> = fs::read_dir(root.join(patches))
        .with_context(|| format!("reading {patches}"))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "patch"))
        .collect();
    files.sort();
    let mut made_of = git(&root, &["ls-files", "--stage", "--", tree])?;
    for file in &files {
        made_of.extend(fs::read(file).with_context(|| format!("reading {}", file.display()))?);
    }
    Ok((files, made_of))
}

/// Where `init` keeps, in the git directory of the submodule at `tree`, what it last made the
/// tree of and how the tree then differed from its commit.
fn patch_records(tree: &str) -> anyhow::Result<(PathBuf, PathBuf)> {
    let dir = git(
        &root_path().join(tree),
        &["rev-parse", "--absolute-git-dir"],
    )?;
    let dir = PathBuf::from(String::from_utf8_lossy(&dir).trim());
    Ok((dir.join("virtx-made-of"), dir.join("virtx-changes")))
}

/// How the submodule at `tree` differs from its commit: what is changed, added and removed, and
/// each change itself. `init` applies the patches to the index too, so a file one adds is in it.
fn changes_in(tree: &str) -> anyhow::Result<Vec<u8>> {
    let tree = root_path().join(tree);
    let mut changes = git(&tree, &["status", "--porcelain"])?;
    changes.extend(git(&tree, &["diff", "HEAD"])?);
    Ok(changes)
}

/// Whether the submodule at `tree` has the commit this repository's index pins checked out.
fn at_pin(tree: &str) -> anyhow::Result<bool> {
    let root = root_path();
    Ok(git(&root, &["rev-parse", &format!(":{tree}")])?
        == git(&root.join(tree), &["rev-parse", "HEAD"])?)
}

/// Brings the submodule at `tree` to its pinned commit with `patches` applied. A tree that is
/// that commit alone is made whatever `init` recorded of it, and one as `init` last left it is
/// made again when the pin or a patch has changed. One changed since by anyone else, in its files
/// or by a commit, is left as it is while the pin and the patches are what it was made of; once
/// they are not, changes in its files are refused unless `force`.
fn apply_patches(tree: &str, patches: &str, force: bool) -> anyhow::Result<()> {
    let root = root_path();
    let (files, made_of) = patches_of(tree, patches)?;
    let (was_made_of, were_changes) = patch_records(tree)?;
    let changes = changes_in(tree)?;
    let untouched = fs::read(&were_changes).is_ok_and(|were| were == changes);
    let made = fs::read(&was_made_of).is_ok_and(|was| was == made_of);
    // A tree that is its pinned commit alone has none of the patches, whatever the records say.
    let bare = !files.is_empty() && changes.is_empty() && at_pin(tree)?;
    if made && !bare && (untouched || !force) {
        return Ok(());
    }
    ensure!(
        force || untouched || changes.is_empty(),
        "{tree} has changes that are not {patches}'s -- `cargo xtask init --force` discards them"
    );
    eprintln!("Applying {patches} to {tree}");
    // The records go before the tree changes, so a tree left half made is not taken as made.
    for record in [&was_made_of, &were_changes] {
        if record.exists() {
            fs::remove_file(record)?;
        }
    }
    git(&root.join(tree), &["reset", "--hard", "--quiet"])?;
    git(&root.join(tree), &["clean", "-fdq"])?;
    let urls = submodule_urls(&root, &[tree])?;
    let mut update: Vec<&str> = urls.iter().map(String::as_str).collect();
    update.extend(["submodule", "update", "--init", "--", tree]);
    git(&root, &update)?;
    for file in &files {
        let file = file.to_str().context("a patch's path is not UTF-8")?;
        if let Err(failed) = git(&root.join(tree), &["apply", "--index", file]) {
            // Back to the commit alone, which the next run may write over.
            git(&root.join(tree), &["reset", "--hard", "--quiet"])?;
            git(&root.join(tree), &["clean", "-fdq"])?;
            return Err(failed);
        }
    }
    fs::write(&was_made_of, made_of)?;
    fs::write(&were_changes, changes_in(tree)?)?;
    Ok(())
}

/// Why the servers cannot be built here yet, if they cannot: what `init` does is not done.
fn servers_unready() -> anyhow::Result<Option<String>> {
    let root = root_path();
    for path in submodules()? {
        if !root.join(&path).join(".git").exists() {
            return Ok(Some(format!("{path} is not checked out")));
        }
    }
    for (tree, patches) in PATCHED {
        let (was_made_of, were_changes) = patch_records(tree)?;
        let (files, made_of) = patches_of(tree, patches)?;
        let changes = changes_in(tree)?;
        if fs::read(&was_made_of).ok() != Some(made_of)
            || (!files.is_empty() && changes.is_empty() && at_pin(tree)?)
        {
            return Ok(Some(format!("{tree} is not at {patches}")));
        }
        if fs::read(&were_changes).ok() != Some(changes) {
            eprintln!("xtask: {tree} has changes that are not {patches}'s, and is built with them");
        }
    }
    if has_guest_target()? == Some(false) {
        return Ok(Some(format!("rustup has no {}", guest_target()?)));
    }
    Ok(None)
}

/// The gate a change passes before it is pushed. The client's half needs nothing but the
/// toolchain; the servers' half needs `init`, and is skipped, saying so, until it has run. The
/// servers' own tests boot machines, which takes a kernel and a signed binary: they are
/// `cargo xtask test -p <server>`, run when a change reaches them.
fn check(client_only: bool) -> anyhow::Result<()> {
    cargo_in_root(&["fmt", "--check"], "the format")?;
    clippy_client()?;
    clippy_web()?;
    cargo_in_root(&["test", "-p", CLIENT_PACKAGE], "the tests of virtx-core")?;
    lint_bindings()?;

    if client_only {
        eprintln!("xtask: the servers left out (--client)");
        return Ok(());
    }
    match guest_tests() {
        Outcome::Passed => {}
        Outcome::Skipped(why) => {
            eprintln!("xtask: the unit tests of {GUEST_PACKAGE} left out: {why}");
        }
        Outcome::Failed(why) => bail!("the unit tests of {GUEST_PACKAGE} failed: {why}"),
    }
    if let Some(why) = servers_unready()? {
        eprintln!("xtask: the servers left out: {why} -- `cargo xtask init` readies them");
        return Ok(());
    }
    clippy_servers(false)?;
    cargo_in_root(
        &["test", "-p", "virtx-uvm", "--lib"],
        "the unit tests of virtx-uvm",
    )?;
    eprintln!("xtask: checked");
    Ok(())
}

/// The unit tests of the agent inside each machine, a workspace of its own: on Linux alone,
/// the only OS it builds for. They need neither `init` nor a guest kernel.
fn guest_tests() -> Outcome {
    if !cfg!(target_os = "linux") {
        return Outcome::Skipped("they run on Linux, the only OS the agent builds for".into());
    }
    eprintln!("xtask: the unit tests of {GUEST_PACKAGE}");
    let ran = guest_cargo().arg("test").status();
    match ran {
        Ok(status) if status.success() => Outcome::Passed,
        Ok(status) => Outcome::Failed(format!("`cargo test` {status}")),
        Err(e) => Outcome::Failed(format!("`cargo test` did not run: {e}")),
    }
}

/// The agent inside each machine: its crate, and the directory it is in.
const GUEST_PACKAGE: &str = "virtx-uvm-guest";

/// cargo in the agent's workspace, building into the root's target directory, where
/// [`compiled_since`] sees what it compiles.
fn guest_cargo() -> Command {
    let mut command = cargo();
    command
        .current_dir(root_path().join(GUEST_PACKAGE))
        .env("CARGO_TARGET_DIR", target_path());
    command
}

/// `check`'s clippy, alone but for the browser's: the client's, and the servers' once `init` has
/// run -- with `gpu`, as a release builds them, the GPU libraries built first. Run on each host,
/// it is the lint of that host's own `cfg`s, which a check on Linux never compiles.
fn clippy(gpu: bool) -> anyhow::Result<()> {
    clippy_client()?;
    if let Some(why) = servers_unready()? {
        ensure!(!gpu, "--gpu, but {why} -- `cargo xtask init` readies it");
        eprintln!("xtask: the servers left out: {why} -- `cargo xtask init` readies them");
        return Ok(());
    }
    if gpu {
        build_gpu_deps()?;
    }
    clippy_servers(gpu)
}

fn clippy_client() -> anyhow::Result<()> {
    let mut clippy = vec!["clippy"];
    clippy.extend(CLIENT_PACKAGES.iter().flat_map(|p| ["-p", *p]));
    clippy.extend(["--all-targets", "--all-features", "--", "-D", "warnings"]);
    cargo_in_root(&clippy, "clippy of the client")?;
    cargo_in_root(
        &[
            "clippy",
            "-p",
            "virtx",
            "--all-targets",
            "--no-default-features",
            "--",
            "-D",
            "warnings",
        ],
        "clippy of virtx over an opened library",
    )
}

/// The target the client is built for in a browser.
const WEB_TARGET: &str = "wasm32-unknown-unknown";

/// Clippy of the client as a browser builds it: `virtx-core` with `client` alone, and
/// `virtx-web` over it, for [`WEB_TARGET`]. `check`'s alone, not `clippy`'s: the same on every
/// host, it is linted once. Left out, saying so, where that target is not installed -- except
/// under CI, where that is a runner without what it needs.
fn clippy_web() -> anyhow::Result<()> {
    let installed = Command::new("rustup")
        .current_dir(root_path())
        .args(["target", "list", "--installed"])
        .output()
        .context("running rustup")?;
    if !String::from_utf8_lossy(&installed.stdout)
        .lines()
        .any(|target| target == WEB_TARGET)
    {
        let why = format!("no {WEB_TARGET} target: rustup target add {WEB_TARGET}");
        ensure!(
            env::var_os("CI").is_none(),
            "clippy of the client in a browser: {why}"
        );
        eprintln!("xtask: clippy of the client in a browser left out: {why}");
        return Ok(());
    }
    cargo_in_root(
        &[
            "clippy",
            "-p",
            "virtx-core",
            "--no-default-features",
            "--features",
            "client",
            "-p",
            "virtx-web",
            "--target",
            WEB_TARGET,
            "--",
            "-D",
            "warnings",
        ],
        "clippy of the client in a browser",
    )
}

/// The servers' clippy; with `gpu`, each with its `gpu` feature -- the only feature they have,
/// and the one a release builds them with -- which takes the GPU libraries built.
fn clippy_servers(gpu: bool) -> anyhow::Result<()> {
    let features: Vec<String> = SERVER_PACKAGES
        .iter()
        .filter(|p| gpu && **p != "xtask")
        .map(|p| format!("{p}/gpu"))
        .collect();
    let features = features.join(",");
    let mut clippy = vec!["clippy"];
    clippy.extend(SERVER_PACKAGES.iter().flat_map(|p| ["-p", *p]));
    if gpu {
        clippy.extend(["--features", features.as_str()]);
    }
    clippy.extend(["--all-targets", "--", "-D", "warnings"]);
    let what = if gpu {
        "clippy of the servers, with gpu"
    } else {
        "clippy of the servers"
    };
    cargo_in_root(&clippy, what)
}

/// The Python and the JavaScript beside the crates: `virtx-py`, `virtx-node`, `virtx-web` and the
/// packages' scripts under `scripts/packages`. ruff lints and checks the format of the Python
/// (`ruff.toml`); biome the JavaScript (`biome.json`), handed the directories it lints, since from
/// the root it would walk the submodules too and warn of MoltenVK's broken links; and tsc
/// type-checks `virtx-node/index.d.ts` and the regression cases in
/// `virtx-node/__test__/*.types.ts`, and `virtx-web/index.d.ts` as a browser has it. Each
/// tool is the version its lockfile pins: ruff `virtx-py`'s dev group, biome and tsc
/// `virtx-node`'s devDependencies.
///
/// Left out, saying so, where uv or npm is not on PATH -- except under CI, where that is a
/// runner without what it needs.
fn lint_bindings() -> anyhow::Result<()> {
    let missing: Vec<&str> = ["uv", NPM]
        .into_iter()
        .filter(|tool| !on_path(tool))
        .collect();
    if !missing.is_empty() {
        let why = format!("no {} on PATH", missing.join(" or "));
        ensure!(env::var_os("CI").is_none(), "the bindings' lint: {why}");
        eprintln!("xtask: the bindings' lint left out: {why}");
        return Ok(());
    }
    let tool = |program: &str, args: &[&str], what: &str| -> anyhow::Result<()> {
        eprintln!("xtask: {what}");
        let status = Command::new(program)
            .current_dir(root_path())
            .args(args)
            .status()
            .with_context(|| format!("running {program}"))?;
        ensure!(status.success(), "{what} failed");
        Ok(())
    };
    let ruff = [
        "run",
        "--project",
        "virtx-py",
        "--only-group",
        "dev",
        "ruff",
    ];
    let python = ["virtx-py", "scripts/packages"];
    tool(
        "uv",
        &[&ruff[..], &["check"], &python].concat(),
        "ruff of the Python",
    )?;
    tool(
        "uv",
        &[&ruff[..], &["format", "--check"], &python].concat(),
        "the format of the Python",
    )?;
    tool(
        NPM,
        &[
            "install",
            "--prefix",
            "virtx-node",
            // The tools alone: not the library its `prepare` builds.
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
            "--silent",
        ],
        "virtx-node's tools",
    )?;
    let exec = ["exec", "--prefix", "virtx-node", "--"];
    tool(
        NPM,
        &[
            &exec[..],
            &[
                "biome",
                "ci",
                "--error-on-warnings",
                "virtx-node",
                "virtx-web",
                "scripts/packages",
            ],
        ]
        .concat(),
        "biome of the JavaScript",
    )?;
    tool(
        NPM,
        &[&exec[..], &["tsc", "-p", "virtx-node/tsconfig.json"]].concat(),
        "tsc of the Node declarations and type regressions",
    )?;
    tool(
        NPM,
        &[&exec[..], &["tsc", "-p", "virtx-web/tsconfig.json"]].concat(),
        "tsc of the browser's declarations",
    )
}

/// npm as a command names it: `npm.cmd` on Windows, where a name without an extension is looked
/// for as `.exe` alone.
const NPM: &str = if cfg!(windows) { "npm.cmd" } else { "npm" };

/// Whether `tool` runs from PATH.
fn on_path(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

/// `cargo <args>` at the root, said first as `what`, which it fails as.
fn cargo_in_root(args: &[&str], what: &str) -> anyhow::Result<()> {
    eprintln!("xtask: {what}");
    let mut command = cargo();
    command.current_dir(root_path()).args(args);
    let status = command.status().context("running cargo")?;
    ensure!(status.success(), "{what} failed");
    Ok(())
}

fn build(options: &Options) -> anyhow::Result<()> {
    if options.has(Component::Client) {
        build_client(options)?;
    }
    // Before the servers, which take both to be beside them.
    if options.has(Component::Kernel) {
        build_kernel()?;
    }
    if options.has(Component::Alib) {
        build_alib()?;
    }
    if options.servers().next().is_some() {
        build_servers(options)?;
    }
    if options.has(Component::Abin) {
        abin::build(options)?;
    }
    let out = match &options.target {
        Some(target) => target_path().join(target).join(options.profile()),
        None => options.out(),
    };
    eprintln!("xtask: built into {}", out.display());
    Ok(())
}

/// The client library's file name on this host: `libvirtx_core.dylib`, `libvirtx_core.so`,
/// `virtx_core.dll`.
fn client_library() -> String {
    format!(
        "{}virtx_core{}",
        env::consts::DLL_PREFIX,
        env::consts::DLL_SUFFIX
    )
}

/// The library alone, and its static library: no kernel and nothing to sign.
fn build_client(options: &Options) -> anyhow::Result<()> {
    let mut cargo = cargo();
    cargo.current_dir(root_path()).args([
        "rustc",
        "-p",
        LIBRARY_PACKAGE,
        "--lib",
        "--crate-type",
        "cdylib,staticlib",
    ]);
    if let Some(target) = &options.target {
        cargo.args(["--target", target]);
    }
    if !options.debug {
        cargo.arg("--release");
    }
    if options.locked {
        cargo.arg("--locked");
    }
    run(cargo, "the client")
}

/// The GPU libraries the servers' `gpu` feature links, built under `build/` by this host's
/// `build-deps`, which runs each library's script in `3rdparty/_scripts/`; each builds only what is not
/// built yet.
fn build_gpu_deps() -> anyhow::Result<()> {
    let scripts = root_path().join("xtask/scripts");
    let mut deps = if cfg!(windows) {
        let mut ps = windows_powershell();
        ps.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(scripts.join("build-deps.ps1"));
        ps
    } else {
        let mut sh = Command::new("sh");
        sh.arg(scripts.join("build-deps.sh"));
        sh
    };
    let status = deps.status().context("running build-deps")?;
    ensure!(status.success(), "building the GPU libraries failed");
    Ok(())
}

/// Windows PowerShell, without the `PSModulePath` it would inherit. PowerShell 7's lists its own
/// modules first, and Windows PowerShell started with it does not find `Get-FileHash`. Without the
/// variable it makes its own.
fn windows_powershell() -> Command {
    let mut ps = Command::new("powershell");
    ps.env_remove("PSModulePath");
    ps
}

/// The servers named, in one cargo run, each signed. Always with the GPU. A host without a
/// Vulkan loader still runs the build -- the boot opens the loader at run time and reports
/// `gpu` only where it finds one -- so one build serves hosts with a GPU and without, and there
/// is no second one to keep working.
fn build_servers(options: &Options) -> anyhow::Result<()> {
    compile_servers(options)?;
    for (_, _, binary) in options.servers() {
        ready(
            &options
                .out()
                .join(format!("{binary}{}", env::consts::EXE_SUFFIX)),
        )?;
    }
    Ok(())
}

/// The servers' cargo build alone, the GPU libraries first: what [`build_servers`] does before
/// readying each, which takes the guest kernel.
fn compile_servers(options: &Options) -> anyhow::Result<()> {
    if let Some(why) = servers_unready()? {
        bail!("{why} -- `cargo xtask init` readies the servers");
    }
    build_gpu_deps()?;

    let mut cargo = cargo();
    cargo.current_dir(root_path()).arg("build");
    for (_, package, _) in options.servers() {
        cargo.args(["-p", package]);
        cargo.args(["--features", &format!("{package}/gpu")]);
    }
    if !options.debug {
        cargo.arg("--release");
    }
    if options.locked {
        cargo.arg("--locked");
    }
    run(cargo, "the servers")
}

/// Make the server binary `exe` one that boots: the guest kernel beside it, where libkrun
/// looks, `alib/` beside it, where a machine's `/alib` is shared from, when there is one to
/// take, and the entitlement on it. `abin/` is not built here: `build abin`
/// puts it there, and the fixture before it serves.
fn ready(exe: &Path) -> anyhow::Result<()> {
    let kernel = kernel_library()?;
    // One from another tag, kernel commit or patches would boot, and fail only what they change.
    ensure!(
        kernel_is_current()?,
        "{} is not built from this checkout's libkrunfw tag, kernel commit and patches -- run `cargo xtask build kernel`",
        kernel.display()
    );
    let dir = exe
        .parent()
        .context("the server binary is in a directory")?;
    let beside = dir.join(kernel.file_name().expect("the kernel is a file"));
    // Replaced whenever it is not the one built, which a new kernel under the same name is not.
    if !same_contents(&kernel, &beside) {
        place(&kernel, &beside)?;
    }
    let alib = alib_dir();
    if alib.is_dir() {
        place_dir(&alib, &dir.join("alib"))?;
    }
    sign(exe)
}

fn sign(exe: &Path) -> anyhow::Result<()> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let out = Command::new("codesign")
        .arg("--entitlements")
        .arg(root_path().join("xtask/hvf-entitlements.plist"))
        .args(["--force", "-s", "-"])
        .arg(exe)
        .output()
        .context("running codesign")?;
    ensure!(
        out.status.success(),
        "codesign of {} failed -- without the hypervisor entitlement it cannot create a VM\n{}",
        exe.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

/// Build with cargo what `args` names, and run it, or each of its tests if `test`, with `vars`
/// added to its environment.
fn run_target(args: Vec<OsString>, test: bool, vars: &[(&str, OsString)]) -> anyhow::Result<()> {
    let split = args.iter().position(|a| a == "--");
    let (cargo_args, program_args) = match split {
        Some(at) => (&args[..at], &args[at + 1..]),
        None => (&args[..], &[][..]),
    };
    let targets = compile_targets(cargo_args, test)?;
    if !test {
        ensure!(
            targets.len() == 1,
            "cargo built {} runnable targets; name one with --bin, --example or -p",
            targets.len()
        );
        let (exe, _) = &targets[0];
        sign(exe)?;
        let status = Command::new(exe)
            .args(program_args)
            .envs(vars.iter().cloned())
            .status()
            .with_context(|| format!("running {}", exe.display()))?;
        std::process::exit(status.code().unwrap_or(1));
    }
    run_tests(&targets, program_args, vars)
}

/// Build what `cargo_args` names (its tests if `test`), and return each executable with its
/// package's directory, made ready to boot a VM.
fn compile_targets(cargo_args: &[OsString], test: bool) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
    // Anything but the client's packages, named each, may build the servers' patched trees.
    let mut packages: Vec<String> = Vec::new();
    let mut named = cargo_args.iter().map(|a| a.to_string_lossy().into_owned());
    while let Some(arg) = named.next() {
        if arg == "-p" || arg == "--package" {
            packages.extend(named.next());
        } else if let Some(name) = arg
            .strip_prefix("--package=")
            .or_else(|| arg.strip_prefix("-p"))
        {
            packages.push(name.trim_start_matches('=').to_owned());
        }
    }
    let servers = packages.is_empty()
        || packages
            .iter()
            .any(|p| !CLIENT_PACKAGES.contains(&p.as_str()));
    if servers && let Some(why) = servers_unready()? {
        bail!("{why} -- `cargo xtask init` readies the servers");
    }

    let mut cargo = cargo();
    if test {
        cargo.args(["test", "--no-run"]);
    } else {
        cargo.arg("build");
    }
    let out = cargo
        .args(cargo_args)
        .arg("--message-format=json-render-diagnostics")
        .stderr(std::process::Stdio::inherit())
        .output()
        .context("running cargo")?;
    ensure!(
        out.status.success(),
        "cargo {} failed",
        if test { "test" } else { "build" }
    );

    let mut targets: Vec<(PathBuf, PathBuf)> = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Ok(message) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if message["reason"] != "compiler-artifact" {
            continue;
        }
        let Some(exe) = message["executable"].as_str() else {
            continue;
        };
        let is_test = message["profile"]["test"].as_bool().unwrap_or(false);
        let kinds = message["target"]["kind"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let runnable = kinds.iter().any(|k| k == "bin" || k == "example");
        // A test's binary spawns the package's own to be the VM, which needs the entitlement
        // and the kernel too.
        if test && !is_test && runnable {
            let is_server = SERVERS
                .iter()
                .any(|(_, _, binary)| message["target"]["name"] == *binary);
            if is_server {
                ready(Path::new(exe))?;
            } else {
                sign(Path::new(exe))?;
            }
        }
        if (test && is_test) || (!test && !is_test && runnable) {
            let manifest_dir = message["manifest_path"]
                .as_str()
                .and_then(|m| Path::new(m).parent())
                .map(Path::to_path_buf)
                .unwrap_or_else(root_path);
            targets.push((exe.into(), manifest_dir));
        }
    }
    Ok(targets)
}

/// Run each test binary in its package's directory; fail after all have run if any did.
fn run_tests(
    targets: &[(PathBuf, PathBuf)],
    program_args: &[OsString],
    vars: &[(&str, OsString)],
) -> anyhow::Result<()> {
    let mut failed = 0;
    for (exe, manifest_dir) in targets {
        // A test may boot machines of itself, as `virtx-uvm`'s do: it needs the kernel beside
        // it, wherever there is one to put there.
        if kernel_library().is_ok() {
            ready(exe)?;
        } else {
            sign(exe)?;
        }
        eprintln!("     Running {}", exe.display());
        let status = Command::new(exe)
            .args(program_args)
            .envs(vars.iter().cloned())
            .current_dir(manifest_dir)
            .env("CARGO_MANIFEST_DIR", manifest_dir)
            .status()
            .with_context(|| format!("running {}", exe.display()))?;
        if !status.success() {
            failed += 1;
        }
    }
    ensure!(failed == 0, "{failed} test binaries failed");
    Ok(())
}

/// Where `/alib` is taken from: `alib/` in virtx's cache, where `build alib` puts it.
fn alib_dir() -> PathBuf {
    cache_root().join("alib")
}

/// Where the guest kernel is built to, and what it is called there.
///
/// One directory under `build/`, like everything else this repository compiles, and the
/// name is the platform's: `libkrunfw.dll`, `libkrunfw.6.dylib`, `libkrunfw.so.6` -- the
/// soname libkrun opens, which `build-libkrunfw.sh` renames the built file to. The Linux
/// name carries the ABI version, so this answers with whatever is there rather than with
/// a name it worked out.
fn kernel_library() -> anyhow::Result<PathBuf> {
    let dir = root_path().join("build/krunfw");
    let matches = |name: &str| {
        if cfg!(windows) {
            name == "libkrunfw.dll"
        } else if cfg!(target_os = "macos") {
            name.starts_with("libkrunfw.") && name.ends_with(".dylib")
        } else {
            name.starts_with("libkrunfw.so")
        }
    };
    let found = fs::read_dir(&dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(matches)
        });
    found.with_context(|| {
        format!(
            "no libkrunfw in {} -- run `cargo xtask build kernel` first",
            dir.display()
        )
    })
}

/// Build the guest kernel.
///
/// The whole of it is in [`build-libkrunfw.sh`](../../3rdparty/_scripts/build-libkrunfw.sh), including
/// why this repository builds one at all rather than installing a release, and why never
/// one older than v5.6.2: before it, the x86_64 config left the guest with no
/// write-combining, which nothing reports and which costs a factor of 36 on the path a
/// GPU's weights take.
///
/// `sh` on every host, Windows included: the script is one piece of logic for three
/// platforms, and Git Bash is already required for the submodules.
fn build_kernel() -> anyhow::Result<()> {
    let mut sh = Command::new("sh");
    sh.arg(root_path().join("3rdparty/_scripts/build-libkrunfw.sh"));
    let status = sh.status().context("running build-libkrunfw.sh")?;
    ensure!(status.success(), "building the guest kernel failed");
    Ok(())
}

/// Whether `build/krunfw` holds this host's kernel built from the tag, the kernel commit and the
/// patches this checkout pins: the script's own answer, so that the two never judge a kernel
/// apart. Asked once a run.
fn kernel_is_current() -> anyhow::Result<bool> {
    static CURRENT: OnceLock<bool> = OnceLock::new();
    if let Some(current) = CURRENT.get() {
        return Ok(*current);
    }
    let status = Command::new("sh")
        .arg(root_path().join("3rdparty/_scripts/build-libkrunfw.sh"))
        .env("LIBKRUNFW_CHECK", "1")
        .env_remove("LIBKRUNFW_TARGET")
        .status()
        .context("running build-libkrunfw.sh")?;
    Ok(*CURRENT.get_or_init(|| status.success()))
}

/// Build `/alib` into [`alib_dir`].
///
/// The whole of it is in [`build-alib.sh`](../scripts/build-alib.sh), including why it is
/// built once for each C library, in that library's own image.
fn build_alib() -> anyhow::Result<()> {
    let mut sh = Command::new("sh");
    sh.arg(root_path().join("xtask/scripts/build-alib.sh"))
        .arg(alib_dir());
    let status = sh.status().context("running build-alib.sh")?;
    ensure!(status.success(), "building alib failed");
    Ok(())
}

/// The platforms a release is published for, as `std::env::consts` spells them, which is
/// how an archive's name spells them. macOS is Apple silicon only and Windows
/// x86_64 only for now.
fn dist_platform() -> anyhow::Result<String> {
    let (os, arch) = (env::consts::OS, env::consts::ARCH);
    ensure!(
        matches!(
            (os, arch),
            ("macos", "aarch64") | ("windows", "x86_64") | ("linux", "x86_64" | "aarch64")
        ),
        "no release is published for {os}-{arch}"
    );
    Ok(format!("{os}-{arch}"))
}

/// Archive each of `servers`, every server when it is empty, with the set `install` would put
/// beside it in `bin/`, as a release carries them:
/// `target/release/dist/<binary>-<os>-<arch>.tar.gz`, which the `release` workflow attaches to
/// the tag's GitHub release. It archives whatever `build` left, and checks nothing about which
/// commit that was.
fn archive(abin: bool, servers: &[Component]) -> anyhow::Result<()> {
    let platform = dist_platform()?;
    let dist = target_path().join("release").join("dist");
    let built = target_path().join("release");
    ensure!(
        !abin || built.join("abin").is_dir(),
        "--with-abin, but no abin in {} -- run `cargo xtask build abin` first",
        built.display()
    );
    ensure!(
        !abin || alib_dir().is_dir(),
        "--with-abin, but no alib in {} -- run `cargo xtask build alib` first",
        alib_dir().display()
    );
    let servers: Vec<_> = SERVERS
        .iter()
        .filter(|(component, _, _)| servers.is_empty() || servers.contains(component))
        .collect();
    // Each one named is checked before any is archived, so a missing one leaves nothing half done.
    for (_, package, binary) in &servers {
        let file = format!("{binary}{}", env::consts::EXE_SUFFIX);
        ensure!(
            built.join(&file).is_file(),
            "no {file} in {} -- run `cargo xtask build {}` first",
            built.display(),
            package.trim_start_matches("virtx-")
        );
    }
    for (_, _, binary) in &servers {
        archive_server(&built, &dist, binary, &platform, abin)?;
    }
    if !abin {
        eprintln!(
            "xtask: leaving abin and alib out; sessions from this release get no /abin and no /alib (--with-abin puts them in)"
        );
    }
    Ok(())
}

fn archive_server(
    built: &Path,
    dist: &Path,
    binary: &str,
    platform: &str,
    abin: bool,
) -> anyhow::Result<()> {
    // Staged under the release profile's own directory, and emptied first: a file a
    // previous build had and this one does not must not ride along.
    let name = format!("{binary}-{platform}");
    let stage = dist.join(&name);
    if stage.exists() {
        fs::remove_dir_all(&stage).with_context(|| format!("emptying {}", stage.display()))?;
    }
    let file = format!("{binary}{}", env::consts::EXE_SUFFIX);
    stage_bin(built, &stage, &[file], abin)?;

    // Relative paths only, run from `dist`: Git Bash's GNU tar reads `C:` in a path as a
    // remote host, and Windows' own bsdtar has no `--force-local` to say otherwise.
    let archive = format!("{name}.tar.gz");
    let mut entries: Vec<OsString> = fs::read_dir(&stage)
        .with_context(|| format!("reading {}", stage.display()))?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<Result<_, _>>()?;
    entries.sort();
    let status = Command::new("tar")
        .current_dir(dist)
        // macOS' bsdtar otherwise adds an AppleDouble `._` file for any file with xattrs.
        .env("COPYFILE_DISABLE", "1")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(&name)
        .args(&entries)
        .status()
        .context("running tar")?;
    ensure!(status.success(), "archiving {} failed", stage.display());
    eprintln!("xtask: archived {}", dist.join(&archive).display());
    Ok(())
}

fn install(options: &Options) -> anyhow::Result<()> {
    let prefix = match &options.prefix {
        Some(prefix) => prefix.clone(),
        None => cache_root(),
    };
    let bin = prefix.join("bin");
    let built = options.out();
    let files: Vec<String> = std::iter::once(client_library())
        .chain(
            SERVERS
                .iter()
                .map(|(_, _, binary)| format!("{binary}{}", env::consts::EXE_SUFFIX)),
        )
        .filter(|file| built.join(file).is_file())
        .collect();
    ensure!(
        !files.is_empty(),
        "nothing built in {} -- run `cargo xtask build <component>` first",
        built.display()
    );
    stage_bin(&built, &bin, &files, true)?;
    eprintln!("xtask: installed to {}", bin.display());
    Ok(())
}

/// Put the set a `bin/` holds -- the `files` named, the guest kernel when a server is among
/// them, and abin from `built` and alib from virtx's cache if they are there and `abin` asks
/// for them -- into `bin`. What
/// `install` does, and what `archive` archives.
fn stage_bin(built: &Path, bin: &Path, files: &[String], abin: bool) -> anyhow::Result<()> {
    // The guest kernel goes with a server. libkrun resolves it by leaf name, and every
    // platform looks beside the running binary before it looks anywhere else -- so a
    // binary installed next to it needs no PATH, no DYLD_FALLBACK_LIBRARY_PATH and no
    // wrapper to be run by hand.
    let server = SERVERS
        .iter()
        .any(|(_, _, binary)| files.contains(&format!("{binary}{}", env::consts::EXE_SUFFIX)));
    let kernel = if server {
        Some(kernel_library()?)
    } else {
        None
    };

    fs::create_dir_all(bin).with_context(|| format!("creating {}", bin.display()))?;
    if let Some(kernel) = kernel {
        place(
            &kernel,
            &bin.join(kernel.file_name().expect("the kernel is a file")),
        )?;
    }
    for file in files {
        place(&built.join(file), &bin.join(file))?;
    }
    if abin && built.join("abin").is_dir() {
        place_dir(&built.join("abin"), &bin.join("abin"))?;
    }
    let alib = alib_dir();
    if abin && alib.is_dir() {
        place_dir(&alib, &bin.join("alib"))?;
    }
    Ok(())
}

fn place(from: &Path, to: &Path) -> anyhow::Result<()> {
    ensure!(from.is_file(), "{} was not built", from.display());
    let part = to.with_extension(format!("{}.part", std::process::id()));
    fs::copy(from, &part)
        .with_context(|| format!("copying {} to {}", from.display(), part.display()))?;
    fs::rename(&part, to)
        .with_context(|| format!("renaming {} to {}", part.display(), to.display()))
}

/// Whether `b` is a file with `a`'s bytes; false where either cannot be read.
fn same_contents(a: &Path, b: &Path) -> bool {
    let len = |path: &Path| fs::metadata(path).ok().map(|meta| meta.len());
    len(a).is_some()
        && len(a) == len(b)
        && matches!((fs::read(a), fs::read(b)), (Ok(a), Ok(b)) if a == b)
}

fn place_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for entry in fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        let path = entry.path();
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            place_dir(&path, &dest)?;
        } else {
            place(&path, &dest)?;
        }
    }
    Ok(())
}

/// Where virtx keeps what it keeps on this host: `$VIRTX_HOME`, or a `virtx` directory in the
/// platform's cache directory.
fn cache_root() -> std::path::PathBuf {
    if let Some(named) = std::env::var_os("VIRTX_HOME") {
        return std::path::PathBuf::from(named);
    }

    #[cfg(windows)]
    return std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var_os("USERPROFILE").unwrap())
                .join("AppData")
                .join("Local")
        })
        .join("virtx");

    #[cfg(target_os = "macos")]
    return std::path::PathBuf::from(std::env::var_os("HOME").unwrap())
        .join("Library")
        .join("Caches")
        .join("virtx");

    #[cfg(not(any(windows, target_os = "macos")))]
    return std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".cache")
        })
        .join("virtx");
}

/// The user every suite's requests are from, and the client the fixture's tokens are for.
const FIXTURE_USER: &str = "test";
const FIXTURE_CLIENT: &str = "virtx-test";
/// The key the fixture's provider signs with, made up and no one's.
const FIXTURE_KEY: &str = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg2VGrzT1wOXvQVtaT\nL+shE0n9BR9/rn3Qn7RrXiJOcHKhRANCAAQCHMHdyNbFbHDPyRIdE7zhyTcL7XuZ\nlymVLSds5EVclDhHznH6nXaR6DUzWH+gad5rKfYNLAnnobLUNbrydOJS\n-----END PRIVATE KEY-----";
const FIXTURE_KEY_ID: &str = "fixture";
/// The projects of the fixture's server, each made by its first member, who adds the others:
/// [`FIXTURE_PROJECT`] for every suite, and two that share nothing for the tests of who reaches
/// what.
const FIXTURE_PROJECTS: &[(&str, &[&str])] = &[
    (FIXTURE_PROJECT, &[FIXTURE_USER]),
    ("demo", &["alice", "carol"]),
    ("other", &["bob"]),
];

/// How long the fixture's tokens are good for, in seconds.
const DAY: i64 = 24 * 60 * 60;

/// The address the fixture's provider names `user` by.
fn fixture_email(user: &str) -> String {
    format!("{user}@example.com")
}

/// The fixture's OpenID Connect provider, on the loopback until this process ends. It serves
/// what a server asks of one, its discovery document and its key, and what `virtx login`
/// does: the device flow, approved as [`FIXTURE_USER`] at the second ask, each refresh
/// replacing the refresh token, and revocation. `GET /keys/asked` says how many times the key
/// was asked for.
struct FixtureProvider {
    issuer: String,
    key: jsonwebtoken::EncodingKey,
    /// How many tokens it signed: each carries its number, so no two are the same.
    signed: std::sync::atomic::AtomicU64,
}

impl FixtureProvider {
    fn serve() -> anyhow::Result<std::sync::Arc<FixtureProvider>> {
        use jsonwebtoken::jwk::{Jwk, JwkSet};
        use jsonwebtoken::{Algorithm, EncodingKey};
        use serde_json::json;
        use std::io::{BufRead as _, Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").context("serving a provider")?;
        let issuer = format!("http://{}", listener.local_addr()?);
        let key = EncodingKey::from_ec_pem(FIXTURE_KEY.as_bytes())?;
        let mut jwk = Jwk::from_encoding_key(&key, Algorithm::ES256)?;
        jwk.common.key_id = Some(FIXTURE_KEY_ID.into());
        let keys = serde_json::to_string(&JwkSet { keys: vec![jwk] })?;
        let discovery = json!({
            "issuer": issuer,
            "jwks_uri": format!("{issuer}/keys"),
            "token_endpoint": format!("{issuer}/token"),
            "device_authorization_endpoint": format!("{issuer}/device"),
            "revocation_endpoint": format!("{issuer}/revoke"),
        })
        .to_string();
        let provider = std::sync::Arc::new(FixtureProvider {
            issuer,
            key,
            signed: Default::default(),
        });

        let serving = std::sync::Arc::clone(&provider);
        std::thread::spawn(move || {
            let mut keys_asked = 0u64;
            // How many times each device's tokens were asked for, and the refresh tokens of
            // the sessions there are.
            let mut devices: Vec<u32> = Vec::new();
            let mut sessions = std::collections::HashSet::new();
            let session = |sessions: &mut std::collections::HashSet<String>, lasts| {
                let refresh = format!("r-{}", serving.signed.load(Ordering::Relaxed));
                sessions.insert(refresh.clone());
                let id_token = serving.token(FIXTURE_USER, lasts).unwrap_or_default();
                (
                    200,
                    json!({ "id_token": id_token, "refresh_token": refresh }).to_string(),
                )
            };
            let refused = |error: &str| (400, json!({ "error": error }).to_string());

            for stream in listener.incoming().flatten() {
                let mut reader = std::io::BufReader::new(&stream);
                let mut asked = String::new();
                let _ = reader.read_line(&mut asked);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                let form = form(&String::from_utf8_lossy(&body));
                let field = |name: &str| form.get(name).map(String::as_str).unwrap_or_default();

                let mut asked = asked.split(' ');
                let (status, body) = match (asked.next(), asked.next()) {
                    (Some("GET"), Some("/keys")) => {
                        keys_asked += 1;
                        (200, keys.clone())
                    }
                    (Some("GET"), Some("/keys/asked")) => (200, keys_asked.to_string()),
                    (Some("POST"), Some("/device")) => {
                        devices.push(0);
                        let codes = json!({
                            "device_code": format!("d-{}", devices.len() - 1),
                            "user_code": "ABCD",
                            "verification_uri": format!("{}/approve", serving.issuer),
                            "expires_in": 60,
                            "interval": 1,
                        });
                        (200, codes.to_string())
                    }
                    (Some("POST"), Some("/token")) if field("client_id") != FIXTURE_CLIENT => {
                        refused("invalid_client")
                    }
                    (Some("POST"), Some("/token")) if field("grant_type") == "refresh_token" => {
                        match sessions.remove(field("refresh_token")) {
                            true => session(&mut sessions, DAY),
                            false => refused("invalid_grant"),
                        }
                    }
                    (Some("POST"), Some("/token")) => {
                        let device = field("device_code").strip_prefix("d-");
                        let device = device.and_then(|n| n.parse::<usize>().ok());
                        match device.and_then(|n| devices.get_mut(n)) {
                            None => refused("expired_token"),
                            Some(asks @ 0) => {
                                *asks += 1;
                                refused("authorization_pending")
                            }
                            // Running out already: the `virtx token` after it refreshes.
                            Some(_) => session(&mut sessions, 60),
                        }
                    }
                    (Some("POST"), Some("/revoke")) => {
                        sessions.remove(field("token"));
                        (200, String::new())
                    }
                    _ => (200, discovery.clone()),
                };
                let _ = write!(
                    &stream,
                    "HTTP/1.1 {status} -\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Ok(provider)
    }

    /// What an ID token of `user`'s says, good for `seconds` from now -- or since, below 0.
    fn claims(&self, user: &str, seconds: i64) -> serde_json::Value {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        serde_json::json!({
            "iss": self.issuer,
            "aud": FIXTURE_CLIENT,
            "sub": user,
            "email": fixture_email(user),
            "email_verified": true,
            "iat": now.min(now + seconds),
            "exp": now + seconds,
            "jti": self.signed.fetch_add(1, Ordering::Relaxed),
        })
    }

    /// `claims`, signed with the provider's key, as of the key `kid` names.
    fn sign(&self, kid: &str, claims: &serde_json::Value) -> anyhow::Result<String> {
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
        header.kid = Some(kid.into());
        Ok(jsonwebtoken::encode(&header, claims, &self.key)?)
    }

    /// An ID token of `user`'s the server takes, good for `seconds`.
    fn token(&self, user: &str, seconds: i64) -> anyhow::Result<String> {
        self.sign(FIXTURE_KEY_ID, &self.claims(user, seconds))
    }

    /// A token of each member of [`FIXTURE_PROJECTS`], by user, as JSON.
    fn users(&self) -> anyhow::Result<String> {
        let mut users = serde_json::Map::new();
        for user in FIXTURE_PROJECTS.iter().flat_map(|(_, members)| *members) {
            users.insert((*user).to_owned(), self.token(user, DAY)?.into());
        }
        Ok(serde_json::Value::from(users).to_string())
    }

    /// Tokens naming a member that the server lets no one in with, by what is wrong with each,
    /// as JSON.
    fn refused(&self) -> anyhow::Result<String> {
        use jsonwebtoken::{Algorithm, EncodingKey, Header};
        let good = |edit: fn(&mut serde_json::Value)| {
            let mut claims = self.claims("alice", DAY);
            edit(&mut claims);
            claims
        };
        // No provider signs with a shared secret: whoever checks one could sign with it.
        let mut shared = Header::new(Algorithm::HS256);
        shared.kid = Some(FIXTURE_KEY_ID.into());
        let shared = jsonwebtoken::encode(
            &shared,
            &self.claims("alice", DAY),
            &EncodingKey::from_secret(b"fixture")?,
        )?;
        Ok(serde_json::json!({
            "expired": self.token("alice", -DAY)?,
            "for another client": self.sign(FIXTURE_KEY_ID, &good(|c| c["aud"] = "another".into()))?,
            "of an address not verified":
                self.sign(FIXTURE_KEY_ID, &good(|c| c["email_verified"] = false.into()))?,
            "of an address not said to be verified": self.sign(
                FIXTURE_KEY_ID,
                &good(|c| _ = c.as_object_mut().unwrap().remove("email_verified")),
            )?,
            "signed with a shared secret": shared,
            "signed with a key the provider has not": self.sign("another", &good(|_| {}))?,
        })
        .to_string())
    }
}

/// The fields of a form, as a client posts one.
fn form(body: &str) -> std::collections::HashMap<String, String> {
    let decoded = |text: &str| {
        let mut bytes = Vec::new();
        let mut rest = text.bytes();
        while let Some(byte) = rest.next() {
            bytes.push(match byte {
                b'+' => b' ',
                b'%' => {
                    let hex = [rest.next().unwrap_or(b'0'), rest.next().unwrap_or(b'0')];
                    u8::from_str_radix(&String::from_utf8_lossy(&hex), 16).unwrap_or(b'?')
                }
                byte => byte,
            });
        }
        String::from_utf8_lossy(&bytes).into_owned()
    };
    body.split('&')
        .filter_map(|field| field.split_once('='))
        .map(|(name, value)| (decoded(name), decoded(value)))
        .collect()
}

/// The one project the fixture's server over HTTP lets a request reach.
const FIXTURE_PROJECT: &str = "test";

/// Run `command` against the fixture, and exit as it does.
fn fixture(command: &[OsString]) -> anyhow::Result<()> {
    // Under a fixture already, as `cargo xtask test` runs `npm test`, the command runs in it.
    let fixture = match env::var_os("VIRTX_TEST_URL") {
        Some(_) => None,
        None => Some(Fixture::start()?),
    };
    let mut run = Command::new(&command[0]);
    run.args(&command[1..]);
    if let Some(fixture) = &fixture {
        run.envs(fixture.vars());
    }
    let status = run
        .status()
        .with_context(|| format!("running {}", command[0].to_string_lossy()))?;
    drop(fixture);
    std::process::exit(status.code().unwrap_or(1));
}

/// Serve the fixture until stdin closes, having written what it names in the environment on
/// stdout as `NAME=value` lines, then `ready`.
fn serve_fixture() -> anyhow::Result<()> {
    use std::io::{Read as _, Write as _};
    let fixture = Fixture::start()?;
    let mut stdout = std::io::stdout().lock();
    for (name, value) in fixture.vars() {
        writeln!(stdout, "{name}={}", value.to_string_lossy())?;
    }
    writeln!(stdout, "ready")?;
    stdout.flush()?;
    drop(stdout);
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
    Ok(())
}

/// `test` with arguments other than `--no-run`: the sign-in tests, or cargo test, against the
/// fixture where they name virtx; every suite without any.
fn test(args: Vec<OsString>) -> anyhow::Result<()> {
    if let Some(sign_in) = sign_in_args(&args) {
        let fixture = Fixture::start()?;
        return run_target(sign_in, true, &fixture.vars());
    }
    match args.as_slice() {
        [] => test_all(),
        [abin] if abin == "abin" => abin::test(false),
        [abin, locked] if abin == "abin" && locked == "--locked" => abin::test(true),
        // virtx-rs's tests are against the fixture too.
        _ if args.iter().any(|arg| arg == "virtx") => {
            let fixture = Fixture::start()?;
            run_target(args, true, &fixture.vars())
        }
        _ => run_target(args, true, &[]),
    }
}

/// Set where abin is put in place built already, as CI hands it on from the job that built it:
/// neither `test --no-run` nor the fixture builds it then.
const ABIN_BUILT: &str = "XTASK_ABIN_BUILT";

/// Set where `cargo xtask test --no-run` has run, as CI's compile step has: `test` then fails if
/// cargo compiles anything during it.
const TESTS_COMPILED: &str = "XTASK_TESTS_COMPILED";

/// The units cargo compiled since `since`, by their directories' names (`<crate>-<hash>`): those
/// under a profile's `.fingerprint`, this host's or a target's, with a file written since. A
/// fresh unit's are left as they were.
fn compiled_since(since: std::time::SystemTime) -> Vec<String> {
    let dirs = |path: &Path| -> Vec<PathBuf> {
        fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect()
    };
    let target = target_path();
    let profiles = dirs(&target)
        .into_iter()
        .flat_map(|dir| [vec![dir.clone()], dirs(&dir)].concat());
    let mut compiled: Vec<String> = profiles
        .flat_map(|profile| dirs(&profile.join(".fingerprint")))
        .filter(|unit| {
            dirs(unit).iter().any(|file| {
                fs::metadata(file)
                    .and_then(|meta| meta.modified())
                    .is_ok_and(|modified| modified >= since)
            })
        })
        .filter_map(|unit| Some(unit.file_name()?.to_string_lossy().into_owned()))
        .collect();
    compiled.sort();
    compiled
}

/// `libvirtx_core` in `dev`, as virtx-rs's tests and the bindings' installs build it.
fn build_test_library() -> anyhow::Result<()> {
    cargo_in_root(
        &["build", "-p", LIBRARY_PACKAGE],
        "the library the packages' tests open",
    )
}

/// Each binding's install: its directory and its command, a no-op once done.
const INSTALLS: &[(&str, &[&str])] = &[
    ("virtx-py", &["uv", "sync"]),
    ("virtx-node", &[NPM, "install", "--no-audit", "--no-fund"]),
];

/// Install the packages of the binding in `dir`, if it is one.
fn install_binding(dir: &str) -> anyhow::Result<()> {
    for (_, argv) in INSTALLS.iter().filter(|install| install.0 == dir) {
        let dir = root_path().join(dir);
        eprintln!("xtask: {} in {}", argv.join(" "), dir.display());
        let status = Command::new(argv[0])
            .args(&argv[1..])
            .current_dir(&dir)
            .status()
            .with_context(|| format!("running {}", argv[0]))?;
        ensure!(status.success(), "`{}` failed", argv.join(" "));
    }
    Ok(())
}

/// The crates that link libkrun, compiled by one cargo: libkrun's cdylib name carries no feature
/// hash, so a cargo per crate would rebuild libkrun before each.
const MACHINE_CRATES: &[&str] = &["virtx-uvm", "virtx-server-stdio", "virtx-server-tcp"];

/// The cargo arguments that name [`MACHINE_CRATES`].
fn machine_crates_args() -> Vec<&'static str> {
    MACHINE_CRATES
        .iter()
        .flat_map(|name| ["-p", name])
        .collect()
}

/// The tests of the `virtx` command's signing in, `virtx-cli`'s though they are `virtx-core`'s:
/// those against the fixture's provider are marked ignored, for the crate's own run to leave out.
const SIGN_IN_TESTS: &[&str] = &[
    "cargo",
    "test",
    "-p",
    "virtx-core",
    "--lib",
    "--",
    "cli::sign_in",
    "--include-ignored",
];

/// `args` that name `-p virtx-cli`, as the sign-in tests' cargo arguments: the rest of `args`
/// passed on, and a test named after `--` taking the place of the `cli::sign_in` filter.
fn sign_in_args(args: &[OsString]) -> Option<Vec<OsString>> {
    let at = args
        .windows(2)
        .position(|pair| pair[0] == "-p" && pair[1] == "virtx-cli")?;
    let rest: Vec<&OsString> = args[..at].iter().chain(&args[at + 2..]).collect();
    let split = rest
        .iter()
        .position(|arg| *arg == "--")
        .unwrap_or(rest.len());
    let (cargo_args, test_args) = (&rest[..split], rest.get(split + 1..).unwrap_or_default());
    let named = test_args
        .iter()
        .any(|arg| !arg.to_string_lossy().starts_with('-'));
    let ours = &SIGN_IN_TESTS[2..];
    let ours_split = ours
        .iter()
        .position(|arg| *arg == "--")
        .unwrap_or(ours.len());
    let mut sign_in: Vec<OsString> = ours[..ours_split].iter().map(OsString::from).collect();
    sign_in.extend(cargo_args.iter().map(|arg| (*arg).clone()));
    sign_in.push("--".into());
    sign_in.extend(
        ours[ours_split + 1..]
            .iter()
            .filter(|arg| !(named && !arg.starts_with('-')))
            .map(OsString::from),
    );
    sign_in.extend(test_args.iter().map(|arg| (*arg).clone()));
    Some(sign_in)
}

/// Each package's tests, the commands run in its directory against the fixture: virtx-rs's with
/// cargo, over the library embedded and then opened, virtx-cli's with cargo, virtx-py's with
/// pytest, and virtx-node's with Node's own runner; the bindings with what [`INSTALLS`] installs.
const PACKAGES: &[(&str, &str, &[&[&str]])] = &[
    (
        "virtx-rs",
        ".",
        &[
            &["cargo", "test", "-p", "virtx"],
            &["cargo", "test", "-p", "virtx", "--no-default-features"],
        ],
    ),
    ("virtx-cli", ".", &[SIGN_IN_TESTS]),
    ("virtx-py", "virtx-py", &[&["uv", "run", "pytest"]]),
    ("virtx-node", "virtx-node", &[&[NPM, "test"]]),
];

/// How a suite of `test_all` ended.
enum Outcome {
    Passed,
    Failed(String),
    Skipped(String),
}

/// The servers the fixture serves, as it builds them.
fn fixture_servers() -> Options {
    Options {
        components: SERVERS.iter().map(|(component, _, _)| *component).collect(),
        prefix: None,
        debug: false,
        target: None,
        locked: false,
    }
}

/// Everything [`test_all`] compiles and installs, the same way, and nothing run: the crates'
/// tests, those of [`MACHINE_CRATES`] by one cargo, the agent's on Linux, the fixture's servers
/// and abin (unless `XTASK_ABIN_BUILT` says abin comes built), the packages' cargo tests, the
/// library the packages open, and the bindings' packages. It takes no guest kernel, so CI does it
/// while the kernel is still being built elsewhere.
fn compile_tests() -> anyhow::Result<()> {
    if let Some(why) = servers_unready()? {
        bail!("{why} -- `cargo xtask init` readies the servers");
    }
    cargo_in_root(
        &["test", "--no-run", "-p", CLIENT_PACKAGE],
        &format!("the tests of {CLIENT_PACKAGE}"),
    )?;
    cargo_in_root(
        &[&["test", "--no-run"][..], &machine_crates_args()].concat(),
        &format!("the tests of {}", MACHINE_CRATES.join(", ")),
    )?;
    // On Linux alone, as `test` runs them.
    if cfg!(target_os = "linux") {
        eprintln!("xtask: the tests of {GUEST_PACKAGE}");
        let status = guest_cargo()
            .args(["test", "--no-run"])
            .status()
            .context("running cargo")?;
        ensure!(
            status.success(),
            "the tests of {GUEST_PACKAGE} failed to build"
        );
    }
    let servers = fixture_servers();
    compile_servers(&servers)?;
    if env::var_os(ABIN_BUILT).is_none() {
        abin::build(&servers)?;
    }
    for (name, _, commands) in PACKAGES {
        for argv in commands
            .iter()
            .filter(|argv| argv[..2] == ["cargo", "test"])
        {
            let mut args = vec!["test", "--no-run"];
            args.extend(&argv[2..]);
            cargo_in_root(&args, &format!("the tests of {name}"))?;
        }
    }
    build_test_library()?;
    for (dir, argv, ..) in INSTALLS {
        // As the bindings' lint is: left out, saying so, but under CI.
        if !on_path(argv[0]) && env::var_os("CI").is_none() {
            eprintln!("xtask: {dir}'s packages left out: no {} on PATH", argv[0]);
            continue;
        }
        install_binding(dir)?;
    }
    eprintln!("xtask: compiled, nothing run");
    Ok(())
}

/// Every suite: the crates' own tests, then the packages' against one fixture, each run whatever
/// came before, and how each ended. The servers' suites and the packages' are skipped until the
/// servers can be built here.
fn test_all() -> anyhow::Result<()> {
    let mut outcomes: Vec<(&str, Outcome)> = Vec::new();

    let unready = match servers_unready()? {
        Some(why) => Some(format!("{why} -- `cargo xtask init` readies them")),
        None if kernel_library().is_err() => {
            Some("no guest kernel -- `cargo xtask build kernel` builds it".to_owned())
        }
        None => None,
    };
    let client = match run_target(vec!["-p".into(), CLIENT_PACKAGE.into()], true, &[]) {
        Ok(()) => Outcome::Passed,
        Err(e) => Outcome::Failed(format!("{e:#}")),
    };
    outcomes.push((CLIENT_PACKAGE, client));
    let machine_tests = match &unready {
        Some(why) => Err(Outcome::Skipped(why.clone())),
        None => {
            let args: Vec<OsString> = machine_crates_args().into_iter().map(Into::into).collect();
            compile_targets(&args, true).map_err(|e| Outcome::Failed(format!("{e:#}")))
        }
    };
    for &name in MACHINE_CRATES {
        let outcome = match &machine_tests {
            Err(Outcome::Skipped(why)) => Outcome::Skipped(why.clone()),
            Err(Outcome::Failed(why)) => Outcome::Failed(why.clone()),
            Err(Outcome::Passed) => unreachable!("the tests compiled"),
            Ok(targets) => {
                let ours: Vec<(PathBuf, PathBuf)> = (targets.iter())
                    .filter(|(_, manifest_dir)| manifest_dir.ends_with(name))
                    .cloned()
                    .collect();
                match run_tests(&ours, &[], &[]) {
                    Ok(()) if ours.is_empty() => Outcome::Failed("cargo built no tests".into()),
                    Ok(()) => Outcome::Passed,
                    Err(e) => Outcome::Failed(format!("{e:#}")),
                }
            }
        };
        outcomes.push((name, outcome));
    }
    outcomes.push((GUEST_PACKAGE, guest_tests()));

    let fixture = match &unready {
        Some(why) => Err(Outcome::Skipped(why.clone())),
        None => build_test_library()
            .and_then(|()| Fixture::start())
            .map_err(|e| Outcome::Failed(format!("the fixture: {e:#}"))),
    };
    for (name, dir, commands) in PACKAGES {
        let outcome = match &fixture {
            Err(Outcome::Skipped(why)) => Outcome::Skipped(why.clone()),
            Err(Outcome::Failed(why)) => Outcome::Failed(why.clone()),
            Err(Outcome::Passed) => unreachable!("the fixture started"),
            Ok(fixture) => match install_binding(dir) {
                Err(e) => Outcome::Failed(format!("installing its packages: {e:#}")),
                Ok(()) => {
                    let mut outcome = Outcome::Passed;
                    for argv in *commands {
                        let mut command = Command::new(argv[0]);
                        command
                            .args(&argv[1..])
                            .envs(fixture.vars())
                            .current_dir(root_path().join(dir));
                        let ran = command.status();
                        let why = match ran {
                            Ok(status) if status.success() => continue,
                            Ok(status) => format!("`{}` {status}", argv.join(" ")),
                            Err(e) => format!("`{}` did not run: {e}", argv.join(" ")),
                        };
                        outcome = Outcome::Failed(why);
                        break;
                    }
                    outcome
                }
            },
        };
        outcomes.push((name, outcome));
    }
    drop(fixture);

    eprintln!();
    for (name, outcome) in &outcomes {
        match outcome {
            Outcome::Passed => eprintln!("xtask: {name:<20} ok"),
            Outcome::Failed(why) => eprintln!("xtask: {name:<20} FAILED: {why}"),
            Outcome::Skipped(why) => eprintln!("xtask: {name:<20} skipped: {why}"),
        }
    }
    let failures = outcomes
        .iter()
        .filter(|(_, outcome)| matches!(outcome, Outcome::Failed(_)))
        .count();
    ensure!(failures == 0, "{failures} suites failed");
    Ok(())
}

/// The servers, built and signed, for tests to run against: `virtx-stdio` for each to spawn,
/// and `virtx-server-tcp` served on the loopback, over a config and a home made for it under a
/// directory of their own. The server is stopped, and the directory removed, when this drops.
struct Fixture {
    process: std::process::Child,
    stdio: PathBuf,
    url: String,
    /// An ID token its provider signed for [`FIXTURE_USER`], one for each member of
    /// [`FIXTURE_PROJECTS`] as JSON, and ones the server refuses, as JSON too.
    token: String,
    users: String,
    refused: String,
    scratch: PathBuf,
}

impl Fixture {
    fn start() -> anyhow::Result<Fixture> {
        if let Some(why) = servers_unready()? {
            bail!("{why} -- `cargo xtask init` readies the servers");
        }
        kernel_library().context("no guest kernel -- `cargo xtask build kernel` builds it")?;
        let options = fixture_servers();
        build_servers(&options)?;
        // The programs as they stand, for the tests that make a sandbox with them -- unless
        // `XTASK_ABIN_BUILT` says the ones there were built from this tree already (CI hands
        // them on from the job that built them).
        let abin = options.out().join("abin");
        if env::var_os(ABIN_BUILT).is_some() && abin.is_dir() {
            eprintln!("xtask: abin as built already, in {}", abin.display());
        } else {
            abin::build(&options)?;
        }
        let built = |name: &str| {
            options
                .out()
                .join(format!("{name}{}", env::consts::EXE_SUFFIX))
        };

        let scratch = env::temp_dir().join(format!("virtx-fixture-{}", std::process::id()));
        if scratch.exists() {
            fs::remove_dir_all(&scratch)
                .with_context(|| format!("emptying {}", scratch.display()))?;
        }
        let home = scratch.join("home");
        fs::create_dir_all(&home).with_context(|| format!("creating {}", home.display()))?;
        let provider = FixtureProvider::serve()?;
        let config = serde_json::json!({
            "listen": "127.0.0.1:0",
            "oidc": { "issuer": provider.issuer, "client_id": FIXTURE_CLIENT },
            "private_issuers": [provider.issuer.trim_start_matches("http://")],
        });
        let config_path = scratch.join("config.json");
        fs::write(&config_path, config.to_string())
            .with_context(|| format!("writing {}", config_path.display()))?;

        let tcp = built("virtx-server-tcp");
        let mut process = Command::new(&tcp)
            .arg("serve")
            .arg("--config")
            .arg(&config_path)
            .env("VIRTX_HOME", &home)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {}", tcp.display()))?;
        // It says where it listens first; the rest, its machines' consoles among it, is read
        // only so that it never blocks.
        let stderr = process.stderr.take().expect("piped");
        let mut lines = std::io::BufRead::lines(std::io::BufReader::new(stderr));
        let mut fixture = Fixture {
            process,
            stdio: built("virtx-stdio"),
            url: String::new(),
            token: provider.token(FIXTURE_USER, DAY)?,
            users: provider.users()?,
            refused: provider.refused()?,
            scratch,
        };
        let line = lines
            .next()
            .context("virtx-server-tcp ended before it served")?
            .context("reading what virtx-server-tcp said")?;
        fixture.url = line
            .strip_prefix("serving at ")
            .with_context(|| format!("virtx-server-tcp said {line:?}, not where it serves"))?
            .to_owned();
        std::thread::spawn(move || lines.for_each(drop));
        for (name, members) in FIXTURE_PROJECTS {
            let (owner, others) = members.split_first().expect("a project has a member");
            let token = provider.token(owner, DAY)?;
            let project = serde_json::json!({ "name": name });
            fixture.send(&token, "POST", "/projects/", &project)?;
            for member in others {
                let path = format!("/projects/{name}/members/{}", fixture_email(member));
                let role = serde_json::json!({ "role": "owner" });
                fixture.send(&token, "PUT", &path, &role)?;
            }
        }
        eprintln!(
            "xtask: the fixture is served at {}, over {}",
            fixture.url,
            home.display()
        );
        Ok(fixture)
    }

    /// `method` sent to `path` on its `virtx-server-tcp` with `body`, as the user `token` is:
    /// refused unless the server answers `2xx`. Plain HTTP/1.1, as its provider is served.
    fn send(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: &serde_json::Value,
    ) -> anyhow::Result<()> {
        use std::io::{Read as _, Write as _};

        let address = self.url.trim_start_matches("http://").trim_end_matches('/');
        let mut stream = std::net::TcpStream::connect(address)
            .with_context(|| format!("reaching virtx-server-tcp at {address}"))?;
        let body = body.to_string();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n\
             {body}",
            body.len()
        )?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer)?;
        let status = answer.lines().next().unwrap_or_default();
        ensure!(
            status
                .split(' ')
                .nth(1)
                .is_some_and(|code| code.starts_with('2')),
            "{method} {path}: virtx-server-tcp answered {status:?}"
        );
        Ok(())
    }

    /// What it names to a command in its environment: the home both servers keep, where
    /// `virtx-stdio` is, and how to reach `virtx-server-tcp`.
    fn vars(&self) -> Vec<(&'static str, OsString)> {
        vec![
            ("VIRTX_HOME", self.scratch.join("home").into()),
            ("VIRTX_TEST_STDIO", self.stdio.clone().into()),
            ("VIRTX_TEST_URL", self.url.clone().into()),
            ("VIRTX_TEST_TOKEN", self.token.clone().into()),
            ("VIRTX_TEST_PROJECT", FIXTURE_PROJECT.into()),
            ("VIRTX_TEST_USERS", self.users.clone().into()),
            ("VIRTX_TEST_REFUSED", self.refused.clone().into()),
        ]
    }
}

impl Drop for Fixture {
    /// Stop it as `ctrl-c` would, so that it ends its sandboxes' machines, and kill it if it
    /// has not ended a while later.
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = Command::new("kill")
            .args(["-INT", &self.process.id().to_string()])
            .status();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while matches!(self.process.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = fs::remove_dir_all(&self.scratch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign_in(args: &[&str]) -> Option<Vec<String>> {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        sign_in_args(&args).map(|args| {
            args.iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect()
        })
    }

    #[test]
    fn windows_powershell_does_not_inherit_powershell_7_s_module_path() {
        let ps = windows_powershell();
        let changed: Vec<_> = ps.get_envs().collect();
        assert_eq!(changed, [("PSModulePath".as_ref(), None)]);
    }

    #[test]
    fn virtx_cli_s_tests_are_virtx_core_s_sign_in_tests_with_the_rest_passed_on() {
        let ours = [
            "-p",
            "virtx-core",
            "--lib",
            "--",
            "cli::sign_in",
            "--include-ignored",
        ];
        assert_eq!(sign_in(&["-p", "virtx-cli"]).unwrap(), ours);
        assert_eq!(
            sign_in(&["-p", "virtx-cli", "--", "--nocapture"]).unwrap(),
            [&ours[..], &["--nocapture"]].concat()
        );
        assert_eq!(
            sign_in(&["--release", "-p", "virtx-cli", "--", "signing_in"]).unwrap(),
            [
                "-p",
                "virtx-core",
                "--lib",
                "--release",
                "--",
                "--include-ignored",
                "signing_in"
            ]
        );
        assert_eq!(sign_in(&["-p", "virtx"]), None);
    }

    #[test]
    fn init_moves_a_clean_detached_submodule_from_an_old_pin_and_leaves_local_work_alone() {
        let root = env::temp_dir().join(format!("virtx-submodule-pin-{}", std::process::id()));
        let tree = root.join("dep");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&tree).unwrap();
        for dir in [&root, &tree] {
            git(dir, &["init", "--quiet"]).unwrap();
            git(dir, &["config", "user.name", "Test"]).unwrap();
            git(dir, &["config", "user.email", "test@example.invalid"]).unwrap();
            git(dir, &["config", "commit.gpgSign", "false"]).unwrap();
            git(dir, &["config", "core.hooksPath", "/dev/null"]).unwrap();
        }
        fs::write(
            root.join(".gitmodules"),
            "[submodule \"dep\"]\npath = dep\nurl = ./dep\n",
        )
        .unwrap();
        fs::write(tree.join(".gitignore"), "/generated\n").unwrap();
        for version in ["one", "two"] {
            if version == "two" {
                fs::write(tree.join("generated"), "new").unwrap();
                git(&tree, &["add", "-f", "generated"]).unwrap();
            }
            fs::write(tree.join("version"), version).unwrap();
            git(&tree, &["add", ".gitignore", "version"]).unwrap();
            git(&tree, &["commit", "-qm", version]).unwrap();
            git(&root, &["add", ".gitmodules", "dep"]).unwrap();
            git(&root, &["commit", "-qm", version]).unwrap();
        }
        let paths = ["dep".to_owned()];
        let version = || fs::read_to_string(tree.join("version")).unwrap();
        git(&tree, &["checkout", "-qb", "work", "HEAD^"]).unwrap();
        checkout_submodules(&root, &paths, false).unwrap();
        assert_eq!(version(), "one");

        git(&tree, &["checkout", "--detach"]).unwrap();
        fs::write(tree.join("version"), "edited").unwrap();
        checkout_submodules(&root, &paths, false).unwrap();
        assert_eq!(version(), "edited");

        git(&tree, &["commit", "-qam", "local"]).unwrap();
        checkout_submodules(&root, &paths, false).unwrap();
        assert_eq!(version(), "edited");

        git(&tree, &["checkout", "--detach", "work"]).unwrap();
        let generated = tree.join("generated");
        fs::write(&generated, "private").unwrap();
        checkout_submodules(&root, &paths, false).unwrap();
        assert_eq!(fs::read_to_string(&generated).unwrap(), "private");
        assert_eq!(version(), "one");

        fs::remove_file(generated).unwrap();
        checkout_submodules(&root, &paths, false).unwrap();
        assert_eq!(version(), "two");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_submodule_is_taken_from_the_url_in_gitmodules_and_git_config_is_left_as_it_is() {
        let root = env::temp_dir().join(format!("virtx-submodule-urls-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "--quiet"]).unwrap();
        let listed: String = ["moved", "cloned", "left", "same", "new"]
            .map(|name| {
                format!("[submodule \"{name}\"]\n\tpath = sub/{name}\n\turl = https://new/{name}\n")
            })
            .concat();
        fs::write(root.join(".gitmodules"), listed).unwrap();
        for (name, url) in [
            ("moved", "https://old/moved"),
            ("cloned", "https://old/cloned"),
            ("left", "https://old/left"),
            ("same", "https://new/same"),
        ] {
            git(&root, &["config", &format!("submodule.{name}.url"), url]).unwrap();
        }
        let cloned = root.join("sub/cloned");
        fs::create_dir_all(&cloned).unwrap();
        git(&cloned, &["init", "--quiet"]).unwrap();
        git(&cloned, &["remote", "add", "origin", "https://old/cloned"]).unwrap();
        // `left` has a git directory, whose `core.worktree` names a tree that is gone, as git leaves
        // one once the tree is removed.
        let left = root.join(".git/modules/left");
        git(
            &root,
            &["init", "--quiet", "--bare", left.to_str().unwrap()],
        )
        .unwrap();
        let left = left.join("config");
        let left = left.to_str().unwrap();
        for (key, value) in [
            ("core.bare", "false"),
            ("core.worktree", "../../../sub/left"),
            ("remote.origin.url", "https://old/left"),
        ] {
            git(&root, &["config", "--file", left, key, value]).unwrap();
        }
        let config = fs::read(root.join(".git/config")).unwrap();

        let options = submodule_urls(&root, &["sub/moved", "sub/same", "sub/new"]).unwrap();
        assert_eq!(options, ["-c", "submodule.moved.url=https://new/moved"]);
        let origin = |dir: &Path, options: &[&str]| {
            configured(dir, options, "remote.origin.url")
                .unwrap()
                .unwrap()
        };
        assert_eq!(origin(&cloned, &[]), "https://old/cloned");

        let options = submodule_urls(&root, &["sub/cloned"]).unwrap();
        assert_eq!(options, ["-c", "submodule.cloned.url=https://new/cloned"]);
        assert_eq!(origin(&cloned, &[]), "https://new/cloned");

        let options = submodule_urls(&root, &["sub/left"]).unwrap();
        assert_eq!(options, ["-c", "submodule.left.url=https://new/left"]);
        assert_eq!(origin(&root, &["--file", left]), "https://new/left");

        assert_eq!(fs::read(root.join(".git/config")).unwrap(), config);
        fs::remove_dir_all(&root).unwrap();
    }
}
