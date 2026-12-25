//! Finds what commands and the file endpoints must not show below the skills root.
use super::FrozenSkillSnapshot;
use crate::{
    RuntimeError,
    error::ErrorCode,
    exec::{DotenvMaskKind, DotenvMaskSpec},
    scan::{ScanBudget, ScanLimits},
    workspace_fs::{
        Skipped, is_dotenv_component, join_virtual_path, open_skills_root_nofollow, walk_directory,
    },
};
use cap_fs_ext::DirExt as _;
use cap_std::fs::{Dir, FileType};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

const MAX_DEPTH: usize = 16;
const MAX_HIDDEN: usize = 256;

struct Scan<'a> {
    root: &'a Dir,
    skills: &'a FrozenSkillSnapshot,
    found: BTreeMap<String, DotenvMaskKind>,
}

/// Returns everything named `.env`, what a symbolic link with this name points to, and the
/// directories that are not usable skills. Other links are harmless, because the sandbox resolves
/// them inside, and the file endpoints do not follow any.
pub(crate) fn hidden_paths(
    skills_root: &Path,
    skills: &FrozenSkillSnapshot,
) -> Result<Vec<DotenvMaskSpec>, RuntimeError> {
    let root = open_skills_root_nofollow(skills_root)?;
    let mut scan = Scan {
        root: &root,
        skills,
        found: BTreeMap::new(),
    };
    scan.directory(&root, Path::new(""), 0)?;
    for link in skills.hidden_links.iter() {
        if let Ok(Some((target, file_type))) = link_target(&root, link) {
            scan.hide(link, &target, file_type)?;
        }
    }
    // The target of a link can be hidden together with its directory, which comes before it.
    let mut hidden = Vec::<DotenvMaskSpec>::new();
    for (relative_path, kind) in scan.found {
        let relative = Path::new(&relative_path);
        if !hidden
            .iter()
            .any(|other| relative.starts_with(&other.relative_path))
        {
            hidden.push(DotenvMaskSpec {
                relative_path,
                kind,
            });
        }
    }
    Ok(hidden)
}

/// Returns the links named `.env` in directories that are hidden as a whole: what they point to is
/// still a secret. Such a directory can be large, or not even readable, so this is done only once.
pub(super) fn links_in_hidden_directories(
    skills_root: &Path,
    skills: &FrozenSkillSnapshot,
) -> Vec<PathBuf> {
    let mut links = Vec::new();
    let Ok(root) = open_skills_root_nofollow(skills_root) else {
        return links;
    };
    for entry in root.entries().into_iter().flatten().flatten() {
        let name = entry.file_name();
        if !skills.hides(&name) {
            continue;
        }
        let Ok(directory) = root.open_dir_nofollow(&name) else {
            continue;
        };
        let _ = walk_directory(
            directory,
            name.into(),
            &Skipped::default(),
            &mut ScanBudget::new(ScanLimits::unlimited(), Arc::default()),
            |entry, _| {
                if is_dotenv_component(entry.name) && entry.file_type.is_symlink() {
                    links.push(entry.relative);
                }
                Ok(())
            },
        );
    }
    links
}

fn invalid(path: &Path, problem: &str) -> RuntimeError {
    RuntimeError::new(
        ErrorCode::SkillsInvalid,
        format!("{}: {problem}", join_virtual_path("/skills", path)),
    )
}

impl Scan<'_> {
    fn directory(&mut self, dir: &Dir, rel: &Path, depth: usize) -> Result<(), RuntimeError> {
        let failed = |error: io::Error| invalid(rel, "scan failed").with_source(error);
        for entry in dir.entries().map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let file_type = entry.file_type().map_err(failed)?;
            let name = entry.file_name();
            let child = rel.join(&name);
            if depth == 0 && file_type.is_dir() && self.skills.hides(&name) {
                self.hide(&child, &child, file_type)?;
                continue;
            }
            if is_dotenv_component(&name) && !rel.iter().any(is_dotenv_component) {
                let target = if file_type.is_symlink() {
                    link_target(self.root, &child).map_err(|error| {
                        invalid(&child, "the target of this link cannot be hidden")
                            .with_source(error)
                    })?
                } else {
                    Some((child.clone(), file_type))
                };
                if let Some((target, target_type)) = target {
                    self.hide(&child, &target, target_type)?;
                }
            }
            if file_type.is_dir() {
                if depth == MAX_DEPTH {
                    return Err(invalid(&child, "more than 16 levels of directories"));
                }
                let subdir = dir.open_dir_nofollow(Path::new(&name)).map_err(failed)?;
                self.directory(&subdir, &child, depth + 1)?;
            }
        }
        Ok(())
    }

    /// `cause` is what the operator has to change if that does not work.
    fn hide(
        &mut self,
        cause: &Path,
        target: &Path,
        file_type: FileType,
    ) -> Result<(), RuntimeError> {
        let mut components = target.iter();
        if components
            .next()
            .is_some_and(|name| self.skills.hides(name))
            && components.next().is_some()
        {
            // It is in a directory that is hidden as a whole.
            return Ok(());
        }
        let kind = if file_type.is_dir() {
            DotenvMaskKind::Directory
        } else if file_type.is_file() {
            DotenvMaskKind::File
        } else {
            return Err(invalid(cause, "neither a file nor a directory"));
        };
        let path = target
            .to_str()
            .filter(|path| path.len() <= 1024)
            .ok_or_else(|| invalid(target, "invalid path"))?;
        if self.found.len() == MAX_HIDDEN && !self.found.contains_key(path) {
            return Err(invalid(
                cause,
                "more than 256 .env files and directories that are not usable skills",
            ));
        }
        self.found.insert(path.to_string(), kind);
        Ok(())
    }
}

/// Resolves a link below the skills root; `None` if there is nothing to hide.
fn link_target(root: &Dir, link: &Path) -> io::Result<Option<(PathBuf, FileType)>> {
    let target = match root.canonicalize(link) {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // A link to a directory that contains it shows nothing new.
    if target == Path::new(".") || link.starts_with(&target) {
        return Ok(None);
    }
    let file_type = root.symlink_metadata(&target)?.file_type();
    Ok(Some((target, file_type)))
}
