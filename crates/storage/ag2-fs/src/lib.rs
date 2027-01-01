//! Local-directory storage for AG2 on Unix. Use a dedicated, private root for
//! each store. All I/O runs on blocking workers, with advisory directory locks
//! coordinating readers and writers across instances and processes.
#![forbid(unsafe_code)]

use std::{
    fs,
    io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use ag2_core::{Error, Event, History, KnowledgeStore, normalize_knowledge_path};
use async_trait::async_trait;
use cap_std::fs::{Dir, File, OpenOptions};
use cap_tempfile::TempFile;

#[derive(Clone, Debug)]
struct Root(PathBuf);

impl Root {
    async fn run<T: Send + 'static>(
        &self,
        exclusive: bool,
        operation: impl FnOnce(&Dir) -> io::Result<T> + Send + 'static,
    ) -> Result<T, Error> {
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || {
            fs::create_dir_all(&path)?;
            // Lock the stable directory inode, since replacement changes file inodes.
            let lock = fs::File::open(&path)?;
            if exclusive {
                lock.lock()?;
            } else {
                lock.lock_shared()?;
            }
            operation(&Dir::from_std_file(lock))
        })
        .await
        .map_err(|e| Error::Storage(e.to_string()))?
        .map_err(|e| Error::Storage(format!("{}: {e}", self.0.display())))
    }
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(e),
    }
}

fn create_parents(root: &Dir, path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        root.create_dir_all(parent)?;
    }
    Ok(())
}

fn replace_file(root: &Dir, path: &Path, bytes: &[u8]) -> io::Result<()> {
    create_parents(root, path)?;
    let mut tmp = TempFile::new(root)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.replace(path)
}

fn append_file(root: &Dir, path: &Path, bytes: &[u8]) -> io::Result<u64> {
    create_parents(root, path)?;
    if optional(root.symlink_metadata(path))?.is_some_and(|meta| !meta.is_file()) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    let mut file = root.open_with(path, OpenOptions::new().create(true).append(true))?;
    let metadata = file.metadata()?;
    #[cfg(unix)]
    if cap_std::fs::MetadataExt::nlink(&metadata) != 1 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "refusing to append to hard link",
        ));
    }
    let offset = metadata.len();
    if let Err(e) = file.write_all(bytes).and_then(|_| file.sync_data()) {
        file.set_len(offset)?;
        return Err(e);
    }
    Ok(offset)
}

/// JSON Lines event history. Stream IDs are opaque and can contain path separators.
#[derive(Clone, Debug)]
pub struct FsHistory(Root);

impl FsHistory {
    /// The directory is created lazily on first use.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self(Root(root.into()))
    }
}

fn history_path(id: &str) -> PathBuf {
    // Hex encoding keeps stream IDs distinct on case-insensitive filesystems.
    // Split long names to stay below filesystem component length limits.
    let mut path = String::new();
    for (i, byte) in id.bytes().enumerate() {
        use std::fmt::Write;
        if i > 0 && i % 100 == 0 {
            path.push('/');
        }
        write!(path, "{byte:02x}").unwrap();
    }
    path.push_str(".jsonl");
    path.into()
}

fn encode(events: &[Event]) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    for event in events {
        serde_json::to_writer(&mut bytes, event).map_err(|e| Error::Storage(e.to_string()))?;
        bytes.push(b'\n');
    }
    Ok(bytes)
}

#[async_trait]
impl History for FsHistory {
    async fn load(&self, id: &str) -> Result<Vec<Event>, Error> {
        let path = history_path(id);
        self.0
            .run(false, move |root| {
                let Some(file) = optional(root.open(path))? else {
                    return Ok(Vec::new());
                };
                serde_json::Deserializer::from_reader(io::BufReader::new(file))
                    .into_iter::<Event>()
                    .collect::<Result<_, _>>()
                    .map_err(io::Error::from)
            })
            .await
    }

    async fn append(&self, id: &str, events: &[Event]) -> Result<(), Error> {
        if events.is_empty() {
            return Ok(());
        }
        let path = history_path(id);
        let bytes = encode(events)?;
        self.0
            .run(true, move |root| {
                append_file(root, &path, &bytes).map(|_| ())
            })
            .await
    }

    async fn replace(&self, id: &str, events: &[Event]) -> Result<(), Error> {
        let path = history_path(id);
        let bytes = encode(events)?;
        self.0
            .run(true, move |root| replace_file(root, &path, &bytes))
            .await
    }

    async fn consume_approval(&self, pending: &ag2_core::PendingApproval) -> Result<bool, Error> {
        let path = history_path(&pending.conversation_id);
        let marker = encode(&[pending.event()])?;
        self.0
            .run(true, move |root| {
                let Some(bytes) = optional(root.read(&path))? else {
                    return Ok(false);
                };
                let Some(prior) = bytes.strip_suffix(marker.as_slice()) else {
                    return Ok(false);
                };
                if !prior.is_empty() && !prior.ends_with(b"\n") {
                    return Ok(false);
                }
                replace_file(root, &path, prior)?;
                Ok(true)
            })
            .await
    }
}

/// A filesystem-backed virtual directory tree. A path such as `/log/a`
/// is directly readable at `root/log/a`. Deleting `/` clears the directory.
#[derive(Clone, Debug)]
pub struct FsKnowledgeStore(Root);

impl FsKnowledgeStore {
    /// The directory is created lazily on first use.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self(Root(root.into()))
    }
}

fn relative(key: &str) -> Result<PathBuf, Error> {
    let normalized = normalize_knowledge_path(key)?;
    Ok(if normalized == "/" {
        "."
    } else {
        &normalized[1..]
    }
    .into())
}

fn writable(key: &str) -> Result<PathBuf, Error> {
    let path = relative(key)?;
    if path == Path::new(".") {
        return Err(Error::Storage("root is a directory".into()));
    }
    Ok(path)
}

fn readable(root: &Dir, path: &Path) -> io::Result<Option<File>> {
    if optional(root.metadata(path))?.is_some_and(|meta| meta.is_file()) {
        root.open(path).map(Some)
    } else {
        Ok(None)
    }
}

fn remove(root: &Dir, path: &Path) -> io::Result<()> {
    let Some(meta) = optional(root.symlink_metadata(path))? else {
        return Ok(());
    };
    if meta.is_dir() {
        root.remove_dir_all(path)?;
    } else {
        root.remove_file(path)?;
    }
    for parent in path
        .ancestors()
        .skip(1)
        .take_while(|p| !p.as_os_str().is_empty())
    {
        match root.remove_dir(parent) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => break,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[async_trait]
impl KnowledgeStore for FsKnowledgeStore {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        let path = relative(key)?;
        self.0
            .run(false, move |root| {
                let Some(mut file) = readable(root, &path)? else {
                    return Ok(None);
                };
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                Ok(Some(bytes))
            })
            .await
    }

    async fn put(&self, key: &str, value: &[u8]) -> Result<(), Error> {
        let path = writable(key)?;
        let bytes = value.to_vec();
        self.0
            .run(true, move |root| replace_file(root, &path, &bytes))
            .await
    }

    async fn append(&self, key: &str, value: &[u8]) -> Result<u64, Error> {
        let path = writable(key)?;
        let bytes = value.to_vec();
        self.0
            .run(true, move |root| append_file(root, &path, &bytes))
            .await
    }

    async fn read_range(&self, key: &str, start: u64, end: Option<u64>) -> Result<Vec<u8>, Error> {
        let path = relative(key)?;
        self.0
            .run(false, move |root| {
                let Some(mut file) = readable(root, &path)? else {
                    return Ok(Vec::new());
                };
                let size = file.metadata()?.len();
                let end = end.unwrap_or(size).min(size);
                if start >= end {
                    return Ok(Vec::new());
                }
                file.seek(SeekFrom::Start(start))?;
                let mut bytes = Vec::new();
                file.take(end - start).read_to_end(&mut bytes)?;
                Ok(bytes)
            })
            .await
    }

    async fn exists(&self, key: &str) -> Result<bool, Error> {
        let path = relative(key)?;
        self.0
            .run(false, move |root| {
                Ok(optional(root.metadata(path))?.is_some())
            })
            .await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, Error> {
        let path = relative(prefix)?;
        self.0
            .run(false, move |root| {
                let mut names = Vec::new();
                if let Some(entries) = optional(root.read_dir(path))? {
                    for entry in entries {
                        let entry = entry?;
                        let mut name = entry.file_name().into_string().map_err(|_| {
                            io::Error::new(ErrorKind::InvalidData, "non-UTF-8 knowledge path")
                        })?;
                        if entry.file_type()?.is_dir() {
                            name.push('/');
                        }
                        names.push(name);
                    }
                }
                names.sort();
                Ok(names)
            })
            .await
    }

    async fn delete(&self, key: &str) -> Result<(), Error> {
        let path = relative(key)?;
        self.0
            .run(true, move |root| {
                if path == Path::new(".") {
                    for entry in root.entries()? {
                        remove(root, Path::new(&entry?.file_name()))?;
                    }
                    Ok(())
                } else {
                    remove(root, &path)
                }
            })
            .await
    }
}
