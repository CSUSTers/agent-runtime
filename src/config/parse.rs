use super::{ConfigError, ConfiguredSandboxMode, LandlockPolicy};
use crate::fetch_auth::MIN_SIGNING_KEY_BYTES;
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeFileConfig {
    bash_sandbox: Option<String>,
    bash_landlock: Option<String>,
}

fn read_runtime_file(path: PathBuf) -> Result<RuntimeFileConfig, ConfigError> {
    if !path.is_absolute() {
        return Err(ConfigError::new(
            "AGENT_RUNTIME_CONFIG_FILE must be an absolute path",
        ));
    }
    let bytes = fs::read(path).map_err(|error| {
        ConfigError::new(format!("AGENT_RUNTIME_CONFIG_FILE cannot be read: {error}"))
    })?;
    serde_json::from_slice(&bytes).map_err(|error| {
        ConfigError::new(format!(
            "AGENT_RUNTIME_CONFIG_FILE contains invalid configuration: {error}"
        ))
    })
}

pub(super) fn sandbox_config(
    get: &impl Fn(&str) -> Option<String>,
) -> Result<(ConfiguredSandboxMode, LandlockPolicy), ConfigError> {
    let file = optional_supplied_path(get, "AGENT_RUNTIME_CONFIG_FILE")?
        .map(read_runtime_file)
        .transpose()?
        .unwrap_or_default();
    let mut mode = ConfiguredSandboxMode::default();
    let mut policy = LandlockPolicy::default();
    for value in file
        .bash_sandbox
        .into_iter()
        .chain(get("AGENT_RUNTIME_BASH_SANDBOX"))
    {
        mode = match value.trim() {
            "auto" => ConfiguredSandboxMode::Auto,
            "namespace" => ConfiguredSandboxMode::Namespace,
            "proot" => ConfiguredSandboxMode::Proot,
            _ => {
                return Err(ConfigError::new(
                    "AGENT_RUNTIME_BASH_SANDBOX must be auto, namespace or proot",
                ));
            }
        };
    }
    for value in file
        .bash_landlock
        .into_iter()
        .chain(get("AGENT_RUNTIME_BASH_LANDLOCK"))
    {
        policy = match value.trim() {
            "auto" => LandlockPolicy::Auto,
            "required" => LandlockPolicy::Required,
            "off" => LandlockPolicy::Off,
            _ => {
                return Err(ConfigError::new(
                    "AGENT_RUNTIME_BASH_LANDLOCK must be auto, required or off",
                ));
            }
        };
    }
    Ok((mode, policy))
}

/// Reports all missing variables together. The operator would otherwise find them one by one.
pub(crate) fn require_all(
    get: &impl Fn(&str) -> Option<String>,
    names: &[&str],
) -> Result<(), ConfigError> {
    let missing = names
        .iter()
        .copied()
        .filter(|name| get(name).is_none_or(|value| value.trim().is_empty()))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(());
    }
    Err(ConfigError::new(format!(
        "required and missing or blank: {}",
        missing.join(", ")
    )))
}

pub(crate) fn required_string(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
) -> Result<String, ConfigError> {
    get(name)
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim().to_string())
        .ok_or_else(|| ConfigError::new(format!("{name} is required and must not be blank")))
}

pub(crate) fn required_absolute_path(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
) -> Result<PathBuf, ConfigError> {
    let path = PathBuf::from(required_string(get, name)?);
    if !path.is_absolute() && !path.has_root() {
        return Err(ConfigError::new(format!("{name} must be an absolute path")));
    }
    Ok(path)
}

pub(crate) fn required_list(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
) -> Result<Vec<String>, ConfigError> {
    let raw = required_string(get, name)?;
    let values = raw
        .split(',')
        .map(str::trim)
        .map(str::to_string)
        .collect::<Vec<_>>();
    if values.iter().any(String::is_empty) {
        return Err(ConfigError::new(format!(
            "{name} must be a non-empty comma-separated list"
        )));
    }
    Ok(values)
}

pub(crate) fn required_positive_number<T>(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
) -> Result<T, ConfigError>
where
    T: std::str::FromStr + PartialEq + From<u8>,
{
    let value = required_string(get, name)?
        .parse::<T>()
        .map_err(|_| ConfigError::new(format!("{name} must be a positive integer")))?;
    if value == T::from(0) {
        return Err(ConfigError::new(format!(
            "{name} must be greater than zero"
        )));
    }
    Ok(value)
}

pub(crate) fn bounded_number<T>(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: T,
    maximum: T,
) -> Result<T, ConfigError>
where
    T: std::str::FromStr + PartialEq + PartialOrd + From<u8> + Copy + std::fmt::Display,
{
    let Some(raw) = get(name) else {
        return Ok(default);
    };
    let value = raw
        .trim()
        .parse::<T>()
        .map_err(|_| ConfigError::new(format!("{name} must be a positive integer")))?;
    if value == T::from(0) || value > maximum {
        return Err(ConfigError::new(format!(
            "{name} must be between 1 and {maximum}"
        )));
    }
    Ok(value)
}

pub(crate) fn bounded_nonnegative_number<T>(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: T,
    maximum: T,
) -> Result<T, ConfigError>
where
    T: std::str::FromStr + PartialOrd + Copy + std::fmt::Display,
{
    let Some(raw) = get(name) else {
        return Ok(default);
    };
    let value = raw
        .trim()
        .parse::<T>()
        .map_err(|_| ConfigError::new(format!("{name} must be a non-negative integer")))?;
    if value > maximum {
        return Err(ConfigError::new(format!(
            "{name} must be between 0 and {maximum}"
        )));
    }
    Ok(value)
}

pub(crate) fn bounded_duration(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: Duration,
    maximum: Duration,
) -> Result<Duration, ConfigError> {
    Ok(Duration::from_millis(bounded_number(
        get,
        name,
        default.as_millis() as u64,
        maximum.as_millis() as u64,
    )?))
}

pub fn load_signing_key(variable: &str, path: &Path) -> Result<Vec<u8>, ConfigError> {
    let file = format!("{variable}: {}", path.display());
    let key = fs::read(path)
        .map_err(|error| ConfigError::new(format!("{file} cannot be read: {error}")))?;
    if key.len() < MIN_SIGNING_KEY_BYTES {
        return Err(ConfigError::new(format!(
            "{file} must contain at least {MIN_SIGNING_KEY_BYTES} bytes"
        )));
    }
    Ok(key)
}

pub(super) fn optional_string(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: &str,
) -> Result<String, ConfigError> {
    match get(name) {
        Some(value) if value.trim().is_empty() => {
            Err(ConfigError::new(format!("{name} must not be blank")))
        }
        Some(value) => Ok(value.trim().to_string()),
        None => Ok(default.to_string()),
    }
}

pub(super) fn optional_path(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: &str,
) -> Result<PathBuf, ConfigError> {
    Ok(PathBuf::from(optional_string(get, name, default)?))
}

pub(super) fn optional_disableable_path(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: &str,
) -> Result<Option<PathBuf>, ConfigError> {
    match get(name) {
        Some(value) if value.trim().is_empty() => Ok(None),
        Some(value) => Ok(Some(PathBuf::from(value.trim()))),
        None => Ok(Some(PathBuf::from(default))),
    }
}

pub(super) fn optional_supplied_path(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
) -> Result<Option<PathBuf>, ConfigError> {
    match get(name) {
        Some(value) if value.trim().is_empty() => {
            Err(ConfigError::new(format!("{name} must not be blank")))
        }
        Some(value) => Ok(Some(PathBuf::from(value.trim()))),
        None => Ok(None),
    }
}

pub(super) fn optional_bool(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: bool,
) -> Result<bool, ConfigError> {
    match get(name).as_deref() {
        None => Ok(default),
        Some("true") => Ok(true),
        Some("false") => Ok(false),
        Some(_) => Err(ConfigError::new(format!(
            "{name} must be exactly true or false"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_signing_key_error_names_the_minimum_length() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fetch.key");
        fs::write(&path, [b'k'; 31]).unwrap();
        assert_eq!(
            load_signing_key("VARIABLE", &path).unwrap_err().to_string(),
            format!(
                "VARIABLE: {} must contain at least 32 bytes",
                path.display()
            )
        );
        fs::write(&path, [b'k'; 32]).unwrap();
        assert_eq!(load_signing_key("VARIABLE", &path).unwrap(), [b'k'; 32]);
    }
}
