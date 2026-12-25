use crate::error::{ErrorCode, RuntimeError};
use crate::skills::{FrozenSkillSnapshot, is_canonical_skill_name};
use serde::{Deserialize, Deserializer, de};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

pub(crate) const BASH_ENV_VERSION: u32 = 1;
pub(crate) const MAX_ENV_BYTES: usize = 8 * 1024;
const MAX_ENV_ITEMS: usize = 64;
const MAX_SKILL_LAYERS: usize = 128;

#[derive(Debug)]
pub(crate) struct EnvError {
    code: ErrorCode,
    variable: Option<String>,
}

impl EnvError {
    fn new(code: ErrorCode) -> Self {
        Self {
            code,
            variable: None,
        }
    }

    /// Only for valid names: anything else can be a secret that was pasted by mistake.
    fn for_variable(code: ErrorCode, name: &str) -> Self {
        Self {
            code,
            variable: Some(name.to_string()),
        }
    }
}

impl fmt::Display for EnvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code.as_str())?;
        match &self.variable {
            Some(name) => write!(f, ": {name}"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for EnvError {}

impl From<EnvError> for RuntimeError {
    fn from(error: EnvError) -> Self {
        Self::new(error.code, error.to_string())
    }
}

#[derive(Clone, Default)]
pub struct ApplicationEnv(BTreeMap<String, String>);

impl fmt::Debug for ApplicationEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApplicationEnv([redacted])")
    }
}

impl<'de> Deserialize<'de> for ApplicationEnv {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EnvVisitor;
        impl<'de> de::Visitor<'de> for EnvVisitor {
            type Value = ApplicationEnv;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an application environment map")
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(ApplicationEnv::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                self.visit_none()
            }
            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
                d.deserialize_map(self)
            }
            fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut values = BTreeMap::new();
                while let Some((name, value)) = map.next_entry::<String, String>()? {
                    if values.insert(name, value).is_some() {
                        return Err(de::Error::custom("runtime_env_duplicate"));
                    }
                    if values.len() > MAX_ENV_ITEMS {
                        return Err(de::Error::custom("runtime_env_limit"));
                    }
                }
                Ok(ApplicationEnv(values))
            }
        }
        deserializer.deserialize_option(EnvVisitor)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "source", deny_unknown_fields)]
pub enum SkillEnvLayer {
    #[serde(rename = "inline", alias = "bot-local")]
    Inline {
        name: String,
        #[serde(default)]
        env: ApplicationEnv,
    },
    #[serde(rename = "runtime-global")]
    RuntimeGlobal { name: String, skill_sha256: String },
}

pub(crate) fn deserialize_skill_layers<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Vec<SkillEnvLayer>, D::Error> {
    Ok(Option::deserialize(d)?.unwrap_or_default())
}

pub(crate) fn validate_application_pair(name: &str, value: &str) -> Result<(), EnvError> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 128
        || !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return Err(EnvError::new(ErrorCode::RuntimeEnvName));
    }
    let upper = name.to_ascii_uppercase();
    // These take effect before the command runs, or change how bash itself works. proot starts
    // with the same environment while no isolation exists yet. The temporary directories keep
    // temporary files out of the workspace and its quota.
    let reserved = [
        "PATH",
        "HOME",
        "SHELL",
        "ENV",
        "BASH_ENV",
        "SHELLOPTS",
        "BASHOPTS",
        "IFS",
        "CDPATH",
        "PWD",
        "OLDPWD",
        "SHLVL",
        "PS4",
        "PROMPT_COMMAND",
        "GLOBIGNORE",
        "TMPDIR",
        "TMP",
        "TEMP",
        "GLIBC_TUNABLES",
        "GCONV_PATH",
        "LOCPATH",
        "NLSPATH",
    ];
    let prefixes = [
        "AGENT_RUNTIME_",
        "AGENT_FETCH_",
        "LD_",
        "DYLD_",
        "BASH_",
        "PROOT_",
        "MALLOC_",
    ];
    if reserved.contains(&upper.as_str()) || prefixes.iter().any(|p| upper.starts_with(p)) {
        return Err(EnvError::for_variable(ErrorCode::RuntimeEnvReserved, name));
    }
    if value.len() > 2048 || value.contains('\0') {
        return Err(EnvError::for_variable(ErrorCode::RuntimeEnvValue, name));
    }
    Ok(())
}

fn check_totals(pairs: &[(&String, &String)]) -> Result<(), EnvError> {
    let bytes = serde_json::to_vec(pairs).expect("strings always serialize");
    if pairs.len() > MAX_ENV_ITEMS || bytes.len() > MAX_ENV_BYTES {
        return Err(EnvError::new(ErrorCode::RuntimeEnvLimit));
    }
    Ok(())
}

const PROOT_VARIABLE: &str = "PROOT_NO_SECCOMP";

/// Tells proot to watch every system call. Debian and Ubuntu build it without its filter, and
/// version 5.4 relies on the filter all the same: then it translates no path at all.
pub(crate) fn proot_variable() -> (String, String) {
    (PROOT_VARIABLE.to_string(), "1".to_string())
}

pub(crate) fn validate_final_environment(env: &[(String, String)]) -> Result<(), EnvError> {
    let mut seen = BTreeSet::new();
    let mut application = Vec::new();
    for (name, value) in env {
        if !seen.insert(name) {
            return Err(EnvError::for_variable(ErrorCode::RuntimeEnvDuplicate, name));
        }
        match name.as_str() {
            "PATH" | "HOME" => {
                if value.contains('\0') {
                    return Err(EnvError::for_variable(ErrorCode::RuntimeEnvValue, name));
                }
            }
            "AGENT_FETCH_CONTROL_FD" => {
                if value != "4" {
                    return Err(EnvError::for_variable(ErrorCode::RuntimeEnvReserved, name));
                }
            }
            crate::fetch_limits::REQUEST_BYTES_VARIABLE | PROOT_VARIABLE => {}
            _ => {
                validate_application_pair(name, value)?;
                application.push((name, value));
            }
        }
    }
    // The variables of the runtime do not count. Otherwise a `.env` file could pass the check at
    // startup, and every command that uses it would fail.
    check_totals(&application)
}

pub(crate) fn resolve_environment(
    version: Option<u32>,
    env: &ApplicationEnv,
    layers: &[SkillEnvLayer],
    skills: &FrozenSkillSnapshot,
    mut internal: Vec<(String, String)>,
) -> Result<Vec<(String, String)>, EnvError> {
    if version.is_some_and(|v| v != BASH_ENV_VERSION)
        || ((!env.0.is_empty() || !layers.is_empty()) && version != Some(BASH_ENV_VERSION))
    {
        return Err(EnvError::new(ErrorCode::RuntimeEnvVersion));
    }
    if layers.len() > MAX_SKILL_LAYERS {
        return Err(EnvError::new(ErrorCode::RuntimeEnvLimit));
    }
    let mut names = BTreeSet::new();
    let mut pairs = Vec::new();
    for layer in layers {
        let (name, values) = match layer {
            SkillEnvLayer::Inline { name, env } => (name, env),
            SkillEnvLayer::RuntimeGlobal { name, skill_sha256 } => (
                name,
                skills
                    .skill_environment(name, skill_sha256)
                    .ok_or(EnvError::new(ErrorCode::RuntimeEnvSkill))?,
            ),
        };
        if !is_canonical_skill_name(name) {
            return Err(EnvError::new(ErrorCode::RuntimeEnvSkill));
        }
        if !names.insert(name) {
            return Err(EnvError::new(ErrorCode::RuntimeEnvDuplicate));
        }
        pairs.extend(values.0.iter());
    }
    pairs.extend(env.0.iter());
    // Includes the values that a later layer replaces.
    for (name, value) in &pairs {
        validate_application_pair(name, value)?;
    }
    check_totals(&pairs)?;
    let merged: BTreeMap<_, _> = pairs
        .into_iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    internal.extend(merged);
    validate_final_environment(&internal)?;
    Ok(internal)
}

/// The error names the line, the rule and the variable, but never a value.
pub(crate) fn parse_dotenv(text: &str) -> Result<ApplicationEnv, String> {
    let mut values = BTreeMap::new();
    for (index, line) in text.split('\n').enumerate() {
        parse_dotenv_line(line, &mut values)
            .map_err(|problem| format!("line {}: {problem}", index + 1))?;
    }
    check_totals(&values.iter().collect::<Vec<_>>()).map_err(|error| {
        format!("{error}: at most {MAX_ENV_ITEMS} variables and {MAX_ENV_BYTES} bytes as JSON")
    })?;
    Ok(ApplicationEnv(values))
}

fn parse_dotenv_line(line: &str, values: &mut BTreeMap<String, String>) -> Result<(), String> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.contains('\r') {
        return Err("carriage return inside the line".into());
    }
    let line = line.trim_matches([' ', '\t']);
    if line.is_empty() || line.starts_with('#') {
        return Ok(());
    }
    let (name, value) = line.split_once('=').ok_or("expected NAME=VALUE")?;
    let name = name.trim_matches([' ', '\t']);
    let name = match name.strip_prefix("export") {
        Some(rest) if rest.starts_with([' ', '\t']) => rest.trim_start_matches([' ', '\t']),
        _ => name,
    };
    let value = value.trim_matches([' ', '\t']);
    let value = if value.starts_with(['\'', '"']) {
        if value.len() < 2 || !value.ends_with(value.as_bytes()[0] as char) {
            return Err("unbalanced quotes".into());
        }
        &value[1..value.len() - 1]
    } else {
        if value.ends_with(['\'', '"']) {
            return Err("unbalanced quotes".into());
        }
        value
    };
    validate_application_pair(name, value).map_err(|error| error.to_string())?;
    if values.insert(name.to_string(), value.to_string()).is_some() {
        return Err(EnvError::for_variable(ErrorCode::RuntimeEnvDuplicate, name).to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
