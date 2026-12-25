use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::runtime_env::ApplicationEnv;

mod frontmatter;
mod hidden;
mod loader;
pub(crate) use hidden::hidden_paths;
use loader::LoadedSkills;
#[cfg(test)]
mod tests;

/// Since version 2, a description can come from the frontmatter. A client must not compute it from
/// the content.
pub const SKILL_SCHEMA_VERSION: u32 = 2;
pub const MAX_SKILL_FILE_BYTES: usize = 64 * 1024;
pub const MAX_SKILLS_PER_SOURCE: usize = 128;
pub const MAX_SKILL_CONTENT_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillDescriptor {
    pub name: String,
    pub description: String,
    pub content: String,
    pub sha256: String,
    pub source: String,
    pub virtual_path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillSnapshot {
    pub schema_version: u32,
    pub snapshot_sha256: String,
    pub skills: Vec<SkillDescriptor>,
}

/// An entry of the skills root that cannot be used as a skill. Shown in `/v1/status`.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SkippedSkill {
    pub name: String,
    pub reason: &'static str,
    pub detail: String,
}

#[derive(Clone)]
pub struct FrozenSkillSnapshot {
    snapshot: Arc<SkillSnapshot>,
    json: Bytes,
    environments: Arc<BTreeMap<String, ApplicationEnv>>,
    skipped: Arc<Vec<SkippedSkill>>,
    /// See [`hidden::links_in_hidden_directories`].
    hidden_links: Arc<Vec<PathBuf>>,
}

impl fmt::Debug for FrozenSkillSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FrozenSkillSnapshot")
            .field("snapshot", &self.snapshot)
            .field("environment_count", &self.environments.len())
            .field("skipped", &self.skipped)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillSnapshotError {
    message: String,
}

impl SkillSnapshotError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for SkillSnapshotError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for SkillSnapshotError {}

impl FrozenSkillSnapshot {
    pub fn load(root: Option<&Path>) -> Result<Self, SkillSnapshotError> {
        let Some(root) = root else {
            return Ok(Self::empty());
        };
        let mut skills = Self::new(loader::load_runtime_skills(root)?);
        skills.hidden_links = Arc::new(hidden::links_in_hidden_directories(root, &skills));
        Ok(skills)
    }

    pub fn empty() -> Self {
        Self::new(LoadedSkills::default())
    }

    fn new(loaded: LoadedSkills) -> Self {
        let snapshot = SkillSnapshot {
            schema_version: SKILL_SCHEMA_VERSION,
            snapshot_sha256: snapshot_sha256(SKILL_SCHEMA_VERSION, &loaded.skills),
            skills: loaded.skills,
        };
        let json = serde_json::to_vec(&snapshot).expect("strings always serialize");
        Self {
            snapshot: Arc::new(snapshot),
            json: Bytes::from(json),
            environments: Arc::new(loaded.environments),
            skipped: Arc::new(loaded.skipped),
            hidden_links: Arc::default(),
        }
    }

    pub fn skipped(&self) -> &[SkippedSkill] {
        &self.skipped
    }

    /// Whether a directory with this name directly below the skills root is hidden from commands
    /// and file endpoints. It can hold anything, such as the credentials in `.git/config`.
    pub(crate) fn hides(&self, name: &OsStr) -> bool {
        is_never_a_skill(name) || self.skipped.iter().any(|skipped| *skipped.name == *name)
    }

    pub fn snapshot(&self) -> &SkillSnapshot {
        &self.snapshot
    }

    pub fn json_bytes(&self) -> Bytes {
        self.json.clone()
    }

    pub(crate) fn skill_environment(&self, name: &str, sha256: &str) -> Option<&ApplicationEnv> {
        self.snapshot
            .skills
            .iter()
            .find(|skill| skill.name == name && skill.sha256 == sha256)
            .and_then(|_| self.environments.get(name))
    }
}

pub fn snapshot_sha256(schema_version: u32, sorted: &[SkillDescriptor]) -> String {
    let mut hasher = Sha256::new();
    for value in [schema_version.to_string(), sorted.len().to_string()] {
        hash_length_prefixed(&mut hasher, &value);
    }
    for descriptor in sorted {
        for value in [
            &descriptor.name,
            &descriptor.description,
            &descriptor.content,
            &descriptor.sha256,
            &descriptor.source,
            &descriptor.virtual_path,
        ] {
            hash_length_prefixed(&mut hasher, value);
        }
    }
    crate::hex_string(&hasher.finalize())
}

fn hash_length_prefixed(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value.as_bytes());
}

/// Entries that belong to other tools, so nobody has to be told that they are skipped: `.git`, the
/// `..data` of a mounted ConfigMap, and the `lost+found` of a new ext4 file system.
fn is_never_a_skill(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".") || name == "lost+found"
}

pub(crate) fn is_canonical_skill_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}
