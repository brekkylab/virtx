//! Images and their jobs, and processes in sandboxes, against the fixture's `virtx-stdio`.

use std::{env, future, pin::Pin};

use futures_core::Stream;
use virtx::{
    ImageJobEnd, ImageJobEntry, ImageJobKind, ImageName, Recipe, RegistryAuth, RemoteSource,
    SandboxCreateArgs, SandboxExecArgs, SandboxExecItem, SandboxJobEnd, SandboxJobEndReason,
    SandboxJobEntry, SandboxResizeArgs, SandboxState, Source, Step,
};

mod common;

use common::ALPINE;

#[test]
fn a_process_run_in_a_sandbox_is_read_from_its_log() {
    let client = common::client();
    common::alpine(&client);
    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new(ALPINE))
        .wait()
        .unwrap();
    assert_eq!(
        client.get_sandbox(sandbox.id()).wait().unwrap().id(),
        sandbox.id()
    );
    let again = client.sandbox(sandbox.info().clone());
    assert_eq!(again.info(), sandbox.info());

    let job = sandbox
        .exec(&SandboxExecArgs::new(["echo", "hi"]))
        .wait()
        .unwrap();
    assert_eq!(job.sandbox_id(), sandbox.id());
    let read: Vec<_> = common::entries(job.log(None))
        .into_iter()
        .map(|entry| entry.entry)
        .collect();
    assert_eq!(
        read,
        [
            SandboxJobEntry::Stdout("hi".into()),
            SandboxJobEntry::End(SandboxJobEnd::exited(0)),
        ]
    );
    let whole = common::entries(job.log(None));
    assert_eq!(common::entries(job.log(Some(whole[0].id))), whole[1..]);
    assert_eq!(job.get().wait().unwrap().info().code, Some(0));
    assert_eq!(job.complete(false).wait().unwrap(), 0);
    assert_eq!(common::block_on(job.complete(true)).unwrap(), 0);
    let exit = SandboxExecArgs::new(["sh", "-c", "exit 3"]);
    assert_eq!(sandbox.exec(&exit).complete(false).wait().unwrap(), 3);
    assert_eq!(
        common::block_on(sandbox.exec(&exit).complete(false)).unwrap(),
        3
    );
    let held = sandbox.job_from(job.info().clone());
    assert_eq!(held.sandbox_id(), sandbox.id());
    assert_eq!(held.get().wait().unwrap().info().code, Some(0));
    let jobs = sandbox.jobs().wait().unwrap();
    assert!(
        jobs.iter()
            .any(|j| j.id() == job.id() && j.info().code == Some(0)),
        "{jobs:?}"
    );

    // `sleep` ends on the signal sent it.
    let sleep = sandbox
        .exec(&SandboxExecArgs::new(["sleep", "60"]))
        .wait()
        .unwrap();
    sleep.signal("SIGTERM").wait().unwrap();
    assert_eq!(sleep.complete(false).wait().unwrap(), 128 + 15);
    let ended = common::entries(sleep.log(None)).pop().unwrap().entry;
    assert_eq!(ended, SandboxJobEntry::End(SandboxJobEnd::exited(128 + 15)));
    let again = sandbox.job(sleep.id()).wait().unwrap();
    assert!(!again.info().running, "{again:?}");
    assert_eq!(again.info().reason, None);
    again.remove().wait().unwrap();
    let gone = sleep.get().wait().unwrap_err();
    assert_eq!(gone.status(), Some(404), "{gone}");
    assert_eq!(gone.source_kind(), Source::Server);

    // Past its `timeout_ms`, the server kills it, and its end and its job say so.
    let timed = SandboxExecArgs::new(["sleep", "60"]).timeout_ms(200);
    let timed = sandbox.exec(&timed).wait().unwrap();
    assert_eq!(timed.complete(false).wait().unwrap(), 137);
    let ended = common::entries(timed.log(None)).pop().unwrap().entry;
    let killed = SandboxJobEnd {
        code: 137,
        reason: Some(SandboxJobEndReason::Timeout),
    };
    assert_eq!(ended, SandboxJobEntry::End(killed));
    let timed = timed.get().wait().unwrap();
    assert_eq!(timed.info().reason, Some(SandboxJobEndReason::Timeout));

    // Its sandbox removed under it: a log being read ends with an end that says so.
    let up = SandboxExecArgs::new(["sh", "-c", "echo up; sleep 60"]);
    let up = sandbox.exec(&up).wait().unwrap();
    let mut log = up.log(None);
    let first = log.wait_next().unwrap().unwrap().entry;
    assert_eq!(first, SandboxJobEntry::Stdout("up".into()));
    sandbox.remove().wait().unwrap();
    let ended = common::entries(log).pop().unwrap().entry;
    let deleted = SandboxJobEnd {
        code: 137,
        reason: Some(SandboxJobEndReason::SandboxDeleted),
    };
    assert_eq!(ended, SandboxJobEntry::End(deleted));
    let gone = client.get_sandbox(sandbox.id()).wait().unwrap_err();
    assert_eq!(gone.status(), Some(404), "{gone}");
}

/// Over each server: resized, a sandbox's VM boots with its new vCPUs and memory, its disk
/// grown, and a smaller disk is refused.
#[test]
fn a_resized_sandbox_boots_so_and_its_disk_only_grows() {
    for client in [common::client(), common::tcp_client()] {
        common::alpine(&client);
        let args = SandboxCreateArgs::new(ALPINE)
            .vcpus(1)
            .memory_mib(512)
            .disk_gib(1);
        let sandbox = client.create_sandbox(&args).wait().unwrap();
        assert_eq!(common::run(&sandbox, &["nproc"]).0, ["1"]);

        let huge = SandboxResizeArgs::default().memory_mib(u32::MAX);
        let refused = sandbox.resize(&huge).wait().unwrap_err();
        assert_eq!(refused.status(), Some(400), "{refused}");
        assert!(refused.to_string().contains("memory_mib"), "{refused}");
        assert!(refused.to_string().contains("limit of"), "{refused}");

        let grown = SandboxResizeArgs::default().vcpus(2).disk_gib(2);
        let resized = sandbox.resize(&grown).wait().unwrap();
        let info = resized.info();
        let size = (info.vcpus, info.memory_mib, info.disk_gib, info.state);
        assert_eq!(size, (Some(2), Some(512), Some(2), SandboxState::Parked));
        let got = client.get_sandbox(sandbox.id()).wait().unwrap();
        assert_eq!(got.info(), info);
        assert_eq!(common::run(&sandbox, &["nproc"]).0, ["2"]);
        let df = ["sh", "-c", "df -k / | awk 'NR==2 {print $2}'"];
        let kib: u64 = common::run(&sandbox, &df).0[0].parse().unwrap();
        assert!(
            kib > 1 << 20 && kib <= 2 << 20,
            "{kib} KiB, past 1 GiB and within 2"
        );

        let shrunk = SandboxResizeArgs::default().disk_gib(1);
        let refused = sandbox.resize(&shrunk).wait().unwrap_err();
        assert_eq!(refused.status(), Some(400), "{refused}");
        sandbox.remove().wait().unwrap();
    }
}

#[test]
fn a_running_process_s_log_is_read_as_it_writes_it() {
    let client = common::client();
    common::alpine(&client);
    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new(ALPINE))
        .wait()
        .unwrap();
    // `b` waits for a file only a second process makes; 30 seconds without it, and `exit 1`.
    let waits = "echo a; i=0; until [ -e /tmp/go ]; do \
                 i=$((i+1)); [ $i -gt 300 ] && exit 1; sleep 0.1; done; echo b";
    let job = sandbox
        .exec(&SandboxExecArgs::new(["sh", "-c", waits]))
        .wait()
        .unwrap();
    let mut log = job.log(None);
    let first = log.wait_next().unwrap().unwrap().entry;
    assert_eq!(first, SandboxJobEntry::Stdout("a".into()));
    let got = job.get().wait().unwrap();
    assert!(got.info().running, "{got:?}");

    let touch = SandboxExecArgs::new(["touch", "/tmp/go"]);
    assert_eq!(sandbox.exec(&touch).complete(false).wait().unwrap(), 0);
    let rest: Vec<_> = common::entries(log)
        .into_iter()
        .map(|entry| entry.entry)
        .collect();
    assert_eq!(
        rest,
        [
            SandboxJobEntry::Stdout("b".into()),
            SandboxJobEntry::End(SandboxJobEnd::exited(0)),
        ]
    );
    sandbox.remove().wait().unwrap();
}

#[test]
fn stdin_written_comes_back_until_it_is_closed() {
    let client = common::client();
    common::alpine(&client);
    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new(ALPINE))
        .wait()
        .unwrap();
    let cat = sandbox
        .exec(&SandboxExecArgs::new(["cat"]).stdin(true))
        .wait()
        .unwrap();
    cat.write_stdin(Some("a\n"), true).wait().unwrap();
    let read: Vec<_> = common::entries(cat.log(None))
        .into_iter()
        .map(|entry| entry.entry)
        .collect();
    assert_eq!(
        read,
        [
            SandboxJobEntry::Stdout("a".into()),
            SandboxJobEntry::End(SandboxJobEnd::exited(0)),
        ]
    );

    // Its process closes its stdin under a write: refused, saying how much of it went in.
    let cut = ["sh", "-c", "head -c 1 >/dev/null; exec 0<&-; sleep 300"];
    let cut = sandbox
        .exec(&SandboxExecArgs::new(cut).stdin(true))
        .wait()
        .unwrap();
    let of = 1 << 20;
    let refused = cut.write_stdin(Some(&"x".repeat(of)), false).wait();
    let refused = refused.unwrap_err();
    assert_eq!(
        (refused.status(), refused.code()),
        (Some(409), Some("ended"))
    );
    let written = refused.written().unwrap();
    assert!(written > 0 && written < of as u64, "{written} of {of}");
    // Any other refusal has none.
    let after = cut.write_stdin(Some("x"), false).wait().unwrap_err();
    assert_eq!((after.code(), after.written()), (Some("ended"), None));
    sandbox.remove().wait().unwrap();
}

#[test]
fn a_build_mounts_only_the_secrets_of_one_run_and_keeps_them_out_of_its_log() {
    for client in [common::client(), common::tcp_client()] {
        common::alpine(&client);
        let source = env::temp_dir().join(common::unique("key"));
        std::fs::write(&source, "original").unwrap();
        let recipe = Recipe::from_dockerfile(format!(r#"FROM {ALPINE}
COPY {} /key
RUN --mount=type=secret,id=npm --mount=type=secret,id=key,target=/key --mount=type=secret,id=key,target=/fresh/nested/key test -s /fresh/nested/key && test "$(wc -c < /run/secrets/npm)" -eq 13 && test "$(wc -c < /key)" -eq 6 && ! echo x >> /key && cat /run/secrets/npm && cat /key >&2
RUN --mount=type=secret,id=npm,dst=/var/run/secrets/npm test -s /run/secrets/npm
RUN test ! -e /fresh && test ! -e /run/secrets/npm && test "$(cat /key)" = original"#, source.display())).unwrap();
        let secrets = [
            ("npm".into(), "private-token".into()),
            ("key".into(), "hidden".into()),
        ]
        .into();
        let reference = format!("{}:latest", common::unique("secret"));
        let job = client
            .build_image_with_secrets(recipe, &reference, secrets)
            .wait()
            .unwrap();
        let log = format!("{:?}", common::entries(job.log(None)));
        assert!(!log.contains("private-token") && !log.contains("hidden"));
        job.complete(false).wait().unwrap();
        client.remove_image(&reference).wait().unwrap();
        std::fs::remove_file(source).unwrap();

        let recipe = Recipe::from_dockerfile(format!(
            "FROM {ALPINE}\nRUN --mount=type=secret,id=key cat /run/secrets/key; cat /run/secrets/key >&2; exit 7"
        )).unwrap();
        let job = client
            .build_image_with_secrets(
                recipe,
                &reference,
                [("key".into(), "failed-private-value".into())].into(),
            )
            .wait()
            .unwrap();
        let (entries, failure) = common::failure(job.log(None));
        let log = format!("{entries:?} {failure}");
        assert!(log.contains("output withheld"), "{log}");
        assert!(!log.contains("failed-private-value"));
        assert!(failure.to_string().contains("exited with 7"), "{failure}");
        assert_eq!(
            job.complete(false).wait().unwrap_err().to_string(),
            failure.to_string()
        );
    }
}

#[test]
fn an_image_build_is_a_job_with_a_log() {
    let client = common::client();
    common::alpine(&client);
    let reference = format!("{}:latest", common::unique("built"));
    let job = client
        .build_image(
            Recipe::new(ALPINE).step(Step::run(format!("echo {reference} > /built"))),
            &reference,
        )
        .wait()
        .unwrap();
    assert_eq!(job.info().kind, ImageJobKind::Build);
    let log = common::entries(job.log(None));
    let built = common::tagged(&client, &reference).unwrap();
    assert_eq!(
        log.last().unwrap().entry,
        ImageJobEntry::End(ImageJobEnd {
            digest: Some(built.clone()),
            error: None,
        })
    );
    assert_eq!(common::entries(job.log(Some(log[0].id))), log[1..]);
    assert_eq!(job.complete(false).wait().unwrap(), built);
    assert_eq!(common::block_on(job.complete(true)).unwrap(), built);
    let done = job.get().wait().unwrap();
    assert_eq!(done.info().digest.as_ref(), Some(&built), "{done:?}");
    let got = client.get_image_job(job.id()).wait().unwrap();
    assert_eq!(got.info().digest.as_ref(), Some(&built), "{got:?}");
    assert!(
        client
            .list_image_job()
            .wait()
            .unwrap()
            .iter()
            .any(|j| j.id() == job.id())
    );
    job.remove().wait().unwrap();
    let gone = job.get().wait().unwrap_err();
    assert_eq!(gone.status(), Some(404), "{gone}");
    client.remove_image(&reference).wait().unwrap();
}

/// Rebuilding a tag a sandbox uses moves it, and old and new sandboxes each run their image.
#[test]
fn rebuilding_a_tag_a_sandbox_uses_keeps_the_old_image_named() {
    for client in [common::client(), common::tcp_client()] {
        common::alpine(&client);
        let name = common::unique("held-rebuild");
        let latest = format!("{name}:latest");
        let recipe = Recipe::new(ALPINE).step(Step::run("echo old > /version"));
        let old = client
            .build_image(recipe.clone(), &latest)
            .complete(false)
            .wait()
            .unwrap();
        let sandbox = client
            .create_sandbox(&SandboxCreateArgs::new(latest.as_str()))
            .wait()
            .unwrap();

        client
            .build_image(recipe, &latest)
            .complete(false)
            .wait()
            .unwrap();
        let new = client
            .build_image(
                Recipe::new(ALPINE).step(Step::run("echo new > /version")),
                &latest,
            )
            .complete(false)
            .wait()
            .unwrap();
        assert_ne!(old, new);
        assert_eq!(common::tagged(&client, &latest), Some(new));
        let kept = format!(
            "{name}:sha256-{}",
            &old.strip_prefix("sha256:").unwrap()[..12]
        );
        assert_eq!(common::tagged(&client, &kept), Some(old));
        assert_eq!(common::run(&sandbox, &["cat", "/version"]).0, ["old"]);
        let again = client
            .create_sandbox(&SandboxCreateArgs::new(latest.as_str()))
            .wait()
            .unwrap();
        assert_eq!(common::run(&again, &["cat", "/version"]).0, ["new"]);

        sandbox.remove().wait().unwrap();
        again.remove().wait().unwrap();
        client.prune_image().wait().unwrap();
        assert_eq!(common::tagged(&client, &kept), None);
        client.remove_image(&latest).wait().unwrap();
    }
}

#[test]
fn a_started_job_is_read_as_its_log() {
    let client = common::client();
    common::alpine(&client);
    let reference = format!("{}:latest", common::unique("read"));
    let mut log = client
        .build_image(
            Recipe::new(ALPINE).step(Step::run(format!("echo {reference} > /built"))),
            &reference,
        )
        .log();
    let mut read = Vec::new();
    while let Some(entry) = log.wait_next() {
        read.push(entry.unwrap().entry);
    }
    let built = common::tagged(&client, &reference);
    assert!(built.is_some());
    assert_eq!(
        read.last(),
        Some(&ImageJobEntry::End(ImageJobEnd {
            digest: built,
            error: None,
        }))
    );
    client.remove_image(&reference).wait().unwrap();

    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new(ALPINE))
        .wait()
        .unwrap();
    let mut log = sandbox.exec(&SandboxExecArgs::new(["echo", "hi"])).log();
    assert!(log.job().is_none());
    let mut read = Vec::new();
    while let Some(entry) = log.wait_next() {
        read.push(entry.unwrap().entry);
        // The job is the log's once started, to act on mid-stream.
        assert_eq!(log.job().unwrap().info().cmd, ["echo", "hi"]);
    }
    assert_eq!(
        read,
        [
            SandboxJobEntry::Stdout("hi".into()),
            SandboxJobEntry::End(SandboxJobEnd::exited(0)),
        ]
    );

    // Polled, as a runtime would.
    let job = common::block_on(sandbox.exec(&SandboxExecArgs::new(["echo", "a"]))).unwrap();
    assert_eq!(job.info().cmd, ["echo", "a"]);
    let mut log = sandbox.exec(&SandboxExecArgs::new(["echo", "b"])).log();
    let mut read = Vec::new();
    while let Some(entry) = common::block_on(future::poll_fn(|cx| Pin::new(&mut log).poll_next(cx)))
    {
        read.push(entry.unwrap().entry);
    }
    assert_eq!(log.job().unwrap().info().cmd, ["echo", "b"]);
    assert_eq!(
        read,
        [
            SandboxJobEntry::Stdout("b".into()),
            SandboxJobEntry::End(SandboxJobEnd::exited(0)),
        ]
    );

    // A start refused is the log's one item.
    let mut log = sandbox
        .exec(&SandboxExecArgs::new(["test-no-such-command"]))
        .log();
    let refused = log.wait_next().unwrap().unwrap_err();
    assert_eq!(refused.status(), Some(422), "{refused}");
    assert!(log.wait_next().is_none());
    assert!(log.job().is_none());
    sandbox.remove().wait().unwrap();
}

#[test]
fn an_image_is_tagged_downloaded_removed_and_uploaded_back() {
    let client = common::client();
    let digest = common::alpine(&client);
    let reference = format!("{}:1", common::unique("copy"));
    client.tag_image(ALPINE, &reference).wait().unwrap();
    assert_eq!(common::tagged(&client, &reference).as_ref(), Some(&digest));

    let path = env::temp_dir().join(format!("virtx-rs-{}-copy.tar", std::process::id()));
    assert_eq!(
        common::output(client.download_image(&reference, &path)).digest,
        digest
    );
    client.remove_image(&reference).wait().unwrap();
    assert_eq!(common::tagged(&client, &reference), None);
    assert_eq!(
        common::output(client.upload_image(&path, &reference)).digest,
        digest
    );
    assert_eq!(common::tagged(&client, &reference).as_ref(), Some(&digest));

    client.untag_image(&reference).wait().unwrap();
    assert_eq!(common::tagged(&client, &reference), None);
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn a_push_that_fails_ends_its_log_and_complete_with_its_error_and_shows_no_credentials() {
    let client = common::client();
    common::alpine(&client);
    // A registry that does not resolve, so the push fails before it reaches anyone.
    let reference = format!("registry.invalid/{}:latest", common::unique("pushed"));
    client.tag_image(ALPINE, &reference).wait().unwrap();
    let auth = RegistryAuth::Bearer {
        token: "test-secret".into(),
    };
    let job = client.push_image(&reference, Some(auth)).wait().unwrap();
    assert_eq!(job.info().kind, ImageJobKind::Push);
    let (log, failed) = common::failure(job.log(None));
    assert_eq!(failed.source_kind(), Source::Job);
    assert_eq!(failed.status(), None);
    let got = job.get().wait().unwrap();
    assert!(got.info().digest.is_none(), "{got:?}");
    assert_eq!(got.info().error, Some(failed.to_string()));
    let completed = job.complete(false).wait().unwrap_err();
    assert_eq!(completed.to_string(), failed.to_string());
    let shown = serde_json::to_string(&(got.info(), &log)).unwrap();
    let shown = format!("{shown} {failed}");
    assert!(!shown.contains("test-secret"), "{shown}");
    client.remove_image(&reference).wait().unwrap();

    let missing = format!("{}:latest", common::unique("unpushed"));
    let job = client.push_image(&missing, None).wait().unwrap();
    common::failure(job.log(None));
    assert!(job.complete(false).wait().is_err());
}

#[test]
fn a_source_at_a_path_taken_is_refused() {
    let client = common::client();
    let volume = client
        .create_volume(Some(&common::unique("sourced")))
        .wait()
        .unwrap();
    let source = || RemoteSource::Notion {
        api_key: "secret".into(),
    };
    volume.add_source("notion", source()).wait().unwrap();
    let again = volume.add_source("notion", source()).wait().unwrap_err();
    volume.remove_source("notion").wait().unwrap();
    assert!(volume.sources().wait().unwrap().is_empty());
    volume.remove().wait().unwrap();
    assert_eq!(again.status(), Some(409), "{again}");
}

#[test]
fn a_built_image_runs_with_what_its_steps_made() {
    let client = common::client();
    common::alpine(&client);
    let reference = format!("{}:latest", common::unique("steps"));
    let recipe = Recipe::new(ALPINE)
        .step(Step::run("apk add --no-cache jq"))
        .step(Step::env("GREETING", "hello"))
        .step(Step::workdir("/work"))
        .step(Step::run("echo \"$GREETING\" > note && rm /etc/motd"))
        // The image's working directory, which no `RUN` comes after to make.
        .step(Step::workdir("left"));
    let job = client.build_image(recipe, &reference).wait().unwrap();
    let log = common::entries(job.log(None));
    let Some(ImageJobEntry::End(ImageJobEnd {
        digest: Some(digest),
        ..
    })) = log.last().map(|entry| entry.entry.clone())
    else {
        panic!("{log:?}")
    };

    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new(reference.as_str()))
        .wait()
        .unwrap();
    let made = "jq -n 1 && echo $GREETING && pwd && cat ../note && test ! -e /etc/motd";
    let ran = common::run(&sandbox, &["sh", "-c", made]);
    let expected = ["1", "hello", "/work/left", "hello"]
        .map(String::from)
        .to_vec();
    assert_eq!(ran, (expected, 0));
    sandbox.remove().wait().unwrap();
    let by_digest = SandboxCreateArgs::new(ImageName::Digest { digest });
    client
        .create_sandbox(&by_digest)
        .wait()
        .unwrap()
        .remove()
        .wait()
        .unwrap();

    // A step that fails fails the build, and names nothing.
    let failed = format!("{}:latest", common::unique("failed"));
    let recipe = Recipe::new(reference.as_str()).step(Step::run("exit 3"));
    let job = client.build_image(recipe, &failed).wait().unwrap();
    common::failure(job.log(None));
    assert!(job.complete(false).wait().is_err());
    let refused = client
        .create_sandbox(&SandboxCreateArgs::new(failed.as_str()))
        .wait()
        .unwrap_err();
    assert_eq!(refused.status(), Some(404), "{refused}");
    client.remove_image(&reference).wait().unwrap();
}

#[test]
fn an_image_whose_working_dir_is_empty_builds_and_boots_in_the_root() {
    // busybox 1.36.0, whose config sets `WorkingDir` to "" as images of older tools do: by
    // digest, so that it is that build whatever its tag points at later.
    let base = "busybox@sha256:9e2bbca079387d7965c3a9cee6d0c53f4f4e63ff7637877a83c4c05f2a666112";
    let client = common::client();
    let reference = format!("{}:latest", common::unique("rootdir"));
    let recipe = Recipe::new(base).step(Step::run("pwd > /built-in"));
    client
        .build_image(recipe, &reference)
        .complete(false)
        .wait()
        .unwrap();

    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new(reference.as_str()))
        .wait()
        .unwrap();
    let ran = common::run(&sandbox, &["sh", "-c", "cat /built-in && pwd"]);
    assert_eq!(ran, (vec!["/".to_owned(), "/".to_owned()], 0));
    sandbox.remove().wait().unwrap();
    client.remove_image(&reference).wait().unwrap();
}

#[test]
fn a_pull_or_a_build_of_what_no_registry_has_fails_and_tags_nothing() {
    let client = common::client();
    // A registry that does not resolve, so each fails before it reaches anyone.
    let missing = "registry.invalid/missing:latest";
    let pull = client.pull_image(missing, None).wait().unwrap();
    assert_eq!(pull.info().kind, ImageJobKind::Pull);
    let built = format!("{}:latest", common::unique("unbuilt"));
    let build = client
        .build_image(Recipe::new(missing), &built)
        .wait()
        .unwrap();
    for job in [pull, build] {
        let (_, failed) = common::failure(job.log(None));
        let got = job.get().wait().unwrap();
        assert!(got.info().digest.is_none(), "{got:?}");
        assert_eq!(got.info().error, Some(failed.to_string()));
        let completed = common::block_on(job.complete(false)).unwrap_err();
        assert_eq!(completed.to_string(), failed.to_string());
    }
    assert_eq!(common::tagged(&client, &built), None);
}

#[test]
fn a_sandbox_is_found_by_its_name_which_no_other_has_until_it_is_removed() {
    for client in [common::client(), common::tcp_client()] {
        common::alpine(&client);
        let name = common::unique("named");
        let args = SandboxCreateArgs::new(ALPINE).name(&name);
        let made = client.create_sandbox(&args).wait().unwrap();
        assert_eq!(made.name(), Some(name.as_str()));
        let found = client.find_sandbox(&name).wait().unwrap().unwrap();
        assert_eq!((found.id(), found.name()), (made.id(), Some(name.as_str())));
        let nobody = client
            .find_sandbox(common::unique("nobody"))
            .wait()
            .unwrap();
        assert!(nobody.is_none());

        let taken = client.create_sandbox(&args).wait().unwrap_err();
        assert_eq!(
            (taken.source_kind(), taken.status()),
            (Source::Server, Some(409)),
            "{taken}"
        );

        made.remove().wait().unwrap();
        assert!(client.find_sandbox(&name).wait().unwrap().is_none());
        let again = client.create_sandbox(&args).wait().unwrap();
        assert_ne!(again.id(), made.id());
        again.remove().wait().unwrap();
    }
}

#[test]
fn a_process_runs_with_the_variables_and_in_the_directory_it_is_given() {
    let client = common::client();
    common::alpine(&client);
    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new(ALPINE))
        .wait()
        .unwrap();
    let args = SandboxExecArgs::new(["sh", "-c", r#"echo "$GREETING"; pwd"#])
        .env("GREETING", "hi")
        .cwd("/work");
    let said = [
        SandboxJobEntry::Stdout("hi".into()),
        SandboxJobEntry::Stdout("/work".into()),
        SandboxJobEntry::End(SandboxJobEnd::exited(0)),
    ];

    let job = sandbox.exec(&args).wait().unwrap();
    let read: Vec<_> = common::entries(job.log(None))
        .into_iter()
        .map(|entry| entry.entry)
        .collect();
    assert_eq!(read, said);

    let mut items = sandbox.exec_with_log(&args);
    let mut read = Vec::new();
    while let Some(item) = items.wait_next() {
        if let SandboxExecItem::Log(entry) = item.unwrap() {
            read.push(entry.entry);
        }
    }
    assert_eq!(read, said);
    sandbox.remove().wait().unwrap();
}

#[test]
fn a_process_is_read_with_its_log_its_job_first() {
    for client in [common::client(), common::tcp_client()] {
        common::alpine(&client);
        let sandbox = client
            .create_sandbox(&SandboxCreateArgs::new(ALPINE))
            .wait()
            .unwrap();
        let mut items =
            sandbox.exec_with_log(&SandboxExecArgs::new(["sh", "-c", "echo hi; exit 3"]));
        let mut read = Vec::new();
        while let Some(item) = items.wait_next() {
            read.push(item.unwrap());
        }
        let SandboxExecItem::Job(job) = &read[0] else {
            panic!("its job first: {read:?}");
        };
        assert_eq!(job.cmd, ["sh", "-c", "echo hi; exit 3"]);
        let entries: Vec<_> = read[1..]
            .iter()
            .map(|item| match item {
                SandboxExecItem::Log(entry) => entry.entry.clone(),
                SandboxExecItem::Job(_) => panic!("one job: {read:?}"),
            })
            .collect();
        assert_eq!(
            entries,
            [
                SandboxJobEntry::Stdout("hi".into()),
                SandboxJobEntry::End(SandboxJobEnd::exited(3)),
            ]
        );
        let got = sandbox.job(&job.id).wait().unwrap();
        assert_eq!(got.info().code, Some(3));
        sandbox.remove().wait().unwrap();
    }
}

#[test]
fn a_job_says_when_it_started_and_once_it_has_ended_when_it_ended() {
    let time = |at: &str| chrono::DateTime::parse_from_rfc3339(at).unwrap();
    for client in [common::client(), common::tcp_client()] {
        common::alpine(&client);
        let sandbox = client
            .create_sandbox(&SandboxCreateArgs::new(ALPINE))
            .wait()
            .unwrap();
        let sleep = sandbox
            .exec(&SandboxExecArgs::new(["sleep", "60"]))
            .wait()
            .unwrap();
        let started_at = sleep.info().started_at.clone();
        assert_eq!(time(&started_at).offset().local_minus_utc(), 0);
        assert_eq!(sleep.info().ended_at, None);
        let listed = sandbox.jobs().wait().unwrap();
        let listed = listed.iter().find(|j| j.id() == sleep.id()).unwrap();
        assert_eq!(listed.info().started_at, started_at);
        assert_eq!(listed.info().ended_at, None);

        sleep.signal("SIGKILL").wait().unwrap();
        assert_eq!(sleep.complete(false).wait().unwrap(), 137);
        let listed = sandbox.jobs().wait().unwrap();
        let listed = listed.iter().find(|j| j.id() == sleep.id()).unwrap();
        assert_eq!(listed.info().started_at, started_at);
        let ended_at = listed.info().ended_at.clone().expect("it has ended");
        assert!(
            time(&ended_at) >= time(&started_at),
            "{ended_at} < {started_at}"
        );
        let got = sandbox.job(sleep.id()).wait().unwrap();
        assert_eq!(got.info().ended_at.as_deref(), Some(&*ended_at));

        // The job an exec answers with its log is the job, its start and all.
        let mut items = sandbox.exec_with_log(&SandboxExecArgs::new(["true"]));
        let Some(Ok(SandboxExecItem::Job(job))) = items.wait_next() else {
            panic!("its job first");
        };
        assert!(time(&job.started_at) >= time(&started_at));
        sandbox.remove().wait().unwrap();
    }
}

/// `virtx-server-tcp` answers an exec that accepts `text/event-stream` with its job as the first
/// event, with no `id`, then its log numbered as the job's own log is, and the job's path in
/// `Location`; and one that does not with the job alone.
#[test]
fn an_exec_that_accepts_an_event_stream_is_answered_with_its_job_then_its_log() {
    let client = common::tcp_client();
    common::alpine(&client);
    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new(ALPINE))
        .wait()
        .unwrap();
    let common::Fixture {
        url,
        token,
        project,
        ..
    } = common::fixture();
    let url = url.trim_end_matches('/');
    let request = |method: reqwest::Method, path: &str| {
        reqwest::blocking::Client::new()
            .request(method, format!("{url}{path}"))
            .bearer_auth(token)
            .header("virtx-project", project)
    };
    let exec = |accept: &str| {
        request(
            reqwest::Method::POST,
            &format!("/sandboxes/{}/jobs/exec/", sandbox.id()),
        )
        .header("content-type", "application/json")
        .header("accept", accept)
        .body(r#"{"cmd": ["echo", "hi"]}"#)
        .send()
        .unwrap()
    };

    let answered = exec("text/event-stream");
    assert_eq!(answered.status(), 201);
    let headers = answered.headers().clone();
    assert_eq!(headers["content-type"], "text/event-stream");
    assert!(headers.get("virtx-job").is_none());
    let body = answered.text().unwrap();
    let (first, log) = body.split_once("\n\n").unwrap();
    let job = first.strip_prefix("data: ").unwrap();
    let job: serde_json::Value = serde_json::from_str(job).unwrap();
    let job: virtx::SandboxJobInfo = serde_json::from_value(job["job"].clone()).unwrap();
    assert_eq!(job.cmd, ["echo", "hi"]);
    let location = format!("/sandboxes/{}/jobs/{}", sandbox.id(), job.id);
    assert_eq!(headers["location"], location.as_str());
    assert_eq!(
        log,
        "id: 1\ndata: {\"stdout\":\"hi\"}\n\nid: 2\ndata: {\"end\":{\"code\":0}}\n\n"
    );
    // Cut off after its first entry, the job's log is read on after that entry's id.
    let rest = request(reqwest::Method::GET, &format!("{location}/events"))
        .header("accept", "text/event-stream")
        .header("last-event-id", "1")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert_eq!(rest, "id: 2\ndata: {\"end\":{\"code\":0}}\n\n");

    let answered = exec("application/json");
    assert_eq!(answered.status(), 201);
    assert_eq!(answered.headers()["content-type"], "application/json");
    let job: virtx::SandboxJobInfo = serde_json::from_str(&answered.text().unwrap()).unwrap();
    assert_eq!(job.cmd, ["echo", "hi"]);
    sandbox.remove().wait().unwrap();
}

#[test]
fn a_copy_builds_the_same_image_from_two_client_directories_over_either_transport() {
    let dir = env::temp_dir().join(common::unique("context"));
    let mut first = None;
    for (client, subdir) in [(common::client(), "one"), (common::tcp_client(), "two")] {
        let source = dir.join(subdir);
        std::fs::create_dir_all(source.join("empty")).unwrap();
        std::fs::write(source.join("file"), b"contents").unwrap();
        let reference = format!("{}:latest", common::unique("context"));
        let recipe = Recipe::new("scratch").step(Step::copy(source.to_str().unwrap(), "/app"));
        let job = client.build_image(recipe, &reference).wait().unwrap();
        std::fs::remove_dir_all(&source).unwrap();
        let digest = job.complete(false).wait().unwrap();
        assert_eq!(first.get_or_insert(digest.clone()), &digest);
        let log = format!("{:?}", common::entries(job.log(None)));
        assert!(
            log.contains("COPY sha256:") && !log.contains(dir.to_str().unwrap()),
            "{log}"
        );
        client.remove_image(&reference).wait().unwrap();
    }
    std::fs::remove_dir(dir).unwrap();
}
