use super::{
    MAX_SKILL_CONTENT_BYTES, MAX_SKILL_FILE_BYTES, MAX_SKILLS_PER_SOURCE, SkillDescriptor,
    SkillSnapshotError, SkippedSkill, frontmatter, is_canonical_skill_name, is_never_a_skill,
};
use crate::{
    error::ErrorCode,
    runtime_env::{ApplicationEnv, MAX_ENV_BYTES, parse_dotenv},
    workspace_fs::{
        is_dotenv_component, is_symlink_loop, open_regular_file_nofollow, open_skills_root_nofollow,
    },
};
use cap_fs_ext::DirExt as _;
use cap_std::fs::Dir;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io::{self, Read as _},
    path::Path,
};

#[derive(Default)]
pub(super) struct LoadedSkills {
    /// Sorted by name.
    pub(super) skills: Vec<SkillDescriptor>,
    pub(super) environments: BTreeMap<String, ApplicationEnv>,
    pub(super) skipped: Vec<SkippedSkill>,
}

/// Why a skill cannot be used: a stable reason, and details that contain neither host paths nor
/// values of environment variables.
type Problem = (&'static str, String);

pub(super) fn load_runtime_skills(root: &Path) -> Result<LoadedSkills, SkillSnapshotError> {
    let root_dir = match open_skills_root_nofollow(root) {
        Err(error) if error.code == ErrorCode::PathNotFound => {
            tracing::warn!(root = %root.display(), "the skills directory does not exist, so there are no skills");
            return Ok(LoadedSkills::default());
        }
        result => result.map_err(|error| {
            SkillSnapshotError::new(format!(
                "skills root {}: {}",
                root.display(),
                error.source.unwrap_or(error.message)
            ))
        })?,
    };
    let read_error = |error| SkillSnapshotError::new(format!("read skills root: {error}"));
    let mut names = Vec::new();
    for entry in root_dir.entries().map_err(read_error)? {
        names.push(entry.map_err(read_error)?.file_name());
    }
    names.sort_unstable();

    let mut loaded = LoadedSkills::default();
    let mut content_bytes = 0;
    for name in names {
        let file_type = root_dir
            .symlink_metadata(&name)
            .map_err(|error| SkillSnapshotError::new(format!("skills entry {name:?}: {error}")))?
            .file_type();
        if file_type.is_file() {
            continue;
        }
        // Everything else can be hidden from commands.
        if is_dotenv_component(&name) && !file_type.is_dir() && !file_type.is_symlink() {
            return Err(SkillSnapshotError::new(
                "skills root: .env must not be a special file",
            ));
        }
        // Skipped directories are hidden from commands by name, and that needs UTF-8.
        let name = name.into_string().map_err(|name| {
            SkillSnapshotError::new(format!("skills entry {name:?} is not valid UTF-8"))
        })?;
        if is_never_a_skill(name.as_ref()) {
            continue;
        }

        let skill = if file_type.is_symlink() {
            Err(("not_a_directory", "is a symbolic link".to_string()))
        } else if !file_type.is_dir() {
            Err(("not_a_directory", "is a special file".to_string()))
        } else {
            load_skill(&root_dir, &name)
        };
        match skill {
            Ok((skill, environment)) => {
                content_bytes += skill.content.len();
                loaded.skills.push(skill);
                loaded.environments.insert(name, environment);
            }
            Err((reason, detail)) => {
                tracing::warn!(skill = %name, reason, %detail, "skill skipped");
                loaded.skipped.push(SkippedSkill {
                    name,
                    reason,
                    detail,
                });
            }
        }
        if loaded.skills.len() > MAX_SKILLS_PER_SOURCE {
            return Err(SkillSnapshotError::new(format!(
                "skills root contains more than {MAX_SKILLS_PER_SOURCE} skills"
            )));
        }
        // Every skipped directory needs a mount in the sandbox of each command.
        if loaded.skipped.len() > MAX_SKILLS_PER_SOURCE {
            return Err(SkillSnapshotError::new(format!(
                "skills root contains more than {MAX_SKILLS_PER_SOURCE} entries that are not \
                 usable skills"
            )));
        }
        if content_bytes > MAX_SKILL_CONTENT_BYTES {
            return Err(SkillSnapshotError::new(format!(
                "the SKILL.md files together exceed {MAX_SKILL_CONTENT_BYTES} bytes"
            )));
        }
    }
    Ok(loaded)
}

fn load_skill(root: &Dir, name: &str) -> Result<(SkillDescriptor, ApplicationEnv), Problem> {
    if !is_canonical_skill_name(name) {
        return Err((
            "name_invalid",
            "use a-z, 0-9 and hyphens, at most 64 characters, no hyphen at the start".to_string(),
        ));
    }
    let directory = root
        .open_dir_nofollow(name)
        .map_err(|error| ("unreadable", error.to_string()))?;
    let content = match read_file(&directory, "SKILL.md", MAX_SKILL_FILE_BYTES) {
        Ok(Some(content)) => content,
        Ok(None) => {
            return Err(("skill_file_missing", "SKILL.md does not exist".to_string()));
        }
        Err(problem) => return Err(("skill_file_invalid", format!("SKILL.md {problem}"))),
    };
    let mut warnings = Vec::new();
    let description = frontmatter::description(name, &content, &mut warnings);
    for warning in warnings {
        tracing::warn!(skill = %name, %warning, "SKILL.md has a problem");
    }
    let description = description.ok_or_else(|| {
        let detail = "SKILL.md has neither a description nor text besides headings";
        ("skill_file_invalid", detail.to_string())
    })?;
    // Only a file that does not exist means that there are no variables.
    let environment = match read_file(&directory, ".env", MAX_ENV_BYTES) {
        Ok(Some(text)) => parse_dotenv(&text).map_err(|problem| ("env_invalid", problem))?,
        Ok(None) => ApplicationEnv::default(),
        Err(problem) => return Err(("env_invalid", format!(".env {problem}"))),
    };
    let skill = SkillDescriptor {
        name: name.to_string(),
        description,
        sha256: crate::hex_string(&Sha256::digest(content.as_bytes())),
        content,
        source: "runtime-global".to_string(),
        virtual_path: format!("/skills/{name}/SKILL.md"),
    };
    Ok((skill, environment))
}

fn read_file(directory: &Dir, name: &str, limit: usize) -> Result<Option<String>, String> {
    let file = match open_regular_file_nofollow(directory, OsStr::new(name)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) if is_symlink_loop(&error) => return Err("is a symbolic link".to_string()),
        Err(error) => return Err(format!("cannot be read: {error}")),
    };
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot be read: {error}"))?;
    if bytes.len() > limit {
        return Err(format!("exceeds {limit} bytes"));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| "is not valid UTF-8".to_string())
}
