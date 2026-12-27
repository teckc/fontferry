use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use crate::archive_path::{EntryNames, MAX_ARCHIVE_ENTRIES, valid_component};
use async_trait::async_trait;
use flate2::read::GzDecoder;
use fontferry_core::filesystem;
use fontferry_core::{DownloadedArtifact, FontFerryError, FontPreparer, PreparedFont, Result};
use sha2::{Digest, Sha256};
use tar::Archive;
use ttf_parser::{Face, name_id};
use walkdir::WalkDir;
use zip::ZipArchive;

const MAX_EXTRACTED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub(crate) const MAX_FONT_BYTES: u64 = 256 * 1024 * 1024;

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
    filesystem::require_directory(staging_directory).map_err(archive_error)?;
    let extracted = staging_directory.join("extracted");
    // Each operation has a private TempDir. Never merge with an existing tree.
    fs::create_dir(&extracted).map_err(archive_error)?;
    let mut budget = ExtractionBudget::new(MAX_EXTRACTED_BYTES, MAX_ARCHIVE_ENTRIES);
    let mut prepared = Vec::new();
    for (index, artifact) in downloaded.iter().enumerate() {
        let path = &artifact.path;
        if path.parent() != Some(staging_directory) {
            return Err(rejected("download is outside staging"));
        }
        let name = path
            .file_name()
            .and_then(|v| v.to_str())
            .filter(|name| valid_component(name))
            .ok_or_else(|| rejected("invalid download filename"))?;
        let lower = name.to_ascii_lowercase();
        let destination = extracted.join(index.to_string());
        fs::create_dir(&destination).map_err(archive_error)?;
        let file = filesystem::open_regular(path).map_err(archive_error)?;
        let size = file.metadata().map_err(archive_error)?.len();
        budget.input_bytes = size.saturating_mul(256).max(8 * 1024 * 1024);
        if is_font_path(path) {
            budget.entry()?;
            write_entry(
                &destination.join(name),
                false,
                size,
                &mut &file,
                &mut budget,
            )?;
        } else if lower.ends_with(".zip") {
            extract_zip(file, &destination, &mut budget)?;
        } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
            extract_tar(GzDecoder::new(file), &destination, &mut budget)?;
        } else if lower.ends_with(".tar") {
            extract_tar(file, &destination, &mut budget)?;
        } else if lower.ends_with(".7z") {
            extract_7z(file, &destination, &mut budget)?;
        } else {
            return Err(rejected("unsupported download format"));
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
    for entry in WalkDir::new(root)
        .follow_links(false)
        .follow_root_links(false)
    {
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

fn rejected(reason: &str) -> FontFerryError {
    FontFerryError::ArchiveRejected(reason.into())
}

fn write_entry(
    target: &Path,
    directory: bool,
    expected: u64,
    reader: &mut dyn Read,
    budget: &mut ExtractionBudget,
) -> Result<()> {
    if directory {
        if expected != 0 {
            return Err(rejected("directory has a payload"));
        }
        return filesystem::create_directories(target).map_err(archive_error);
    }
    let parent = target
        .parent()
        .ok_or_else(|| rejected("missing extraction directory"))?;
    filesystem::create_directories(parent).map_err(archive_error)?;
    let mut output = File::create_new(target).map_err(archive_error)?;
    let limit = if is_font_path(target) {
        MAX_FONT_BYTES
    } else {
        MAX_EXTRACTED_BYTES
    };
    if expected > limit {
        return Err(rejected("entry exceeds file size limit"));
    }
    budget.copy_exact(reader, &mut output, expected)?;
    output.flush().map_err(archive_error)
}

fn validate_kind(mode: u32, directory: bool) -> Result<()> {
    let kind = mode & 0o170000;
    if kind != 0 && kind != if directory { 0o040000 } else { 0o100000 } {
        return Err(rejected("archive contains a link or special file"));
    }
    Ok(())
}

fn extract_7z(file: File, destination: &Path, budget: &mut ExtractionBudget) -> Result<()> {
    let mut archive = sevenz_rust2::ArchiveReader::new(file, sevenz_rust2::Password::empty())
        .map_err(|error| rejected(&error.to_string()))?;
    if archive.archive().files.len() > budget.entries {
        return Err(rejected("archive contains too many entries"));
    }
    let mut names = EntryNames::default();
    archive
        .for_each_entries(|entry, reader| {
            let result = (|| -> Result<()> {
                budget.entry()?;
                let attributes = entry.windows_attributes();
                if entry.is_anti_item()
                    || (entry.has_windows_attributes && attributes & 0x440 != 0)
                    || (entry.is_directory() && entry.has_stream)
                {
                    return Err(rejected("unsupported 7z entry type"));
                }
                if entry.has_windows_attributes {
                    validate_kind(attributes >> 16, entry.is_directory())?;
                }
                let target = names
                    .reserve(destination, entry.name(), entry.is_directory())
                    .map_err(archive_error)?;
                write_entry(&target, entry.is_directory(), entry.size(), reader, budget)
            })();
            result
                .map(|()| true)
                .map_err(|e| sevenz_rust2::Error::from(std::io::Error::other(e.to_string())))
        })
        .map_err(|error| rejected(&error.to_string()))
}

fn extract_zip(file: File, destination: &Path, budget: &mut ExtractionBudget) -> Result<()> {
    let mut archive = ZipArchive::new(file).map_err(|error| rejected(&error.to_string()))?;
    if archive.len() > budget.entries
        || archive.has_duplicate_names()
        || archive
            .has_overlapping_entries()
            .map_err(|error| rejected(&error.to_string()))?
    {
        return Err(rejected("too many, duplicate or overlapping ZIP entries"));
    }
    let mut names = EntryNames::default();
    for index in 0..archive.len() {
        budget.entry()?;
        let mut entry = archive
            .by_index(index)
            .map_err(|error| rejected(&error.to_string()))?;
        let directory = entry.is_dir();
        validate_kind(entry.unix_mode().unwrap_or_default(), directory)?;
        // Use the original name, not a normalized Path that has lost components.
        let name = entry.name().map_err(|error| rejected(&error.to_string()))?;
        let target = names
            .reserve(destination, &name, directory)
            .map_err(archive_error)?;
        write_entry(&target, directory, entry.size(), &mut entry, budget)?;
    }
    Ok(())
}

fn extract_tar(reader: impl Read, destination: &Path, budget: &mut ExtractionBudget) -> Result<()> {
    // Count metadata records too; bound extensions before allocating their contents.
    let mut archive = Archive::new(reader);
    let mut names = EntryNames::default();
    let mut next_name = None;
    let mut pending = false;
    for entry in archive.entries().map_err(archive_error)?.raw(true) {
        budget.entry()?;
        let mut entry = entry.map_err(archive_error)?;
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() || kind.is_pax_local_extensions() {
            if pending || entry.size() > 64 * 1024 {
                return Err(rejected("invalid or excessive TAR metadata"));
            }
            pending = true;
            let mut data = Vec::new();
            let size = entry.size();
            budget.copy_exact(&mut entry, &mut data, size)?;
            if kind.is_gnu_longname() {
                if data.last() == Some(&0) {
                    data.pop();
                }
                next_name = Some(data);
            } else {
                for field in tar::PaxExtensions::new(&data) {
                    let field = field.map_err(archive_error)?;
                    match field.key_bytes() {
                        b"path" if next_name.is_none() => {
                            next_name = Some(field.value_bytes().to_vec())
                        }
                        b"path" | b"linkpath" | b"size" => {
                            return Err(rejected("unsupported TAR override"));
                        }
                        key if key.starts_with(b"GNU.sparse.") => {
                            return Err(rejected("sparse TAR entry"));
                        }
                        _ => (),
                    }
                }
            }
            continue;
        }
        pending = false;
        if !(kind.is_file() || kind.is_dir()) {
            return Err(rejected("archive contains a link or special file"));
        }
        let bytes = next_name
            .take()
            .unwrap_or_else(|| entry.path_bytes().into_owned());
        let name =
            std::str::from_utf8(&bytes).map_err(|_| rejected("invalid TAR path encoding"))?;
        // tar -cf archive.tar . emits a root directory and root-relative names.
        // Strip only complete leading components; never normalize interior paths.
        let relative = name.trim_start_matches("./");
        if kind.is_dir() && !name.is_empty() && matches!(relative, "" | ".") {
            if entry.size() != 0 {
                return Err(rejected("directory has a payload"));
            }
            continue;
        }
        let target = names
            .reserve(destination, relative, kind.is_dir())
            .map_err(archive_error)?;
        write_entry(&target, kind.is_dir(), entry.size(), &mut entry, budget)?;
    }
    if pending {
        return Err(rejected("orphaned TAR metadata"));
    }
    // Read through the gzip trailer to check its checksum, with bounded TAR padding.
    let mut tail = archive.into_inner().take(1024 * 1024 + 1);
    let mut padding = [0; 8192];
    loop {
        let n = tail.read(&mut padding).map_err(archive_error)?;
        if n == 0 {
            return Ok(());
        }
        if tail.limit() == 0 || padding[..n].iter().any(|byte| *byte != 0) {
            return Err(rejected("invalid trailing TAR data"));
        }
    }
}

fn archive_error(error: std::io::Error) -> FontFerryError {
    FontFerryError::ArchiveRejected(error.to_string())
}

struct ExtractionBudget {
    bytes: u64,
    input_bytes: u64,
    entries: usize,
}
impl ExtractionBudget {
    fn new(bytes: u64, entries: usize) -> Self {
        Self {
            bytes,
            input_bytes: bytes,
            entries,
        }
    }
    fn entry(&mut self) -> Result<()> {
        self.entries = self.entries.checked_sub(1).ok_or_else(|| {
            FontFerryError::ArchiveRejected("operation contains too many archive entries".into())
        })?;
        Ok(())
    }
    fn copy_exact(
        &mut self,
        reader: &mut dyn Read,
        writer: &mut dyn Write,
        expected: u64,
    ) -> Result<()> {
        // Charge actual bytes, but also require the decoder to agree with its header.
        let mut entry = reader.take(expected);
        self.copy(&mut entry, writer)?;
        if entry.limit() != 0 || entry.into_inner().read(&mut [0]).map_err(archive_error)? != 0 {
            return Err(rejected("entry length does not match declared size"));
        }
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
            self.input_bytes = self
                .input_bytes
                .checked_sub(count as u64)
                .ok_or_else(|| rejected("archive expansion exceeds ratio limit"))?;
            writer.write_all(&buffer[..count]).map_err(archive_error)?;
        }
    }
}

fn validate_extracted_tree(root: &Path) -> Result<()> {
    filesystem::require_directory(root).map_err(archive_error)?;
    let canonical_root = fs::canonicalize(root)
        .map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
    let mut total = 0_u64;
    let mut count = 0_usize;
    for entry in WalkDir::new(root)
        .follow_links(false)
        .follow_root_links(false)
    {
        let entry = entry.map_err(|error| FontFerryError::ArchiveRejected(error.to_string()))?;
        count += 1;
        if count > MAX_ARCHIVE_ENTRIES {
            return Err(FontFerryError::ArchiveRejected(
                "extracted tree contains too many entries".into(),
            ));
        }
        if filesystem::is_link(&fs::symlink_metadata(entry.path()).map_err(archive_error)?) {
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
    filesystem::open_regular(path)
        .and_then(|file| file.take(MAX_FONT_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| FontFerryError::FontRejected(error.to_string()))?;
    if bytes.len() as u64 > MAX_FONT_BYTES {
        return Err(FontFerryError::FontRejected("font exceeds 256 MiB".into()));
    }
    Ok(bytes)
}

pub fn inspect_font_file(path: &Path) -> Result<PreparedFont> {
    let bytes = read_font_bytes(path)?;
    let extension = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let invalid =
        || FontFerryError::FontRejected("font header does not match its extension".into());
    match extension.as_str() {
        "ttf" if bytes.starts_with(b"\0\x01\0\0") || bytes.starts_with(b"true") => (),
        "otf" if bytes.starts_with(b"OTTO") => (),
        "ttc" | "otc" => {
            let faces = ttf_parser::fonts_in_collection(&bytes)
                .filter(|count| (1..=1024).contains(count))
                .ok_or_else(invalid)?;
            for index in 1..faces {
                Face::parse(&bytes, index).map_err(|_| invalid())?;
            }
        }
        _ => return Err(invalid()),
    }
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
                File::open(&archive_path)?,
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
        fs::create_dir(&destination)?;
        extract_zip(
            File::open(&archive_path)?,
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
                EntryNames::default()
                    .reserve(Path::new("out"), name, false)
                    .is_err(),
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
        assert!(
            extract_7z(
                File::open(&archive)?,
                &out,
                &mut ExtractionBudget::new(5, 10)
            )
            .is_err()
        );
        assert!(fs::metadata(out.join("payload.ttf"))?.len() <= 5);
        let mut budget = ExtractionBudget::new(100, 1);
        extract_7z(
            File::open(&archive)?,
            &directory.path().join("first"),
            &mut budget,
        )?;
        assert!(
            extract_7z(
                File::open(&archive)?,
                &directory.path().join("second"),
                &mut budget
            )
            .is_err()
        );
        let traversal = directory.path().join("traversal.7z");
        let mut writer = ArchiveWriter::create(&traversal)?;
        writer.push_archive_entry(ArchiveEntry::new_file("../escape.ttf"), Some(&b"bad"[..]))?;
        writer.finish()?;
        assert!(
            extract_7z(
                File::open(&traversal)?,
                &directory.path().join("safe"),
                &mut ExtractionBudget::new(100, 10)
            )
            .is_err()
        );
        assert!(!directory.path().join("escape.ttf").exists());
        Ok(())
    }
}

#[cfg(test)]
mod format_tests {
    use super::*;
    use crate::test_support::{SEED, cases, font};
    use flate2::{Compression, write::GzEncoder};
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter};
    use zip::{ZipWriter, write::SimpleFileOptions};

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn supported_containers_prepare_identical_font_bytes() -> TestResult {
        let bytes = font("Sample");
        let expected = hex::encode(Sha256::digest(&bytes));
        for suffix in ["ttf", "zip", "tar", "tar.gz", "7z"] {
            let temp = tempfile::tempdir()?;
            let path = temp.path().join(format!("fixture.{suffix}"));
            let names: Vec<_> = if suffix == "ttf" {
                vec![format!("fixture.{suffix}")]
            } else {
                cases(256)
                    .map(|(case, value)| format!("Fonts/{}/Sample-{case}-{value:x}.ttf", value % 8))
                    .collect()
            };
            match suffix {
                "ttf" => fs::write(&path, &bytes)?,
                "zip" => {
                    let mut writer = ZipWriter::new(File::create(&path)?);
                    for name in &names {
                        writer.start_file(name.as_str(), SimpleFileOptions::default())?;
                        writer.write_all(&bytes)?;
                    }
                    writer.finish()?;
                }
                "7z" => {
                    let mut writer = ArchiveWriter::create(&path)?;
                    writer.push_archive_entries(
                        names
                            .iter()
                            .map(|name| ArchiveEntry::new_file(name.as_str()))
                            .collect(),
                        names
                            .iter()
                            .map(|_| sevenz_rust2::SourceReader::new(bytes.as_slice()))
                            .collect(),
                    )?;
                    writer.finish()?;
                }
                _ => {
                    let mut builder = tar::Builder::new(Vec::new());
                    let mut header = tar::Header::new_gnu();
                    header.set_size(bytes.len() as u64);
                    header.set_mode(0o644);
                    for name in &names {
                        builder.append_data(&mut header, name, bytes.as_slice())?;
                    }
                    let tar = builder.into_inner()?;
                    if suffix == "tar" {
                        fs::write(&path, tar)?;
                    } else {
                        let mut writer = GzEncoder::new(File::create(&path)?, Compression::fast());
                        writer.write_all(&tar)?;
                        writer.finish()?;
                    }
                }
            }
            let prepared = prepare_sync(
                &[DownloadedArtifact {
                    path,
                    include_all: true,
                    required_members: Vec::new(),
                }],
                temp.path(),
            )
            .map_err(|e| format!("seed={SEED:#x} format={suffix}: {e}"))?;
            assert_eq!(
                prepared.len(),
                names.len(),
                "seed={SEED:#x} format={suffix}"
            );
            let root = temp.path().join("extracted").join("0");
            let by_path: std::collections::BTreeMap<_, _> =
                prepared.iter().map(|font| (&font.path, font)).collect();
            for (case, name) in names.iter().enumerate() {
                let context = format!("seed={SEED:#x} case={case} format={suffix} name={name:?}");
                let font = by_path
                    .get(&root.join(name))
                    .ok_or_else(|| context.clone())?;
                assert_eq!(font.family, "Sample", "{context}");
                assert_eq!(font.sha256, expected, "{context}");
            }
        }
        Ok(())
    }

    #[test]
    fn tar_root_entries_and_leading_dots_are_compatible_but_not_interior_dots() -> TestResult {
        let bytes = font("Sample");
        for suffix in ["tar", "tar.gz"] {
            for name in [
                "./Family/Regular.ttf",
                "././Family/Regular.ttf",
                "a/./b.ttf",
                "./../b.ttf",
                "./CON.ttf",
                ".//b.ttf",
                "./C:/b.ttf",
                "./a:b.ttf",
                r"./\\host\share\b.ttf",
            ] {
                let temp = tempfile::tempdir()?;
                let path = temp.path().join(format!("fixture.{suffix}"));
                let mut builder = tar::Builder::new(Vec::new());
                for entry in [".", "./", "./Family/", name] {
                    let mut header = tar::Header::new_gnu();
                    // append_data would normalize the very components under test.
                    header.as_old_mut().name[..entry.len()].copy_from_slice(entry.as_bytes());
                    let data = if entry == name {
                        header.set_entry_type(tar::EntryType::Regular);
                        bytes.as_slice()
                    } else {
                        header.set_entry_type(tar::EntryType::Directory);
                        &[]
                    };
                    header.set_size(data.len() as u64);
                    header.set_cksum();
                    builder.append(&header, data)?;
                }
                let tar = builder.into_inner()?;
                if suffix == "tar.gz" {
                    let mut writer = GzEncoder::new(File::create(&path)?, Compression::fast());
                    writer.write_all(&tar)?;
                    writer.finish()?;
                } else {
                    fs::write(&path, tar)?;
                }
                let result = prepare_sync(
                    &[DownloadedArtifact {
                        path,
                        include_all: true,
                        required_members: Vec::new(),
                    }],
                    temp.path(),
                );
                if name.ends_with("Family/Regular.ttf") {
                    let prepared = result?;
                    assert_eq!(prepared.len(), 1);
                    assert_eq!(
                        prepared[0].path,
                        temp.path().join("extracted/0/Family/Regular.ttf")
                    );
                    assert_eq!(fs::read(&prepared[0].path)?, bytes);
                } else {
                    assert!(
                        matches!(result, Err(FontFerryError::ArchiveRejected(_))),
                        "{suffix} {name}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn decoder_length_must_match_the_stream() {
        for (case, value) in cases(1024) {
            let actual = value % 4096;
            let expected = match case % 3 {
                0 => actual,
                1 => actual.saturating_sub(1),
                _ => actual + 1,
            };
            let mut budget = ExtractionBudget::new(4096, 1);
            let mut output = Vec::new();
            let result =
                budget.copy_exact(&mut std::io::repeat(0).take(actual), &mut output, expected);
            assert_eq!(
                result.is_ok(),
                actual == expected,
                "seed={SEED:#x} case={case} actual={actual} expected={expected}"
            );
            assert_eq!(
                output.len() as u64,
                actual.min(expected),
                "seed={SEED:#x} case={case} actual={actual} expected={expected}"
            );
        }
    }

    #[test]
    fn streamed_limits_never_publish_excess_bytes() {
        for (case, value) in cases(1024) {
            let limit = value % 4096;
            let size = (value >> 24) % 4096;
            let mut budget = ExtractionBudget::new(limit, 1);
            let mut output = Vec::new();
            let result = budget.copy(&mut std::io::repeat(0).take(size), &mut output);
            assert_eq!(
                result.is_ok(),
                size <= limit,
                "seed={SEED:#x} case={case} size={size} limit={limit}"
            );
            assert!(
                output.len() as u64 <= limit,
                "seed={SEED:#x} case={case} size={size} limit={limit}"
            );
        }
        let block = 64 * 1024;
        for size in [block + 1, 2 * block, 2 * block + 17] {
            for limit in [size - 1, size, size + 1] {
                let mut budget = ExtractionBudget::new(limit, 1);
                let mut output = Vec::new();
                let result = budget.copy(&mut std::io::repeat(42).take(size), &mut output);
                assert_eq!(result.is_ok(), size <= limit);
                assert!(output.len() as u64 <= limit);
                assert_eq!(
                    output.len() as u64,
                    if size <= limit {
                        size
                    } else {
                        limit / block * block
                    }
                );
            }
        }
    }

    #[test]
    fn mismatched_font_container_and_special_entries_are_rejected_during_preparation() -> TestResult
    {
        let temp = tempfile::tempdir()?;
        for suffix in ["otf", "ttc", "otc", "woff2"] {
            let path = temp.path().join(format!("sample.{suffix}"));
            fs::write(&path, font("Sample"))?;
            assert!(inspect_font_file(&path).is_err(), "{suffix}");
        }
        for mode in [0o010000, 0o020000, 0o060000, 0o120000, 0o140000] {
            assert!(validate_kind(mode, false).is_err(), "{mode:o}");
        }
        for kind in [
            tar::EntryType::Link,
            tar::EntryType::Symlink,
            tar::EntryType::Fifo,
        ] {
            let mut builder = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_entry_type(kind);
            builder.append_data(&mut header, "entry", std::io::empty())?;
            let data = builder.into_inner()?;
            assert!(
                extract_tar(
                    data.as_slice(),
                    temp.path(),
                    &mut ExtractionBudget::new(100, 2)
                )
                .is_err()
            );
            assert!(!temp.path().join("entry").exists());
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn extraction_refuses_junction_parent() -> TestResult {
        let temp = tempfile::tempdir()?;
        let _link = crate::test_support::Junction::new(temp.path(), "linked")?;
        let mut budget = ExtractionBudget::new(32, 1);
        assert!(
            write_entry(
                &temp.path().join("linked/font.ttf"),
                false,
                4,
                &mut &b"data"[..],
                &mut budget
            )
            .is_err()
        );
        assert_eq!(fs::read_dir(temp.path().join("peer"))?.count(), 0);
        Ok(())
    }
}
