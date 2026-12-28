//! A client of `virtx-stdio` closed takes its sandboxes' machines with it.

use std::{thread, time::Duration};

use virtx::SandboxCreateArgs;

mod common;

use common::ALPINE;

#[test]
fn a_client_closed_takes_its_sandboxes_machines_with_it() {
    let client = common::client();
    common::alpine(&client);
    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new(ALPINE))
        .wait()
        .unwrap();
    // A machine's process names its sandbox's upper disk, `<id>.ext4`, on its command line.
    let upper = format!("{}.ext4", sandbox.id());
    assert!(common::process_running(&upper));

    // The sandbox holds the session too: the last hold let go of ends it.
    drop(sandbox);
    client.close().wait().unwrap();
    for _ in 0..50 {
        if !common::process_running(&upper) {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("a sandbox's machine outlived its client");
}
