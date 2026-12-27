//! Shared checks for application-owned paths, before creating or opening anything.
//! These reject existing links. They do not lock out changes to ancestor directories.
use std::{
    fs::{self, File, Metadata},
    io,
    path::{Component, Path, PathBuf},
};

pub fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Junctions and other reparse points are not necessarily symlinks.
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// Only NotFound denotes an absent path. Check parents first, without following links.
pub fn plain_metadata(path: &Path) -> io::Result<Option<Metadata>> {
    let mut prefix = PathBuf::new();
    let mut result = None;
    for component in path.components() {
        if component == Component::ParentDir {
            return Err(io::Error::other("parent component in managed path"));
        }
        prefix.push(component);
        if matches!(component, Component::Prefix(_)) {
            continue;
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if is_link(&meta) => {
                // Darwin's temporary directories are below system-owned aliases.
                #[cfg(target_os = "macos")]
                if (prefix == Path::new("/var")
                    && fs::canonicalize(&prefix)? == Path::new("/private/var"))
                    || (prefix == Path::new("/tmp")
                        && fs::canonicalize(&prefix)? == Path::new("/private/tmp"))
                {
                    continue;
                }
                return Err(io::Error::other("link or reparse point in managed path"));
            }
            Ok(meta) => result = Some(meta),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(result)
}

pub fn require_directory(path: &Path) -> io::Result<()> {
    if plain_metadata(path)?.is_some_and(|meta| meta.is_dir()) {
        Ok(())
    } else {
        Err(io::Error::other("expected an existing directory"))
    }
}

pub fn create_directories(path: &Path) -> io::Result<()> {
    if plain_metadata(path)?.is_none() {
        fs::create_dir_all(path)?;
    }
    require_directory(path)
}

pub fn open_regular(path: &Path) -> io::Result<File> {
    if !plain_metadata(path)?.is_some_and(|meta| meta.is_file()) {
        return Err(io::Error::other("expected a regular file"));
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || is_link(&meta) {
        return Err(io::Error::other("not an ordinary file"));
    }
    Ok(file)
}
