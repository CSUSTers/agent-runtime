//! `/v1/read` with `start_line` and `/v1/edit` with `old_string`.
use super::*;
use serde_json::Value;

/// Uses the file of `app_with_file` unless the request names another one.
async fn call(app: &Router, path: &str, mut extra: Value) -> (StatusCode, Value) {
    let fields = extra.as_object_mut().unwrap();
    fields.entry("path").or_insert("file".into());
    super::call(app, path, extra).await
}

fn app_with_file(content: &[u8], max_output_chars: usize) -> (Router, PathBuf) {
    let mut state = test_state();
    state.max_output_chars = max_output_chars;
    let workspace = test_workspace(&state, "ns");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("file"), content).unwrap();
    std::fs::write(state.skills_root.as_ref().unwrap().join("file"), content).unwrap();
    (app(state), workspace.join("file"))
}

async fn read(app: &Router, extra: Value) -> Value {
    let (status, body) = call(app, "/v1/read", extra.clone()).await;
    assert_eq!(status, StatusCode::OK, "{extra}: {body}");
    body
}

#[tokio::test]
async fn parts_of_a_file_add_up_to_the_file() {
    let mut content = String::new();
    for line in 0.. {
        content.push_str(&format!("line {line} 中文\r\n"));
        if line % 7 == 0 {
            content.push('\n');
        }
        if content.len() > 40_000 {
            break;
        }
    }
    content.push_str("no line break at the end");
    let (app, _) = app_with_file(content.as_bytes(), 12_000);
    for path in ["file", "/skills/file"] {
        for max_lines in [Value::Null, json!(1), json!(200)] {
            let mut joined = String::new();
            let mut next = json!(1);
            while !next.is_null() {
                let request = json!({"path": path, "start_line": next, "max_lines": max_lines});
                let part = read(&app, request).await;
                assert_eq!(part["start_line"], next);
                assert_eq!(part["size"], content.len());
                assert_eq!(part["truncated"], part.get("next_line").is_some());
                assert!(part.get("line_truncated").is_none());
                joined.push_str(part["content"].as_str().unwrap());
                next = part["next_line"].clone();
            }
            assert!(joined == content, "{path} {max_lines}");
        }
    }
}

#[tokio::test]
async fn lines_are_counted_from_both_ends() {
    let (app, _) = app_with_file(b"1\n2\n3\n4\n", 100);
    for (request, content, start, next) in [
        (json!({"start_line": 2}), "2\n3\n4\n", 2, None),
        (json!({"max_lines": 2}), "1\n2\n", 1, Some(3)),
        (json!({"start_line": 3, "max_lines": 2}), "3\n4\n", 3, None),
        (json!({"start_line": -1}), "4\n", 4, None),
        (json!({"start_line": -3, "max_lines": 1}), "2\n", 2, Some(3)),
        (json!({"start_line": -4}), "1\n2\n3\n4\n", 1, None),
        (json!({"start_line": i64::MIN}), "1\n2\n3\n4\n", 1, None),
        (json!({"start_line": 5}), "", 5, None),
        (json!({"start_line": 900}), "", 900, None),
    ] {
        let part = read(&app, request.clone()).await;
        assert_eq!(
            part["content"].as_str().unwrap_or_default(),
            content,
            "{request}"
        );
        assert_eq!(part["start_line"], start, "{request}");
        assert_eq!(part["next_line"].as_u64(), next, "{request}");
    }
    for request in [json!({"start_line": 0}), json!({"max_lines": 0})] {
        let (status, body) = call(&app, "/v1/read", request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
    }

    // The last line does not end with a line break.
    let (app, _) = app_with_file(b"1\n2", 100);
    let part = read(&app, json!({"start_line": -1})).await;
    assert_eq!(
        (&part["content"], &part["start_line"]),
        (&json!("2"), &json!(2))
    );
    let (app, _) = app_with_file(b"", 100);
    let part = read(&app, json!({"start_line": -5})).await;
    assert_eq!((&part["start_line"], &part["size"]), (&json!(1), &json!(0)));
}

#[tokio::test]
async fn long_line_is_cut_and_the_next_one_can_be_read() {
    let content = format!("short\n{}\n12345678901\nend", "中".repeat(1000));
    let (app, _) = app_with_file(content.as_bytes(), 11);
    let part = read(&app, json!({"start_line": 1})).await;
    assert_eq!(
        (&part["content"], &part["next_line"]),
        (&json!("short\n"), &json!(2))
    );
    let part = read(&app, json!({"start_line": 2})).await;
    assert_eq!(part["content"], "中中中");
    assert_eq!(part["line_truncated"], true);
    assert_eq!(part["next_line"], 3);
    // Only the line break does not fit.
    let part = read(&app, json!({"start_line": 3})).await;
    assert_eq!(part["content"], "12345678901");
    assert_eq!(part["line_truncated"], true);
    let part = read(&app, json!({"start_line": part["next_line"]})).await;
    assert_eq!(part["content"], "end");
    assert_eq!(part["truncated"], false);
}

#[tokio::test]
async fn read_without_lines_is_unchanged_except_for_the_size() {
    let (app, _) = app_with_file(b"0123456789", 4);
    assert_eq!(
        read(&app, json!({})).await,
        json!({"content": "0123\n[truncated]", "ok": true, "bytes": 0, "truncated": true, "size": 10})
    );
    let (app, _) = app_with_file(b"ok\n\xff\xfe\n", 100);
    assert_eq!(read(&app, json!({"max_lines": 1})).await["content"], "ok\n");
    let (status, body) = call(&app, "/v1/read", json!({"start_line": 2})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "not_utf8");
}

#[tokio::test]
async fn text_is_replaced_only_when_the_place_is_clear() {
    let content = "let port = 80;\nlet other = 80;\n// port 80\n";
    let (app, file) = app_with_file(content.as_bytes(), 1000);
    let edit = |old: &str, new: &str| json!({"old_string": old, "new_string": new});

    let (status, body) = call(&app, "/v1/edit", edit("80", "8080")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "invalid_argument");
    assert!(body["error"].as_str().unwrap().contains("3 places"));
    let (status, body) = call(&app, "/v1/edit", edit("missing", "x")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "patch_conflict");
    let patch = "@@ -1 +1 @@\n-a\n+b\n";
    for request in [
        json!({}),
        edit("", "x"),
        json!({"old_string": "port"}),
        json!({"new_string": "port"}),
        json!({"patch": patch, "old_string": "port", "new_string": "x"}),
    ] {
        let (status, body) = call(&app, "/v1/edit", request.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{request}");
        assert_eq!(body["code"], "invalid_argument", "{request}");
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), content);

    let request = edit("let port = 80;", "let port = 8080;");
    let (status, body) = call(&app, "/v1/edit", request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["replacements"], 1);
    let mut request = edit("80;", "$0;");
    request["replace_all"] = json!(true);
    request["expected_sha256"] = body["sha256"].clone();
    let (status, body) = call(&app, "/v1/edit", request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["replacements"], 2);
    let expected = "let port = 80$0;\nlet other = $0;\n// port 80\n";
    assert_eq!(std::fs::read_to_string(&file).unwrap(), expected);
    assert_eq!(body["bytes"], expected.len());

    // Text can also be removed.
    let (status, _) = call(&app, "/v1/edit", edit("// port 80\n", "")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn replacement_cannot_need_any_amount_of_memory() {
    let (app, file) = app_with_file(&vec![b'a'; 1_000_000], 1000);
    let request = json!({
        "old_string": "a",
        "new_string": "b".repeat(1_000_000),
        "replace_all": true,
    });
    let (status, body) = call(&app, "/v1/edit", request).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["code"], "file_too_large");
    assert_eq!(std::fs::metadata(file).unwrap().len(), 1_000_000);
}
