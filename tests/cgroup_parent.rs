//! What the parent cgroup must allow. The cgroups are ordinary directories here.

use agent_runtime::cgroup::{CgroupTopologyConfig, CommandLimits, ParentLimits};
use std::{fs, path::PathBuf};

const GIB: u64 = 1024 * 1024 * 1024;

struct Fixture {
    root: tempfile::TempDir,
    limits: CommandLimits,
    allow_unlimited: bool,
}

impl Fixture {
    /// Two cores, 1 GiB and 512 processes, like the first deployment.
    fn new() -> Self {
        let fixture = Self {
            root: tempfile::tempdir().unwrap(),
            limits: CommandLimits::approved_defaults(),
            allow_unlimited: false,
        };
        fs::create_dir(fixture.parent()).unwrap();
        for child in ["service", "commands"] {
            fs::create_dir(fixture.parent().join(child)).unwrap();
        }
        for (file, content) in [
            ("cgroup.controllers", "pids memory cpu"),
            ("cgroup.subtree_control", "pids memory cpu"),
            ("cgroup.procs", ""),
            ("pids.max", "512\n"),
            ("memory.max", "1073741824\n"),
            ("memory.swap.max", "0\n"),
            ("cpu.max", "200000 100000\n"),
        ] {
            fixture.set(file, content);
        }
        fixture
    }

    fn parent(&self) -> PathBuf {
        self.root.path().join("parent")
    }

    fn set(&self, file: &str, content: impl ToString) {
        fs::write(self.parent().join(file), content.to_string()).unwrap();
    }

    fn validate_with(&self, commands: &str, service: &str) -> Result<ParentLimits, String> {
        CgroupTopologyConfig {
            aggregate_root: self.parent(),
            commands_root: self.parent().join(commands),
        }
        .validate(
            &self.parent().join(service),
            &self.limits,
            self.allow_unlimited,
        )
        .map_err(|error| error.to_string())
    }

    fn validate(&self) -> Result<ParentLimits, String> {
        self.validate_with("commands", "service")
    }

    #[track_caller]
    fn assert_error_has(&self, parts: &[&str]) {
        let error = self.validate().unwrap_err();
        for part in parts {
            assert!(error.contains(part), "{part}: {error}");
        }
    }
}

#[test]
fn default_limits_of_the_first_deployment_give_the_same_numbers() {
    let mut fixture = Fixture::new();
    let parent = fixture.validate().unwrap();
    assert_eq!(parent.command_pids(), 480);
    assert_eq!(parent.max_concurrent_commands(&fixture.limits), 3);
    fixture.limits.memory_max_bytes = GIB / 16;
    assert_eq!(parent.max_concurrent_commands(&fixture.limits), 7);
    fixture.limits.pids_max = 32;
    assert_eq!(parent.max_concurrent_commands(&fixture.limits), 15);
}

#[test]
fn larger_parent_is_accepted() {
    let fixture = Fixture::new();
    fixture.set("pids.max", 4096);
    fixture.set("memory.max", 8 * GIB);
    fixture.set("memory.swap.max", GIB);
    fixture.set("cpu.max", "800000 100000");
    let parent = fixture.validate().unwrap();
    assert_eq!(parent.command_pids(), 4064);
    assert_eq!(parent.max_concurrent_commands(&fixture.limits), 31);
}

#[test]
fn parent_must_have_room_for_one_command_and_the_runtime() {
    let mut fixture = Fixture::new();
    fixture.limits.memory_max_bytes = GIB - 64 * 1024 * 1024;
    fixture.validate().unwrap();
    fixture.limits.memory_max_bytes += 1;
    fixture.assert_error_has(&[
        "memory.max is 1073741824",
        "at least 1073741825",
        "AGENT_RUNTIME_COMMAND_MEMORY_MAX_BYTES",
    ]);

    let mut fixture = Fixture::new();
    fixture.limits.pids_max = 480;
    fixture.validate().unwrap();
    fixture.limits.pids_max = 481;
    fixture.assert_error_has(&["pids.max is 512", "at least 513"]);

    let mut fixture = Fixture::new();
    fixture.limits.memory_swap_max_bytes = 1;
    fixture.assert_error_has(&["memory.swap.max is 0", "at least 1"]);
}

#[test]
fn cpu_time_is_compared_as_a_ratio() {
    let mut fixture = Fixture::new();
    fixture.limits.cpu_quota_us = 200_000;
    for two_cores in ["200000 100000", "400000 200000", "20000 10000"] {
        fixture.set("cpu.max", two_cores);
        fixture.validate().unwrap();
    }
    fixture.set("cpu.max", "399999 200000");
    fixture.assert_error_has(&["cpu.max is 399999 200000", "at least 400000 200000"]);
}

#[test]
fn missing_limit_must_be_allowed_explicitly() {
    for (file, unlimited) in [
        ("pids.max", "max\n"),
        ("memory.max", "max\n"),
        ("memory.swap.max", "max\n"),
        ("cpu.max", "max 100000\n"),
    ] {
        let mut fixture = Fixture::new();
        fixture.set(file, unlimited);
        fixture.assert_error_has(&[file, "must have a limit"]);
        fixture.allow_unlimited = true;
        fixture.validate().unwrap();
    }
}

#[test]
fn runtime_and_commands_must_be_children_of_the_parent() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.parent().join("commands/nested")).unwrap();
    fs::create_dir(fixture.root.path().join("unrelated")).unwrap();
    for (commands, service) in [
        ("commands/nested", "service"),
        ("commands", "commands"),
        ("commands", "../unrelated"),
        ("commands", "."),
    ] {
        let error = fixture.validate_with(commands, service).unwrap_err();
        assert!(error.contains("distinct direct children"), "{error}");
    }
}

#[cfg(unix)]
#[test]
fn files_that_are_needed_later_are_named() {
    let fixture = Fixture::new();
    fixture.set("cgroup.subtree_control", "pids memory");
    fixture.assert_error_has(&["controller cpu", "cgroup.subtree_control"]);

    let fixture = Fixture::new();
    fs::remove_file(fixture.parent().join("cgroup.procs")).unwrap();
    fs::create_dir(fixture.parent().join("cgroup.procs")).unwrap();
    fixture.assert_error_has(&["parent/cgroup.procs"]);
}
