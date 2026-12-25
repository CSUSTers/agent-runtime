use std::{
    fs::{File, OpenOptions, rename},
    io::{self, Read as _, Seek as _, SeekFrom, Write as _},
    mem,
    path::{Path, PathBuf},
};

/// A file with one JSON record per line that can replace itself by a new one.
pub(crate) struct JsonlFile {
    path: PathBuf,
    max_bytes: u64,
    max_files: u32,
    file: Option<OpenedFile>,
    rotation_failed: bool,
    log_rotation_failure: fn(&io::Error),
}

struct OpenedFile {
    file: File,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl OpenedFile {
    fn open(path: &Path) -> io::Result<Self> {
        // A failed write can leave half a record. Finish that line, or the next record would
        // become a part of it.
        let unfinished = ends_with_unfinished_line(path);
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        if unfinished {
            file.write_all(b"\n")?;
        }
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt as _;
            let meta = file.metadata()?;
            (meta.dev(), meta.ino())
        };
        Ok(Self {
            file,
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
        })
    }

    fn matches_path(&self, path: &Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            match std::fs::metadata(path) {
                Ok(meta) => meta.dev() == self.dev && meta.ino() == self.ino,
                Err(_) => false,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            true
        }
    }
}

fn ends_with_unfinished_line(path: &Path) -> bool {
    // Opening a FIFO here would block.
    if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    let mut last = *b"\n";
    File::open(path)
        .and_then(|mut file| {
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)
        })
        .is_ok()
        && last != *b"\n"
}

impl JsonlFile {
    /// When the file would exceed `max_bytes`, it becomes `<path>.1`, and at most `max_files` old
    /// files are kept. A `max_bytes` of 0 turns that off.
    ///
    /// While the file cannot be renamed, it is used further. Only the first failure is logged.
    pub(crate) fn new(
        path: PathBuf,
        max_bytes: u64,
        max_files: u32,
        log_rotation_failure: fn(&io::Error),
    ) -> Self {
        Self {
            path,
            max_bytes,
            max_files,
            file: None,
            rotation_failed: false,
            log_rotation_failure,
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// `append` does this when necessary.
    pub(crate) fn open(&mut self) -> io::Result<()> {
        self.file = None;
        self.file = Some(OpenedFile::open(&self.path)?);
        Ok(())
    }

    /// `record` ends with a newline. Returns the file, so that the caller can sync it.
    pub(crate) fn append(&mut self, record: &[u8]) -> io::Result<&File> {
        // An external log rotation may have moved the file away.
        if !self
            .file
            .as_ref()
            .is_some_and(|opened| opened.matches_path(&self.path))
        {
            self.open()?;
        }
        let size = self.opened().metadata()?.len();
        if self.max_bytes > 0 && size > 0 && size + record.len() as u64 > self.max_bytes {
            let result = self.rotate();
            let failed_before = mem::replace(&mut self.rotation_failed, result.is_err());
            match result {
                Ok(()) => self.open()?,
                Err(error) if !failed_before => (self.log_rotation_failure)(&error),
                Err(_) => {}
            }
        }
        if let Err(error) = self.opened().write_all(record) {
            self.file = None;
            return Err(error);
        }
        Ok(self.opened())
    }

    fn opened(&mut self) -> &mut File {
        &mut self.file.as_mut().expect("the file is open").file
    }

    fn rotate(&self) -> io::Result<()> {
        // Files after a gap stay where they are. Otherwise every attempt would push out an old
        // file when only the last step fails.
        let gap = (1..self.max_files)
            .find(|number| !self.old_path(*number).exists())
            .unwrap_or(self.max_files);
        for number in (1..gap).rev() {
            rename(self.old_path(number), self.old_path(number + 1))?;
        }
        rename(&self.path, self.old_path(1))
    }

    fn old_path(&self, number: u32) -> PathBuf {
        let mut path = self.path.clone().into_os_string();
        path.push(format!(".{number}"));
        path.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{create_dir, read_to_string, remove_dir, remove_file, write},
        sync::atomic::{AtomicU32, Ordering},
    };

    #[test]
    fn failed_rotation_is_logged_once_until_it_works_again() {
        static FAILURES: AtomicU32 = AtomicU32::new(0);

        let root = tempfile::tempdir().unwrap();
        let old_path = root.path().join("file.1");
        let mut file = JsonlFile::new(root.path().join("file"), 5, 1, |_| {
            FAILURES.fetch_add(1, Ordering::Relaxed);
        });
        for failures in 1..=2 {
            // A file cannot replace a directory.
            create_dir(&old_path).unwrap();
            for _ in 0..3 {
                file.append(b"123\n").unwrap();
            }
            assert_eq!(FAILURES.load(Ordering::Relaxed), failures);
            remove_dir(&old_path).unwrap();
            file.append(b"123\n").unwrap();
            remove_file(&old_path).unwrap();
        }
    }

    #[test]
    fn rotation_moves_old_files_only_up_to_a_gap() {
        let root = tempfile::tempdir().unwrap();
        let path = |name| root.path().join(name);
        for name in ["file", "file.1", "file.3"] {
            write(path(name), name).unwrap();
        }
        let file = JsonlFile::new(path("file"), 0, 3, |_| {});
        file.rotate().unwrap();
        for (new_name, name) in [
            ("file.1", "file"),
            ("file.2", "file.1"),
            ("file.3", "file.3"),
        ] {
            assert_eq!(read_to_string(path(new_name)).unwrap(), name);
        }
    }
}
