//! Files and directories of the host that the operator shows to all commands.

use super::ConfigError;
use crate::{exec::ReadonlyPath, sandbox::ETC_PATHS};
use std::{
    io,
    path::{Component, Path, PathBuf},
};

const NAME: &str = "AGENT_RUNTIME_SANDBOX_READONLY_PATHS";
/// These exist in the sandbox already, or programs treat them specially.
const RESERVED: [&str; 12] = [
    "/bin",
    "/dev",
    "/lib",
    "/lib64",
    "/proc",
    "/run",
    "/skills",
    "/sys",
    "/tmp",
    "/usr",
    "/workspace",
    "/.old_root",
];
/// Devices, sockets and the state of the host. A mount that is read-only does not prevent
/// connections to sockets.
const FORBIDDEN_HOST: [&str; 4] = ["/dev", "/proc", "/run", "/sys"];

fn error(entry: &str, problem: impl std::fmt::Display) -> ConfigError {
    ConfigError::new(format!("{NAME}: {entry}: {problem}"))
}

fn is_reserved(sandbox: &Path) -> bool {
    sandbox.parent().is_none()
        || RESERVED.iter().any(|path| sandbox.starts_with(path))
        || ETC_PATHS
            .iter()
            .any(|name| overlap(sandbox, &Path::new("/etc").join(name)))
}

fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Parses `/host/path` and `/host/path:/sandbox/path`, separated by commas.
pub(super) fn parse(value: &str) -> Result<Vec<ReadonlyPath>, ConfigError> {
    let mut paths = Vec::<ReadonlyPath>::new();
    for entry in value.split(',').map(str::trim).filter(|v| !v.is_empty()) {
        let (host, sandbox) = entry.split_once(':').unwrap_or((entry, entry));
        // Without repeated slashes and `.`.
        let normal = |path: &str| -> PathBuf { Path::new(path).components().collect() };
        let (host, sandbox) = (normal(host), normal(sandbox));
        for path in [&host, &sandbox] {
            if !path.has_root() || path.components().any(|part| part == Component::ParentDir) {
                return Err(error(entry, "must be an absolute path without .."));
            }
        }
        if is_reserved(&sandbox) || paths.iter().any(|path| overlap(&path.sandbox, &sandbox)) {
            return Err(error(
                entry,
                format_args!("{} is not free in the sandbox", sandbox.display()),
            ));
        }
        paths.push(ReadonlyPath { host, sandbox });
    }
    Ok(paths)
}

/// Replaces the host paths by their real paths. Fails if one of them shows something in `private`.
pub(super) fn resolve(paths: &mut [ReadonlyPath], private: &[&Path]) -> Result<(), ConfigError> {
    for path in paths {
        let entry = path.host.display().to_string();
        let failed = |problem: io::Error| error(&entry, problem);
        let host = path.host.canonicalize().map_err(failed)?;
        let kind = host.metadata().map_err(failed)?;
        if !kind.is_dir() && !kind.is_file() {
            return Err(error(&entry, "neither a file nor a directory"));
        }
        if host.parent().is_none() || FORBIDDEN_HOST.iter().any(|path| host.starts_with(path)) {
            return Err(error(&entry, "cannot be shown to commands"));
        }
        for private in private {
            let private = real_path(private).map_err(failed)?;
            if overlap(&host, &private) {
                return Err(error(
                    &entry,
                    format_args!("overlaps with {}, which is private", private.display()),
                ));
            }
        }
        path.host = host;
    }
    Ok(())
}

/// Like `canonicalize`, but the end of the path does not have to exist yet.
fn real_path(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    for ancestor in path.ancestors() {
        if let Ok(real) = ancestor.canonicalize() {
            let rest = path.strip_prefix(ancestor).map_err(io::Error::other)?;
            return Ok(real.join(rest));
        }
    }
    Ok(path)
}
