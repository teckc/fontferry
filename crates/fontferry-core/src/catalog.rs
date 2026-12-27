use std::collections::BTreeSet;

use regex::Regex;
use serde::{
    Deserialize, Serialize,
    de::{MapAccess, SeqAccess, Visitor},
};
use time::{Date, OffsetDateTime};
use url::Url;

use crate::{FontFerryError, Result};

fn public_url<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Url, D::Error> {
    let raw = String::deserialize(deserializer)?;
    crate::network::parse_public_https(&raw).map_err(serde::de::Error::custom)
}

pub const CATALOG_SCHEMA_VERSION: u32 = 2;

/// Deserialize before the typed catalog: Serde otherwise skips unknown fields,
/// including duplicate keys in nested extension objects. Compare decoded keys.
#[derive(Debug)]
pub struct UniqueObjectKeys;

impl<'de> Deserialize<'de> for UniqueObjectKeys {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(Self)
    }
}

impl<'de> Visitor<'de> for UniqueObjectKeys {
    type Value = Self;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON with unique object keys")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> std::result::Result<Self, M::Error> {
        let mut keys = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(serde::de::Error::custom("duplicate JSON object key"));
            }
            map.next_value::<Self>()?;
        }
        Ok(self)
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> std::result::Result<Self, S::Error> {
        while seq.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_bool<E>(self, _: bool) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_f64<E>(self, _: f64) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_unit<E>(self) -> std::result::Result<Self, E> {
        Ok(self)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Catalog {
    pub schema_version: u32,
    pub revision: String,
    #[serde(with = "time::serde::rfc3339")]
    pub generated_at: OffsetDateTime,
    pub fonts: Vec<FontDefinition>,
}

impl Catalog {
    pub fn validate(&self) -> Result<()> {
        if !matches!(self.schema_version, 1 | CATALOG_SCHEMA_VERSION) {
            return Err(FontFerryError::InvalidCatalog(format!(
                "unsupported schema version {}",
                self.schema_version
            )));
        }
        let mut ids = BTreeSet::new();
        for font in &self.fonts {
            font.validate()?;
            if !ids.insert(&font.id) {
                return Err(FontFerryError::InvalidCatalog(format!(
                    "duplicate font id '{}'",
                    font.id
                )));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FontDefinition {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(deserialize_with = "public_url")]
    pub homepage: Url,
    pub license: LicensePolicy,
    pub version_provider: VersionProvider,
    pub artifact_provider: Option<ArtifactProvider>,
    pub delivery_policy: DeliveryPolicy,
    #[serde(default)]
    pub version_policy: VersionPolicy,
    #[serde(default)]
    pub variants: Vec<Variant>,
    #[serde(default)]
    pub platforms: BTreeSet<Platform>,
}

pub fn valid_font_id(id: &str) -> bool {
    (2..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !id.starts_with('-')
        && !id.ends_with('-')
}

impl FontDefinition {
    pub fn validate(&self) -> Result<()> {
        if !valid_font_id(&self.id) {
            return Err(FontFerryError::InvalidCatalog(format!(
                "invalid id '{}'",
                self.id
            )));
        }
        crate::network::validate_public_https(&self.homepage)?;
        crate::network::validate_public_https(&self.license.url)?;
        match &self.version_provider {
            VersionProvider::GitHubRelease { repository, .. } => {
                crate::network::validate_repository(repository)?
            }
            VersionProvider::HttpFingerprint { url }
            | VersionProvider::JsonEndpoint { url, .. } => {
                crate::network::validate_public_https(url)?
            }
            VersionProvider::FontAwesomeReleaseApi { .. } => (),
        }
        match &self.artifact_provider {
            Some(ArtifactProvider::DirectUrl { url }) => {
                crate::network::validate_public_https(url)?
            }
            Some(ArtifactProvider::GitHubAsset { repository }) => {
                crate::network::validate_repository(repository)?;
                if !matches!(&self.version_provider, VersionProvider::GitHubRelease {repository: source, ..} if source.eq_ignore_ascii_case(repository))
                {
                    return Err(FontFerryError::InvalidCatalog(
                        "asset repository must match release repository".into(),
                    ));
                }
            }
            None => (),
        }
        if self.delivery_policy == DeliveryPolicy::AutoInstall && self.artifact_provider.is_none() {
            return Err(FontFerryError::InvalidCatalog(format!(
                "auto-install font '{}' has no artifact provider",
                self.id
            )));
        }
        if self.version_policy.upstream_latest
            && (!matches!(
                self.version_provider,
                VersionProvider::GitHubRelease {
                    channel: ReleaseChannel::Stable,
                    ..
                }
            ) || self.version_policy.major.is_some()
                || self.version_policy.maximum_version.is_some()
                || self.version_policy.updates_through.is_some())
        {
            return Err(FontFerryError::InvalidCatalog(
                "upstreamLatest requires an unrestricted stable GitHub source".into(),
            ));
        }
        let mut variant_ids = BTreeSet::new();
        for variant in &self.variants {
            if !variant_ids.insert(&variant.id) {
                return Err(FontFerryError::InvalidCatalog(format!(
                    "font '{}' has duplicate variant '{}'",
                    self.id, variant.id
                )));
            }
            let mut members = BTreeSet::new();
            if (variant.web_only && variant.default)
                || variant.archive_members.iter().any(|name| {
                    name.is_empty() || name.contains(['/', '\\', ':']) || !members.insert(name)
                })
            {
                return Err(FontFerryError::InvalidCatalog(format!(
                    "font '{}' variant '{}' has invalid package options",
                    self.id, variant.id
                )));
            }
            Regex::new(&variant.asset_pattern).map_err(|error| {
                FontFerryError::InvalidCatalog(format!(
                    "font '{}' variant '{}' has invalid pattern: {error}",
                    self.id, variant.id
                ))
            })?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LicensePolicy {
    pub name: String,
    #[serde(deserialize_with = "public_url")]
    pub url: Url,
    pub spdx: Option<String>,
    pub revision: String,
    pub requires_acceptance: bool,
    pub redistribution_allowed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum VersionProvider {
    #[serde(rename = "githubRelease")]
    GitHubRelease {
        repository: String,
        channel: ReleaseChannel,
    },
    JsonEndpoint {
        #[serde(deserialize_with = "public_url")]
        url: Url,
        version_pointer: String,
        date_pointer: Option<String>,
    },
    FontAwesomeReleaseApi {
        major: Option<u64>,
    },
    HttpFingerprint {
        #[serde(deserialize_with = "public_url")]
        url: Url,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ArtifactProvider {
    #[serde(rename = "githubAsset")]
    GitHubAsset { repository: String },
    DirectUrl {
        #[serde(deserialize_with = "public_url")]
        url: Url,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum DeliveryPolicy {
    AutoInstall,
    NotifyOnly,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ReleaseChannel {
    Stable,
    Prerelease,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VersionPolicy {
    /// Follow the release marked Latest by the upstream maintainer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub upstream_latest: bool,
    pub major: Option<u64>,
    pub maximum_version: Option<String>,
    #[serde(default, with = "optional_date")]
    pub updates_through: Option<Date>,
}

mod optional_date {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use time::Date;

    pub fn serialize<S>(value: &Option<Date>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        value.map(|date| date.to_string()).serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Date>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<String>::deserialize(deserializer)?
            .map(|value| {
                Date::parse(
                    &value,
                    &time::format_description::well_known::Iso8601::DEFAULT,
                )
                .map_err(serde::de::Error::custom)
            })
            .transpose()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Variant {
    pub id: String,
    pub name: String,
    pub description: String,
    pub asset_pattern: String,
    pub default: bool,
    #[serde(default)]
    pub advanced: bool,
    #[serde(default)]
    pub web_only: bool,
    #[serde(default)]
    pub archive_members: Vec<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Windows,
    Macos,
    Linux,
}
