#[cfg(target_os = "linux")]
mod body;
mod client;
mod expression;
mod parser;
#[cfg(target_os = "linux")]
mod workspace_io;

use http::{HeaderName, HeaderValue, Method};
use serde_json::Value;
use std::{fmt, path::PathBuf, time::Duration};

pub use client::run_fetch;
#[cfg(target_os = "linux")]
pub use client::run_proxy;

pub const HELP: &str = "\
Sends an HTTP request and writes the body of the response to standard output.

Usage: fetch [OPTION...] [METHOD] URL [ITEM...]
       fetch proxy -- COMMAND [ARGUMENT...]

Without METHOD it is GET, or POST if there is a body.

Items:
  name=text        field of a JSON object, or of a form with --form
  name:=json       field with a JSON value, for example count:=3
  name@path        file to upload, sends multipart/form-data
  @path            file with the whole body, @- for standard input
  Name:value       request header

Options:
  --follow         follow redirects
  --output PATH    save the body to a file in the workspace
  --headers        write the status line and the headers of the response to standard error
  --check-status   exit with 22 if the status is 4xx or 5xx
  --timeout TIME   for example 500ms, 30s or 1m30s (default 30s)
  --form           send a form instead of JSON

Exit codes:
  0 a response came, also one like 404   2 wrong arguments   28 timeout
  65 refused by a rule or a limit   69 no connection   70 cannot write the file

`fetch proxy` runs a command that needs HTTPS_PROXY, for example git. Not every deployment allows it.

Examples:
  fetch --follow https://example.com/data.json | jq .
  fetch --follow --output data.zip https://example.com/data.zip
  fetch https://example.com/items name=book count:=3
  fetch PUT https://example.com/items/1 @body.json Content-Type:application/json
";

/// Applies unless the runtime passes another limit to the command.
pub const MAX_REQUEST_BODY_BYTES: usize = crate::fetch_limits::DEFAULT_REQUEST_BYTES as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum FetchExit {
    Success = 0,
    Usage = 2,
    HttpStatus = 22,
    Timeout = 28,
    Policy = 65,
    Unavailable = 69,
    Internal = 70,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchErrorKind {
    Usage,
    Policy,
    Auth,
    Timeout,
    NetworkProtocol,
    Status,
    OutputIo,
    BrokenPipe,
}

#[derive(Debug)]
pub struct FetchError {
    kind: FetchErrorKind,
    message: String,
}

impl FetchError {
    pub fn new(kind: FetchErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn kind(&self) -> FetchErrorKind {
        self.kind
    }

    pub fn exit_code(&self) -> FetchExit {
        match self.kind {
            FetchErrorKind::Usage => FetchExit::Usage,
            FetchErrorKind::Policy => FetchExit::Policy,
            FetchErrorKind::Auth | FetchErrorKind::NetworkProtocol => FetchExit::Unavailable,
            FetchErrorKind::Timeout => FetchExit::Timeout,
            FetchErrorKind::Status => FetchExit::HttpStatus,
            FetchErrorKind::OutputIo => FetchExit::Internal,
            FetchErrorKind::BrokenPipe => FetchExit::Success,
        }
    }

    pub fn is_broken_pipe(&self) -> bool {
        self.kind == FetchErrorKind::BrokenPipe
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for FetchError {}

#[derive(Clone, Debug, PartialEq)]
pub struct JsonField {
    pub name: String,
    pub value: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormField {
    pub name: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormPart {
    Field(FormField),
    File { name: String, path: PathBuf },
}

#[derive(Clone, Debug, PartialEq)]
pub enum BodySource {
    Empty,
    Json(Vec<JsonField>),
    Form(Vec<FormField>),
    Multipart(Vec<FormPart>),
    RawFile(PathBuf),
    RawStdin,
}

#[derive(Clone, Debug)]
pub struct FetchCli {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    pub body: BodySource,
    pub follow: bool,
    pub show_headers: bool,
    pub check_status: bool,
    pub output: Option<PathBuf>,
    pub timeout: Option<Duration>,
}

impl FetchCli {
    pub fn parse<I, S>(argv: I) -> Result<Self, FetchError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        parser::parse(argv)
    }
}

fn usage(message: impl Into<String>) -> FetchError {
    FetchError::new(FetchErrorKind::Usage, message)
}
