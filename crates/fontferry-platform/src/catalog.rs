use std::{fs, path::Path};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use fontferry_core::{Catalog, FontFerryError, Result};
use url::Url;

use crate::{HttpClient, validate_public_https};

const MAX_CATALOG_BYTES: usize = 5 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct CatalogVerifier {
    public_key: VerifyingKey,
}

impl CatalogVerifier {
    pub fn from_base64(public_key: &str) -> Result<Self> {
        let bytes = STANDARD
            .decode(public_key.trim())
            .map_err(|_| FontFerryError::InvalidCatalogSignature)?;
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| FontFerryError::InvalidCatalogSignature)?;
        let public_key = VerifyingKey::from_bytes(&bytes)
            .map_err(|_| FontFerryError::InvalidCatalogSignature)?;
        Ok(Self { public_key })
    }

    pub fn verify(&self, body: &[u8], signature: &str) -> Result<Catalog> {
        let signature = STANDARD
            .decode(signature.trim())
            .map_err(|_| FontFerryError::InvalidCatalogSignature)?;
        let signature = Signature::from_slice(&signature)
            .map_err(|_| FontFerryError::InvalidCatalogSignature)?;
        self.public_key
            .verify(body, &signature)
            .map_err(|_| FontFerryError::InvalidCatalogSignature)?;
        parse_catalog(body)
    }
}

pub fn parse_catalog(body: &[u8]) -> Result<Catalog> {
    let catalog: Catalog = serde_json::from_slice(body)
        .map_err(|error| FontFerryError::InvalidCatalog(error.to_string()))?;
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
    if let Some(verifier) = verifier
        && let (Ok(body), Ok(signature)) =
            (fs::read(cached_body), fs::read_to_string(cached_signature))
        && let Ok(catalog) = verifier.verify(&body, &signature)
        && catalog.generated_at > builtin.generated_at
    {
        return Ok(catalog);
    }
    Ok(builtin)
}

pub async fn refresh_signed_catalog(
    client: &HttpClient,
    catalog_url: &Url,
    signature_url: &Url,
    cached_body: &Path,
    cached_signature: &Path,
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
    let catalog = verifier.verify(&body, &signature)?;
    write_atomic(cached_body, &body)?;
    write_atomic(cached_signature, signature.as_bytes())?;
    Ok(catalog)
}

fn write_atomic(path: &Path, body: &[u8]) -> Result<()> {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, body).map_err(|error| FontFerryError::State(error.to_string()))?;
    fs::rename(&temporary, path).map_err(|error| FontFerryError::State(error.to_string()))
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};

    use super::*;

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
