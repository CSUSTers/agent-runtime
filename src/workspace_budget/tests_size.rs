use super::*;
use crate::remove_tree::remove_tree;
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use std::process::{Command, Stdio};

/// The limit for open files belongs to the whole process, so this test runs in its own one.
#[test]
fn deep_directories_are_measured_with_few_open_files() {
    const CHILD: &str = "WORKSPACE_SIZE_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "workspace_budget::tests_size::deep_directories_are_measured_with_few_open_files",
            ])
            .env(CHILD, "1")
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root_dir = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
    let mut directory = root_dir.try_clone().unwrap();
    for _ in 0..3000 {
        directory.create_dir("d").unwrap();
        directory = directory.open_dir("d").unwrap();
        directory.write("file", "x").unwrap();
    }
    drop(directory);
    let limit = getrlimit(Resource::Nofile);
    let few = Rlimit {
        current: Some(32),
        ..limit
    };
    setrlimit(Resource::Nofile, few).unwrap();

    let budget = WorkspaceBudget::new(root.path(), 1 << 20).unwrap();
    budget.measure();
    // The namespace itself and 128 levels below it.
    assert_eq!(budget.used_bytes(), 129);
    // The standard library needs an open file for every level.
    remove_tree(&root_dir, OsStr::new("d")).unwrap();
}

#[test]
fn every_subdirectory_of_a_large_directory_counts_once() {
    let root = tempfile::tempdir().unwrap();
    for index in 0..2500 {
        let directory = root.path().join(format!("namespace/{index}"));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("file"), "x").unwrap();
    }
    let budget = WorkspaceBudget::new(root.path(), 1 << 20).unwrap();
    budget.measure();
    assert_eq!(budget.used_bytes(), 2500);
}
