use std::{env, fs, process::Command};

#[test]
fn a_shared_xtask_installs_the_kernel_of_the_checkout_it_runs_in() {
    let dir = env::temp_dir().join(format!("virtx-xtask-{}", std::process::id()));
    let target = dir.join("target");
    let release = target.join("release");
    fs::create_dir_all(&release).unwrap();
    let server = format!("virtx-stdio{}", env::consts::EXE_SUFFIX);
    fs::write(release.join(server), []).unwrap();
    let kernel = if cfg!(windows) {
        "libkrunfw.dll"
    } else if cfg!(target_os = "macos") {
        "libkrunfw.6.dylib"
    } else {
        "libkrunfw.so.6"
    };
    for name in ["one", "two"] {
        let root = dir.join(name);
        fs::create_dir_all(root.join("xtask/src")).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = ['xtask']").unwrap();
        fs::write(
            root.join("xtask/Cargo.toml"),
            "[package]\nname = 'xtask'\nversion = '0.1.0'",
        )
        .unwrap();
        fs::write(root.join("xtask/src/main.rs"), "fn main() {}").unwrap();
        fs::create_dir_all(root.join("build/krunfw")).unwrap();
        fs::write(root.join("build/krunfw").join(kernel), name).unwrap();

        let mut install = Command::new(env!("CARGO_BIN_EXE_xtask"));
        install
            .current_dir(root.join("xtask/src"))
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env("VIRTX_HOME", root.join("home"));
        if name == "one" {
            install.env("CARGO_TARGET_DIR", &target);
        } else {
            fs::create_dir_all(root.join(".cargo")).unwrap();
            fs::write(
                root.join(".cargo/config.toml"),
                "[build]\ntarget-dir = '../target'",
            )
            .unwrap();
            install.env_remove("CARGO_TARGET_DIR");
        }
        assert!(install.arg("install").status().unwrap().success());
        assert_eq!(
            fs::read_to_string(root.join("home/bin").join(kernel)).unwrap(),
            name
        );
    }
    fs::remove_dir_all(dir).unwrap();
}
