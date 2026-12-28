//! `browser`: vercel-labs/agent-browser, driving the Chromium installed with it.
//!
//! Started by a caller, this runs agent-browser with its arguments, naming this program as the
//! browser to launch. Started by agent-browser as that browser, it runs Chromium with the
//! libraries and fonts installed for it, which nothing else agent-browser starts is given.
//! `build.rs` says what is installed and why.

use std::{
    env,
    ffi::OsString,
    fs,
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime},
};

/// Set for agent-browser, and so for the browser it launches: that this program is started as
/// the browser.
const AS_BROWSER: &str = "VIRTX_BROWSER_AS_BROWSER";

fn main() {
    let me = env::current_exe().expect("/proc/self/exe names this program");
    // What `build.rs` installs, in `.browser/` beside this program.
    let home = me.with_file_name(".browser");
    let mut command;
    if env::var_os(AS_BROWSER).is_some() {
        command = Command::new(home.join("chromium/chromium"));
        command
            .env_remove(AS_BROWSER)
            // In place of the image's own: Chromium's libraries are glibc's, built together.
            .env("LD_LIBRARY_PATH", home.join("lib"))
            .env("FONTCONFIG_FILE", home.join("fonts/fonts.conf"));
    } else {
        command = Command::new(home.join("agent-browser"));
        if env::var_os("AGENT_BROWSER_EXECUTABLE_PATH").is_none() {
            command
                .env("AGENT_BROWSER_EXECUTABLE_PATH", &me)
                .env(AS_BROWSER, "1");
        }
        if env::var_os("AGENT_BROWSER_SKILLS_DIR").is_none() {
            command.env("AGENT_BROWSER_SKILLS_DIR", home.join("skill-data"));
        }
        // The check compares Chrome's version with Google's release blog, over a network a
        // sandbox may not have, about a Chromium that is pinned here.
        if env::var_os("AGENT_BROWSER_NO_VERSION_CHECK").is_none() {
            command.env("AGENT_BROWSER_NO_VERSION_CHECK", "1");
        }
        // Named, so that where a session's `.pid` is is known here.
        let sockets = env::var_os("AGENT_BROWSER_SOCKET_DIR")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| Path::new(&home).join(".agent-browser")));
        if let Some(sockets) = sockets {
            command.env("AGENT_BROWSER_SOCKET_DIR", &sockets);
            let args: Vec<OsString> = env::args_os().skip(1).collect();
            // A namespace's `.pid` is in `namespaces/<namespace>/run/`, not looked in here: with
            // one, no warning, rather than one about a session the command does not use.
            if !namespaced(&args, env::var("AGENT_BROWSER_NAMESPACE").ok())
                && let Some(session) = session(&args, env::var("AGENT_BROWSER_SESSION").ok())
                && gone(&sockets.join(format!("{session}.pid")))
            {
                eprintln!(
                    "browser: the browser of session {session} has ended, with the machine \
                     parked or on its own: its pages, tabs, cookies and refs are gone, and \
                     `browser open` starts it again"
                );
            }
        }
    }
    let error = command.args(env::args_os().skip(1)).exec();
    eprintln!(
        "browser: running {}: {error}",
        command.get_program().to_string_lossy()
    );
    std::process::exit(127);
}

/// The session agent-browser runs for `args`, with `variable` as `AGENT_BROWSER_SESSION`: the
/// last `--session <name>` before any `--`, else the variable, else `default`; none for a name
/// agent-browser refuses, as it then runs no session. A `session` in its config file is not read,
/// nor are its other flags: one that takes a value, such as `--profile`, takes the argument after
/// it as that value, where this reads a `--session` there as the flag and a `--` as the end. A
/// command agent-browser answers with no session, such as `skills` or `--version`, still gets
/// one here.
fn session(args: &[OsString], variable: Option<String>) -> Option<String> {
    let mut named = None;
    let mut args = args.iter().map(|arg| arg.to_string_lossy());
    while let Some(arg) = args.next() {
        match arg.as_ref() {
            "--" => break,
            "--session" => named = args.next().map(|name| name.into_owned()).or(named),
            _ => {}
        }
    }
    let name = named.or(variable).unwrap_or_else(|| "default".into());
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_');
    valid.then_some(name)
}

/// Whether agent-browser runs `args` in a namespace, with `variable` as `AGENT_BROWSER_NAMESPACE`:
/// the last `--namespace <name>` before any `--`, else the variable, not empty. A `namespace` in
/// its config file is not read.
fn namespaced(args: &[OsString], variable: Option<String>) -> bool {
    let mut named = None;
    let mut args = args.iter().map(|arg| arg.to_string_lossy());
    while let Some(arg) = args.next() {
        match arg.as_ref() {
            "--" => break,
            "--namespace" => named = args.next().map(|name| name.into_owned()).or(named),
            _ => {}
        }
    }
    named.or(variable).is_some_and(|name| !name.is_empty())
}

/// Whether the daemon `pid` names is gone, though the file is still there: written before the
/// machine last booted, as a parked machine boots again with none of its processes, or naming a
/// process that is not running.
fn gone(pid: &Path) -> bool {
    let Ok(written) = fs::metadata(pid).and_then(|about| about.modified()) else {
        return false;
    };
    let booted = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|uptime| uptime.split_whitespace().next()?.parse::<f64>().ok())
        .and_then(|up| SystemTime::now().checked_sub(Duration::from_secs_f64(up)));
    let running = fs::read_to_string(pid)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists());
    booted.is_some_and(|booted| written < booted) || !running
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn with_no_flag_and_no_variable_the_session_is_default() {
        assert_eq!(
            session(&args(&["open", "https://example.com"]), None).as_deref(),
            Some("default")
        );
        assert_eq!(session(&args(&[]), None).as_deref(), Some("default"));
    }

    #[test]
    fn the_session_flag_names_the_next_argument_before_or_after_the_command() {
        assert_eq!(
            session(&args(&["--session", "work", "open"]), None).as_deref(),
            Some("work")
        );
        assert_eq!(
            session(&args(&["open", "--session", "work"]), None).as_deref(),
            Some("work")
        );
    }

    #[test]
    fn the_last_session_flag_with_a_name_wins() {
        assert_eq!(
            session(&args(&["--session", "a", "--session", "b", "open"]), None).as_deref(),
            Some("b")
        );
        assert_eq!(
            session(&args(&["--session", "a", "open", "--session"]), None).as_deref(),
            Some("a")
        );
    }

    #[test]
    fn the_variable_names_the_session_the_flag_does_not() {
        let variable = || Some("from-variable".to_owned());
        assert_eq!(
            session(&args(&["open"]), variable()).as_deref(),
            Some("from-variable")
        );
        assert_eq!(
            session(&args(&["--session", "work", "open"]), variable()).as_deref(),
            Some("work")
        );
    }

    #[test]
    fn a_session_flag_with_an_equals_sign_names_nothing() {
        assert_eq!(
            session(&args(&["open", "--session=work"]), None).as_deref(),
            Some("default")
        );
        assert_eq!(
            session(
                &args(&["open", "--session="]),
                Some("from-variable".to_owned())
            )
            .as_deref(),
            Some("from-variable")
        );
    }

    #[test]
    fn a_session_flag_with_an_equals_sign_keeps_the_name_before_it() {
        assert_eq!(
            session(&args(&["--session", "first", "--session=second"]), None).as_deref(),
            Some("first")
        );
    }

    #[test]
    fn a_session_flag_after_an_equals_sign_still_names_the_session() {
        assert_eq!(
            session(&args(&["--session=first", "--session", "second"]), None).as_deref(),
            Some("second")
        );
    }

    #[test]
    fn session_flags_with_only_equals_signs_leave_the_default() {
        assert_eq!(
            session(&args(&["--session=first", "--session=second"]), None).as_deref(),
            Some("default")
        );
    }

    #[test]
    fn an_equals_sign_with_no_name_leaves_the_default() {
        assert_eq!(
            session(&args(&["--session="]), None).as_deref(),
            Some("default")
        );
    }

    #[test]
    fn a_session_flag_after_a_double_dash_names_nothing() {
        assert_eq!(
            session(&args(&["eval", "--", "--session", "work"]), None).as_deref(),
            Some("default")
        );
    }

    #[test]
    fn a_name_agent_browser_refuses_is_no_session() {
        assert_eq!(session(&args(&["open"]), Some(String::new())), None);
        assert_eq!(
            session(&args(&["--session", "../work", "open"]), None),
            None
        );
        assert_eq!(
            session(
                &args(&["--session", "../work", "open"]),
                Some("from-variable".to_owned())
            ),
            None
        );
        assert_eq!(session(&args(&["--session", "a b", "open"]), None), None);
        assert_eq!(
            session(&args(&["--session", "café-東京_7", "open"]), None).as_deref(),
            Some("café-東京_7")
        );
    }

    #[test]
    fn a_namespace_flag_or_variable_is_a_namespace() {
        assert!(!namespaced(&args(&["open"]), None));
        assert!(namespaced(&args(&["--namespace", "ns", "open"]), None));
        assert!(namespaced(&args(&["open", "--namespace", "ns"]), None));
        assert!(namespaced(&args(&["open"]), Some("ns".to_owned())));
        assert!(namespaced(
            &args(&["--namespace", "ns", "open", "--namespace"]),
            None
        ));
    }

    #[test]
    fn an_empty_name_a_flag_with_no_name_or_one_after_a_double_dash_is_no_namespace() {
        assert!(!namespaced(&args(&["open"]), Some(String::new())));
        assert!(!namespaced(&args(&["--namespace", "", "open"]), None));
        assert!(!namespaced(
            &args(&["--namespace", "", "open"]),
            Some("ns".to_owned())
        ));
        assert!(!namespaced(&args(&["open", "--namespace"]), None));
        assert!(!namespaced(
            &args(&["eval", "--", "--namespace", "ns"]),
            None
        ));
    }

    // `gone` reads `/proc`, so these run where there is one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pid_file_that_does_not_exist_is_not_gone() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!gone(&dir.path().join("default.pid")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_fresh_pid_file_naming_a_running_process_is_not_gone() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("default.pid");
        fs::write(&pid, std::process::id().to_string()).unwrap();
        assert!(!gone(&pid));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_fresh_pid_file_naming_no_running_process_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("default.pid");
        // Above any `pid_max` Linux allows, so no process has it.
        fs::write(&pid, u32::MAX.to_string()).unwrap();
        assert!(gone(&pid));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pid_file_that_is_not_a_number_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("default.pid");
        fs::write(&pid, "not a pid").unwrap();
        assert!(gone(&pid));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pid_file_written_before_boot_is_gone_even_if_its_process_runs() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("default.pid");
        fs::write(&pid, std::process::id().to_string()).unwrap();
        fs::File::options()
            .write(true)
            .open(&pid)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        assert!(gone(&pid));
    }
}
