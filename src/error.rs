use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

macro_rules! error_codes {
    ($($code:ident, $name:literal, $status:ident, $is_retryable:literal;)+) => {
        /// The `code` field of an error response. Clients decide what to do by this value, so
        /// nothing in the row of an existing code ever changes.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum ErrorCode {
            $($code,)+
        }

        impl ErrorCode {
            pub const ALL: &[Self] = &[$(Self::$code,)+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$code => $name,)+
                }
            }

            pub fn status(self) -> StatusCode {
                match self {
                    $(Self::$code => StatusCode::$status,)+
                }
            }

            pub fn is_retryable(self) -> bool {
                match self {
                    $(Self::$code => $is_retryable,)+
                }
            }
        }
    };
}

// 4xx: the caller can solve it with another request or by cleaning up the workspace.
// 5xx: the operator has to do something.
// 404 means that the endpoint does not exist, which clients use to detect an older runtime, or that
// there is no such exec. A missing file is not a 404.
// true: the same request can succeed soon although nobody does anything about it. Clients repeat it
// then, so it must not have started a command or changed a file.
error_codes! {
    // Request
    Unauthorized, "unauthorized", UNAUTHORIZED, false;
    Forbidden, "forbidden", FORBIDDEN, false;
    UnsupportedMediaType, "unsupported_media_type", UNSUPPORTED_MEDIA_TYPE, false;
    InvalidJson, "invalid_json", BAD_REQUEST, false;
    InvalidBody, "invalid_body", UNPROCESSABLE_ENTITY, false;
    InvalidArgument, "invalid_argument", BAD_REQUEST, false;
    // Files
    PathNotAllowed, "path_not_allowed", FORBIDDEN, false;
    PermissionDenied, "permission_denied", FORBIDDEN, false;
    PathNotFound, "path_not_found", BAD_REQUEST, false;
    WrongFileType, "wrong_file_type", BAD_REQUEST, false;
    NameTooLong, "name_too_long", BAD_REQUEST, false;
    NotUtf8, "not_utf8", BAD_REQUEST, false;
    FileTooLarge, "file_too_large", PAYLOAD_TOO_LARGE, false;
    BodyTooLarge, "body_too_large", PAYLOAD_TOO_LARGE, false;
    BodyIncomplete, "body_incomplete", BAD_REQUEST, true;
    BodyTimeout, "body_timeout", REQUEST_TIMEOUT, true;
    InvalidPatch, "invalid_patch", BAD_REQUEST, false;
    PatchConflict, "patch_conflict", CONFLICT, false;
    InvalidPattern, "invalid_pattern", BAD_REQUEST, false;
    DestinationBusy, "destination_busy", CONFLICT, true;
    DestinationExists, "destination_exists", CONFLICT, false;
    DirectoryTooLarge, "directory_too_large", PAYLOAD_TOO_LARGE, false;
    ContentChanged, "content_changed", CONFLICT, false;
    // Workspace
    NamespaceActive, "namespace_active", CONFLICT, false;
    ResetInProgress, "reset_in_progress", CONFLICT, true;
    QuotaExceeded, "quota_exceeded", CONFLICT, false;
    QuotaCheckFailed, "quota_check_failed", INTERNAL_SERVER_ERROR, false;
    DiskFull, "disk_full", INSUFFICIENT_STORAGE, false;
    // Commands
    CommandTooLarge, "command_too_large", BAD_REQUEST, false;
    TooManyCommands, "too_many_commands", TOO_MANY_REQUESTS, true;
    ResourcesExhausted, "resources_exhausted", SERVICE_UNAVAILABLE, true;
    BashDisabled, "bash_disabled", NOT_IMPLEMENTED, false;
    BashUnavailable, "bash_unavailable", SERVICE_UNAVAILABLE, true;
    ExecNotFound, "exec_not_found", NOT_FOUND, false;
    TooManyExecs, "too_many_execs", TOO_MANY_REQUESTS, false;
    ExecExited, "exec_exited", CONFLICT, false;
    StdinClosed, "stdin_closed", CONFLICT, false;
    // Skills and environment variables
    SkillsInvalid, "skills_invalid", INTERNAL_SERVER_ERROR, false;
    RuntimeEnvRequest, "runtime_env_request", BAD_REQUEST, false;
    RuntimeEnvVersion, "runtime_env_version", BAD_REQUEST, false;
    RuntimeEnvName, "runtime_env_name", BAD_REQUEST, false;
    RuntimeEnvReserved, "runtime_env_reserved", BAD_REQUEST, false;
    RuntimeEnvValue, "runtime_env_value", BAD_REQUEST, false;
    RuntimeEnvLimit, "runtime_env_limit", BAD_REQUEST, false;
    RuntimeEnvDuplicate, "runtime_env_duplicate", BAD_REQUEST, false;
    RuntimeEnvSkill, "runtime_env_skill", BAD_REQUEST, false;
    // Everything else
    RouteNotFound, "route_not_found", NOT_FOUND, false;
    MethodNotAllowed, "method_not_allowed", METHOD_NOT_ALLOWED, false;
    Internal, "internal", INTERNAL_SERVER_ERROR, false;
}

#[derive(Debug)]
pub struct RuntimeError {
    pub(crate) code: ErrorCode,
    /// Sent to the caller, so it must not contain host paths.
    pub(crate) message: String,
    /// The execs that prevent a reset.
    pub(crate) exec_ids: Vec<String>,
    /// The details for the operator. Only written to the log.
    pub(crate) source: Option<String>,
}

impl RuntimeError {
    pub(crate) fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            exec_ids: Vec::new(),
            source: None,
        }
    }

    pub(crate) fn with_source(mut self, source: impl ToString) -> Self {
        self.source = Some(source.to_string());
        self
    }

    pub(crate) fn internal(message: impl Into<String>, source: impl ToString) -> Self {
        Self::new(ErrorCode::Internal, message).with_source(source)
    }

    /// A body with an unknown field. What does not look like a name is not repeated: it can be a
    /// secret in the wrong place.
    pub(crate) fn unknown_field(name: &str) -> Self {
        let is_name = (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        Self::new(
            ErrorCode::InvalidBody,
            if is_name {
                format!("unknown field `{name}`")
            } else {
                "request body has an unknown field".to_string()
            },
        )
    }
}

impl IntoResponse for RuntimeError {
    fn into_response(self) -> Response {
        let mut body = serde_json::json!({
            "error": self.message,
            "code": self.code.as_str(),
            "retryable": self.code.is_retryable(),
        });
        if !self.exec_ids.is_empty() {
            body["exec_ids"] = self.exec_ids.into();
        }
        let mut response = (self.code.status(), Json(body)).into_response();
        // For the request metrics.
        response.extensions_mut().insert(self.code);
        let headers = response.headers_mut();
        if self.code == ErrorCode::Unauthorized {
            headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        if self.code.is_retryable() {
            headers.insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        }
        response
    }
}
