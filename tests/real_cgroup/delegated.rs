//! A runtime that divides the cgroup that it was started in.
use super::cgroup_root;
use agent_runtime::cgroup::{CgroupMode, CommandLimits};
use std::{env, fs, path::Path, process::Command};

const UNIT: &str = "TEST_IN_CGROUP";

fn divide_twice(unit: &Path) {
    let limits = CommandLimits::approved_defaults();
    let too_high = CommandLimits {
        pids_max: 1000,
        ..limits.clone()
    };

    let error = CgroupMode::Delegated.prepare(&too_high, false, 0);
    let (commands, _) = CgroupMode::Delegated.prepare(&limits, false, 0).unwrap();

    assert!(error.unwrap_err().to_string().contains("pids.max"));
    assert_eq!(commands, unit.join("commands"));
}

/// The first attempt has already moved the runtime to another cgroup when it fails.
#[test]
#[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
fn cgroup_can_be_divided_again_after_a_failed_attempt() {
    if let Some(unit) = env::var_os(UNIT) {
        return divide_twice(Path::new(&unit));
    }
    let unit = cgroup_root().join("divided-twice");
    fs::create_dir(&unit).unwrap();
    for (file, limit) in [
        ("pids.max", "200"),
        ("memory.max", "734003200"),
        ("memory.swap.max", "0"),
        ("cpu.max", "100000 100000"),
    ] {
        fs::write(unit.join(file), limit).unwrap();
    }

    let output = Command::new("bash")
        .args(["-c", "echo $$ > \"$0/cgroup.procs\" && exec \"$@\""])
        .arg(&unit)
        .arg(env::current_exe().unwrap())
        .args(["--exact", "--ignored"])
        .arg("real_cgroup::delegated::cgroup_can_be_divided_again_after_a_failed_attempt")
        .env(UNIT, &unit)
        .output()
        .unwrap();

    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("1 passed"), "{text}");
    for directory in [unit.join("service"), unit.join("commands"), unit] {
        fs::remove_dir(directory).unwrap();
    }
}
