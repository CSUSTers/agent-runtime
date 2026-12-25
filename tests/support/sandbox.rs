//! What this system offers for the sandboxes. A test that needs more is skipped visibly, or fails if
//! the environment says that the sandbox has to work, as in the CI. Also writes programs for them.

// Not every test program needs all of it.
#![allow(dead_code)]

use std::{env, io::Write as _, path::Path, process::Command};

const REQUIRE_NAMESPACE: &str = "AGENT_RUNTIME_TEST_REQUIRE_NAMESPACE";
const REQUIRE_PROOT: &str = "AGENT_RUNTIME_TEST_REQUIRE_PROOT";

pub fn skip(reason: &str) {
    // Unlike eprintln!, this is visible without --nocapture. A single write is not torn apart by the
    // output of other tests.
    let _ = std::io::stderr().write_all(format!("SKIP: {reason}\n").as_bytes());
}

/// Returns `available`.
fn check(available: bool, required: &str, reason: &str) -> bool {
    if !available {
        assert!(
            env::var_os(required).is_none(),
            "{required} is set, but {reason}"
        );
        skip(reason);
    }
    available
}

pub fn proot_available() -> bool {
    let proot = Command::new("proot").arg("--version").output();
    check(proot.is_ok(), REQUIRE_PROOT, "proot is not installed")
}

/// Whether this user may create namespaces. This does not ask the runtime: if the system allows
/// them and the sandbox still does not work, the test has to fail.
pub fn namespace_available() -> bool {
    let namespaces = Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "--pid", "--fork"])
        .args(["--mount-proc", "true"])
        .output();
    check(
        namespaces.is_ok_and(|output| output.status.success()),
        REQUIRE_NAMESPACE,
        "this user cannot create namespaces",
    )
}

/// Writes a script that can be executed at once. If this process wrote it, a child that another test
/// is just starting could still have it open, and nobody can execute a file that is open for writing
/// ("Text file busy").
pub fn write_script(path: &Path, content: &str) {
    let write = r#"printf %s "$1" > "$0" && chmod 755 "$0""#;
    run(Command::new("sh")
        .args(["-c", write])
        .arg(path)
        .arg(content));
}

/// Copies a program so that the copy can be executed at once, for the same reason.
pub fn copy_program(from: &Path, to: &Path) {
    run(Command::new("cp").arg(from).arg(to));
}

fn run(command: &mut Command) {
    assert!(command.status().unwrap().success(), "{command:?}");
}

/// Whether commands in the namespace sandbox can use this program.
pub fn installed(program: &str) -> bool {
    check(
        Path::new("/usr/bin").join(program).exists(),
        REQUIRE_NAMESPACE,
        &format!("{program} is not installed"),
    )
}
