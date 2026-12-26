use std::collections::BTreeSet;

use regex::Regex;
use serde::{Deserialize, Serialize};
use time::{Date, OffsetDateTime};
use url::Url;

use crate::{FontFerryError, Result};

pub const CATALOG_SCHEMA_VERSION: u32 = 2;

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
        if self.homepage.scheme() != "https" {
            return Err(FontFerryError::InvalidCatalog(format!(
                "homepage for '{}' must use HTTPS",
                self.id
            )));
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
        url: Url,
        version_pointer: String,
        date_pointer: Option<String>,
    },
    FontAwesomeReleaseApi {
        major: Option<u64>,
    },
    HttpFingerprint {
        url: Url,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ArtifactProvider {
    #[serde(rename = "githubAsset")]
    GitHubAsset {
        repository: String,
    },
    DirectUrl {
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
