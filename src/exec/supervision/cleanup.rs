use super::super::*;
use crate::remove_tree::remove_tree;
use cap_std::fs::Dir;

pub(crate) async fn cleanup_directory(directory: Option<&Path>) -> io::Result<()> {
    let Some(directory) = directory else {
        return Ok(());
    };
    let directory = directory.to_path_buf();
    tokio::task::spawn_blocking(move || match remove_directory(&directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    })
    .await
    .map_err(io::Error::other)?
}

fn remove_directory(path: &Path) -> io::Result<()> {
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let parent = open_parent(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    if !parent.symlink_metadata(name)?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    remove_tree(&parent, name).map(|_| ())
}

#[cfg(target_os = "linux")]
fn open_parent(path: &Path) -> io::Result<Dir> {
    crate::sandbox::namespace::open_dir_nofollow(path).map(Dir::from_std_file)
}

#[cfg(not(target_os = "linux"))]
fn open_parent(path: &Path) -> io::Result<Dir> {
    Dir::open_ambient_dir(path, cap_std::ambient_authority())
}

/// Kills the process group that a command starts in, if it still exists.
#[cfg(unix)]
pub(in crate::exec) fn kill_process_group(child_id: Option<u32>) {
    use rustix::process::{Pid, Signal, kill_process_group};

    if let Some(pid) = child_id
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw)
    {
        let _ = kill_process_group(pid, Signal::KILL);
    }
}

#[cfg(not(unix))]
pub(in crate::exec) fn kill_process_group(_child_id: Option<u32>) {}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::cleanup_directory;
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    use std::{fs, process::Command};

    /// The limit for open files belongs to the whole process, so this test runs in its own one.
    #[tokio::test]
    async fn wide_and_deep_command_directories_are_removed_with_few_open_files() {
        const CHILD: &str = "CLEANUP_DIRECTORY_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "exec::supervision::cleanup::tests::wide_and_deep_command_directories_are_removed_with_few_open_files",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{text}");
            assert!(text.contains("1 passed"), "{text}");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let wide = root.path().join("wide");
        for index in 0..5000 {
            fs::create_dir_all(wide.join(index.to_string())).unwrap();
        }
        let deep = root.path().join("deep");
        fs::create_dir_all(deep.join("d/".repeat(1000))).unwrap();

        setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(256),
                ..getrlimit(Resource::Nofile)
            },
        )
        .unwrap();
        for directory in [wide, deep] {
            cleanup_directory(Some(&directory)).await.unwrap();
            assert!(!directory.exists());
        }
        assert!(root.path().exists());
    }
}
