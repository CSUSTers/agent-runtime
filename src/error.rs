use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

macro_rules! error_codes {
    ($($code:ident, $name:literal, $status:ident;)+) => {
        /// The `code` field of an error response. Clients decide what to do by this value, so the
        /// name and the status of an existing code never change.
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
        }
    };
}

// 4xx: the caller can solve it with another request or by cleaning up the workspace.
// 5xx: the operator has to do something.
// 404 means that the endpoint does not exist, which clients use to detect an older runtime, or that
// there is no such exec. A missing file is not a 404.
error_codes! {
    // Request
    Unauthorized, "unauthorized", UNAUTHORIZED;
    UnsupportedMediaType, "unsupported_media_type", UNSUPPORTED_MEDIA_TYPE;
    InvalidJson, "invalid_json", BAD_REQUEST;
    InvalidBody, "invalid_body", UNPROCESSABLE_ENTITY;
    InvalidArgument, "invalid_argument", BAD_REQUEST;
    // Files
    PathNotAllowed, "path_not_allowed", FORBIDDEN;
    PermissionDenied, "permission_denied", FORBIDDEN;
    PathNotFound, "path_not_found", BAD_REQUEST;
    WrongFileType, "wrong_file_type", BAD_REQUEST;
    NameTooLong, "name_too_long", BAD_REQUEST;
    NotUtf8, "not_utf8", BAD_REQUEST;
    FileTooLarge, "file_too_large", PAYLOAD_TOO_LARGE;
    BodyTooLarge, "body_too_large", PAYLOAD_TOO_LARGE;
    BodyIncomplete, "body_incomplete", BAD_REQUEST;
    BodyTimeout, "body_timeout", REQUEST_TIMEOUT;
    InvalidPatch, "invalid_patch", BAD_REQUEST;
    PatchConflict, "patch_conflict", CONFLICT;
    InvalidPattern, "invalid_pattern", BAD_REQUEST;
    DestinationBusy, "destination_busy", CONFLICT;
    DestinationExists, "destination_exists", CONFLICT;
    DirectoryTooLarge, "directory_too_large", PAYLOAD_TOO_LARGE;
    ContentChanged, "content_changed", CONFLICT;
    // Workspace
    NamespaceActive, "namespace_active", CONFLICT;
    ResetInProgress, "reset_in_progress", CONFLICT;
    QuotaExceeded, "quota_exceeded", CONFLICT;
    QuotaCheckFailed, "quota_check_failed", INTERNAL_SERVER_ERROR;
    DiskFull, "disk_full", INSUFFICIENT_STORAGE;
    // Commands
    CommandTooLarge, "command_too_large", BAD_REQUEST;
    TooManyCommands, "too_many_commands", TOO_MANY_REQUESTS;
    ResourcesExhausted, "resources_exhausted", SERVICE_UNAVAILABLE;
    BashDisabled, "bash_disabled", NOT_IMPLEMENTED;
    BashUnavailable, "bash_unavailable", SERVICE_UNAVAILABLE;
    ExecNotFound, "exec_not_found", NOT_FOUND;
    TooManyExecs, "too_many_execs", TOO_MANY_REQUESTS;
    ExecExited, "exec_exited", CONFLICT;
    StdinClosed, "stdin_closed", CONFLICT;
    // Skills and environment variables
    SkillsInvalid, "skills_invalid", INTERNAL_SERVER_ERROR;
    RuntimeEnvRequest, "runtime_env_request", BAD_REQUEST;
    RuntimeEnvVersion, "runtime_env_version", BAD_REQUEST;
    RuntimeEnvName, "runtime_env_name", BAD_REQUEST;
    RuntimeEnvReserved, "runtime_env_reserved", BAD_REQUEST;
    RuntimeEnvValue, "runtime_env_value", BAD_REQUEST;
    RuntimeEnvLimit, "runtime_env_limit", BAD_REQUEST;
    RuntimeEnvDuplicate, "runtime_env_duplicate", BAD_REQUEST;
    RuntimeEnvSkill, "runtime_env_skill", BAD_REQUEST;
    // Everything else
    RouteNotFound, "route_not_found", NOT_FOUND;
    MethodNotAllowed, "method_not_allowed", METHOD_NOT_ALLOWED;
    Internal, "internal", INTERNAL_SERVER_ERROR;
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
}

impl IntoResponse for RuntimeError {
    fn into_response(self) -> Response {
        let mut body = serde_json::json!({ "error": self.message, "code": self.code.as_str() });
        if !self.exec_ids.is_empty() {
            body["exec_ids"] = self.exec_ids.into();
        }
        let mut response = (self.code.status(), Json(body)).into_response();
        // For the request metrics.
        response.extensions_mut().insert(self.code);
        if self.code == ErrorCode::Unauthorized {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}
