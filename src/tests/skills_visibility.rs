use super::*;

/// One usable skill next to a `.git` directory, a skill with a rejected `.env`, and a directory
/// that nobody may read.
fn state_with_unusable_entries() -> AppState {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    let mut state = test_state();
    state.max_output_chars = 4096;
    let root = state.skills_root.clone().unwrap();
    for (path, content) in [
        ("good/SKILL.md", "# Good\nmarker-good"),
        ("good/.github/notes.txt", "marker-good-nested"),
        (".git/config", "marker-git"),
        ("broken/SKILL.md", "# Broken\nmarker-broken"),
        ("broken/.env", "LD_PRELOAD=marker-value\n"),
        ("my_skill/SKILL.md", "# Name\nmarker-name"),
        ("lost+found/file", "marker-lost"),
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    fs::set_permissions(root.join("lost+found"), fs::Permissions::from_mode(0o0)).unwrap();
    std::os::unix::fs::symlink(".git", root.join("..data")).unwrap();
    state.skill_snapshot = skills::FrozenSkillSnapshot::load(Some(&root)).unwrap();
    state
}

#[tokio::test]
async fn status_lists_skipped_skills_and_stays_ok() {
    let state = state_with_unusable_entries();
    let root = state.skills_root.clone().unwrap();
    let app = app(state);

    let response = app.clone().oneshot(get_request("/v1/status")).await;
    let status = error_body(response.unwrap()).await;
    assert_eq!(status["ok"], true);
    assert_eq!(
        status["skills_skipped"],
        json!([
            {
                "name": "broken",
                "reason": "env_invalid",
                "detail": "line 1: runtime_env_reserved: LD_PRELOAD",
            },
            {
                "name": "my_skill",
                "reason": "name_invalid",
                "detail": "use a-z, 0-9 and hyphens, at most 64 characters, no hyphen at the start",
            },
        ])
    );
    let skipped = status["skills_skipped"].to_string();
    assert!(!skipped.contains("marker"));
    assert!(!skipped.contains(root.to_str().unwrap()));

    let response = app.oneshot(get_request("/v1/skills")).await.unwrap();
    let skills = error_body(response).await;
    assert_eq!(skills["skills"].as_array().unwrap().len(), 1);
    assert!(skills.get("skills_skipped").is_none());
}

#[tokio::test]
async fn file_endpoints_hide_everything_that_is_not_a_usable_skill() {
    let app = app(state_with_unusable_entries());
    let post = async |path: &str, target: &str| {
        let body = json!({"path": target, "pattern": "marker"});
        call(&app, path, body).await
    };

    for target in [
        "/skills/.git/config",
        "/skills/broken/SKILL.md",
        "/skills/my_skill/SKILL.md",
        "/skills/lost+found/file",
        "/skills/..data/config",
        "/skills/.git",
    ] {
        for endpoint in ["/v1/read", "/v1/grep", "/v1/list", "/v1/stat"] {
            let (status, body) = post(endpoint, target).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{endpoint} {target}");
            assert_eq!(body["code"], "path_not_allowed");
        }
    }
    let (status, body) = post("/v1/grep", "/skills").await;
    assert_eq!(status, StatusCode::OK);
    // The names count only directly below the skills root.
    let mut lines = body["output"].as_str().unwrap().lines().collect::<Vec<_>>();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "/skills/good/.github/notes.txt:1:marker-good-nested",
            "/skills/good/SKILL.md:2:marker-good"
        ]
    );
    for recursive in [false, true] {
        let request = json!({"path": "/skills", "recursive": recursive});
        let (_, body) = call(&app, "/v1/list", request).await;
        let entries = body["entries"].as_array().unwrap().iter();
        let top = entries
            .map(|entry| entry["path"].as_str().unwrap())
            .filter(|path| path.matches('/').count() == 2)
            .collect::<Vec<_>>();
        assert_eq!(top, ["/skills/good"], "{body}");
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandboxes_cover_everything_that_is_not_a_usable_skill() {
    let mut state = state_with_unusable_entries();
    let hidden = [".git", "broken", "lost+found", "my_skill"];
    let identity = valid_identity(&common("ns", "run"));
    let cwd = test_workspace(&state, "ns");

    state.bash_sandbox.effective = BashSandboxMode::Namespace;
    let (_, sandbox, cleanup) =
        shell_exec_target(&state, &identity, "ns", "true", &cwd, "/workspace")
            .await
            .unwrap();
    exec::cleanup_directory(cleanup.as_deref()).await.unwrap();
    let exec::ExecSandboxSpec::Namespace(spec) = sandbox else {
        panic!("expected namespace")
    };
    let masks = spec.skills_dotenv_masks.iter().map(|mask| {
        assert!(mask.kind == exec::DotenvMaskKind::Directory);
        mask.relative_path.as_str()
    });
    assert_eq!(masks.collect::<Vec<_>>(), hidden);

    state.bash_sandbox.effective = BashSandboxMode::Proot;
    let (target, _, cleanup) =
        shell_exec_target(&state, &identity, "proot", "true", &cwd, "/workspace")
            .await
            .unwrap();
    let jail = cleanup.unwrap();
    for name in hidden {
        let bind = format!("{}/.empty-dotenv-mask:/skills/{name}", jail.display());
        assert!(target.args.contains(&bind), "{bind}");
    }
    exec::cleanup_directory(Some(&jail)).await.unwrap();
}

#[tokio::test]
async fn proot_commands_see_only_usable_skills_when_available() {
    if !proot_available() {
        return;
    }
    let mut state = state_with_unusable_entries();
    state.bash_sandbox.effective = BashSandboxMode::Proot;
    let command = "cat /skills/good/SKILL.md; \
        cat /skills/*/* /skills/.git/* /skills/..data/* 2>/dev/null | grep -c marker";
    let (_, body) = call(&app(state), "/v1/bash", json!({"command": command})).await;
    // The second number is the usable skill again.
    assert_eq!(body["stdout"], "# Good\nmarker-good1\n", "{body}");
}
