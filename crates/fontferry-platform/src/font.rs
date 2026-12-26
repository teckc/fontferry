use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use flate2::read::GzDecoder;
use fontferry_core::{DownloadedArtifact, FontFerryError, FontPreparer, PreparedFont, Result};
use sha2::{Digest, Sha256};
use tar::Archive;
use ttf_parser::{Face, name_id};
use walkdir::WalkDir;
use zip::ZipArchive;

const MAX_EXTRACTED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 10_000;

#[derive(Clone, Debug, Default)]
pub struct SafeFontPreparer;

#[async_trait]
impl FontPreparer for SafeFontPreparer {
    async fn prepare(
        &self,
        downloaded: &[DownloadedArtifact],
        staging_directory: &Path,
    ) -> Result<Vec<PreparedFont>> {
        let downloaded = downloaded.to_vec();
        let staging_directory = staging_directory.to_path_buf();
        tokio::task::spawn_blocking(move || prepare_sync(&downloaded, &staging_directory))
            .await
            .map_err(|error| FontFerryError::State(error.to_string()))?
    }
}

fn prepare_sync(
    downloaded: &[DownloadedArtifact],
    staging_directory: &Path,
) -> Result<Vec<PreparedFont>> {
    let extracted = staging_directory.join("extracted");
    fs::create_dir_all(&extracted).map_err(|error| FontFerryError::State(error.to_string()))?;
    let mut budget = ExtractionBudget::new(MAX_EXTRACTED_BYTES, MAX_ARCHIVE_ENTRIES);
    let mut prepared = Vec::new();
    for (index, artifact) in downloaded.iter().enumerate() {
        let path = &artifact.path;
        let destination = extracted.join(index.to_string());
        fs::create_dir_all(&destination)
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        let lower = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if is_font_path(path) {
            let filename = path
                .file_name()
                .ok_or_else(|| FontFerryError::FontRejected("font has no filename".into()))?;
            budget.entry()?;
            budget.copy(
                &mut File::open(path).map_err(archive_error)?,
                &mut File::create(destination.join(filename)).map_err(archive_error)?,
            )?;
        } else if lower.ends_with(".zip") {
            extract_zip(path, &destination, &mut budget)?;
        } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
            extract_tar_gz(path, &destination, &mut budget)?;
        } else if lower.ends_with(".7z") {
            extract_7z(path, &destination, &mut budget)?;
        } else {
            return Err(FontFerryError::ArchiveRejected(format!(
                "unsupported file '{}'",
                path.display()
            )));
        }
        validate_extracted_tree(&destination)?;
        for path in select_font_files(&destination, artifact)? {
            prepared.push(inspect_font_file(&path)?);
        }
    }
    if prepared.is_empty() {
        return Err(FontFerryError::FontRejected(
            "download contains no supported font files".into(),
        ));
    }
    Ok(prepared)
}

fn select_font_files(root: &Path, artifact: &DownloadedArtifact) -> Result<Vec<PathBuf>> {
    let mut fonts = Vec::new();
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry.map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
        if entry.file_type().is_file() && is_font_path(entry.path()) {
            fonts.push(entry.into_path());
        }
    }
    let mut selected = Vec::new();
    for name in &artifact.required_members {
        let matches: Vec<_> = fonts
            .iter()
            .filter(|path| path.file_name().and_then(|value| value.to_str()) == Some(name))
            .collect();
        if matches.len() != 1 {
            return Err(FontFerryError::FontRejected(format!(
                "归档内需要恰好一个 {name}，找到 {} 个",
                matches.len()
            )));
        }
        selected.push(matches[0].clone());
    }
    if artifact.include_all {
        return Ok(fonts);
    }
    Ok(selected)
}

fn extract_7z(path: &Path, destination: &Path, budget: &mut ExtractionBudget) -> Result<()> {
    sevenz_rust2::decompress_file_with_extract_fn(path, destination, |entry, reader, _| {
        let result = (|| -> Result<()> {
            budget.entry()?;
            let target = safe_target(destination, Path::new(entry.name()))?;
            if entry.is_directory() {
                fs::create_dir_all(target).map_err(archive_error)?;
            } else {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(archive_error)?;
                }
                let mut output = File::options()
                    .write(true)
                    .create_new(true)
                    .open(target)
                    .map_err(archive_error)?;
                budget.copy(reader, &mut output)?;
            }
            Ok(())
        })();
        result
            .map(|()| true)
            .map_err(|e| sevenz_rust2::Error::from(std::io::Error::other(e.to_string())))
    })
    .map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))
}

fn extract_zip(source: &Path, destination: &Path, budget: &mut ExtractionBudget) -> Result<()> {
    let file =
        File::open(source).map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(FontFerryError::ArchiveRejected(
            "archive contains too many entries".into(),
        ));
    }
    for index in 0..archive.len() {
        budget.entry()?;
        let mut entry = archive
            .by_index(index)
            .map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
        if entry
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            return Err(FontFerryError::ArchiveRejected(
                "archive contains a symbolic link".into(),
            ));
        }
        // Validate the archive spelling before ZIP normalizes separators to the host format.
        let name = entry
            .name()
            .map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
        let target = safe_target(destination, Path::new(name.as_ref()))?;
        if entry.enclosed_name().is_none() {
            return Err(FontFerryError::ArchiveRejected(
                "archive entry escapes destination".into(),
            ));
        }
        if entry.is_dir() {
            fs::create_dir_all(&target)
                .map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
        }
        let mut output = File::options()
            .write(true)
            .create_new(true)
            .open(target)
            .map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
        budget.copy(&mut entry, &mut output)?;
        output
            .flush()
            .map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
    }
    Ok(())
}

fn extract_tar_gz(source: &Path, destination: &Path, budget: &mut ExtractionBudget) -> Result<()> {
    let file = File::open(source).map_err(archive_error)?;
    let mut archive = Archive::new(GzDecoder::new(file));
    for entry in archive.entries().map_err(archive_error)? {
        budget.entry()?;
        let mut entry = entry.map_err(archive_error)?;
        let target = safe_target(destination, &entry.path().map_err(archive_error)?)?;
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            fs::create_dir_all(target).map_err(archive_error)?;
        } else if kind.is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(archive_error)?;
            }
            let mut output = File::options()
                .write(true)
                .create_new(true)
                .open(target)
                .map_err(archive_error)?;
            budget.copy(&mut entry, &mut output)?;
        } else {
            return Err(FontFerryError::ArchiveRejected(
                "archive contains a link or special file".into(),
            ));
        }
    }
    Ok(())
}

fn safe_target(root: &Path, entry: &Path) -> Result<PathBuf> {
    if entry.as_os_str().is_empty()
        || entry.components().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
        || entry.to_string_lossy().contains(['\\', ':'])
    {
        return Err(FontFerryError::ArchiveRejected(
            "archive path escapes destination".into(),
        ));
    }
    Ok(root.join(entry))
}

fn archive_error(error: std::io::Error) -> FontFerryError {
    FontFerryError::ArchiveRejected(error.to_string())
}

struct ExtractionBudget {
    bytes: u64,
    entries: usize,
}
impl ExtractionBudget {
    fn new(bytes: u64, entries: usize) -> Self {
        Self { bytes, entries }
    }
    fn entry(&mut self) -> Result<()> {
        self.entries = self.entries.checked_sub(1).ok_or_else(|| {
            FontFerryError::ArchiveRejected("operation contains too many archive entries".into())
        })?;
        Ok(())
    }
    fn copy(&mut self, reader: &mut dyn Read, writer: &mut dyn Write) -> Result<()> {
        let mut buffer = [0; 64 * 1024];
        loop {
            let count = reader.read(&mut buffer).map_err(archive_error)?;
            if count == 0 {
                return Ok(());
            }
            self.bytes = self.bytes.checked_sub(count as u64).ok_or_else(|| {
                FontFerryError::ArchiveRejected("operation exceeds extraction byte budget".into())
            })?;
            writer.write_all(&buffer[..count]).map_err(archive_error)?;
        }
    }
}

fn validate_extracted_tree(root: &Path) -> Result<()> {
    let canonical_root = fs::canonicalize(root)
        .map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
    let mut total = 0_u64;
    let mut count = 0_usize;
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry.map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
        count += 1;
        if count > MAX_ARCHIVE_ENTRIES {
            return Err(FontFerryError::ArchiveRejected(
                "extracted tree contains too many entries".into(),
            ));
        }
        if entry.path_is_symlink() {
            return Err(FontFerryError::ArchiveRejected(
                "extracted tree contains a symbolic link".into(),
            ));
        }
        let canonical = fs::canonicalize(entry.path())
            .map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
        if !canonical.starts_with(&canonical_root) {
            return Err(FontFerryError::ArchiveRejected(
                "extracted path escapes destination".into(),
            ));
        }
        if entry.file_type().is_file() {
            total = total.saturating_add(
                entry
                    .metadata()
                    .map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?
                    .len(),
            );
            if total > MAX_EXTRACTED_BYTES {
                return Err(FontFerryError::ArchiveRejected(
                    "extracted tree exceeds 4 GiB".into(),
                ));
            }
        }
    }
    Ok(())
}

fn read_font_bytes(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(256 * 1024 * 1024 + 1).read_to_end(&mut bytes))
        .map_err(|error| FontFerryError::FontRejected(error.to_string()))?;
    if bytes.len() > 256 * 1024 * 1024 {
        return Err(FontFerryError::FontRejected("font exceeds 256 MiB".into()));
    }
    Ok(bytes)
}

pub fn inspect_font_file(path: &Path) -> Result<PreparedFont> {
    let bytes = read_font_bytes(path)?;
    let info = font_metadata(path, &bytes)?;
    Ok(PreparedFont {
        path: path.to_path_buf(),
        family: info.family,
        style: info.style,
        postscript_name: info.postscript_name,
        version: info.version,
        sha256: hex::encode(Sha256::digest(&bytes)),
    })
}

pub(crate) struct FontMetadata {
    pub family: String,
    pub style: String,
    pub postscript_name: Option<String>,
    pub version: Option<String>,
}

pub(crate) fn scan_metadata(path: &Path) -> Result<FontMetadata> {
    // Discovery needs names, not a full hash of every font on the computer.
    font_metadata(path, &read_font_bytes(path)?)
}

fn font_metadata(path: &Path, bytes: &[u8]) -> Result<FontMetadata> {
    let face = Face::parse(bytes, 0)
        .map_err(|_| FontFerryError::FontRejected(format!("invalid font '{}'", path.display())))?;
    let name = |id| {
        face.names()
            .into_iter()
            .filter(|name| name.name_id == id)
            .find_map(|name| name.to_string())
    };
    let family = name(name_id::TYPOGRAPHIC_FAMILY)
        .or_else(|| name(name_id::FAMILY))
        .ok_or_else(|| FontFerryError::FontRejected("font has no family name".into()))?;
    let style = name(name_id::TYPOGRAPHIC_SUBFAMILY)
        .or_else(|| name(name_id::SUBFAMILY))
        .unwrap_or_else(|| "Regular".into());
    let version = name(name_id::VERSION).map(|value| {
        value
            .strip_prefix("Version ")
            .unwrap_or(&value)
            .trim()
            .to_owned()
    });
    Ok(FontMetadata {
        family,
        style,
        postscript_name: name(name_id::POST_SCRIPT_NAME),
        version,
    })
}

pub(crate) fn font_names(path: &Path) -> Result<std::collections::BTreeSet<String>> {
    let bytes = read_font_bytes(path)?;
    let mut names = std::collections::BTreeSet::new();
    for index in 0..ttf_parser::fonts_in_collection(&bytes).unwrap_or(1) {
        let face = Face::parse(&bytes, index)
            .map_err(|_| FontFerryError::FontRejected("无法读取字体名称".into()))?;
        names.extend(face.names().into_iter().filter_map(|name| {
            let kind = match name.name_id {
                name_id::FULL_NAME => "full",
                name_id::POST_SCRIPT_NAME => "postscript",
                _ => return None,
            };
            name.to_string()
                .map(|name| format!("{kind}:{}", name.trim().to_lowercase()))
        }));
    }
    Ok(names)
}

pub(crate) fn is_font_path(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "ttf" | "otf" | "ttc" | "otc"
            )
        })
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use zip::{ZipWriter, write::SimpleFileOptions};

    use super::*;

    #[test]
    fn rejects_zip_path_traversal() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temporary = tempdir()?;
        let root = temporary.path();
        let archive_path = root.join("bad.zip");
        let file = File::create(&archive_path)?;
        let mut archive = ZipWriter::new(file);
        archive.start_file("../escape.ttf", SimpleFileOptions::default())?;
        archive.write_all(b"not-a-font")?;
        archive.finish()?;
        assert!(
            extract_zip(
                &archive_path,
                &root.join("out"),
                &mut ExtractionBudget::new(1024, 10)
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn extracts_zip_with_nested_font_paths() -> std::result::Result<(), Box<dyn std::error::Error>>
    {
        let temporary = tempdir()?;
        let archive_path = temporary.path().join("font.zip");
        let mut archive = ZipWriter::new(File::create(&archive_path)?);
        archive.add_directory("release/fonts/", SimpleFileOptions::default())?;
        archive.start_file("release/fonts/font.ttf", SimpleFileOptions::default())?;
        archive.write_all(b"font bytes")?;
        archive.finish()?;
        let destination = temporary.path().join("out");
        extract_zip(
            &archive_path,
            &destination,
            &mut ExtractionBudget::new(1024, 10),
        )?;
        assert_eq!(
            fs::read(destination.join("release/fonts/font.ttf"))?,
            b"font bytes"
        );
        Ok(())
    }

    #[test]
    fn archive_members_are_selected_and_must_be_unique()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempdir()?;
        let root = directory.path();
        let fonts = root.join("fonts");
        fs::create_dir(&fonts)?;
        for name in [
            "WenKai-Regular.ttf",
            "WenKaiMono-Regular.ttf",
            "WenKaiMono-Light.ttf",
        ] {
            fs::write(fonts.join(name), [])?;
        }
        let mut artifact = DownloadedArtifact {
            path: root.join("release.zip"),
            required_members: vec![
                "WenKaiMono-Regular.ttf".into(),
                "WenKaiMono-Light.ttf".into(),
            ],
            include_all: false,
        };
        let selected = select_font_files(root, &artifact)?;
        assert_eq!(
            selected,
            [
                fonts.join("WenKaiMono-Regular.ttf"),
                fonts.join("WenKaiMono-Light.ttf")
            ]
        );
        artifact
            .required_members
            .push("WenKaiMono-Medium.ttf".into());
        assert!(select_font_files(root, &artifact).is_err());
        fs::write(root.join("WenKaiMono-Medium.ttf"), [])?;
        fs::write(fonts.join("WenKaiMono-Medium.ttf"), [])?;
        assert!(select_font_files(root, &artifact).is_err());
        Ok(())
    }

    #[test]
    fn rejects_non_font_bytes() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temporary = tempdir()?;
        let path = temporary.path().join("fake.ttf");
        fs::write(&path, b"not a font")?;
        assert!(inspect_font_file(&path).is_err());
        Ok(())
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    #[test]
    fn actual_output_budget_is_shared_and_never_writes_over_limit() -> Result<()> {
        let mut budget = ExtractionBudget::new(5, 2);
        let mut first = Vec::new();
        budget.entry()?;
        budget.copy(&mut &b"abc"[..], &mut first)?;
        let mut second = Vec::new();
        budget.entry()?;
        assert!(budget.copy(&mut &b"def"[..], &mut second).is_err());
        assert!(second.is_empty());
        assert!(budget.entry().is_err());
        Ok(())
    }
    #[test]
    fn rejects_cross_platform_archive_escape_paths() {
        for name in [
            "../outside",
            "/absolute",
            "C:\\outside",
            "dir/../../outside",
            "dir\\..\\outside",
        ] {
            assert!(
                safe_target(Path::new("out"), Path::new(name)).is_err(),
                "{name}"
            );
        }
    }
}

#[cfg(test)]
mod sevenz_tests {
    use super::*;
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter};

    #[test]
    fn sevenz_callback_enforces_paths_output_and_cumulative_entry_budget()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let archive = directory.path().join("payload.7z");
        let mut writer = ArchiveWriter::create(&archive)?;
        writer.push_archive_entry(ArchiveEntry::new_file("payload.ttf"), Some(&b"sixsix"[..]))?;
        writer.finish()?;
        let out = directory.path().join("out");
        assert!(extract_7z(&archive, &out, &mut ExtractionBudget::new(5, 10)).is_err());
        assert!(fs::metadata(out.join("payload.ttf"))?.len() <= 5);
        let mut budget = ExtractionBudget::new(100, 1);
        extract_7z(&archive, &directory.path().join("first"), &mut budget)?;
        assert!(extract_7z(&archive, &directory.path().join("second"), &mut budget).is_err());
        let traversal = directory.path().join("traversal.7z");
        let mut writer = ArchiveWriter::create(&traversal)?;
        writer.push_archive_entry(ArchiveEntry::new_file("../escape.ttf"), Some(&b"bad"[..]))?;
        writer.finish()?;
        assert!(
            extract_7z(
                &traversal,
                &directory.path().join("safe"),
                &mut ExtractionBudget::new(100, 10)
            )
            .is_err()
        );
        assert!(!directory.path().join("escape.ttf").exists());
        Ok(())
    }
}
