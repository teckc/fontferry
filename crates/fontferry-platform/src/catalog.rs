use std::{io::Read, path::Path};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey};
use fontferry_core::{Catalog, FontFerryError, Result, UniqueObjectKeys};
use url::Url;

use crate::{AppPaths, HttpClient, SqliteState, validate_public_https};
use fontferry_core::filesystem;

const BUILTIN: &[u8] = include_bytes!("../../../catalog/builtin/catalog.json");
pub(crate) const MAX_CATALOG_BYTES: usize = 5 * 1024 * 1024;

// xtask writes one base64 line with LF. Accept a Windows line ending as well.
fn decode_line(value: &str, length: usize) -> Result<Vec<u8>> {
    let line = value
        .strip_suffix("\r\n")
        .or_else(|| value.strip_suffix('\n'))
        .unwrap_or(value);
    if line.len() != length {
        return Err(FontFerryError::InvalidCatalogSignature);
    }
    STANDARD
        .decode(line)
        .map_err(|_| FontFerryError::InvalidCatalogSignature)
}

#[derive(Clone, Debug)]
pub struct CatalogVerifier {
    public_key: VerifyingKey,
}

impl CatalogVerifier {
    pub fn from_base64(public_key: &str) -> Result<Self> {
        let bytes = decode_line(public_key, 44)?;
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| FontFerryError::InvalidCatalogSignature)?;
        let public_key = VerifyingKey::from_bytes(&bytes)
            .map_err(|_| FontFerryError::InvalidCatalogSignature)?;
        if public_key.is_weak() {
            return Err(FontFerryError::InvalidCatalogSignature);
        }
        Ok(Self { public_key })
    }

    pub fn verify(&self, body: &[u8], signature: &str) -> Result<Catalog> {
        if body.len() > MAX_CATALOG_BYTES {
            return Err(FontFerryError::InvalidCatalog(
                "catalog exceeds size limit".into(),
            ));
        }
        let signature = decode_line(signature, 88)?;
        let signature = Signature::from_slice(&signature)
            .map_err(|_| FontFerryError::InvalidCatalogSignature)?;
        self.public_key
            .verify_strict(body, &signature)
            .map_err(|_| FontFerryError::InvalidCatalogSignature)?;
        parse_catalog(body)
    }
}

pub fn parse_catalog(body: &[u8]) -> Result<Catalog> {
    let invalid = |error: serde_json::Error| FontFerryError::InvalidCatalog(error.to_string());
    serde_json::from_slice::<UniqueObjectKeys>(body).map_err(invalid)?;
    let catalog: Catalog = serde_json::from_slice(body).map_err(invalid)?;
    catalog.validate()?;
    Ok(catalog)
}

pub fn load_embedded_or_cached(
    embedded: &[u8],
    cached_body: &Path,
    cached_signature: &Path,
    verifier: Option<&CatalogVerifier>,
) -> Result<Catalog> {
    let builtin = parse_catalog(embedded)?;
    let Some(verifier) = verifier else {
        return Ok(builtin);
    };
    // Read the legacy detached files, but only publish new pairs in one SQLite row.
    let read_pair = || -> Result<Option<Catalog>> {
        if filesystem::plain_metadata(cached_body)
            .map_err(cache_error)?
            .is_none()
        {
            return Ok(None);
        }
        let mut body = Vec::new();
        let mut signature = String::new();
        filesystem::open_regular(cached_body)
            .and_then(|f| f.take(MAX_CATALOG_BYTES as u64 + 1).read_to_end(&mut body))
            .map_err(cache_error)?;
        filesystem::open_regular(cached_signature)
            .and_then(|f| f.take(1025).read_to_string(&mut signature))
            .map_err(cache_error)?;
        verifier.verify(&body, &signature).map(Some)
    };
    match read_pair() {
        Ok(Some(catalog)) if catalog.generated_at > builtin.generated_at => Ok(catalog),
        Ok(None) => Ok(builtin),
        _ => {
            tracing::warn!("legacy catalog cache was invalid or obsolete; using built-in catalog");
            Ok(builtin)
        }
    }
}

fn cache_error(e: std::io::Error) -> FontFerryError {
    FontFerryError::State(e.to_string())
}

fn trusted_baseline(paths: &AppPaths, verifier: &CatalogVerifier) -> Result<Catalog> {
    load_embedded_or_cached(
        BUILTIN,
        &paths.catalog_cache_body(),
        &paths.catalog_cache_signature(),
        Some(verifier),
    )
}

pub fn load_current_catalog(
    paths: &AppPaths,
    state: &SqliteState,
    verifier: &CatalogVerifier,
) -> Result<Catalog> {
    let baseline = trusted_baseline(paths, verifier)?;
    load_cached_or_baseline(state, verifier, baseline)
}

fn load_cached_or_baseline(
    state: &SqliteState,
    verifier: &CatalogVerifier,
    baseline: Catalog,
) -> Result<Catalog> {
    if let Some((body, signature)) = state.cached_catalog()? {
        match verifier.verify(&body, &signature) {
            Ok(remote) if remote.generated_at > baseline.generated_at => return Ok(remote),
            _ => tracing::warn!("catalog cache was invalid or obsolete; using trusted baseline"),
        }
    }
    Ok(baseline)
}

fn store_verified(
    state: &SqliteState,
    verifier: &CatalogVerifier,
    baseline: &Catalog,
    body: &[u8],
    signature: &str,
) -> Result<Catalog> {
    let catalog = verifier.verify(body, signature)?;
    let check_date = |previous: &Catalog| {
        if catalog.generated_at < previous.generated_at
            || (catalog.generated_at == previous.generated_at && catalog != *previous)
        {
            return Err(FontFerryError::InvalidCatalog(
                "catalog predates or conflicts with a trusted revision".into(),
            ));
        }
        Ok(())
    };
    check_date(baseline)?;
    state.replace_catalog(body, signature, |cached, sig| {
        match verifier.verify(cached, sig) {
            Ok(previous) => check_date(&previous),
            Err(_) => {
                tracing::warn!("replacing invalid catalog cache with a verified catalog");
                Ok(())
            }
        }
    })?;
    Ok(catalog)
}

pub async fn refresh_signed_catalog(
    client: &HttpClient,
    catalog_url: &Url,
    signature_url: &Url,
    paths: &AppPaths,
    state: &SqliteState,
    verifier: &CatalogVerifier,
) -> Result<Catalog> {
    validate_public_https(catalog_url)?;
    validate_public_https(signature_url)?;
    let response = client
        .raw()
        .get(catalog_url.clone())
        .send()
        .await
        .map_err(|e| FontFerryError::Network(e.without_url().to_string()))?
        .error_for_status()
        .map_err(|e| FontFerryError::Network(e.without_url().to_string()))?;
    let body = crate::http::bounded_body(response, MAX_CATALOG_BYTES).await?;
    let response = client
        .raw()
        .get(signature_url.clone())
        .send()
        .await
        .map_err(|e| FontFerryError::Network(e.without_url().to_string()))?
        .error_for_status()
        .map_err(|e| FontFerryError::Network(e.without_url().to_string()))?;
    let signature = String::from_utf8(crate::http::bounded_body(response, 1024).await?)
        .map_err(|_| FontFerryError::InvalidCatalogSignature)?;
    let baseline = trusted_baseline(paths, verifier)?;
    store_verified(state, verifier, &baseline, &body, &signature)
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};

    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    use std::fs;
    #[test]
    fn older_signed_cache_cannot_hide_an_upgraded_catalog()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let body = dir.path().join("catalog.json");
        let sig = dir.path().join("catalog.json.sig");
        let key = SigningKey::from_bytes(&[7_u8; 32]);
        let verifier = CatalogVerifier {
            public_key: key.verifying_key(),
        };
        let builtin = include_bytes!("../../../catalog/builtin/catalog.json");
        let mut cached = parse_catalog(builtin)?;
        let revision = cached.revision.clone();
        cached.revision = "other".into();
        for (offset, expected) in [
            (-1, revision.as_str()),
            (0, revision.as_str()),
            (1, "other"),
        ] {
            cached.generated_at =
                parse_catalog(builtin)?.generated_at + time::Duration::days(offset);
            let bytes = serde_json::to_vec(&cached)?;
            fs::write(&body, &bytes)?;
            fs::write(&sig, STANDARD.encode(key.sign(&bytes).to_bytes()))?;
            assert_eq!(
                load_embedded_or_cached(builtin, &body, &sig, Some(&verifier))?.revision,
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn builtin_catalog_is_valid() -> TestResult {
        assert!(!parse_catalog(BUILTIN)?.fonts.is_empty());
        Ok(())
    }

    #[test]
    fn detached_signatures_cover_exact_bytes_and_one_line_only() -> TestResult {
        use crate::test_support::{SEED, cases};
        let key = SigningKey::from_bytes(&[7; 32]);
        let public = STANDARD.encode(key.verifying_key().to_bytes());
        let verifier = CatalogVerifier::from_base64(&format!("{public}\n"))?;
        CatalogVerifier::from_base64(include_str!("../../../catalog/public-key.txt"))?;
        let sig = STANDARD.encode(key.sign(BUILTIN).to_bytes());
        for ending in ["", "\n", "\r\n"] {
            assert_eq!(
                verifier.verify(BUILTIN, &format!("{sig}{ending}"))?,
                parse_catalog(BUILTIN)?
            );
        }
        let other = SigningKey::from_bytes(&[8; 32]);
        assert!(
            verifier
                .verify(BUILTIN, &STANDARD.encode(other.sign(BUILTIN).to_bytes()))
                .is_err()
        );
        for value in [
            format!(" {sig}"),
            format!("{sig}\t"),
            format!("{sig}\n\n"),
            sig[..87].to_owned(),
            format!("{sig}="),
            format!("{}=A", &sig[..86]),
        ] {
            assert!(verifier.verify(BUILTIN, &value).is_err(), "{value:?}");
        }
        for value in [
            format!("{public} "),
            public[..43].to_owned(),
            STANDARD.encode([0; 32]),
        ] {
            assert!(CatalogVerifier::from_base64(&value).is_err());
        }
        let mut bytes = BUILTIN.to_vec();
        for (case, value) in cases(256) {
            let index = value as usize % bytes.len();
            let bit = 1 << ((value >> 40) % 8);
            bytes[index] ^= bit;
            assert!(
                matches!(
                    verifier.verify(&bytes, &sig),
                    Err(FontFerryError::InvalidCatalogSignature)
                ),
                "seed={SEED:#x} case={case} offset={index} bit={bit}"
            );
            bytes[index] ^= bit;
        }
        Ok(())
    }

    #[test]
    fn signed_v1_refresh_is_monotonic_and_atomic() -> TestResult {
        let dir = tempfile::tempdir()?;
        let paths = AppPaths {
            data: dir.path().to_owned(),
            cache: dir.path().to_owned(),
            backups: dir.path().join("backups"),
            logs: dir.path().join("logs"),
            staging: dir.path().join("staging"),
        };
        let state = SqliteState::open_app(&paths)?;
        let signing = SigningKey::from_bytes(&[7; 32]);
        let verifier = CatalogVerifier {
            public_key: signing.verifying_key(),
        };
        let sign = |body: &[u8]| STANDARD.encode(signing.sign(body).to_bytes());
        let older = br#"{"schemaVersion":1,"revision":"older","generatedAt":"2026-01-01T00:00:00Z","fonts":[]}"#;
        let embedded = br#"{"schemaVersion":1,"revision":"baseline","generatedAt":"2026-06-01T00:00:00Z","fonts":[]}"#;
        let newer = br#"{"schemaVersion":1,"revision":"new","generatedAt":"2026-10-01T00:00:00Z","fonts":[]}"#;
        std::fs::write(paths.catalog_cache_body(), older)?;
        std::fs::write(paths.catalog_cache_signature(), sign(older))?;
        let builtin = load_embedded_or_cached(
            embedded,
            &paths.catalog_cache_body(),
            &paths.catalog_cache_signature(),
            Some(&verifier),
        )?;
        assert_eq!(builtin, parse_catalog(embedded)?);
        assert!(store_verified(&state, &verifier, &builtin, older, &sign(older)).is_err());
        for _ in 0..2 {
            store_verified(&state, &verifier, &builtin, newer, &sign(newer))?;
        }
        assert!(store_verified(&state, &verifier, &builtin, embedded, &sign(embedded)).is_err());
        assert!(store_verified(&state, &verifier, &builtin, newer, &sign(older)).is_err());
        drop(state);
        let reopened = SqliteState::open_app(&paths)?;
        assert_eq!(
            load_cached_or_baseline(&reopened, &verifier, builtin)?.revision,
            "new"
        );
        assert_eq!(
            reopened.cached_catalog()?,
            Some((newer.to_vec(), sign(newer)))
        );
        Ok(())
    }

    #[test]
    fn signed_json_still_requires_unambiguous_schema_fields() {
        let signing = SigningKey::from_bytes(&[7; 32]);
        let verifier = CatalogVerifier {
            public_key: signing.verifying_key(),
        };
        let valid = br#"{"schemaVersion":1,"revision":"a","generatedAt":"2026-07-29T00:00:00Z","fonts":[],"extra":[{"id":1},{"\u0069d":2}]}"#;
        let sig = STANDARD.encode(signing.sign(valid).to_bytes());
        assert!(verifier.verify(valid, &sig).is_ok());
        for body in [
            r#"{"schemaVersion":1,"revision":"a","revision":"b","generatedAt":"2026-07-29T00:00:00Z","fonts":[]}"#,
            r#"{"schemaVersion":1,"revision":"a","generatedAt":"2026-07-29T00:00:00Z","fonts":[],"extra":[{"id":1,"id":2}]}"#,
            r#"{"schemaVersion":1,"revision":"a","generatedAt":"2026-07-29T00:00:00Z","fonts":[],"extra":{"id":1,"\u0069d":2}}"#,
            r#"{"schemaVersion":1,"revision":"a","generatedAt":"2026-07-29T00:00:00Z","fonts":[]}{}"#,
        ] {
            let sig = STANDARD.encode(signing.sign(body.as_bytes()).to_bytes());
            assert!(matches!(
                verifier.verify(body.as_bytes(), &sig),
                Err(FontFerryError::InvalidCatalog(_))
            ));
        }
    }

    #[test]
    fn rejects_tampered_catalog() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let signing = SigningKey::from_bytes(&[7_u8; 32]);
        let verifier = CatalogVerifier {
            public_key: signing.verifying_key(),
        };
        let body = br#"{"schemaVersion":1,"revision":"test","generatedAt":"2026-07-29T00:00:00Z","fonts":[]}"#;
        let signature = STANDARD.encode(signing.sign(body).to_bytes());
        assert_eq!(verifier.verify(body, &signature)?.revision, "test");
        assert!(verifier.verify(b"tampered", &signature).is_err());
        Ok(())
    }
}
