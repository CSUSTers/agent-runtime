use super::*;
use crate::scan::SearchLimit;

async fn grep(state: AppState, path: &str) -> TextResponse {
    grep_without(state, path, &[]).await
}

async fn grep_without(state: AppState, path: &str, exclude: &[&str]) -> TextResponse {
    let request = json!({"pattern": "needle", "path": path, "exclude": exclude});
    let (status, body) = call(&app(state), "/v1/grep", request).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_value(body).unwrap()
}

fn workspace_with_match() -> (AppState, PathBuf) {
    let mut state = test_state();
    state.max_output_chars = 12_000;
    let workspace = test_workspace(&state, "ns");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::write(workspace.join("src/main.py"), b"print('needle')\n").unwrap();
    (state, workspace)
}

const MATCH: &str = "/workspace/src/main.py:1:print('needle')\n";

#[tokio::test]
async fn long_lines_do_not_end_the_search_of_a_directory() {
    let (state, workspace) = workspace_with_match();
    std::fs::write(workspace.join("dist.min.js"), vec![b'x'; 100 * 1024]).unwrap();
    std::fs::write(workspace.join("disk.img"), vec![0; 100 * 1024]).unwrap();
    let result = grep(state.clone(), "/workspace").await;
    assert!(result.output.starts_with(MATCH), "{}", result.output);
    assert!(result.truncated);
    assert_eq!(result.truncated_by, [SearchLimit::LongLine]);

    let matching = format!("needle{}\n", "x".repeat(70_000));
    std::fs::write(workspace.join("dist.min.js"), matching).unwrap();
    let result = grep(state, "/workspace").await;
    assert!(result.output.contains(MATCH), "{}", result.output);
    assert!(result.output.contains("/workspace/dist.min.js:1:needlexxx"));
    assert_eq!(result.truncated_by, [SearchLimit::LongLine]);
}

#[tokio::test]
async fn incomplete_search_tells_the_reason() {
    let (state, workspace) = workspace_with_match();
    let result = grep(state.clone(), "/workspace").await;
    assert_eq!(result.output, MATCH);
    assert!(!result.truncated && result.truncated_by.is_empty());

    std::fs::create_dir(workspace.join("many")).unwrap();
    for index in 0..10_100 {
        std::fs::File::create(workspace.join("many").join(index.to_string())).unwrap();
    }
    let result = grep(state.clone(), "/workspace").await;
    assert_eq!(result.truncated_by, [SearchLimit::Entries]);
    assert!(result.output.contains("stopped after 10000 files"));
    assert!(result.output.ends_with("\n[truncated]"));
    assert!(!grep(state.clone(), "/workspace/src").await.truncated);
    let result = grep_without(state.clone(), "/workspace", &["many", ".git"]).await;
    assert_eq!(result.output, MATCH);
    assert!(!result.truncated);
    // A name is left out at every level, but not where the search begins.
    let result = grep_without(state.clone(), "/workspace", &["main.py", "many"]).await;
    assert_eq!(result.output, "");
    let result = grep_without(state, "/workspace/src", &["src"]).await;
    assert_eq!(result.output, MATCH);
    // `test_state` leaves its directory behind, and these files use up the inodes of /tmp.
    std::fs::remove_dir_all(workspace.join("many")).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_files_and_directories_are_reported_and_do_not_end_the_search() {
    use std::os::unix::fs::PermissionsExt as _;

    if rustix::process::geteuid().is_root() {
        return;
    }
    let (state, workspace) = workspace_with_match();
    std::fs::create_dir(workspace.join("directory")).unwrap();
    std::fs::write(workspace.join("file"), "needle").unwrap();
    for name in ["directory", "file"] {
        let set_mode = |mode| {
            let permissions = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(workspace.join(name), permissions).unwrap();
        };
        set_mode(0o000);
        let path = "/workspace";
        let result = grep_without(state.clone(), path, &["directory", "file"]).await;
        assert_eq!(result.output, MATCH);
        assert!(!result.truncated);
        let other = if name == "file" { "directory" } else { "file" };
        let result = grep_without(state.clone(), path, &[other]).await;
        set_mode(0o700);
        assert!(result.output.starts_with(MATCH), "{}", result.output);
        assert!(result.output.contains("could not be read"), "{name}");
        assert!(result.truncated);
        assert_eq!(result.truncated_by, [SearchLimit::Unreadable], "{name}");
    }
}

#[tokio::test]
async fn temporary_files_of_running_writes_are_not_searched() {
    let (state, workspace) = workspace_with_match();
    let write = state
        .workspace_budget
        .begin_replace(workspace.join("src/new"))
        .unwrap();
    let temporary = workspace.join("src").join(write.temporary_name());
    std::fs::write(temporary, "needle").unwrap();
    assert_eq!(grep(state.clone(), "/workspace").await.output, MATCH);

    // Without the write it is a file like any other.
    drop(write);
    let output = grep(state, "/workspace").await.output;
    assert!(output.contains(".tmp:1:needle\n"), "{output}");
}

#[cfg(unix)]
#[tokio::test]
async fn backslash_in_a_name_is_not_shown_as_a_directory() {
    let (state, workspace) = workspace_with_match();
    std::fs::write(workspace.join(r"src/c\d.txt"), b"needle").unwrap();
    let result = grep(state, "/workspace/src").await;
    assert!(result.output.contains("/workspace/src/c\\d.txt:1:needle\n"));
}

#[tokio::test]
async fn search_without_a_path_begins_in_the_working_directory() {
    let (state, _) = workspace_with_match();
    let app = app(state);
    let mut request = json!({"pattern": "needle", "cwd": "src", "exclude": []});
    let (_, body) = call(&app, "/v1/grep", request.clone()).await;
    assert_eq!(body["output"], MATCH);
    // This would never match a name.
    request["exclude"] = json!(["a/b"]);
    let (status, _) = call(&app, "/v1/grep", request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
