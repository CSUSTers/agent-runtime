use super::*;
use crate::{identity::namespace_storage_key, runtime_fetch_proxy::RuntimeFetchProxyErrorCategory};

fn active_phase() -> Arc<Mutex<CommandBindingPhase>> {
    Arc::new(Mutex::new(CommandBindingPhase::Active))
}

#[test]
fn directory_sync_failure_after_the_rename_is_a_success() {
    let root = tempfile::tempdir().unwrap();
    let namespace_key = namespace_storage_key("ns");
    std::fs::create_dir(root.path().join(&namespace_key)).unwrap();
    let budget = WorkspaceBudget::new(root.path(), 1024).unwrap();
    let mut output = OutputCommitGuard::new_inner(
        root.path(),
        &namespace_key,
        "/workspace/result.txt",
        &budget,
        active_phase(),
        Arc::new(|_| Err(io::Error::other("injected directory sync failure"))),
    )
    .unwrap();
    output.write_chunk(b"committed-value").unwrap();

    let outcome = output.commit_if_active().unwrap();

    assert_eq!(outcome, super::OutputCommitOutcome::Committed);
    assert_eq!(
        std::fs::read(root.path().join(namespace_key).join("result.txt")).unwrap(),
        b"committed-value"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn write_and_sync_failures_keep_the_old_file() {
    // /dev/full rejects writes; /dev/null accepts them but cannot be synced.
    for (device, category) in [
        ("/dev/full", RuntimeFetchProxyErrorCategory::Policy),
        ("/dev/null", RuntimeFetchProxyErrorCategory::Internal),
    ] {
        let root = tempfile::tempdir().unwrap();
        let namespace = root.path().join(namespace_storage_key("ns"));
        std::fs::create_dir(&namespace).unwrap();
        std::fs::write(namespace.join("result.txt"), b"old").unwrap();
        let budget = WorkspaceBudget::new(root.path(), 1024).unwrap();
        let mut output = OutputCommitGuard::new(
            root.path(),
            "ns",
            "/workspace/result.txt",
            &budget,
            active_phase(),
        )
        .unwrap();
        let handle = std::fs::OpenOptions::new()
            .write(true)
            .open(device)
            .unwrap();
        output.file = Some(cap_std::fs::File::from_std(handle));

        let error = match output.write_chunk(b"new") {
            Ok(()) => output.commit_if_active().unwrap_err(),
            Err(error) => {
                drop(output);
                error
            }
        };

        assert_eq!(error.category(), category, "{device}");
        assert_eq!(std::fs::read(namespace.join("result.txt")).unwrap(), b"old");
        assert_eq!(
            std::fs::read_dir(&namespace).unwrap().count(),
            1,
            "{device}"
        );
    }
}

#[test]
fn unsafe_or_busy_destination_is_a_policy_error() {
    let root = tempfile::tempdir().unwrap();
    let budget = WorkspaceBudget::new(root.path(), 1024).unwrap();
    let open = |path| OutputCommitGuard::new(root.path(), "ns", path, &budget, active_phase());
    let busy = open("/workspace/busy").unwrap();

    for path in ["/workspace/../escape", "/workspace/busy"] {
        let error = open(path).err().expect("destination must be rejected");
        assert_eq!(
            error.category(),
            RuntimeFetchProxyErrorCategory::Policy,
            "{path}"
        );
    }
    drop(busy);
    open("/workspace/busy").unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn uncreatable_output_directory_is_an_internal_error() {
    let root = Path::new("/proc/self/fdinfo");
    let budget = WorkspaceBudget::new(root, 1024).unwrap();
    let error = OutputCommitGuard::new(root, "ns", "/workspace/result", &budget, active_phase())
        .err()
        .expect("/proc cannot hold a workspace directory");

    assert_eq!(error.category(), RuntimeFetchProxyErrorCategory::Internal);
}
