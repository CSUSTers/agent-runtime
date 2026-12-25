//! Removes directory trees. The number of open files does not depend on the number or the depth of
//! the directories.
use crate::workspace_fs::adjacent_temporary_name_io;
use cap_fs_ext::DirExt as _;
use cap_std::fs::Dir;
use std::{ffi::OsStr, io};

/// So that one huge directory, or one that a command keeps filling, does not hold up the others.
const ENTRIES_PER_VISIT: usize = 10_000;

/// Removes `name` and, if it is a directory, everything in it. Returns false when it does not
/// exist.
pub(crate) fn remove_tree(parent: &Dir, name: &OsStr) -> io::Result<bool> {
    match parent.symlink_metadata(name) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return parent.remove_file(name).map(|()| true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    make_accessible(parent, name)?;
    empty_directory(&parent.open_dir_nofollow(name)?, || false)?;
    parent.remove_dir(name)?;
    Ok(true)
}

/// Removes everything in `root`. Commands may still work in the directories below it, so every
/// step starts at an open directory and follows no link.
///
/// Fails when nothing more can be removed, or when `stop` returns true. Trying again later goes on
/// with the rest.
pub(crate) fn empty_directory(root: &Dir, stop: impl Fn() -> bool) -> io::Result<()> {
    loop {
        let mut empty = true;
        let mut removed = false;
        let mut failure = None;
        for entry in root.entries()? {
            empty = false;
            if stop() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let name = entry?.file_name();
            let result = if is_dir(root, &name) {
                flatten_directory(root, &name, &mut removed)
            } else {
                root.remove_file(&name)
            };
            match result {
                Ok(()) => removed = true,
                Err(error) => failure = Some(error),
            }
        }
        if empty {
            return Ok(());
        }
        if !removed {
            return Err(failure.unwrap_or_else(|| io::ErrorKind::DirectoryNotEmpty.into()));
        }
    }
}

/// Removes the files of a directory in `root`, moves its subdirectories to `root` and removes it if
/// nothing is left.
fn flatten_directory(root: &Dir, name: &OsStr, removed: &mut bool) -> io::Result<()> {
    make_accessible(root, name)?;
    let directory = root.open_dir_nofollow(name)?;
    let mut failure = None;
    for entry in directory.entries()?.take(ENTRIES_PER_VISIT) {
        let child = entry?.file_name();
        let result = if !is_dir(&directory, &child) {
            directory.remove_file(&child)
        } else if directory.remove_dir(&child).is_ok() {
            Ok(())
        } else {
            // A directory can only be moved by somebody who may write to it.
            make_accessible(&directory, &child)
                .and_then(|()| adjacent_temporary_name_io(OsStr::new("")))
                .and_then(|new_name| directory.rename(&child, root, new_name))
        };
        match result {
            Ok(()) => *removed = true,
            Err(error) => failure = Some(error),
        }
    }
    root.remove_dir(name)
        .map_err(|error| failure.unwrap_or(error))
}

fn is_dir(parent: &Dir, name: &OsStr) -> bool {
    parent
        .symlink_metadata(name)
        .is_ok_and(|metadata| metadata.is_dir())
}

/// Gives the owner all permissions for a directory. If a command puts a link in its place, this can
/// change the target of the link, but only below `parent`.
#[cfg(unix)]
pub(crate) fn make_accessible(parent: &Dir, name: &OsStr) -> io::Result<()> {
    use cap_std::fs::{Permissions, PermissionsExt as _};

    let mode = parent.symlink_metadata(name)?.permissions().mode();
    if mode & 0o700 == 0o700 {
        return Ok(());
    }
    parent.set_permissions(name, Permissions::from_mode(mode | 0o700))
}

#[cfg(not(unix))]
pub(crate) fn make_accessible(_parent: &Dir, _name: &OsStr) -> io::Result<()> {
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use cap_std::ambient_authority;
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    use std::{
        fs,
        os::unix::fs::PermissionsExt as _,
        path::Path,
        process::Command,
        time::{Duration, Instant},
    };

    fn open(path: &Path) -> Dir {
        Dir::open_ambient_dir(path, ambient_authority()).unwrap()
    }

    /// The limit for open files belongs to the whole process, so this test runs in its own one.
    #[test]
    fn wide_and_deep_trees_need_few_open_files() {
        const CHILD: &str = "REMOVE_TREE_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "remove_tree::tests::wide_and_deep_trees_need_few_open_files",
                ])
                .env(CHILD, "1")
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let tree = root.path().join("tree");
        for index in 0..500 {
            fs::create_dir_all(tree.join(format!("wide/{index}/child"))).unwrap();
        }
        // Longer than the longest path that a system call accepts.
        let mut deep = open(&tree);
        for _ in 0..3000 {
            deep.create_dir("d").unwrap();
            deep.write("file", "").unwrap();
            deep = deep.open_dir("d").unwrap();
        }
        drop(deep);

        let limit = getrlimit(Resource::Nofile);
        setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(32),
                ..limit
            },
        )
        .unwrap();
        assert!(remove_tree(&open(root.path()), OsStr::new("tree")).unwrap());
        assert!(!tree.exists());
    }

    #[test]
    fn permissions_and_links_do_not_get_in_the_way() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(outside.path().join("kept")).unwrap();
        fs::write(outside.path().join("kept/file"), "").unwrap();
        let tree = root.path().join("tree");
        fs::create_dir_all(tree.join("a/b/c")).unwrap();
        fs::write(tree.join("a/b/c/file"), "").unwrap();
        for link in ["link", "a/link", "a/b/link"] {
            std::os::unix::fs::symlink(outside.path(), tree.join(link)).unwrap();
        }
        for directory in ["a/b/c", "a/b", "a", ""] {
            let mode = fs::Permissions::from_mode(0o000);
            fs::set_permissions(tree.join(directory), mode).unwrap();
        }

        assert!(remove_tree(&open(root.path()), OsStr::new("tree")).unwrap());
        assert!(!tree.exists());
        assert!(outside.path().join("kept/file").exists());
        assert!(!remove_tree(&open(root.path()), OsStr::new("tree")).unwrap());
    }

    #[test]
    fn links_that_appear_during_the_removal_are_not_followed() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        for index in 0..20 {
            fs::write(outside.path().join(index.to_string()), "").unwrap();
        }
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            // A command that works in a directory that is being removed.
            scope.spawn(|| {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let Ok(entries) = fs::read_dir(root.path()) else {
                        continue;
                    };
                    for entry in entries.flatten() {
                        let path = entry.path().join("swapped");
                        let _ = fs::remove_dir(&path);
                        let _ = std::os::unix::fs::symlink(outside.path(), &path);
                        let _ = fs::remove_file(&path);
                        let _ = fs::create_dir(&path);
                    }
                }
            });
            for _ in 0..50 {
                fs::create_dir_all(root.path().join("tree")).unwrap();
                // Without a limit this would go on as long as the command.
                let start = Instant::now();
                let limit = || start.elapsed() > Duration::from_millis(20);
                let _ = empty_directory(&open(root.path()), limit);
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        empty_directory(&open(root.path()), || false).unwrap();
        // The thread above can add something itself.
        for index in 0..20 {
            assert!(outside.path().join(index.to_string()).exists());
        }
    }
}
