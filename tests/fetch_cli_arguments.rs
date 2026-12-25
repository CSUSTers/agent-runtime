#![cfg(target_os = "linux")]

#[path = "support/proxy.rs"]
mod proxy;

use agent_runtime::{
    fetch_cli::{FetchCli, FetchExit, HELP},
    fetch_protocol::FetchRequestHead,
};
use proxy::{Command, answer};
use std::{os::unix::fs::symlink, process::Output, time::Duration};
use tokio::time::timeout;

const LONG: Duration = Duration::from_secs(10);
const URL: &str = "https://public.example/";

/// Runs the fetch command with one response and returns what the broker got.
async fn run(
    args: &[&str],
    headers: &[(&str, &str)],
    response: &'static [u8],
) -> (FetchRequestHead, Vec<u8>, Output) {
    let command = Command::new(2, 20);
    let child = command.fetch(args).spawn().unwrap();
    let (mut broker, request) = timeout(LONG, command.accept_request()).await.unwrap();
    let body = answer(&mut broker, headers, response).await;
    let output = timeout(LONG, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
    (request, body, output)
}

/// Runs the fetch command with arguments that it refuses by itself.
async fn refused(args: &[&str]) -> Output {
    let command = Command::new(2, 20);
    timeout(LONG, command.fetch(args).output())
        .await
        .expect("the fetch command hangs")
        .unwrap()
}

fn header<'a>(request: &'a FetchRequestHead, name: &str) -> &'a str {
    let mut values = request.headers.iter().filter(|(key, _)| key == name);
    let value = values.next().unwrap_or_else(|| panic!("{name} is missing"));
    assert!(values.next().is_none(), "{name} is repeated");
    &value.1
}

#[test]
fn timeouts_may_have_a_unit_and_a_fraction() {
    for (raw, milliseconds) in [
        ("1ms", 1),
        ("31ms", 31),
        ("2500ms", 2_500),
        ("7", 7_000),
        ("31s", 31_000),
        ("0.5", 500),
        ("1.5s", 1_500),
        ("2m", 120_000),
        ("0.5h", 1_800_000),
        ("1m30s", 90_000),
    ] {
        let cli = FetchCli::parse(["fetch", "--timeout", raw, URL])
            .unwrap_or_else(|error| panic!("{raw}: {error}"));
        assert_eq!(cli.timeout.unwrap().as_millis(), milliseconds, "{raw}");
    }
    for raw in [
        "0", "0s", "0.0", "0.1ms", "-1", "+1", "1e3", "inf", "nan", "s", ".", "1.2.3", "1 s", "1d",
        "1S",
    ] {
        let error = FetchCli::parse(["fetch", "--timeout", raw, URL]).unwrap_err();
        assert_eq!(error.exit_code(), FetchExit::Usage, "{raw}");
    }
}

#[tokio::test]
async fn long_timeouts_are_sent_and_huge_ones_reduced() {
    let (request, _, output) = run(&["--timeout", "2m", URL], &[], b"").await;
    assert_eq!(request.timeout_ms, Some(120_000));
    assert!(output.stderr.is_empty(), "{output:?}");

    for huge in ["2h", "99999999999999999999999999", &"9".repeat(400)] {
        let (request, _, output) = run(&["--timeout", huge, URL], &[], b"").await;
        assert_eq!(request.timeout_ms, Some(3_600_000), "{huge}");
        let note = String::from_utf8(output.stderr).unwrap();
        assert!(note.contains("3600s"), "{huge}: {note}");
    }
}

#[tokio::test]
async fn the_content_type_of_the_command_replaces_the_default() {
    for content_type in [
        "application/json; charset=utf-8",
        "application/vnd.api+json",
    ] {
        let expression = format!("Content-Type: {content_type}");
        let (request, body, _) = run(&[URL, &expression, "a=b"], &[], b"").await;
        assert_eq!(header(&request, "content-type"), content_type);
        assert_eq!(body, br#"{"a":"b"}"#);
    }
    let form_type = "application/x-www-form-urlencoded; charset=utf-8";
    let expression = format!("Content-Type:{form_type}");
    let (request, body, _) = run(&["--form", URL, &expression, "a=b"], &[], b"").await;
    assert_eq!(header(&request, "content-type"), form_type);
    assert_eq!(body, b"a=b");
}

#[tokio::test]
async fn header_values_and_urls_need_not_be_ascii() {
    let name = "\u{5f20}\u{4e09}";
    let url = format!("https://public.example/{name}?q=a:=b");
    let expression = format!("X-Name: {name}");
    let (request, _, _) = run(&[&url, &expression], &[], b"").await;
    assert_eq!(header(&request, "x-name"), name);
    assert_eq!(request.url, url);
    assert_eq!(request.method, "GET");
}

#[test]
fn help_works_without_a_runtime() {
    let fetch = |args: &[&str]| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_fetch"));
        command.args(args).output().unwrap()
    };

    let help = fetch(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert_eq!(String::from_utf8(help.stdout).unwrap(), HELP);
    let mistake = fetch(&["--folow", URL]);
    assert_eq!(mistake.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&mistake.stderr).contains("fetch --help"));
}

#[test]
fn the_examples_in_the_help_are_valid() {
    let examples = HELP.split("Examples:\n").nth(1).unwrap().lines();
    assert!(examples.clone().count() > 2);
    for example in examples {
        let arguments = example.split(" | ").next().unwrap().split_whitespace();
        FetchCli::parse(arguments).unwrap_or_else(|error| panic!("{example}: {error}"));
    }
}

#[test]
fn a_missing_scheme_still_shows_a_mistake_in_the_arguments() {
    for url in [
        "count:=2",
        "name=value",
        "file@path",
        "https://a.example/a b",
    ] {
        let error = FetchCli::parse(["fetch", url]).unwrap_err();
        assert_eq!(error.exit_code(), FetchExit::Usage, "{url}");
    }
}

#[tokio::test]
async fn any_readable_file_can_be_uploaded() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("data.txt");
    let link = directory.path().join("link.txt");
    let parent = directory.path().join("parent");
    std::fs::write(&file, b"content").unwrap();
    symlink(&file, &link).unwrap();
    symlink(directory.path(), &parent).unwrap();
    for path in [file, link.clone(), parent.join("data.txt")] {
        let raw = format!("@{}", path.display());
        let (request, body, _) = run(&["PUT", URL, "--raw", &raw], &[], b"").await;
        assert_eq!(request.declared_body_bytes, Some(7), "{raw}");
        assert_eq!(body, b"content", "{raw}");
    }
    let part = format!("file@{}", link.display());
    let (_, body, _) = run(&[URL, &part], &[], b"").await;
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("filename=\"link.txt\""), "{body}");
    assert!(body.contains("\r\n\r\ncontent\r\n"), "{body}");
}

#[tokio::test]
async fn directories_and_pipes_are_refused_at_once() {
    let directory = tempfile::tempdir().unwrap();
    let pipe = directory.path().join("pipe");
    let path = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    for path in [
        directory.path().to_path_buf(),
        directory.path().join(".."),
        pipe,
        directory.path().join("missing"),
        "/dev/zero".into(),
    ] {
        let raw = format!("@{}", path.display());
        let output = refused(&["PUT", URL, "--raw", &raw]).await;
        assert_eq!(output.status.code(), Some(65), "{raw}: {output:?}");
    }
}

#[tokio::test]
async fn a_body_that_is_still_encoded_is_reported() {
    let zstd: &[(&str, &str)] = &[("content-encoding", "zstd")];
    let (_, _, output) = run(&[URL], zstd, b"encoded").await;
    assert_eq!(output.stdout, b"encoded");
    let note = String::from_utf8(output.stderr).unwrap();
    assert!(note.contains("zstd"), "{note}");

    for (headers, body) in [
        (zstd, &b""[..]),
        (&[("content-encoding", "identity")], b"plain"),
    ] {
        let (_, _, output) = run(&[URL], headers, body).await;
        assert!(output.stderr.is_empty(), "{output:?}");
    }
}
