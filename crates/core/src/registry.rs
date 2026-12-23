//! The version registry: a signed index of downloadable tool versions.
//!
//! The registry is two static files under a base URL:
//!
//! - `index.json`: the [`Index`], listing tools, versions and one archive per
//!   platform with its SHA-256 and size.
//! - `index.json.sig`: a [`SignatureFile`] with Ed25519 signatures over the
//!   exact bytes of `index.json`.
//!
//! A client accepts an index only if a trusted key signed it, it has not
//! expired, and its `serial` is not lower than the last one it accepted.
//! That blocks tampering, stale mirrors and rollback to an older index that
//! still lists vulnerable versions.

use std::collections::BTreeMap;

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::version::{Version, VersionRequest};

/// Where the official registry will be served from.
pub const DEFAULT_REGISTRY_URL: &str = "https://env.javal.ge/registry/v1/";

/// Public keys (hex) of the official registry: the one that signs the
/// published list, and a spare whose secret half stays offline.
pub const OFFICIAL_KEYS: &[&str] = &[
    "f6bc6865d0518ce4e8ce2932dc862220164ff8851cb9b60a240075707deae1c8",
    "b5a82b8b05a02ed8608c0768840807fa2141f80b446a5150080cd3785a7e59d0",
];

/// File names under the registry base URL.
pub const INDEX_FILE: &str = "index.json";
pub const SIGNATURE_FILE: &str = "index.json.sig";

/// Index schema understood by this build.
pub const SCHEMA_VERSION: u32 = 1;

/// Largest archive the registry may list (2 GiB).
pub const MAX_ARCHIVE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum RegistryError {
    #[error("no trusted registry keys are configured")]
    NoTrustedKeys,
    #[error("invalid public key `{0}`")]
    BadKey(String),
    #[error("index signature is missing or not made by a trusted key")]
    BadSignature,
    #[error("invalid signature file: {0}")]
    BadSignatureFile(serde_json::Error),
    #[error("invalid index: {0}")]
    BadIndex(String),
    #[error("index schema {0} is not supported; update Javal Env")]
    UnsupportedSchema(u32),
    #[error("index expired (expires {expires}, now {now})")]
    Expired { expires: u64, now: u64 },
    #[error("index serial {got} is older than the last accepted serial {min}")]
    Rollback { got: u64, min: u64 },
}

/// The registry index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// Unknown top-level keys are ignored so a newer registry (with new
// sections) stays readable by older builds.
pub struct Index {
    pub schema: u32,
    /// Increases with every published index.
    pub serial: u64,
    /// Unix time (seconds) after which the index must not be used.
    pub expires: u64,
    #[serde(default)]
    pub tools: BTreeMap<String, ToolEntry>,
    /// Plugins this registry offers, by plugin id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<String, PluginEntry>,
    /// The newest release of Javal Env itself. One this build cannot use
    /// is left out; it must not stop the installs.
    #[serde(
        default,
        deserialize_with = "usable_release",
        skip_serializing_if = "Option::is_none"
    )]
    pub app: Option<AppRelease>,
    /// Plugin entries left out when the index was checked, and why.
    #[serde(skip)]
    pub skipped: Vec<String>,
}

/// A release of Javal Env, for the notice that a newer one is out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRelease {
    pub version: String,
    /// The page to get it from.
    pub url: String,
    /// Platform key (see [`current_platform`]) to installer.
    #[serde(
        default,
        deserialize_with = "usable_installers",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub platforms: BTreeMap<String, Artifact>,
}

/// One a newer list describes in another way is left out; the page is still
/// there to get it from.
fn usable_installers<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, Artifact>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    let found = serde_json::from_value::<BTreeMap<String, serde_json::Value>>(value);
    let usable = found.unwrap_or_default().into_iter().filter_map(|(k, v)| {
        let a = serde_json::from_value::<Artifact>(v).ok()?;
        (a.format == ArchiveFormat::File && check_artifact("installer", &a).is_ok())
            .then_some((k, a))
    });
    Ok(usable.collect())
}

impl AppRelease {
    pub fn is_newer_than(&self, version: &str) -> bool {
        matches!(
            (Version::parse(&self.version), Version::parse(version)),
            (Some(release), Some(v)) if release > v
        )
    }
}

/// Clients show the version and open the address.
fn usable_release<'de, D: Deserializer<'de>>(d: D) -> Result<Option<AppRelease>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    let release = serde_json::from_value::<AppRelease>(value).ok();
    Ok(release.filter(|r| {
        // Only numbers: what follows them does not count when comparing.
        Version::parse(&r.version).is_some()
            && r.version.chars().all(|c| c.is_ascii_digit() || c == '.')
            && r.url.starts_with("https://")
            && r.url.chars().all(|c| c.is_ascii_graphic())
    }))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEntry {
    #[serde(default)]
    pub versions: Vec<PluginVersion>,
}

/// One published plugin version: what the marketplace shows, and the
/// package (a zip of the plugin folder, the same on every platform).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginVersion {
    pub version: String,
    /// Plugin format; this build installs only [`crate::plugin::API_VERSION`].
    pub api: u32,
    pub name: String,
    #[serde(default)]
    pub description: crate::module::LocalText,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    /// Same meaning as in the manifest; empty means all.
    #[serde(default)]
    pub platforms: Vec<String>,
    /// What it does with default settings; the package must match.
    #[serde(default)]
    pub permissions: crate::rpc::PluginPermissions,
    pub artifact: Artifact,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolEntry {
    #[serde(default)]
    pub versions: Vec<VersionEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionEntry {
    pub version: String,
    /// Platform key (see [`current_platform`]) to archive.
    pub platforms: BTreeMap<String, Artifact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    /// `https://` URL, or a path relative to the registry base URL.
    pub url: String,
    /// Other places with the same bytes, tried in order when `url` does not
    /// have them (any more).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirrors: Vec<String>,
    /// Lowercase hex SHA-256 of the archive.
    pub sha256: String,
    /// Archive size in bytes.
    pub size: u64,
    #[serde(default)]
    pub format: ArchiveFormat,
    /// Top folder of the archive that holds the tool, for archives with
    /// other files beside it; those are left out. Without it, a single
    /// wrapping folder named after the tool or version is recognised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
}

impl Artifact {
    /// Name of a [`ArchiveFormat::File`]: the end of its URL.
    pub fn file_name(&self) -> Option<&str> {
        let name = self.url.rsplit('/').next()?;
        let ok = name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        ok.then_some(name)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArchiveFormat {
    #[default]
    Zip,
    /// One file that is used as it is, under the name its URL ends with,
    /// such as `composer.phar`.
    File,
    /// Of a newer registry; only this entry cannot be installed.
    #[serde(other)]
    Unknown,
}

/// Detached signatures over `index.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignatureFile {
    pub signatures: Vec<SignatureEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignatureEntry {
    /// [`key_id`] of the signing key.
    pub key_id: String,
    /// Hex Ed25519 signature.
    pub signature: String,
}

/// Platform key for archives that run anywhere (phpMyAdmin and other PHP
/// or script tools). A platform's own archive wins over it.
pub const ANY_PLATFORM: &str = "any";

/// The archive of `v` for `platform`, else its [`ANY_PLATFORM`] one.
fn artifact_for<'a>(v: &'a VersionEntry, platform: &str) -> Option<&'a Artifact> {
    v.platforms
        .get(platform)
        .or_else(|| v.platforms.get(ANY_PLATFORM))
}

/// Platform key for this build, e.g. `windows-x86_64`.
pub fn current_platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Short identifier of a public key: first 8 bytes of its SHA-256, hex.
pub fn key_id(key: &VerifyingKey) -> String {
    hex::encode(&Sha256::digest(key.as_bytes())[..8])
}

/// Parse a hex Ed25519 public key.
pub fn parse_public_key(hex_key: &str) -> Result<VerifyingKey, RegistryError> {
    let bytes: [u8; 32] = hex::decode(hex_key.trim())
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| RegistryError::BadKey(hex_key.to_owned()))?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| RegistryError::BadKey(hex_key.to_owned()))
}

/// Sign `index_bytes` with `key`, adding to any signatures already present.
pub fn sign(
    index_bytes: &[u8],
    key: &SigningKey,
    existing: Option<SignatureFile>,
) -> SignatureFile {
    let mut file = existing.unwrap_or_default();
    let id = key_id(&key.verifying_key());
    file.signatures.retain(|s| s.key_id != id);
    file.signatures.push(SignatureEntry {
        key_id: id,
        signature: hex::encode(key.sign(index_bytes).to_bytes()),
    });
    file
}

/// Check signatures, schema, expiry and serial, then parse and validate the index.
pub fn verify_index(
    index_bytes: &[u8],
    signature_bytes: &[u8],
    trusted_keys: &[String],
    now: u64,
    min_serial: u64,
) -> Result<Index, RegistryError> {
    if trusted_keys.is_empty() {
        return Err(RegistryError::NoTrustedKeys);
    }
    let keys = trusted_keys
        .iter()
        .map(|k| parse_public_key(k))
        .collect::<Result<Vec<_>, _>>()?;
    let sigs: SignatureFile =
        serde_json::from_slice(signature_bytes).map_err(RegistryError::BadSignatureFile)?;

    let signed = sigs.signatures.iter().any(|entry| {
        let Some(key) = keys.iter().find(|k| key_id(k) == entry.key_id) else {
            return false;
        };
        let Some(sig) = hex::decode(&entry.signature)
            .ok()
            .and_then(|b| <[u8; 64]>::try_from(b).ok())
        else {
            return false;
        };
        key.verify(index_bytes, &Signature::from_bytes(&sig))
            .is_ok()
    });
    if !signed {
        return Err(RegistryError::BadSignature);
    }

    // Read the schema first so a newer format gives a clear message.
    #[derive(Deserialize)]
    struct Head {
        schema: u32,
    }
    let head: Head =
        serde_json::from_slice(index_bytes).map_err(|e| RegistryError::BadIndex(e.to_string()))?;
    if head.schema != SCHEMA_VERSION {
        return Err(RegistryError::UnsupportedSchema(head.schema));
    }
    let mut index: Index =
        serde_json::from_slice(index_bytes).map_err(|e| RegistryError::BadIndex(e.to_string()))?;
    if index.expires <= now {
        return Err(RegistryError::Expired {
            expires: index.expires,
            now,
        });
    }
    if index.serial < min_serial {
        return Err(RegistryError::Rollback {
            got: index.serial,
            min: min_serial,
        });
    }
    index.validate()?;
    Ok(index)
}

fn check_plugin_version(id: &str, v: &PluginVersion) -> Result<(), String> {
    if Version::parse(&v.version).is_none() || !is_valid_name(&v.version) {
        return Err(format!("invalid version `{}` for plugin {id}", v.version));
    }
    let what = format!("plugin {id} {}", v.version);
    check_artifact(&what, &v.artifact).map_err(|e| e.to_string())?;
    if v.artifact.size > MAX_PLUGIN_BYTES {
        return Err(format!("{what}: packages are at most 8 MiB"));
    }
    if v.name.trim().is_empty() || v.name.len() > 64 {
        return Err(format!("{what}: name must be 1-64 bytes"));
    }
    Ok(())
}

/// Size, hash and URL rules shared by tool archives and plugin packages.
fn check_artifact(what: &str, a: &Artifact) -> Result<(), RegistryError> {
    let bad = |msg: String| Err(RegistryError::BadIndex(msg));
    if a.sha256.len() != 64
        || !a
            .sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return bad(format!("{what}: sha256 must be 64 lowercase hex chars"));
    }
    if a.size == 0 || a.size > MAX_ARCHIVE_BYTES {
        return bad(format!("{what}: size {} out of range", a.size));
    }
    for url in std::iter::once(&a.url).chain(&a.mirrors) {
        let relative = !url.contains("://");
        let unsafe_relative = url.contains(['\\', '%', '?', '#', ':'])
            || url
                .split('/')
                .any(|p| p.is_empty() || p == ".." || p == ".");
        if relative && unsafe_relative {
            return bad(format!("{what}: relative url must stay under the registry"));
        }
        if !relative && !url.starts_with("https://") {
            return bad(format!("{what}: url must use https"));
        }
    }
    if a.format == ArchiveFormat::File && a.file_name().is_none() {
        return bad(format!("{what}: url must end in the name of the file"));
    }
    if let Some(root) = &a.root
        && (matches!(root.as_str(), "" | "." | "..") || root.contains(['/', '\\', ':']))
    {
        return bad(format!("{what}: root `{root}` must be one folder name"));
    }
    Ok(())
}

/// Largest plugin package a registry may list.
pub const MAX_PLUGIN_BYTES: u64 = 8 * 1024 * 1024;

fn runs_on(platforms: &[String], platform: &str) -> bool {
    let os = platform.split('-').next().unwrap_or(platform);
    platforms.is_empty() || platforms.iter().any(|p| p == platform || p == os)
}

impl Index {
    /// Plugin versions installable here (this plugin format, this
    /// platform), highest first.
    pub fn plugin_versions(&self, id: &str, platform: &str) -> Vec<&PluginVersion> {
        let mut out: Vec<(Version, &PluginVersion)> = self
            .plugins
            .get(id)
            .map(|p| {
                p.versions
                    .iter()
                    .filter(|v| {
                        v.api == crate::plugin::API_VERSION && runs_on(&v.platforms, platform)
                    })
                    .filter_map(|v| Version::parse(&v.version).map(|parsed| (parsed, v)))
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by(|a, b| b.0.cmp(&a.0));
        out.into_iter().map(|(_, v)| v).collect()
    }

    /// The highest installable version of plugin `id` matching `request`.
    pub fn find_plugin(
        &self,
        id: &str,
        request: &VersionRequest,
        platform: &str,
    ) -> Option<&PluginVersion> {
        self.plugin_versions(id, platform)
            .into_iter()
            .find(|v| Version::parse(&v.version).is_some_and(|p| request.matches(&p)))
    }

    /// Check the index. Tools must all be valid; a plugin entry this build
    /// cannot use is dropped instead, so one odd or newer-format plugin does
    /// not stop every tool install. The dropped entries are in `skipped`.
    fn validate(&mut self) -> Result<(), RegistryError> {
        let bad = |msg: String| Err(RegistryError::BadIndex(msg));
        let mut skipped = Vec::new();
        self.plugins.retain(|id, entry| {
            if !crate::module::is_valid_id(id) {
                skipped.push(format!("invalid plugin id `{id}`"));
                return false;
            }
            entry
                .versions
                .retain(|v| match check_plugin_version(id, v) {
                    Ok(()) => true,
                    Err(e) => {
                        skipped.push(e);
                        false
                    }
                });
            !entry.versions.is_empty()
        });
        self.skipped = skipped;
        for (tool, entry) in &self.tools {
            if !is_valid_name(tool) {
                return bad(format!("invalid tool name `{tool}`"));
            }
            for v in &entry.versions {
                if Version::parse(&v.version).is_none() || !is_valid_name(&v.version) {
                    return bad(format!("invalid version `{}` for {tool}", v.version));
                }
                for (platform, a) in &v.platforms {
                    check_artifact(&format!("{tool} {} ({platform})", v.version), a)?;
                }
            }
        }
        Ok(())
    }

    /// Versions of `tool` available for `platform`, highest first.
    pub fn versions(&self, tool: &str, platform: &str) -> Vec<String> {
        let mut out: Vec<Version> = self
            .tools
            .get(tool)
            .map(|t| {
                t.versions
                    .iter()
                    .filter(|v| artifact_for(v, platform).is_some())
                    .filter_map(|v| Version::parse(&v.version))
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out.reverse();
        out.into_iter().map(|v| v.to_string()).collect()
    }

    /// The highest version of `tool` matching `request` for `platform`.
    pub fn find(
        &self,
        tool: &str,
        request: &VersionRequest,
        platform: &str,
    ) -> Option<(&VersionEntry, &Artifact)> {
        self.tools
            .get(tool)?
            .versions
            .iter()
            .filter_map(|v| {
                let parsed = Version::parse(&v.version)?;
                let artifact = artifact_for(v, platform)?;
                request.matches(&parsed).then_some((parsed, v, artifact))
            })
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, v, a)| (v, a))
    }
}

/// Names used as folder names: letters, digits, `.`, `-`, `_`, no leading dot.
pub fn is_valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLATFORM: &str = "windows-x86_64";

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn sample_index(serial: u64, expires: u64) -> Vec<u8> {
        let sha = "a".repeat(64);
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema": 1,
            "serial": serial,
            "expires": expires,
            "tools": {
                "php": { "versions": [
                    { "version": "8.3.14", "platforms": { PLATFORM: { "url": "php/php-8.3.14.zip", "sha256": sha, "size": 10 } } },
                    { "version": "8.3.9", "platforms": { PLATFORM: { "url": "https://example.test/php-8.3.9.zip", "sha256": sha, "size": 10 } } },
                    { "version": "8.4.1", "platforms": { "linux-x86_64": { "url": "php-8.4.1.zip", "sha256": sha, "size": 10 } } }
                ]},
                "phpmyadmin": { "versions": [
                    { "version": "5.2.2", "platforms": { "any": { "url": "pma-5.2.2.zip", "sha256": sha, "size": 10 } } },
                    { "version": "5.2.3", "platforms": {
                        "any": { "url": "pma-any.zip", "sha256": sha, "size": 10 },
                        PLATFORM: { "url": "pma-own.zip", "sha256": sha, "size": 10 }
                    } }
                ]}
            }
        }))
        .expect("json")
    }

    fn trusted(k: &SigningKey) -> Vec<String> {
        vec![hex::encode(k.verifying_key().as_bytes())]
    }

    fn sig_bytes(index: &[u8], k: &SigningKey) -> Vec<u8> {
        serde_json::to_vec(&sign(index, k, None)).expect("json")
    }

    fn plugin_index(versions: serde_json::Value) -> Result<Index, RegistryError> {
        let mut index: Index = serde_json::from_value(serde_json::json!({
            "schema": 1, "serial": 1, "expires": 10,
            "plugins": { "dev.example.mail": { "versions": versions } }
        }))
        .map_err(|e| RegistryError::BadIndex(e.to_string()))?;
        index.validate()?;
        Ok(index)
    }

    #[test]
    fn plugin_entries_are_checked_and_filtered() {
        let sha = "b".repeat(64);
        let v = |version: &str, api: u32, platforms: serde_json::Value, url: &str| {
            serde_json::json!({
                "version": version, "api": api, "name": "Mail",
                "platforms": platforms,
                "artifact": { "url": url, "sha256": sha, "size": 100 }
            })
        };
        let index = plugin_index(serde_json::json!([
            v("1.0.0", 1, serde_json::json!([]), "p/mail-1.0.0.zip"),
            v("1.2.0", 1, serde_json::json!(["linux"]), "p/mail-1.2.0.zip"),
            v("2.0.0", 2, serde_json::json!([]), "p/mail-2.0.0.zip"),
            v(
                "1.1.0",
                1,
                serde_json::json!(["windows-x86_64"]),
                "p/mail-1.1.0.zip"
            ),
        ]))
        .expect("valid");
        let any = VersionRequest::parse("latest").expect("req");
        // Newest of this plugin format for the platform.
        let found = index
            .find_plugin("dev.example.mail", &any, PLATFORM)
            .expect("found");
        assert_eq!(found.version, "1.1.0");
        let found = index
            .find_plugin("dev.example.mail", &any, "linux-x86_64")
            .expect("found");
        assert_eq!(found.version, "1.2.0");
        assert!(
            index
                .find_plugin("dev.example.none", &any, PLATFORM)
                .is_none()
        );

        // A bad plugin entry is left out; the rest of the index stays usable.
        let mut big = v("1.0.1", 1, serde_json::json!([]), "a.zip");
        big["artifact"]["size"] = serde_json::json!(MAX_PLUGIN_BYTES + 1);
        let mut long = v("1.0.2", 1, serde_json::json!([]), "b.zip");
        long["name"] = serde_json::json!("x".repeat(65));
        let mut outside = v("1.0.5", 1, serde_json::json!([]), "c.zip");
        outside["artifact"]["root"] = serde_json::json!("../mail");
        for bad in [
            v("1.0.3", 1, serde_json::json!([]), "../x.zip"),
            v("1.0.4", 1, serde_json::json!([]), "http://x/a.zip"),
            v("x", 1, serde_json::json!([]), "a.zip"),
            big,
            long,
            outside,
        ] {
            let index = plugin_index(serde_json::json!([
                bad,
                v("1.0.0", 1, serde_json::json!([]), "ok.zip")
            ]))
            .expect("still usable");
            assert_eq!(index.skipped.len(), 1, "{:?}", index.skipped);
            let found = index
                .find_plugin("dev.example.mail", &any, PLATFORM)
                .expect("good one");
            assert_eq!(found.version, "1.0.0");
        }
        // Fields added by newer registries are ignored.
        let mut unknown = v("1.0.0", 1, serde_json::json!([]), "a.zip");
        unknown["icon"] = serde_json::json!("x");
        assert!(plugin_index(serde_json::json!([unknown])).is_ok());
    }

    #[test]
    fn accepts_valid_signed_index() {
        let k = key(1);
        let idx = sample_index(5, 2_000);
        let index = verify_index(&idx, &sig_bytes(&idx, &k), &trusted(&k), 1_000, 5).expect("ok");
        assert_eq!(index.serial, 5);
        assert_eq!(index.versions("php", PLATFORM), vec!["8.3.14", "8.3.9"]);
        let req = VersionRequest::parse("8.3").expect("req");
        let (v, a) = index.find("php", &req, PLATFORM).expect("found");
        assert_eq!(v.version, "8.3.14");
        assert_eq!(a.format, ArchiveFormat::Zip);
        let req = VersionRequest::parse("8.4").expect("req");
        assert!(
            index.find("php", &req, PLATFORM).is_none(),
            "8.4 has no windows build"
        );
        // Platform-independent archives serve every platform; an own one wins.
        assert_eq!(
            index.versions("phpmyadmin", "freebsd-riscv"),
            vec!["5.2.3", "5.2.2"]
        );
        let any = VersionRequest::parse("latest").expect("req");
        let (v, a) = index.find("phpmyadmin", &any, PLATFORM).expect("found");
        assert_eq!(
            (v.version.as_str(), a.url.as_str()),
            ("5.2.3", "pma-own.zip")
        );
        let (_, a) = index
            .find("phpmyadmin", &any, "freebsd-riscv")
            .expect("any");
        assert_eq!(a.url, "pma-any.zip");
    }

    #[test]
    fn rejects_untrusted_or_tampered() {
        let k = key(1);
        let other = key(2);
        let idx = sample_index(5, 2_000);
        let sig = sig_bytes(&idx, &other);
        assert!(matches!(
            verify_index(&idx, &sig, &trusted(&k), 1_000, 0),
            Err(RegistryError::BadSignature)
        ));

        let sig = sig_bytes(&idx, &k);
        let mut tampered = idx.clone();
        let pos = tampered
            .iter()
            .position(|b| *b == b'5')
            .expect("serial digit");
        tampered[pos] = b'9';
        assert!(matches!(
            verify_index(&tampered, &sig, &trusted(&k), 1_000, 0),
            Err(RegistryError::BadSignature)
        ));
        assert!(matches!(
            verify_index(&idx, &sig, &[], 1_000, 0),
            Err(RegistryError::NoTrustedKeys)
        ));
    }

    #[test]
    fn official_keys_are_two_usable_keys() {
        // One bad key would make every list fail, see `verify_index`.
        let keys: Vec<_> = OFFICIAL_KEYS
            .iter()
            .map(|k| parse_public_key(k).expect("official key"))
            .collect();
        assert_eq!(keys.len(), 2);
        assert_ne!(keys[0], keys[1]);
    }

    #[test]
    fn any_trusted_signature_is_enough() {
        let (k1, k2) = (key(1), key(2));
        let idx = sample_index(1, 2_000);
        let both = sign(&idx, &k2, Some(sign(&idx, &k1, None)));
        assert_eq!(both.signatures.len(), 2);
        let bytes = serde_json::to_vec(&both).expect("json");
        verify_index(&idx, &bytes, &trusted(&k2), 1_000, 0).expect("k2 trusted");
    }

    #[test]
    fn rejects_expired_and_rollback() {
        let k = key(1);
        let idx = sample_index(5, 2_000);
        let sig = sig_bytes(&idx, &k);
        assert!(matches!(
            verify_index(&idx, &sig, &trusted(&k), 2_000, 0),
            Err(RegistryError::Expired { .. })
        ));
        assert!(matches!(
            verify_index(&idx, &sig, &trusted(&k), 1_000, 6),
            Err(RegistryError::Rollback { got: 5, min: 6 })
        ));
    }

    #[test]
    fn rejects_unsafe_entries() {
        let k = key(1);
        let sha = "b".repeat(64);
        for (url, size, sha) in [
            ("http://example.test/a.zip", 10, sha.as_str()),
            ("../../evil.zip", 10, sha.as_str()),
            ("/abs.zip", 10, sha.as_str()),
            ("..\\..\\evil.zip", 10, sha.as_str()),
            ("%2e%2e/evil.zip", 10, sha.as_str()),
            ("a//b.zip", 10, sha.as_str()),
            ("C:evil.zip", 10, sha.as_str()),
            ("a.zip", 0, sha.as_str()),
            ("a.zip", 10, "ABC"),
        ] {
            let idx = serde_json::to_vec(&serde_json::json!({
                "schema": 1, "serial": 1, "expires": 2_000,
                "tools": { "php": { "versions": [
                    { "version": "8.3.1", "platforms": { PLATFORM: { "url": url, "sha256": sha, "size": size } } }
                ]}}
            }))
            .expect("json");
            let res = verify_index(&idx, &sig_bytes(&idx, &k), &trusted(&k), 1_000, 0);
            assert!(
                matches!(res, Err(RegistryError::BadIndex(_))),
                "{url} {size} {sha}"
            );
        }
    }

    #[test]
    fn an_odd_app_release_is_left_out() {
        let k = key(1);
        let read = |app: serde_json::Value| {
            let mut v: serde_json::Value =
                serde_json::from_slice(&sample_index(1, 100)).expect("json");
            v["app"] = app;
            let index = v.to_string().into_bytes();
            verify_index(&index, &sig_bytes(&index, &k), &trusted(&k), 50, 0).expect("index")
        };
        let good = read(serde_json::json!({"version": "0.3.0", "url": "https://a/b", "new": 1}));
        assert_eq!(good.app.expect("app").version, "0.3.0");
        let setup = serde_json::json!({
            "url": "https://a/setup.exe", "sha256": "a".repeat(64), "size": 9, "format": "file"
        });
        let mut zip = setup.clone();
        zip["format"] = "zip".into();
        let mut plain = setup.clone();
        plain["url"] = "http://a/setup.exe".into();
        for platforms in [
            serde_json::json!({ "p": setup, "zip": zip, "plain": plain, "new": { "store": 1 } }),
            serde_json::json!("soon"),
        ] {
            let some = platforms.is_object();
            let app = read(serde_json::json!({
                "version": "0.3.0", "url": "https://a/b", "platforms": platforms
            }));
            let found = app.app.expect("app").platforms;
            let expected: &[&str] = if some { &["p"] } else { &[] };
            assert_eq!(found.keys().collect::<Vec<_>>(), expected);
        }
        for odd in [
            serde_json::json!({"version": "0.3.0", "url": "http://a"}),
            serde_json::json!({"version": "0.3.0", "url": "https://a\u{1b}["}),
            serde_json::json!({"version": "x", "url": "https://a"}),
            serde_json::json!({"version": "0.3.0-rc1", "url": "https://a"}),
            serde_json::json!({"version": "0.3.0", "url": {"windows": "https://a"}}),
            serde_json::json!("0.3.0"),
        ] {
            let i = read(odd.clone());
            assert!(i.app.is_none() && !i.tools.is_empty(), "{odd}");
        }
    }

    #[test]
    fn only_a_higher_release_is_newer() {
        let r = AppRelease {
            version: "0.10.0".into(),
            url: String::new(),
            platforms: BTreeMap::new(),
        };
        assert!(r.is_newer_than("0.9.1"));
        assert!(!r.is_newer_than("0.10.0") && !r.is_newer_than("1.0"));
    }

    #[test]
    fn rejects_newer_schema_clearly() {
        let k = key(1);
        let idx = br#"{"schema":2,"serial":1,"expires":2000,"future":true}"#;
        assert!(matches!(
            verify_index(idx, &sig_bytes(idx, &k), &trusted(&k), 1_000, 0),
            Err(RegistryError::UnsupportedSchema(2))
        ));
    }

    #[test]
    fn name_rules() {
        assert!(is_valid_name("8.3.14"));
        assert!(is_valid_name("php"));
        for bad in ["", "..", ".hidden", "a/b", "a\\b", "x y"] {
            assert!(!is_valid_name(bad), "{bad}");
        }
    }
}
