//! What a sandbox is answered as: where its VM is, its size, when it was made, and the tag it
//! was made by, against the fixture's servers.

use virtx::{ImageName, SandboxCreateArgs, SandboxResizeArgs, SandboxState};

mod common;

use common::ALPINE;

/// Over each server: a sandbox made by a tag is answered with it, up, its size and when it was
/// made, alike by its making, its listing and its own request; resized, it is answered parked;
/// its VM ended, exited. One made by digest is answered with no tag.
#[test]
fn a_sandbox_is_answered_with_its_state_size_making_and_tag() {
    for client in [common::client(), common::tcp_client()] {
        common::alpine(&client);
        let args = SandboxCreateArgs::new(ALPINE).memory_mib(512);
        let sandbox = client.create_sandbox(&args).wait().unwrap();
        let made = sandbox.info().clone();
        assert_eq!(made.tag.as_deref(), Some(ALPINE));
        assert!(made.image.starts_with("sha256:"), "{made:?}");
        assert_eq!((made.state, made.running), (SandboxState::Up, true));
        assert_eq!(made.memory_mib, Some(512));
        assert!(made.vcpus > Some(0) && made.disk_gib > Some(0), "{made:?}");
        // RFC 3339 in UTC, to the millisecond, as `2026-12-11T05:00:00.123Z`.
        let created_at = made.created_at.clone().expect("when it was made");
        let at = created_at.as_bytes();
        assert_eq!((at.len(), at[10], at[23]), (24, b'T', b'Z'), "{made:?}");
        let got = client.get_sandbox(sandbox.id()).wait().unwrap();
        assert_eq!(got.info(), &made);
        let listed = client.list_sandbox().wait().unwrap();
        let listed = listed.iter().find(|listed| listed.id() == sandbox.id());
        assert_eq!(listed.map(|listed| listed.info()), Some(&made));

        let by_digest = SandboxCreateArgs::new(ImageName::Digest {
            digest: made.image.clone(),
        })
        .memory_mib(512);
        let other = client.create_sandbox(&by_digest).wait().unwrap();
        assert_eq!(other.info().tag, None);
        assert_eq!(other.info().image, made.image);
        // Times as written compare as the times they are.
        assert!(other.info().created_at >= made.created_at, "{other:?}");
        other.remove().wait().unwrap();

        let resized = sandbox.resize(&SandboxResizeArgs::default().vcpus(1));
        let resized = resized.wait().unwrap();
        assert_eq!(resized.info().state, SandboxState::Parked);
        assert_eq!(resized.info().vcpus, Some(1));
        assert_eq!(resized.info().created_at, made.created_at);
        assert_eq!(common::run(&sandbox, &["true"]).1, 0);
        let up = client.get_sandbox(sandbox.id()).wait().unwrap();
        assert_eq!(up.info().state, SandboxState::Up);

        common::run(&sandbox, &["sh", "-c", "sync; reboot -f"]);
        let exited = client.get_sandbox(sandbox.id()).wait().unwrap();
        assert_eq!(exited.info().state, SandboxState::Exited);
        assert!(!exited.info().running);
        sandbox.remove().wait().unwrap();
    }
}
