//! File operations under an application-supplied directory. Each component
//! below that directory is opened relative to its parent's handle.
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, File, Metadata, OpenOptions},
};
use std::{
    io::{self, ErrorKind},
    path::Path,
    sync::Arc,
};

#[derive(Clone)]
pub(crate) struct Directory(Arc<Dir>);

pub(crate) fn component(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\', ':'])
        && !name.contains(char::is_control)
}

fn denied() -> io::Error {
    io::Error::from(ErrorKind::PermissionDenied)
}

fn regular(md: &Metadata) -> bool {
    #[cfg(unix)]
    if cap_std::fs::MetadataExt::nlink(md) != 1 {
        return false;
    }
    md.is_file()
}

impl Directory {
    /// Only the application selects the ambient parent. Refuse a link as the root itself.
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        if path.as_os_str().is_empty() {
            return Err(denied());
        }
        let dir = if let Some(name) = path.file_name() {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            Dir::open_ambient_dir(parent, ambient_authority())?.open_dir_nofollow(name)?
        } else {
            Dir::open_ambient_dir(path, ambient_authority())?
        };
        Ok(Self(Arc::new(dir)))
    }

    pub(crate) fn child(&self, name: &str) -> io::Result<Self> {
        if !component(name) {
            return Err(denied());
        }
        self.0.open_dir_nofollow(name).map(Arc::new).map(Self)
    }

    pub(crate) fn parent<'a>(&self, relative: &'a str) -> io::Result<(Self, &'a str)> {
        let mut path = relative.split('/');
        let leaf = path.next_back().ok_or_else(denied)?;
        if !component(leaf) {
            return Err(denied());
        }
        let dir = path.try_fold(self.clone(), |dir, name| dir.child(name))?;
        Ok((dir, leaf))
    }

    pub(crate) fn file(&self, relative: &str) -> io::Result<File> {
        let (dir, leaf) = self.parent(relative)?;
        if !regular(&dir.0.symlink_metadata(leaf)?) {
            return Err(denied());
        }
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No).nonblock(true);
        let file = dir.0.open_with(leaf, &options)?;
        if !regular(&file.metadata()?) {
            return Err(denied());
        }
        Ok(file)
    }

    pub(crate) fn entries(&self) -> io::Result<Vec<(String, bool)>> {
        let mut out = Vec::new();
        for entry in self.0.entries()? {
            let Ok(name) = entry?.file_name().into_string() else {
                continue;
            };
            if !component(&name) {
                continue;
            }
            let Ok(metadata) = self.0.symlink_metadata(&name) else {
                continue;
            };
            if metadata.is_dir() || regular(&metadata) {
                out.push((name, metadata.is_dir()));
            }
        }
        out.sort_unstable();
        Ok(out)
    }
}
