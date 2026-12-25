use crate::{
    CommonRequest, RuntimeError, error::ErrorCode, fetch_policy::NO_FETCH_POLICY,
    workspace_fs::JAILS_DIRECTORY,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub(crate) const MAX_NAMESPACE_BYTES: usize = 256;
pub(crate) const MAX_RUN_ID_BYTES: usize = 128;

/// Who sent a request. The authentication attaches it to the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Caller {
    /// Has the main token, or authentication is disabled.
    Main,
    /// Has a token for one namespace.
    Namespace(NamespaceClaims),
}

/// What a token for one namespace says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NamespaceClaims {
    pub(crate) namespace: String,
    /// Of all commands. `None` for the default policy of the deployment.
    pub(crate) fetch_policy: Option<String>,
    /// Unix time in seconds.
    pub(crate) expires_at: i64,
}

impl Caller {
    /// The fetch policy of a command. `default` is the one of the deployment.
    pub(crate) fn fetch_policy<'a>(
        &'a self,
        requested: Option<&'a str>,
        default: &'a str,
    ) -> Result<&'a str, RuntimeError> {
        let Self::Namespace(claims) = self else {
            return Ok(requested.unwrap_or(default));
        };
        let allowed = claims.fetch_policy.as_deref().unwrap_or(default);
        match requested {
            Some(other) if other != allowed && other != NO_FETCH_POLICY => Err(RuntimeError::new(
                ErrorCode::Forbidden,
                format!("the token is for the fetch policy {allowed}"),
            )),
            _ => Ok(requested.unwrap_or(allowed)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RuntimeIdentity {
    namespace: String,
    run_id: String,
    namespace_key: String,
    caller: Caller,
}

impl RuntimeIdentity {
    pub(crate) fn from_common(
        common: &CommonRequest,
        caller: Caller,
    ) -> Result<Self, RuntimeError> {
        if let Some(name) = common.unknown.keys().next() {
            return Err(RuntimeError::unknown_field(name));
        }
        let namespace = match (&caller, &common.namespace) {
            (Caller::Namespace(claims), Some(other)) if *other != claims.namespace => {
                return Err(RuntimeError::new(
                    ErrorCode::Forbidden,
                    "the token is for another namespace",
                ));
            }
            (Caller::Namespace(claims), _) => claims.namespace.clone(),
            (Caller::Main, Some(namespace)) => namespace.clone(),
            (Caller::Main, None) => {
                return Err(RuntimeError::new(
                    ErrorCode::InvalidBody,
                    "missing field `namespace`",
                ));
            }
        };
        validate_identity_value("namespace", &namespace, MAX_NAMESPACE_BYTES)?;
        validate_identity_value("run_id", &common.run_id, MAX_RUN_ID_BYTES)?;
        Ok(Self {
            run_id: common.run_id.clone(),
            namespace_key: namespace_storage_key(&namespace),
            namespace,
            caller,
        })
    }

    pub(crate) fn namespace(&self) -> &str {
        &self.namespace
    }

    pub(crate) fn run_id(&self) -> &str {
        &self.run_id
    }

    pub(crate) fn namespace_key(&self) -> &str {
        &self.namespace_key
    }

    pub(crate) fn caller(&self) -> &Caller {
        &self.caller
    }
}

pub(crate) fn namespace_storage_key(namespace: &str) -> String {
    crate::hex_string(&Sha256::digest(namespace.as_bytes()))
}

/// Whether `key` can be the name of a workspace directory.
pub(crate) fn is_storage_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// For requests that name a workspace by its namespace or by the hash of it.
pub(crate) fn selected_namespace_key(
    namespace: Option<String>,
    hash: Option<String>,
) -> Result<Option<String>, RuntimeError> {
    let invalid = |message| RuntimeError::new(ErrorCode::InvalidArgument, message);
    match (namespace, hash) {
        (None, None) => Ok(None),
        (Some(namespace), None) => {
            validate_identity_value("namespace", &namespace, MAX_NAMESPACE_BYTES)?;
            Ok(Some(namespace_storage_key(&namespace)))
        }
        // It becomes the name of a directory.
        (None, Some(hash)) if is_storage_key(&hash) => Ok(Some(hash)),
        (None, Some(_)) => Err(invalid(
            "namespace_hash must have 64 lower case hexadecimal digits",
        )),
        (Some(_), Some(_)) => Err(invalid(
            "namespace and namespace_hash cannot be used together",
        )),
    }
}

pub(crate) fn command_jail_root(
    root: &Path,
    identity: &RuntimeIdentity,
    command_id: &str,
) -> PathBuf {
    root.join(JAILS_DIRECTORY)
        .join(identity.namespace_key())
        .join(command_id)
}

pub(crate) fn validate_identity_value(
    name: &str,
    value: &str,
    maximum_bytes: usize,
) -> Result<(), RuntimeError> {
    if value.trim().is_empty() {
        return Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            format!("{name} is empty"),
        ));
    }
    if value.len() > maximum_bytes {
        return Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            format!("{name} exceeds {maximum_bytes} bytes"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_storage_key_is_full_lowercase_sha256() {
        let first = namespace_storage_key("a:b");
        let second = namespace_storage_key("a/b");
        assert_eq!(first.len(), 64);
        assert_eq!(second.len(), 64);
        assert!(
            first
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        );
        assert!(
            second
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        );
        assert_ne!(first, second);
    }
}
