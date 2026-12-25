#![cfg(unix)]

use agent_runtime::config::RuntimeConfig;
use std::{fs, path::Path};

/// Reads the configuration of a runtime whose files are in `base`.
fn config(base: &Path, paths: &str) -> Result<RuntimeConfig, String> {
    let file = |name: &str| base.join(name).display().to_string();
    let mut config = RuntimeConfig::from_env(|name| {
        Some(match name {
            "AGENT_RUNTIME_SANDBOX_READONLY_PATHS" => paths.to_string(),
            "AGENT_RUNTIME_CGROUP_MODE" => "delegated".to_string(),
            "AGENT_RUNTIME_WORKSPACE_MAX_BYTES" => "1000".to_string(),
            "AGENT_RUNTIME_TOKEN" => "token".to_string(),
            "AGENT_RUNTIME_WORKSPACE_ROOT" => file("data/workspaces"),
            "AGENT_RUNTIME_SKILLS_ROOT" => file("skills"),
            "AGENT_RUNTIME_TRACE_JSONL" => file("logs/trace.jsonl"),
            "AGENT_RUNTIME_FETCH_ENABLED" => "true".to_string(),
            "AGENT_FETCH_POLICY_VERSION" => "v1".to_string(),
            "AGENT_FETCH_SOCKET" => file("broker/fetch.sock"),
            "AGENT_FETCH_HMAC_KEY_FILE" => file("link-to-secrets/key"),
            _ => return None,
        })
    })
    .map_err(|error| error.to_string())?;
    config.resolve_roots().map_err(|error| error.to_string())?;
    Ok(config)
}

#[test]
fn paths_are_replaced_by_their_real_paths() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().canonicalize().unwrap();
    fs::create_dir_all(base.join("tools-1/bin")).unwrap();
    fs::write(base.join("tools-1/file"), "").unwrap();
    std::os::unix::fs::symlink("tools-1", base.join("tools")).unwrap();
    let link = base.join("tools").display().to_string();

    assert!(
        config(&base, " ")
            .unwrap()
            .sandbox_readonly_paths
            .is_empty()
    );
    let paths =
        format!("{link}/bin:/bin-of-tools, {link}:/opt//tools/./, {link}/file:/etc/my-tool.conf");
    let paths = config(&base, &paths).unwrap().sandbox_readonly_paths;

    let paths = paths
        .iter()
        .map(|path| (path.host.as_path(), path.sandbox.to_str().unwrap()))
        .collect::<Vec<_>>();
    let real = base.join("tools-1");
    assert_eq!(
        paths,
        [
            (real.join("bin").as_path(), "/bin-of-tools"),
            (real.as_path(), "/opt/tools"),
            (real.join("file").as_path(), "/etc/my-tool.conf"),
        ]
    );
}

#[test]
fn unusable_paths_are_named_in_the_error() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().canonicalize().unwrap();
    for directory in ["free", "secrets", "logs", "skills/demo"] {
        fs::create_dir_all(base.join(directory)).unwrap();
    }
    std::os::unix::fs::symlink("secrets", base.join("link-to-secrets")).unwrap();
    std::os::unix::fs::symlink("/proc", base.join("link-to-proc")).unwrap();
    let base_name = base.display().to_string();
    let free = format!("{base_name}/free");
    for (paths, expected) in [
        ("relative".to_string(), "relative"),
        (format!("{free}/../free"), "without .."),
        (format!("{free}:relative"), "absolute"),
        (format!("{free}:/"), "not free"),
        (format!("{free}:/usr/local/free"), "/usr/local/free"),
        (format!("{free}:/tmp/free"), "/tmp/free"),
        (format!("{free}:/run"), "/run"),
        (format!("{free}:/etc"), "/etc"),
        (format!("{free}:/etc/ssl"), "/etc/ssl"),
        (format!("{free}:/etc/ssl/certs/more"), "/etc/ssl/certs/more"),
        (format!("{free}:/opt,{free}:/opt/free"), "/opt/free"),
        (free.clone(), "/free is not free"),
        (format!("{base_name}/missing:/opt"), "/missing"),
        ("/:/host".to_string(), "/:"),
        ("/sys:/host".to_string(), "/sys"),
        ("/dev/null:/null".to_string(), "/dev/null"),
        (format!("{base_name}/link-to-proc:/host"), "link-to-proc"),
        // Each of these would show something private.
        (format!("{base_name}:/opt"), "data/workspaces"),
        (format!("{base_name}/data:/opt"), "data/workspaces"),
        (format!("{base_name}/skills/demo:/opt"), "skills"),
        (format!("{base_name}/logs:/opt"), "logs/trace.jsonl"),
        (format!("{base_name}/secrets:/opt"), "secrets/key"),
    ] {
        let error = config(&base, &paths).unwrap_err();
        assert!(error.contains(expected), "{paths}: {error}");
        assert!(
            error.starts_with("AGENT_RUNTIME_SANDBOX_READONLY_PATHS: "),
            "{error}"
        );
    }
}
