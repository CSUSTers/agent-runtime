//! Sends a workspace as a tar archive. Requests and commands can go on meanwhile.
use crate::{
    AppState, RuntimeError,
    http::write_workspace_trace,
    namespace_gate::{NamespaceLease, spawn_leased_blocking},
    scan::{ScanBudget, ScanLimits},
    workspace_budget::WorkspaceBudget,
    workspace_fs::{
        Skipped, WalkEntry, open_regular_file_nofollow, open_workspace_namespace_nofollow,
        walk_directory,
    },
};
use axum::{
    body::{Body, Bytes},
    http::{Response, header},
};
use cap_std::fs::{Dir, Metadata};
use std::{
    io::{self, BufWriter, Read as _, Write},
    path::PathBuf,
    sync::Arc,
    time::Instant,
};
use tar::{Builder, EntryType, Header};
use tokio::sync::mpsc;

const CHUNK_BYTES: usize = 64 * 1024;

/// Hands the archive to the response. Waits while the client is slow, and fails when it is gone.
struct ChannelWriter(mpsc::Sender<io::Result<Bytes>>);

impl Write for ChannelWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0
            .blocking_send(Ok(Bytes::copy_from_slice(buffer)))
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) async fn export_workspace(
    state: &Arc<AppState>,
    key: String,
    use_lease: NamespaceLease,
) -> Result<Response<Body>, RuntimeError> {
    let start = Instant::now();
    let root = state.workspace_root.clone();
    let open_key = key.clone();
    let opened = spawn_leased_blocking(Arc::clone(&use_lease), move |_| {
        open_workspace_namespace_nofollow(&root, &open_key, false)
    })
    .await
    .map_err(|error| RuntimeError::internal("export task failed", error))
    .flatten();
    let directory = match opened {
        Ok(directory) => directory,
        Err(error) => {
            write_workspace_trace(state, "export", &key, start, Some(&error), false).await;
            return Err(error);
        }
    };

    let (sender, mut receiver) = mpsc::channel(2);
    let budget = state.workspace_budget.clone();
    let archive_key = key.clone();
    let archive = tokio::task::spawn_blocking(move || {
        let _lease = use_lease;
        let writer = BufWriter::with_capacity(CHUNK_BYTES, ChannelWriter(sender.clone()));
        let result = write_archive(writer, directory, &budget, &archive_key);
        if let Err(error) = &result {
            // Without the end of the body, the client sees that the archive is not complete.
            let _ = sender.blocking_send(Err(io::Error::other(error.message.clone())));
        }
        result
    });
    // Not one of the background tasks: these would delay the end of the runtime until the client has
    // received everything.
    tokio::spawn({
        let state = Arc::clone(state);
        async move {
            let result = archive
                .await
                .map_err(|error| RuntimeError::internal("export task failed", error))
                .flatten();
            let is_partial = *result.as_ref().unwrap_or(&false);
            let error = result.as_ref().err();
            write_workspace_trace(&state, "export", &key, start, error, is_partial).await;
        }
    });
    let body = futures_util::stream::poll_fn(move |context| receiver.poll_recv(context));
    Response::builder()
        .header(header::CONTENT_TYPE, "application/x-tar")
        .body(Body::from_stream(body))
        .map_err(|error| RuntimeError::internal("build export response failed", error))
}

/// Returns whether something is missing in the archive because it could not be read.
fn write_archive(
    writer: impl Write,
    directory: Dir,
    budget: &WorkspaceBudget,
    key: &str,
) -> Result<bool, RuntimeError> {
    let failed = |error| RuntimeError::internal("export failed", error);
    let mut builder = Builder::new(writer);
    let mut scan = ScanBudget::new(ScanLimits::unlimited(), Arc::default());
    walk_directory(
        directory,
        PathBuf::new(),
        &Skipped::temporary_files(budget, key.as_ref()),
        &mut scan,
        |entry, scan| match read_entry(&entry) {
            Ok(Some(content)) => append(&mut builder, &entry, content).map_err(failed),
            Ok(None) => Ok(()),
            Err(error) => {
                scan.unreadable(&entry.relative, &error);
                Ok(())
            }
        },
    )?;
    builder
        .into_inner()
        .and_then(|mut writer| writer.flush())
        .map_err(failed)?;
    Ok(scan.warn_if_incomplete(key, "an exported archive is not complete"))
}

enum Content {
    Directory(Metadata),
    File(std::fs::File, std::fs::Metadata),
    Link(PathBuf, Metadata),
}

/// Returns `None` for something that an archive cannot contain, like a socket.
fn read_entry(entry: &WalkEntry<'_>) -> io::Result<Option<Content>> {
    if entry.file_type.is_dir() {
        // Right before its content, as tar does it. GNU tar gives a directory its mode as soon as
        // something outside of it follows. It could not create the content later if the owner had no
        // write permission.
        let metadata = entry.opened.map(Dir::dir_metadata).transpose()?;
        return Ok(metadata.map(Content::Directory));
    }
    if entry.file_type.is_file() {
        let file = open_regular_file_nofollow(entry.parent, entry.name)?;
        let metadata = file.metadata()?;
        return Ok(Some(Content::File(file, metadata)));
    }
    let metadata = entry.parent.symlink_metadata(entry.name)?;
    if metadata.is_symlink() {
        let target = entry.parent.read_link_contents(entry.name)?;
        Ok(Some(Content::Link(target, metadata)))
    } else {
        Ok(None)
    }
}

fn append(
    builder: &mut Builder<impl Write>,
    entry: &WalkEntry<'_>,
    content: Content,
) -> io::Result<()> {
    let mut header = Header::new_gnu();
    header.set_size(0);
    match content {
        Content::Directory(metadata) => {
            header.set_entry_type(EntryType::Directory);
            set_attributes(&mut header, &metadata);
            builder.append_data(&mut header, &entry.relative, io::empty())
        }
        Content::Link(target, metadata) => {
            header.set_entry_type(EntryType::Symlink);
            set_attributes(&mut header, &metadata);
            builder.append_link(&mut header, &entry.relative, target)
        }
        Content::File(file, metadata) => {
            header.set_entry_type(EntryType::Regular);
            header.set_size(metadata.len());
            set_attributes(&mut header, &Metadata::from_just_metadata(metadata.clone()));
            // A command can change the size while the file is read. The archive would be damaged if
            // the content did not have the size in the header.
            let content = file.chain(io::repeat(0)).take(metadata.len());
            builder.append_data(&mut header, &entry.relative, content)
        }
    }
}

fn set_attributes(header: &mut Header, metadata: &Metadata) {
    #[cfg(unix)]
    {
        use cap_std::fs::PermissionsExt as _;

        header.set_mode(metadata.permissions().mode() & 0o777);
    }
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.into_std().duration_since(std::time::UNIX_EPOCH).ok());
    header.set_mtime(modified.unwrap_or_default().as_secs());
}
