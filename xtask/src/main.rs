use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::{Parser, Subcommand};
use ed25519_dalek::{Signer, SigningKey};
use fontferry_core::{Catalog, UniqueObjectKeys, filesystem};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

#[derive(Debug, Parser)]
#[command(about = "FontFerry repository and release tasks")]
struct Xtask {
    #[command(subcommand)]
    command: Task,
}

#[derive(Debug, Subcommand)]
enum Task {
    Check,
    ValidateCatalog,
    CatalogPublicKey,
    SignCatalog {
        #[arg(default_value = "catalog/builtin/catalog.json")]
        input: PathBuf,
        #[arg(default_value = "catalog.json.sig")]
        output: PathBuf,
    },
    Checksums {
        directory: PathBuf,
    },
}

fn main() -> Result<()> {
    let task = Xtask::parse().command;
    match task {
        Task::Check => {
            let pnpm = if cfg!(windows) { "pnpm.cmd" } else { "pnpm" };
            run("cargo", &["fmt", "--all", "--", "--check"])?;
            run(
                "cargo",
                &[
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--locked",
                    "--",
                    "-D",
                    "warnings",
                ],
            )?;
            run("cargo", &["test", "--workspace", "--locked"])?;
            run("node", &["scripts/generate-catalog.mjs", "--check"])?;
            validate_catalog()?;
            run(pnpm, &["check"])?;
            run(pnpm, &["test"])?;
            run(pnpm, &["build"])
        }
        Task::ValidateCatalog => validate_catalog(),
        Task::CatalogPublicKey => {
            let signing_key = catalog_signing_key()?;
            println!(
                "{}",
                STANDARD.encode(signing_key.verifying_key().to_bytes())
            );
            Ok(())
        }
        Task::SignCatalog { input, output } => {
            sign_catalog(&input, &output, &catalog_signing_key()?)
        }
        Task::Checksums { directory } => checksums(&directory),
    }
}

fn validate_catalog() -> Result<()> {
    let body = catalog_bytes(Path::new("catalog/builtin/catalog.json"))?;
    println!("catalog: {} entries", validate_bytes(&body)?.fonts.len());
    Ok(())
}

fn catalog_bytes(path: &Path) -> Result<Vec<u8>> {
    const MAX_BYTES: u64 = 5 * 1024 * 1024;
    let mut body = Vec::new();
    filesystem::open_regular(path)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut body)?;
    if body.len() as u64 > MAX_BYTES {
        bail!("catalog exceeds client size limit");
    }
    Ok(body)
}

fn validate_bytes(body: &[u8]) -> Result<Catalog> {
    serde_json::from_slice::<UniqueObjectKeys>(body).context("check catalog JSON keys")?;
    let catalog: Catalog = serde_json::from_slice(body).context("parse catalog JSON")?;
    catalog.validate()?;
    if catalog.fonts.is_empty() || catalog.revision.is_empty() {
        bail!("release catalog requires a revision and at least one font");
    }
    Ok(catalog)
}

fn catalog_signing_key() -> Result<SigningKey> {
    let encoded = std::env::var("FONTFERRY_CATALOG_SIGNING_KEY")
        .context("FONTFERRY_CATALOG_SIGNING_KEY is not set")?;
    let bytes = STANDARD
        .decode(encoded.trim())
        .context("decode catalog signing key as base64")?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("catalog signing key must contain exactly 32 bytes"))?;
    Ok(SigningKey::from_bytes(&bytes))
}

fn sign_catalog(input: &Path, output: &Path, key: &SigningKey) -> Result<()> {
    let body = catalog_bytes(input).with_context(|| format!("read {}", input.display()))?;
    validate_bytes(&body)?;
    if filesystem::plain_metadata(output)?.is_some()
        && fs::canonicalize(input)? == fs::canonicalize(output)?
    {
        bail!("signature must be distinct from the catalog");
    }
    if STANDARD.encode(key.verifying_key().to_bytes())
        != include_str!("../../catalog/public-key.txt").trim()
    {
        eprintln!("warning: signing key does not match catalog/public-key.txt");
    }
    let signature = key.sign(&body);
    publish(
        output,
        format!("{}\n", STANDARD.encode(signature.to_bytes())),
    )
    .with_context(|| format!("write {}", output.display()))?;
    println!("signed {} -> {}", input.display(), output.display());
    Ok(())
}

fn publish(output: &Path, contents: String) -> Result<()> {
    if filesystem::plain_metadata(output)?.is_some_and(|m| !m.is_file()) {
        bail!("output is not a regular file");
    }
    let temporary = output.with_file_name(format!(".fontferry-{}.tmp", std::process::id()));
    let mut file = fs::File::create_new(&temporary)?;
    let result = (|| -> std::io::Result<()> {
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, output)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(temporary);
        return Err(error.into());
    }
    Ok(())
}

fn checksums(directory: &Path) -> Result<()> {
    filesystem::require_directory(directory)?;
    let mut lines = Vec::new();
    for entry in WalkDir::new(directory).min_depth(1).max_depth(1) {
        let entry = entry?;
        if filesystem::is_link(&fs::symlink_metadata(entry.path())?) {
            bail!("links are not distributable artifacts");
        }
        let name = entry
            .file_name()
            .to_str()
            .context("non-UTF-8 artifact name")?;
        if name.chars().any(char::is_control) || name.contains('\\') {
            bail!("ambiguous checksum filename");
        }
        if name == "SHA256SUMS" || entry.file_type().is_dir() {
            continue;
        }
        if name.eq_ignore_ascii_case("SHA256SUMS") {
            bail!("artifact name conflicts with checksum output");
        }
        let mut file = filesystem::open_regular(entry.path())?;
        let mut digest = Sha256::new();
        let mut buffer = vec![0_u8; 64 * 1024];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            digest.update(&buffer[..read]);
        }
        lines.push(format!("{}  {}", hex_lower(&digest.finalize()), name));
    }
    lines.sort();
    publish(
        &directory.join("SHA256SUMS"),
        format!("{}\n", lines.join("\n")),
    )?;
    Ok(())
}

fn run(program: &str, arguments: &[&str]) -> Result<()> {
    let status = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("run {program}"))?;
    if !status.success() {
        bail!("{program} failed with {status}");
    }
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push(char::from(HEX[usize::from(byte >> 4)]));
        result.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_and_validation_use_the_same_preflight() -> Result<()> {
        let bytes = include_bytes!("../../catalog/builtin/catalog.json");
        assert!(!validate_bytes(bytes)?.fonts.is_empty());
        let mut value: serde_json::Value = serde_json::from_slice(bytes)?;
        let mut duplicate = value.clone();
        duplicate["fonts"][1]["id"] = value["fonts"][0]["id"].clone();
        assert!(validate_bytes(&serde_json::to_vec(&duplicate)?).is_err());
        value["fonts"][0]["versionProvider"]["repository"] = "owner/repo/".into();
        assert!(validate_bytes(&serde_json::to_vec(&value)?).is_err());
        assert!(validate_bytes(br#"{"schemaVersion":1,"fonts":[]}"#).is_err());
        Ok(())
    }

    #[test]
    fn detached_signature_round_trips_the_original_catalog_bytes() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("fontferry-sign-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let input = dir.join("catalog.json");
        let output = dir.join("catalog.json.sig");
        let key = SigningKey::from_bytes(&[7; 32]);
        let mut body = include_bytes!("../../catalog/builtin/catalog.json").to_vec();
        body.extend_from_slice(b" \r\n");
        fs::write(&input, &body)?;
        sign_catalog(&input, &output, &key)?;
        let line = fs::read_to_string(&output)?;
        let signature = ed25519_dalek::Signature::from_slice(
            &STANDARD.decode(line.strip_suffix('\n').context("missing LF")?)?,
        )?;
        key.verifying_key().verify_strict(&body, &signature)?;
        assert!(
            key.verifying_key()
                .verify_strict(&body[..body.len() - 3], &signature)
                .is_err()
        );
        assert_eq!(
            serde_json::from_slice::<Catalog>(&fs::read(&input)?)?,
            validate_bytes(&body)?
        );

        let ambiguous =
            std::str::from_utf8(&body)?.replacen('{', r#"{"extra":[{"key":1,"\u006bey":2}],"#, 1);
        fs::write(&input, ambiguous)?;
        assert!(sign_catalog(&input, &output, &key).is_err());
        assert_eq!(fs::read_to_string(&output)?, line);
        fs::remove_file(input)?;
        fs::remove_file(output)?;
        fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn checksum_rebuild_is_stable_and_does_not_hash_its_output() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("fontferry-xtask-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let file = dir.join("sample.dat");
        fs::write(&file, b"abc")?;
        let output = dir.join("SHA256SUMS");
        for _ in 0..2 {
            checksums(&dir)?;
            assert_eq!(
                fs::read_to_string(&output)?,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  sample.dat\n"
            );
        }
        fs::remove_file(file)?;
        fs::remove_file(output)?;
        fs::remove_dir(dir)?;
        Ok(())
    }
}
