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

#[tokio::test]
async fn file_endpoints_hide_what_commands_cannot_see() {
    let (mut state, skills) = skills_with_links();
    state.max_output_chars = 4096;
    // `linked` is skipped because its `.env` is a link; the target is in a usable skill.
    for skill in ["alpha", "beta"] {
        std::fs::write(skills.join(skill).join("SKILL.md"), "Description\n").unwrap();
    }
    std::fs::remove_file(skills.join("beta/.env")).unwrap();
    std::fs::remove_file(skills.join("alpha/.env")).unwrap();
    std::fs::write(skills.join("alpha/token"), "token-secret\n").unwrap();
    std::fs::create_dir(skills.join("linked")).unwrap();
    std::fs::write(skills.join("linked/SKILL.md"), "Description\n").unwrap();
    symlink("../alpha/token", skills.join("linked/.env")).unwrap();
    symlink("../shared", skills.join("beta/config/dir.env")).unwrap();
    std::fs::create_dir(skills.join("beta/more")).unwrap();
    symlink("../shared", skills.join("beta/more/.env")).unwrap();
    state.skill_snapshot = skills::FrozenSkillSnapshot::load(Some(&skills)).unwrap();
    assert_eq!(state.skill_snapshot.snapshot().skills.len(), 2);
    let hidden = [
        "alpha/token",
        "beta/config/prod.env",
        "beta/shared",
        "linked",
    ];
    assert_eq!(masks(&state).await.unwrap(), hidden);

    let app = app(state);
    let post = async |endpoint: &str, path: &str| {
        let body = json!({"path": path, "pattern": "secret", "recursive": true});
        call(&app, endpoint, body).await
    };
    for path in hidden.iter().chain(&["beta/shared/key"]) {
        for endpoint in ["/v1/read", "/v1/grep", "/v1/list", "/v1/stat"] {
            let (status, body) = post(endpoint, &format!("/skills/{path}")).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{endpoint} {path} {body}");
        }
    }
    let (_, found) = post("/v1/grep", "/skills").await;
    assert!(found.get("output").is_none(), "{found}");
    let (_, list) = post("/v1/list", "/skills").await;
    let paths = list["entries"].as_array().unwrap().iter();
    let files = paths
        .filter(|entry| entry["type"] == "file")
        .map(|entry| entry["path"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        files,
        [
            "/skills/alpha/SKILL.md",
            "/skills/alpha/tool",
            "/skills/beta/SKILL.md"
        ]
    );
    let (status, _) = post("/v1/read", "/skills/alpha/tool").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn targets_of_dotenv_links_are_hidden_wherever_the_link_is() {
    use std::os::unix::fs::PermissionsExt as _;

    let mut state = test_state();
    state.bash_sandbox.effective = BashSandboxMode::Namespace;
    let skills = state.skills_root.clone().unwrap();
    for (link, target) in [
        ("alpha/config", "alpha/first"),
        ("not_a_skill/a/b", "alpha/second"),
        (".other/a/b", "alpha/third"),
    ] {
        std::fs::create_dir_all(skills.join(link)).unwrap();
        std::fs::write(skills.join(target), "secret\n").unwrap();
        let up = "../".repeat(Path::new(link).components().count());
        symlink(format!("{up}{target}"), skills.join(link).join(".env")).unwrap();
    }
    std::fs::write(skills.join("alpha/SKILL.md"), "Description\n").unwrap();
    let locked = skills.join("not_a_skill/locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    state.skill_snapshot = skills::FrozenSkillSnapshot::load(Some(&skills)).unwrap();

    let masks = masks(&state).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        masks.unwrap(),
        [
            ".other",
            "alpha/first",
            "alpha/second",
            "alpha/third",
            "not_a_skill"
        ]
    );
}

#[tokio::test]
async fn links_in_a_hidden_directory_cause_no_error() {
    let mut state = test_state();
    state.bash_sandbox.effective = BashSandboxMode::Namespace;
    let skills = state.skills_root.clone().unwrap();
    std::fs::create_dir(skills.join("alpha")).unwrap();
    std::fs::write(skills.join("alpha/SKILL.md"), "Description\n").unwrap();
    std::fs::write(skills.join("alpha/shared"), "secret\n").unwrap();
    let repository = skills.join("My_Repository");
    std::fs::create_dir(&repository).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(repository.join("socket")).unwrap();
    // More links than the number of paths that can be hidden.
    for index in 0..600 {
        let package = repository.join(format!("package{index}"));
        std::fs::create_dir(&package).unwrap();
        let target = ["../socket", "../../alpha/shared"][index % 2];
        symlink(target, package.join(".env")).unwrap();
    }
    state.skill_snapshot = skills::FrozenSkillSnapshot::load(Some(&skills)).unwrap();

    let masks = masks(&state).await.unwrap();
    assert_eq!(masks, ["My_Repository", "alpha/shared"]);
}
