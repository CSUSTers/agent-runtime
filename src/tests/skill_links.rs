use super::*;
use std::os::unix::fs::symlink;

/// Paths that the sandbox hides, or the error that a command gets.
async fn masks(state: &AppState) -> Result<Vec<String>, RuntimeError> {
    let identity = valid_identity(&common("namespace", "run"));
    let (_, sandbox, jail) = shell_exec_target(
        state,
        &identity,
        "command",
        "true",
        &state.workspace_root,
        "/workspace",
    )
    .await?;
    exec::cleanup_directory(jail.as_deref()).await.unwrap();
    let exec::ExecSandboxSpec::Namespace(spec) = sandbox else {
        panic!("expected namespace")
    };
    Ok(spec
        .skills_dotenv_masks
        .into_iter()
        .map(|mask| mask.relative_path)
        .collect())
}

fn skills_with_links() -> (AppState, PathBuf) {
    let mut state = test_state();
    state.bash_sandbox.effective = BashSandboxMode::Namespace;
    let skills = state.skills_root.clone().unwrap();
    for dir in ["alpha/bin", "beta/config", "beta/shared"] {
        std::fs::create_dir_all(skills.join(dir)).unwrap();
    }
    std::fs::write(skills.join("alpha/tool"), b"tool\n").unwrap();
    std::fs::write(skills.join("alpha/.env"), b"alpha-secret\n").unwrap();
    std::fs::write(skills.join("beta/config/prod.env"), b"beta-secret\n").unwrap();
    std::fs::write(skills.join("beta/shared/key"), b"shared-secret\n").unwrap();
    symlink("../tool", skills.join("alpha/bin/tool")).unwrap();
    symlink("../../alpha/.env", skills.join("beta/config/other")).unwrap();
    symlink("prod.env", skills.join("beta/config/.env")).unwrap();
    symlink("shared", skills.join("beta/.env")).unwrap();
    symlink("missing", skills.join("alpha/bin/.env")).unwrap();
    (state, skills)
}

#[tokio::test]
async fn links_in_skills_are_allowed_and_targets_of_dotenv_links_are_hidden() {
    let (state, skills) = skills_with_links();
    let expected = ["alpha/.env", "beta/config/prod.env", "beta/shared"];
    assert_eq!(masks(&state).await.unwrap(), expected);

    // Nothing is hidden twice.
    std::fs::write(skills.join("beta/shared/.env"), b"secret\n").unwrap();
    std::fs::create_dir(skills.join("gamma")).unwrap();
    symlink("../alpha/.env", skills.join("gamma/.env")).unwrap();
    assert_eq!(masks(&state).await.unwrap(), expected);
}

#[tokio::test]
async fn dotenv_link_out_of_the_skills_is_an_error_that_names_the_link() {
    let (state, skills) = skills_with_links();
    symlink("/etc/passwd", skills.join("beta/shared/.env")).unwrap();
    let error = masks(&state).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::SkillsInvalid);
    assert!(
        error.message.contains("/skills/beta/shared/.env"),
        "{error:?}"
    );
}

#[tokio::test]
async fn proot_hides_the_targets_of_links() {
    if !proot_available() {
        eprintln!("SKIP: proot is not available");
        return;
    }
    let (mut state, _) = skills_with_links();
    state.bash_sandbox.effective = BashSandboxMode::Proot;
    let output = run_bash_for_test(
        &state,
        &BashRequest {
            common: common("namespace", "run"),
            command: "cat /skills/alpha/bin/tool; cat /skills/beta/config/other \
                /skills/beta/config/.env /skills/beta/config/prod.env /skills/beta/.env/key 2>&1"
                .into(),
            timeout: String::new(),
            timeout_ms: None,
            bash_env_version: None,
            env: Default::default(),
            skill_env: Vec::new(),
        },
    )
    .await
    .unwrap();
    assert!(output.stdout.starts_with("tool\n"), "{output:?}");
    assert!(!output.stdout.contains("secret"), "{output:?}");
}
