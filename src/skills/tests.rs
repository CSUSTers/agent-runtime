use super::*;
use sha2::Sha256;
use std::{fs, path::Path};
use tempfile::tempdir;

fn write_skill(root: &Path, name: &str, content: &[u8]) {
    let skill = root.join(name);
    fs::create_dir_all(&skill).unwrap();
    fs::write(skill.join("SKILL.md"), content).unwrap();
}

fn canonical_bytes_for_test(schema_version: u32, skills: &[SkillDescriptor]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut write = |value: &str| {
        bytes.extend_from_slice(&(value.len() as u64).to_be_bytes());
        bytes.extend_from_slice(value.as_bytes());
    };
    write(&schema_version.to_string());
    write(&skills.len().to_string());
    for skill in skills {
        for value in [
            &skill.name,
            &skill.description,
            &skill.content,
            &skill.sha256,
            &skill.source,
            &skill.virtual_path,
        ] {
            write(value);
        }
    }
    bytes
}

#[test]
fn runtime_skill_snapshot_loads_only_direct_children_and_preserves_content() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("README.md"), "ignored").unwrap();
    write_skill(root.path(), "alpha", b"# Alpha\nAlpha description.\n");
    fs::create_dir_all(root.path().join("alpha/scripts")).unwrap();
    fs::write(root.path().join("alpha/scripts/tool.sh"), "ignored").unwrap();
    write_skill(
        &root.path().join("alpha/nested"),
        "ignored",
        b"# Ignored\nNot discovered.\n",
    );

    let snapshot = FrozenSkillSnapshot::load(Some(root.path())).unwrap();
    assert_eq!(snapshot.snapshot().skills.len(), 1);
    assert_eq!(snapshot.snapshot().skills[0].name, "alpha");
    assert_eq!(snapshot.snapshot().skills[0].source, "runtime-global");
    assert_eq!(
        snapshot.snapshot().skills[0].virtual_path,
        "/skills/alpha/SKILL.md"
    );
    assert_eq!(
        snapshot.snapshot().skills[0].content,
        "# Alpha\nAlpha description.\n"
    );
    assert!(
        FrozenSkillSnapshot::load(None)
            .unwrap()
            .snapshot()
            .skills
            .is_empty()
    );
}

fn load(root: &Path) -> FrozenSkillSnapshot {
    FrozenSkillSnapshot::load(Some(root)).unwrap()
}

fn skipped(root: &Path) -> Vec<(String, &'static str, String)> {
    load(root)
        .skipped()
        .iter()
        .map(|skill| (skill.name.clone(), skill.reason, skill.detail.clone()))
        .collect()
}

fn load_error(root: &Path) -> String {
    FrozenSkillSnapshot::load(Some(root))
        .unwrap_err()
        .to_string()
}

#[test]
fn unusable_skills_are_skipped_with_a_reason_and_the_others_load() {
    let root = tempdir().unwrap();
    write_skill(root.path(), "good", b"# Good\nWorks.\n");
    write_skill(root.path(), "a-utf8", b"# Alpha\n\xff");
    write_skill(root.path(), "b-big", &vec![b'a'; MAX_SKILL_FILE_BYTES + 1]);
    write_skill(root.path(), "c-empty", b"");
    write_skill(root.path(), "d-headings", b"# Only\n## headings\n");
    write_skill(root.path(), "my_skill", b"# Name\nWrong name.\n");
    fs::create_dir(root.path().join("assets")).unwrap();
    write_skill(
        root.path(),
        "exact-limit",
        &vec![b'a'; MAX_SKILL_FILE_BYTES],
    );

    let snapshot = load(root.path());
    let names = snapshot.snapshot().skills.iter().map(|skill| &skill.name);
    assert_eq!(names.collect::<Vec<_>>(), ["exact-limit", "good"]);
    let skipped = skipped(root.path());
    assert_eq!(
        skipped
            .iter()
            .map(|(name, reason, detail)| (name.as_str(), *reason, detail.as_str()))
            .collect::<Vec<_>>(),
        [
            (
                "a-utf8",
                "skill_file_invalid",
                "SKILL.md is not valid UTF-8"
            ),
            ("assets", "skill_file_missing", "SKILL.md does not exist"),
            (
                "b-big",
                "skill_file_invalid",
                "SKILL.md exceeds 65536 bytes"
            ),
            (
                "c-empty",
                "skill_file_invalid",
                "SKILL.md has neither a description nor text besides headings"
            ),
            (
                "d-headings",
                "skill_file_invalid",
                "SKILL.md has neither a description nor text besides headings"
            ),
            (
                "my_skill",
                "name_invalid",
                "use a-z, 0-9 and hyphens, at most 64 characters, no hyphen at the start"
            ),
        ]
    );
}

#[test]
fn entries_of_other_tools_are_not_reported() {
    let root = tempdir().unwrap();
    write_skill(root.path(), "alpha", b"# Alpha\nDescription\n");
    for name in [".git", "lost+found", ".github"] {
        fs::create_dir(root.path().join(name)).unwrap();
    }
    fs::write(root.path().join("README.md"), "ignored").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("alpha", root.path().join("..data")).unwrap();

    let snapshot = load(root.path());
    assert_eq!(snapshot.snapshot().skills.len(), 1);
    assert_eq!(snapshot.skipped(), []);
}

#[test]
fn too_many_skills_or_too_much_content_stop_the_start_and_name_the_limit() {
    let count = tempdir().unwrap();
    for index in 0..MAX_SKILLS_PER_SOURCE {
        write_skill(count.path(), &format!("skill-{index}"), b"Description\n");
    }
    // Entries that are no skills do not count.
    fs::create_dir(count.path().join(".git")).unwrap();
    fs::create_dir(count.path().join("assets")).unwrap();
    assert_eq!(load(count.path()).snapshot().skills.len(), 128);
    write_skill(count.path(), "one-more", b"Description\n");
    assert_eq!(
        load_error(count.path()),
        "skills root contains more than 128 skills"
    );

    let content = tempdir().unwrap();
    for index in 0..17 {
        write_skill(
            content.path(),
            &format!("skill-{index}"),
            &vec![b'a'; MAX_SKILL_FILE_BYTES],
        );
    }
    assert_eq!(
        load_error(content.path()),
        "the SKILL.md files together exceed 1048576 bytes"
    );
}

#[cfg(unix)]
#[test]
fn symbolic_links_and_special_files_are_never_followed_or_opened() {
    use std::os::unix::fs::symlink;

    let fixture = tempdir().unwrap();
    let target = fixture.path().join("target");
    write_skill(&target, "alpha", b"# Alpha\nDescription\n");
    let root_link = fixture.path().join("root-link");
    symlink(&target, &root_link).unwrap();
    assert!(FrozenSkillSnapshot::load(Some(&root_link)).is_err());

    let root = fixture.path().join("root");
    fs::create_dir_all(root.join("file-link")).unwrap();
    fs::create_dir(root.join("fifo")).unwrap();
    fs::create_dir_all(root.join("directory/SKILL.md")).unwrap();
    symlink(target.join("alpha"), root.join("link")).unwrap();
    symlink(
        target.join("alpha/SKILL.md"),
        root.join("file-link/SKILL.md"),
    )
    .unwrap();
    make_fifo(&root.join("fifo/SKILL.md"));
    make_fifo(&root.join("top-fifo"));

    let expected = [
        (
            "directory",
            "skill_file_invalid",
            "SKILL.md cannot be read: path is a directory",
        ),
        (
            "fifo",
            "skill_file_invalid",
            "SKILL.md cannot be read: path is not a regular file",
        ),
        (
            "file-link",
            "skill_file_invalid",
            "SKILL.md is a symbolic link",
        ),
        ("link", "not_a_directory", "is a symbolic link"),
        ("top-fifo", "not_a_directory", "is a special file"),
    ]
    .map(|(name, reason, detail)| (name.to_string(), reason, detail.to_string()));
    assert_eq!(skipped(&root), expected);

    make_fifo(&root.join(".env"));
    assert_eq!(
        load_error(&root),
        "skills root: .env must not be a special file"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn names_that_cannot_be_masked_stop_the_start() {
    use std::os::unix::ffi::OsStrExt as _;

    let root = tempdir().unwrap();
    fs::create_dir(root.path().join(OsStr::from_bytes(b"caf\xe9"))).unwrap();
    assert!(load_error(root.path()).contains("not valid UTF-8"));
}

#[cfg(unix)]
fn make_fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn runtime_skill_description_and_hash_match_cross_language_vector() {
    let root = tempdir().unwrap();
    write_skill(root.path(), "alpha", b"# Alpha\nAlpha skill.\n");

    let snapshot = FrozenSkillSnapshot::load(Some(root.path())).unwrap();
    let skill = &snapshot.snapshot().skills[0];
    assert_eq!(snapshot.snapshot().schema_version, 2);
    assert_eq!(skill.description, "Alpha skill.");
    assert_eq!(
        skill.sha256,
        "1fbaf47fc271ddf43f40756a9a3d2776156e7e2c6472bf9bf4cd66ea143be574"
    );
    assert_eq!(
        snapshot.snapshot().snapshot_sha256,
        "0a5137c03d18be449bf721defa3fd01e7d126ee268aca3baf497595f35c1197f"
    );
    let expected = crate::hex_string(&Sha256::digest(canonical_bytes_for_test(
        SKILL_SCHEMA_VERSION,
        &snapshot.snapshot().skills,
    )));
    assert_eq!(snapshot.snapshot().snapshot_sha256, expected);
    assert_eq!(
        snapshot.json_bytes(),
        Bytes::from(serde_json::to_vec(snapshot.snapshot()).unwrap())
    );

    let content = "---\nname: beta\ndescription: Demo skill\n---\n# Demo\nbody\n";
    write_skill(root.path(), "beta", content.as_bytes());
    let snapshot = load(root.path());
    let skill = &snapshot.snapshot().skills[1];
    assert_eq!(skill.description, "Demo skill");
    assert_eq!(skill.content, content);
    assert_eq!(skill.sha256, crate::hash(content));
}

#[test]
fn frozen_runtime_skill_snapshot_ignores_post_startup_file_changes() {
    let root = tempdir().unwrap();
    write_skill(root.path(), "alpha", b"# Alpha\nBefore startup.\n");
    let frozen = FrozenSkillSnapshot::load(Some(root.path())).unwrap();
    fs::write(
        root.path().join("alpha/SKILL.md"),
        b"# Alpha\nAfter startup.\n",
    )
    .unwrap();

    assert_eq!(
        frozen.snapshot().skills[0].content,
        "# Alpha\nBefore startup.\n"
    );
}

#[test]
fn runtime_skill_environment_is_private_and_frozen_without_changing_public_hash() {
    let root = tempdir().unwrap();
    write_skill(root.path(), "alpha", b"# Alpha\nBefore startup.\n");
    let before = FrozenSkillSnapshot::load(Some(root.path())).unwrap();
    let public_bytes = before.json_bytes();
    let public_hash = before.snapshot().snapshot_sha256.clone();

    let env_path = root.path().join("alpha/.env");
    fs::write(&env_path, b"API_KEY=private-startup-marker\n").unwrap();
    let frozen = FrozenSkillSnapshot::load(Some(root.path())).unwrap();
    let skill = &frozen.snapshot().skills[0];
    let environment = frozen
        .skill_environment(&skill.name, &skill.sha256)
        .unwrap();
    assert_eq!(frozen.json_bytes(), public_bytes);
    assert_eq!(frozen.snapshot().snapshot_sha256, public_hash);
    assert!(!String::from_utf8_lossy(&frozen.json_bytes()).contains("private-startup-marker"));
    assert!(!format!("{frozen:?}").contains("private-startup-marker"));
    assert!(frozen.skill_environment("other", &skill.sha256).is_none());
    assert!(
        frozen
            .skill_environment(&skill.name, "wrong-hash")
            .is_none()
    );
    assert!(
        before
            .skill_environment(&skill.name, &skill.sha256)
            .is_some()
    );

    fs::write(&env_path, b"API_KEY=replaced-marker\n").unwrap();
    assert!(std::ptr::eq(
        environment,
        frozen
            .skill_environment(&skill.name, &skill.sha256)
            .unwrap()
    ));
    assert!(!format!("{frozen:?}").contains("replaced-marker"));
    let reloaded = FrozenSkillSnapshot::load(Some(root.path())).unwrap();
    assert_eq!(reloaded.json_bytes(), frozen.json_bytes());
    assert!(
        reloaded
            .skill_environment(&skill.name, &skill.sha256)
            .is_some()
    );
    let copied = frozen.clone();
    assert!(
        copied
            .skill_environment(&skill.name, &skill.sha256)
            .is_some()
    );
}

#[test]
fn invalid_skill_environment_skips_the_skill_without_exposing_path_or_values() {
    let root = tempdir().unwrap();
    write_skill(root.path(), "alpha", b"# Alpha\nDescription\n");
    write_skill(root.path(), "beta", b"# Beta\nDescription\n");
    let env_path = root.path().join("alpha/.env");

    let comment = |length: usize| format!("#{}", "a".repeat(length - 1)).into_bytes();
    for valid in [b"# comment\n".to_vec(), comment(8192)] {
        fs::write(&env_path, valid).unwrap();
        assert_eq!(skipped(root.path()), []);
    }
    for (invalid, detail) in [
        (
            b"API_KEY=private-marker\nAPI_KEY=duplicate\n".to_vec(),
            "line 2: runtime_env_duplicate: API_KEY",
        ),
        (
            b"NO_EQUALS private-marker\n".to_vec(),
            "line 1: expected NAME=VALUE",
        ),
        (
            b"A=b\nLD_PRELOAD=private-marker\n".to_vec(),
            "line 2: runtime_env_reserved: LD_PRELOAD",
        ),
        (
            b"API_KEY=\xffprivate-marker\n".to_vec(),
            ".env is not valid UTF-8",
        ),
        (comment(8193), ".env exceeds 8192 bytes"),
    ] {
        fs::write(&env_path, invalid).unwrap();
        let frozen = load(root.path());
        assert_eq!(frozen.snapshot().skills.len(), 1);
        assert_eq!(frozen.snapshot().skills[0].name, "beta");
        assert_eq!(
            frozen.skipped(),
            [SkippedSkill {
                name: "alpha".into(),
                reason: "env_invalid",
                detail: detail.into()
            }]
        );
        assert!(!format!("{frozen:?}").contains("private-marker"));
    }
}

#[cfg(unix)]
#[test]
fn skill_environment_that_is_a_directory_or_link_does_not_count_as_missing() {
    let fixture = tempdir().unwrap();
    let root = fixture.path().join("root");
    write_skill(&root, "alpha", b"# Alpha\nDescription\n");
    let env_path = root.join("alpha/.env");
    fs::create_dir(&env_path).unwrap();
    assert_eq!(skipped(&root)[0].1, "env_invalid");
    fs::remove_dir(&env_path).unwrap();

    // Also a link whose target does not exist.
    std::os::unix::fs::symlink(fixture.path().join("target.env"), &env_path).unwrap();
    let (_, reason, detail) = skipped(&root).remove(0);
    assert_eq!(
        (reason, &*detail),
        ("env_invalid", ".env is a symbolic link")
    );
}

#[cfg(unix)]
#[test]
fn skill_environment_that_is_a_fifo_or_unreadable_skips_the_skill() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempdir().unwrap();
    write_skill(root.path(), "alpha", b"# Alpha\nDescription\n");
    let env = root.path().join("alpha/.env");
    make_fifo(&env);
    assert_eq!(
        skipped(root.path())[0].2,
        ".env cannot be read: path is not a regular file"
    );

    fs::remove_file(&env).unwrap();
    fs::write(&env, b"API_KEY=private-marker\n").unwrap();
    fs::set_permissions(&env, fs::Permissions::from_mode(0o0)).unwrap();
    // Root can read it.
    if fs::File::open(&env).is_err() {
        let detail = &skipped(root.path())[0].2;
        assert!(detail.starts_with(".env cannot be read: "), "{detail}");
    }
}
