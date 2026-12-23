//! Version installs: fetch the signed registry index, download an archive,
//! verify it and unpack it into `versions/<tool>/<version>/`.
//!
//! Everything here is blocking I/O; the daemon runs it on the blocking pool.
//!
//! Safety rules:
//! - The index is used only after [`verify_index`] accepts its signature,
//!   expiry and serial. The highest accepted serial is stored so an attacker
//!   cannot serve an older, still-signed index later.
//! - An archive is unpacked only after its size and SHA-256 match the index.
//! - Zip entries must stay inside the target folder; links are refused.
//! - Work happens in a staging folder that is renamed into place at the end,
//!   so a failed or interrupted install never leaves a half-written version.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use javal_env_core::config::Config;
use javal_env_core::paths::Paths;
use javal_env_core::registry::{
    ArchiveFormat, Artifact, INDEX_FILE, Index, SIGNATURE_FILE, current_platform, is_valid_name,
    verify_index,
};
use javal_env_core::rpc::{AvailableResult, AvailableTool, InstallResult, InstalledVersion, code};
use javal_env_core::version::{Version, VersionRequest, installed_versions};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tracing::{info, warn};

/// Largest index or signature file we accept.
const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;
/// Cap on the unpacked size of one archive (zip bomb guard).
const MAX_UNPACKED_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Written into every installed version folder.
pub const INSTALL_RECORD: &str = ".javal-env-install.json";

#[derive(Debug, Error)]
pub enum InstallError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Registry(String),
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    Disabled(String),
    #[error("{0}")]
    PortInUse(String),
}

impl From<javal_env_core::plugin::PluginError> for InstallError {
    fn from(e: javal_env_core::plugin::PluginError) -> Self {
        Self::Invalid(e.0)
    }
}

impl InstallError {
    /// JSON-RPC error code for this failure.
    pub fn code(&self) -> i64 {
        match self {
            Self::Invalid(_) => code::INVALID_PARAMS,
            Self::NotFound(_) => code::NOT_FOUND,
            Self::Registry(_) => code::REGISTRY,
            Self::Failed(_) => code::INSTALL_FAILED,
            Self::Disabled(_) => code::MODULE_DISABLED,
            Self::PortInUse(_) => code::PORT_IN_USE,
        }
    }
}

type Result<T> = std::result::Result<T, InstallError>;

fn io_err(what: impl std::fmt::Display) -> impl FnOnce(io::Error) -> InstallError {
    move |e| InstallError::Failed(format!("{what}: {e}"))
}

/// What we remember about the registry between runs.
#[derive(Debug, Default, Serialize, Deserialize)]
struct RegistryState {
    /// Highest index serial accepted so far, per registry URL.
    #[serde(default)]
    serials: std::collections::BTreeMap<String, u64>,
}

/// Saved next to each installed version.
#[derive(Debug, Serialize, Deserialize)]
struct InstallRecord {
    tool: String,
    version: String,
    url: String,
    sha256: String,
    installed_at: u64,
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

pub(crate) fn load_config(paths: &Paths) -> Result<Config> {
    Config::load(&paths.config_file()).map_err(|e| InstallError::Invalid(e.to_string()))
}

fn check_tool(tool: &str) -> Result<()> {
    if is_valid_name(tool) {
        Ok(())
    } else {
        Err(InstallError::Invalid(format!("invalid tool name `{tool}`")))
    }
}

static REGISTRY_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A missing file means a first run. Anything else is an error: silently
/// starting from serial 0 would switch off rollback protection.
fn read_registry_state(path: &Path) -> Result<RegistryState> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
            InstallError::Registry(format!(
                "{} is damaged ({e}); delete it to trust the registry from scratch",
                path.display()
            ))
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(RegistryState::default()),
        Err(e) => Err(InstallError::Registry(format!(
            "reading {}: {e}",
            path.display()
        ))),
    }
}

/// Fetch and verify the registry index named by the config.
pub fn load_index(paths: &Paths) -> Result<(Index, String)> {
    let config = load_config(paths)?;
    let base = config.registry_url();
    let index = load_index_at(paths, &base, &config.trusted_keys())?;
    Ok((index, base))
}

/// The index a tool comes from: a plugin installed from a user-added source
/// gets its binaries from that source (signed by that source's key), every
/// other tool from the official registry.
pub fn load_index_for(paths: &Paths, tool: &str) -> Result<(Index, String)> {
    let config = load_config(paths)?;
    // Every installed plugin counts, loading or not: never fall back to the
    // official registry for a tool a third-party plugin names, since a tool
    // of the same name there may come from someone else.
    let sources = crate::plugins::third_party_sources_of_tool(paths, tool);
    match sources.as_slice() {
        [] => load_index(paths),
        [source] => {
            let Some(src) = config.plugin_sources.iter().find(|s| &s.base() == source) else {
                return Err(InstallError::NotFound(format!(
                    "{tool} comes from {source}, which is no longer a plugin source"
                )));
            };
            let base = src.base();
            let index = load_index_at(paths, &base, std::slice::from_ref(&src.key))?;
            Ok((index, base))
        }
        many => Err(InstallError::Invalid(format!(
            "plugins from several sources name the tool {tool} ({}); remove all but one",
            many.join(", ")
        ))),
    }
}

/// Fetch `index.json` under `base` and verify it with one of `keys`, with
/// rollback protection per URL.
pub fn load_index_at(paths: &Paths, base: &str, keys: &[String]) -> Result<Index> {
    let base = base.to_owned();
    let state_file = paths.data_dir().join("registry").join("state.json");
    let index_bytes = fetch_bytes(&format!("{base}{INDEX_FILE}"), MAX_INDEX_BYTES)?;
    let sig_bytes = fetch_bytes(&format!("{base}{SIGNATURE_FILE}"), MAX_INDEX_BYTES)?;
    // The downloads above run unlocked, so a slow source does not hold up
    // the others. Checking and storing the serial is one locked step, so
    // two requests cannot lower the stored serial by writing in the wrong
    // order.
    let _guard = REGISTRY_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut state = read_registry_state(&state_file)?;
    let min_serial = state.serials.get(&base).copied().unwrap_or(0);
    let index = verify_index(&index_bytes, &sig_bytes, keys, now_secs(), min_serial)
        .map_err(|e| InstallError::Registry(format!("registry {base}: {e}")))?;
    for why in &index.skipped {
        warn!(registry = %base, "left out a plugin entry: {why}");
    }

    if index.serial > min_serial {
        state.serials.insert(base.clone(), index.serial);
        let dir = state_file.parent().unwrap_or(paths.data_dir());
        fs::create_dir_all(dir).map_err(io_err(format!("creating {}", dir.display())))?;
        let text = serde_json::to_vec_pretty(&state)
            .map_err(|e| InstallError::Failed(format!("encoding registry state: {e}")))?;
        write_atomic(&state_file, &text)?;
    }
    Ok(index)
}

/// Versions the registry offers for this platform.
pub fn available(paths: &Paths, tool: Option<&str>) -> Result<AvailableResult> {
    if let Some(t) = tool {
        check_tool(t)?;
    }
    let (index, base) = match tool {
        Some(t) => load_index_for(paths, t)?,
        None => load_index(paths)?,
    };
    let platform = current_platform();
    let tools = index
        .tools
        .keys()
        .filter(|t| tool.is_none_or(|want| want == t.as_str()))
        .map(|t| AvailableTool {
            tool: t.clone(),
            versions: index.versions(t, &platform),
        })
        .filter(|t| !t.versions.is_empty())
        .collect();
    Ok(AvailableResult {
        platform,
        registry: base,
        serial: index.serial,
        tools,
    })
}

/// Installed versions, sorted by tool then highest version first.
pub fn installed(paths: &Paths, tool: Option<&str>) -> Result<Vec<InstalledVersion>> {
    let root = paths.versions_dir();
    let tools: Vec<String> = match tool {
        Some(t) => {
            check_tool(t)?;
            vec![t.to_owned()]
        }
        None => match fs::read_dir(&root) {
            Ok(entries) => {
                let mut names: Vec<String> = entries
                    .filter_map(|e| e.ok())
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .filter_map(|e| e.file_name().to_str().map(str::to_owned))
                    .filter(|n| is_valid_name(n))
                    .collect();
                names.sort();
                names
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(io_err(format!("reading {}", root.display()))(e)),
        },
    };
    let mut out = Vec::new();
    for t in tools {
        let mut versions: Vec<Version> = installed_versions(&root, &t)
            .map_err(io_err(format!("reading {}", root.join(&t).display())))?
            .iter()
            .filter(|v| is_valid_name(v))
            .filter_map(|v| Version::parse(v))
            .collect();
        versions.sort();
        for v in versions.into_iter().rev() {
            let version = v.to_string();
            out.push(InstalledVersion {
                path: root.join(&t).join(&version).display().to_string(),
                tool: t.clone(),
                version,
            });
        }
    }
    Ok(out)
}

/// Install the best registry match for `tool` and `request`.
pub fn install(paths: &Paths, tool: &str, request: Option<&str>) -> Result<InstallResult> {
    check_tool(tool)?;
    let req_text = request.unwrap_or("latest");
    let req = VersionRequest::parse(req_text)
        .ok_or_else(|| InstallError::Invalid(format!("invalid version `{req_text}`")))?;
    crate::modules::require_enabled(paths, tool)?;
    let (index, base) = load_index_for(paths, tool)?;
    let platform = current_platform();
    let (entry, artifact) = index.find(tool, &req, &platform).ok_or_else(|| {
        InstallError::NotFound(format!(
            "no {tool} {req_text} for {platform} in the registry"
        ))
    })?;
    let version = entry.version.clone();
    let target = paths.versions_dir().join(tool).join(&version);
    let installed = InstalledVersion {
        tool: tool.to_owned(),
        version: version.clone(),
        path: target.display().to_string(),
    };
    if target.is_dir() {
        return Ok(InstallResult {
            installed,
            downloaded: false,
        });
    }

    info!(%tool, %version, url = artifact.url, "installing");
    let tmp_root = paths.data_dir().join("tmp");
    fs::create_dir_all(&tmp_root).map_err(io_err(format!("creating {}", tmp_root.display())))?;
    let staging = tempfile::Builder::new()
        .prefix("install-")
        .tempdir_in(&tmp_root)
        .map_err(io_err(format!(
            "creating a folder in {}",
            tmp_root.display()
        )))?;

    let unpacked = staging.path().join("unpacked");
    let archive = staging.path().join("archive");
    let url = fetch(&base, artifact, &archive, &unpacked, &[tool, &version])?;
    let record = InstallRecord {
        tool: tool.to_owned(),
        version: version.clone(),
        url,
        sha256: artifact.sha256.clone(),
        installed_at: now_secs(),
    };
    let text = serde_json::to_vec_pretty(&record)
        .map_err(|e| InstallError::Failed(format!("encoding install record: {e}")))?;
    fs::write(unpacked.join(INSTALL_RECORD), text)
        .map_err(io_err(format!("writing {INSTALL_RECORD}")))?;

    let parent = paths.versions_dir().join(tool);
    fs::create_dir_all(&parent).map_err(io_err(format!("creating {}", parent.display())))?;
    fs::rename(&unpacked, &target).map_err(io_err(format!(
        "moving {} into {}",
        unpacked.display(),
        target.display()
    )))?;
    info!(%tool, %version, path = %target.display(), "installed");
    Ok(InstallResult {
        installed,
        downloaded: true,
    })
}

/// Download `artifact` to the file `archive`, check it and unpack it into the
/// folder `dest`, which may exist if it is empty. Returns where it came from.
fn fetch(
    base: &str,
    artifact: &Artifact,
    archive: &Path,
    dest: &Path,
    wrapper_hints: &[&str],
) -> Result<String> {
    if artifact.format == ArchiveFormat::Unknown {
        return Err(InstallError::Failed(format!(
            "{} is packed in a way this version of Javal Env does not know; update Javal Env",
            artifact.url
        )));
    }
    let url = download(base, artifact, archive)?;
    if artifact.format != ArchiveFormat::File {
        extract_zip(archive, dest, artifact.root.as_deref(), wrapper_hints)?;
        return Ok(url);
    }
    let name = artifact
        .file_name()
        .ok_or_else(|| InstallError::Failed(format!("{url} does not end in a file name")))?;
    let file = dest.join(name);
    fs::create_dir_all(dest)
        .and_then(|()| fs::rename(archive, &file))
        .map_err(io_err(format!("writing {}", file.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755))
            .map_err(io_err(format!("changing {}", file.display())))?;
    }
    Ok(url)
}

/// Unpack the newest `tool` of the official registry into the empty folder
/// `dest`: the start of the user's own project, not an installed version.
pub fn unpack_newest(paths: &Paths, tool: &str, dest: &Path) -> Result<()> {
    let (index, base) = load_index(paths)?;
    let (entry, artifact) = index
        .find(tool, &VersionRequest::Latest, &current_platform())
        .ok_or_else(|| InstallError::NotFound(format!("no {tool} in the registry")))?;
    info!(%tool, version = %entry.version, url = artifact.url, "downloading for a new project");
    let tmp_root = paths.data_dir().join("tmp");
    fs::create_dir_all(&tmp_root).map_err(io_err(format!("creating {}", tmp_root.display())))?;
    let staging = tempfile::Builder::new()
        .prefix("install-")
        .tempdir_in(&tmp_root)
        .map_err(io_err(format!(
            "creating a folder in {}",
            tmp_root.display()
        )))?;
    let archive = staging.path().join("archive");
    fetch(&base, artifact, &archive, dest, &[tool, &entry.version]).map(|_| ())
}

/// Delete an installed version.
pub fn remove(paths: &Paths, tool: &str, version: &str) -> Result<()> {
    check_tool(tool)?;
    if !is_valid_name(version) {
        return Err(InstallError::Invalid(format!(
            "invalid version `{version}`"
        )));
    }
    let target = paths.versions_dir().join(tool).join(version);
    if !target.is_dir() {
        return Err(InstallError::NotFound(format!(
            "{tool} {version} is not installed"
        )));
    }
    // Move aside first so the version disappears at once, then delete.
    let tmp_root = paths.data_dir().join("tmp");
    fs::create_dir_all(&tmp_root).map_err(io_err(format!("creating {}", tmp_root.display())))?;
    let trash = tmp_root.join(format!(
        "remove-{tool}-{version}-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ));
    fs::rename(&target, &trash).map_err(io_err(format!(
        "removing {} (is it in use?)",
        target.display()
    )))?;
    // The version is gone once the rename succeeded. A file still locked
    // (antivirus, a running process) is cleaned up by the next sweep.
    if let Err(e) = fs::remove_dir_all(&trash) {
        warn!(path = %trash.display(), error = %e, "could not delete removed version yet");
    }
    info!(%tool, %version, "removed");
    Ok(())
}

/// Delete leftovers of interrupted installs and removals. Called at daemon
/// start, before any install can run.
pub fn sweep_tmp(paths: &Paths) {
    let tmp_root = paths.data_dir().join("tmp");
    let Ok(entries) = fs::read_dir(&tmp_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let result =
            if (name.starts_with("install-") || name.starts_with("remove-")) && kind.is_dir() {
                fs::remove_dir_all(entry.path())
            } else if name.starts_with("old-shim-") && kind.is_file() {
                fs::remove_file(entry.path())
            } else {
                continue;
            };
        if let Err(e) = result {
            warn!(path = %entry.path().display(), error = %e, "could not delete leftover");
        }
    }
}

/// Download `artifact` of the registry at `base` into `dest` from the first
/// place that has the bytes the index lists. Returns that place; the error
/// is the one of `url` itself.
pub fn download(base: &str, artifact: &Artifact, dest: &Path) -> Result<String> {
    let mut first = None;
    for url in std::iter::once(&artifact.url).chain(&artifact.mirrors) {
        let url = if url.contains("://") {
            url.clone()
        } else {
            format!("{base}{url}")
        };
        match download_verified(&url, artifact, dest) {
            Ok(()) => return Ok(url),
            Err(e) => {
                warn!(%url, error = %e, "download failed");
                first.get_or_insert(e);
            }
        }
    }
    Err(first.unwrap_or_else(|| InstallError::Failed(format!("{} has no address", artifact.url))))
}

/// `file://` URLs map to local paths (mirrors and tests); everything else goes
/// over HTTPS.
fn open_url(url: &str, limit: u64) -> Result<Box<dyn Read>> {
    if let Some(path) = file_url_path(url) {
        let path = path?;
        let file = File::open(&path).map_err(io_err(format!("opening {}", path.display())))?;
        return Ok(Box::new(file.take(limit)));
    }
    if !url.starts_with("https://") {
        return Err(InstallError::Invalid(format!(
            "refusing `{url}`: only https:// and file:// are allowed"
        )));
    }
    let resp = agent()
        .get(url)
        .call()
        .map_err(|e| InstallError::Failed(format!("downloading {url}: {e}")))?;
    Ok(Box::new(
        resp.into_body().into_with_config().limit(limit).reader(),
    ))
}

fn agent() -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    ureq::Agent::config_builder()
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::NativeTls)
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        // A stalled server must not hold the install lock forever.
        .timeout_per_read(Some(Duration::from_secs(60)))
        .user_agent(format!("javal-env/{}", javal_env_core::VERSION))
        .build()
        .into()
}

/// Map a `file://` URL to a path: `file:///C:/x` → `C:/x`, `file:///srv/x` →
/// `/srv/x`, `file://localhost/...` is local, `file://host/share/...` is a UNC
/// path on Windows. `%XX` escapes are decoded. `None` for other schemes;
/// `Some(Err)` for file URLs that cannot be used.
pub(crate) fn file_url_path(url: &str) -> Option<Result<PathBuf>> {
    let rest = url.strip_prefix("file://")?;
    Some(
        parse_file_url(rest)
            .ok_or_else(|| InstallError::Invalid(format!("`{url}` is not a usable file:// URL"))),
    )
}

fn parse_file_url(rest: &str) -> Option<PathBuf> {
    let split = rest.find('/')?;
    let (host, path) = rest.split_at(split);
    let path = percent_decode(path)?;
    if path.contains('\0') {
        return None;
    }
    let local = host.is_empty() || host.eq_ignore_ascii_case("localhost");
    if !local {
        return if cfg!(windows) {
            Some(PathBuf::from(format!(
                r"\\{host}{}",
                path.replace('/', "\\")
            )))
        } else {
            None
        };
    }
    let b = path.as_bytes();
    if b.len() > 2 && b[2] == b':' && b[1].is_ascii_alphabetic() {
        return Some(PathBuf::from(&path[1..]));
    }
    Some(PathBuf::from(path))
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub fn fetch_bytes(url: &str, limit: u64) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut reader = open_url(url, limit + 1).map_err(|e| match e {
        InstallError::Failed(msg) => InstallError::Registry(msg),
        other => other,
    })?;
    reader
        .read_to_end(&mut out)
        .map_err(|e| InstallError::Registry(format!("reading {url}: {e}")))?;
    if out.len() as u64 > limit {
        return Err(InstallError::Registry(format!(
            "{url} is larger than {limit} bytes"
        )));
    }
    Ok(out)
}

/// Stream `url` into `dest`, checking size and SHA-256 against the index.
fn download_verified(url: &str, artifact: &Artifact, dest: &Path) -> Result<()> {
    let mut reader = open_url(url, artifact.size + 1)?;
    let mut file = File::create(dest).map_err(io_err(format!("creating {}", dest.display())))?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| InstallError::Failed(format!("downloading {url}: {e}")))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > artifact.size {
            return Err(InstallError::Failed(format!(
                "{url} is larger than the {} bytes the registry lists",
                artifact.size
            )));
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])
            .map_err(io_err(format!("writing {}", dest.display())))?;
    }
    file.sync_all()
        .map_err(io_err(format!("writing {}", dest.display())))?;
    if total != artifact.size {
        return Err(InstallError::Failed(format!(
            "{url}: got {total} bytes, registry lists {}",
            artifact.size
        )));
    }
    let got = hex::encode(hasher.finalize());
    if got != artifact.sha256 {
        return Err(InstallError::Failed(format!(
            "{url}: SHA-256 mismatch (got {got}, registry lists {})",
            artifact.sha256
        )));
    }
    Ok(())
}

/// Unpack `archive` into `dest`. With `root`, only what that top folder holds
/// lands there. Otherwise, if every entry sits under one top folder whose
/// name contains one of `wrapper_hints` (the tool or version), that folder
/// is stripped so `php-8.3.14-win/php.exe` lands at `dest/php.exe`,
/// while an archive of only `bin/...` keeps its layout.
pub fn extract_zip(
    archive: &Path,
    dest: &Path,
    root: Option<&str>,
    wrapper_hints: &[&str],
) -> Result<()> {
    let file = File::open(archive).map_err(io_err(format!("opening {}", archive.display())))?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| InstallError::Failed(format!("reading {}: {e}", archive.display())))?;
    let zip_err = |e: zip::result::ZipError| {
        InstallError::Failed(format!("reading {}: {e}", archive.display()))
    };

    // Collect safe relative paths first.
    let mut names = Vec::with_capacity(zip.len());
    for i in 0..zip.len() {
        let entry = zip.by_index(i).map_err(zip_err)?;
        let shown = entry
            .name()
            .map(|n| n.into_owned())
            .unwrap_or_else(|_| format!("#{i}"));
        if entry.is_symlink() {
            return Err(InstallError::Failed(format!(
                "archive entry `{}` is a link; links are not allowed",
                shown
            )));
        }
        let Some(path) = entry.enclosed_name() else {
            return Err(InstallError::Failed(format!(
                "archive entry `{}` escapes the install folder",
                shown
            )));
        };
        if path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(InstallError::Failed(format!(
                "archive entry `{}` has an unsafe path",
                shown
            )));
        }
        names.push((path, entry.is_dir()));
    }
    let strip = match root {
        Some(root) => {
            // Files below it, not just an entry of that name.
            let holds_files = names.iter().any(|(path, is_dir)| {
                !is_dir && path.starts_with(root) && path.components().count() > 1
            });
            if !holds_files {
                return Err(InstallError::Failed(format!(
                    "{} has no files in a folder `{root}`",
                    archive.display()
                )));
            }
            Some(PathBuf::from(root))
        }
        None => common_root(&names).filter(|root| {
            let name = root.to_string_lossy().to_ascii_lowercase();
            wrapper_hints
                .iter()
                .any(|h| !h.is_empty() && name.contains(&h.to_ascii_lowercase()))
        }),
    };

    fs::create_dir_all(dest).map_err(io_err(format!("creating {}", dest.display())))?;
    let mut unpacked: u64 = 0;
    for (i, (path, is_dir)) in names.iter().enumerate() {
        let rel = match &strip {
            Some(root) => match path.strip_prefix(root) {
                Ok(rel) => rel,
                // Beside the folder that was asked for.
                Err(_) => continue,
            },
            None => path.as_path(),
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let out = dest.join(rel);
        if *is_dir {
            fs::create_dir_all(&out).map_err(io_err(format!("creating {}", out.display())))?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(io_err(format!("creating {}", parent.display())))?;
        }
        let mut entry = zip.by_index(i).map_err(zip_err)?;
        let mut target =
            File::create(&out).map_err(io_err(format!("creating {}", out.display())))?;
        let room = MAX_UNPACKED_BYTES.saturating_sub(unpacked);
        let copied = io::copy(&mut (&mut entry).take(room + 1), &mut target)
            .map_err(io_err(format!("unpacking {}", out.display())))?;
        unpacked += copied;
        if unpacked > MAX_UNPACKED_BYTES {
            return Err(InstallError::Failed(format!(
                "{} unpacks to more than {MAX_UNPACKED_BYTES} bytes",
                archive.display()
            )));
        }
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            // Keep the executable bits, drop setuid/setgid/sticky and
            // group/world write.
            let mode = mode & 0o755;
            fs::set_permissions(&out, fs::Permissions::from_mode(mode | 0o600))
                .map_err(io_err(format!("setting permissions on {}", out.display())))?;
        }
    }
    Ok(())
}

/// The single top-level folder shared by every entry, if there is one.
fn common_root(names: &[(PathBuf, bool)]) -> Option<PathBuf> {
    let mut root: Option<&std::ffi::OsStr> = None;
    for (path, is_dir) in names {
        let mut comps = path.components();
        let first = comps.next()?.as_os_str();
        // A file at top level means there is no wrapping folder.
        if comps.next().is_none() && !is_dir {
            return None;
        }
        match root {
            None => root = Some(first),
            Some(r) if r == first => {}
            Some(_) => return None,
        }
    }
    root.map(PathBuf::from)
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .map_err(io_err(format!("creating a file in {}", dir.display())))?;
    tmp.write_all(bytes)
        .and_then(|()| tmp.as_file().sync_all())
        .map_err(io_err(format!("writing {}", path.display())))?;
    tmp.persist(path)
        .map_err(|e| InstallError::Failed(format!("writing {}: {}", path.display(), e.error)))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zip_with(entries: &[(&str, &[u8])]) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().expect("tmp");
        let mut w = zip::ZipWriter::new(file.reopen().expect("reopen"));
        for (name, data) in entries {
            if name.ends_with('/') {
                w.add_directory(*name, zip::write::SimpleFileOptions::default())
                    .expect("dir");
            } else {
                w.start_file(*name, zip::write::SimpleFileOptions::default())
                    .expect("start");
                w.write_all(data).expect("write");
            }
        }
        w.finish().expect("finish");
        file
    }

    #[test]
    fn strips_single_root_folder() {
        let z = zip_with(&[
            ("php-8.3/", b""),
            ("php-8.3/php.exe", b"bin"),
            ("php-8.3/ext/a.dll", b"ext"),
        ]);
        let out = tempfile::tempdir().expect("tmp");
        extract_zip(z.path(), out.path(), None, &["php", "8.3.14"]).expect("extract");
        assert_eq!(fs::read(out.path().join("php.exe")).expect("read"), b"bin");
        assert!(out.path().join("ext/a.dll").is_file());
    }

    #[test]
    fn takes_only_the_given_root() {
        // Apache Lounge puts notes beside the folder with the server.
        let z = zip_with(&[
            ("ReadMe.txt", b"notes"),
            ("Apache24/bin/httpd.exe", b"bin"),
            ("Apache24/README.txt", b"readme"),
        ]);
        let out = tempfile::tempdir().expect("tmp");
        extract_zip(z.path(), out.path(), Some("Apache24"), &["apache"]).expect("extract");
        assert!(out.path().join("bin/httpd.exe").is_file());
        assert_eq!(
            fs::read(out.path().join("README.txt")).expect("read"),
            b"readme"
        );
        assert!(!out.path().join("ReadMe.txt").exists() || cfg!(windows));
        for missing in ["Apache25", "ReadMe.txt"] {
            let err = extract_zip(z.path(), &out.path().join("v"), Some(missing), &[])
                .expect_err("must fail");
            assert!(err.to_string().contains("no files in a folder"), "{err}");
        }
    }

    #[test]
    fn keeps_layout_without_single_root() {
        let z = zip_with(&[("php.exe", b"bin"), ("ext/a.dll", b"ext")]);
        let out = tempfile::tempdir().expect("tmp");
        extract_zip(z.path(), out.path(), None, &["php"]).expect("extract");
        assert!(out.path().join("php.exe").is_file());
        assert!(out.path().join("ext/a.dll").is_file());
    }

    #[test]
    fn keeps_non_wrapper_top_folder() {
        let z = zip_with(&[("bin/mysqld.exe", b"d"), ("bin/mysql.exe", b"c")]);
        let out = tempfile::tempdir().expect("tmp");
        extract_zip(z.path(), out.path(), None, &["mysql", "8.4.3"]).expect("extract");
        assert!(out.path().join("bin/mysqld.exe").is_file());
    }

    #[test]
    fn refuses_path_traversal() {
        let z = zip_with(&[("../evil.txt", b"x")]);
        let out = tempfile::tempdir().expect("tmp");
        let err = extract_zip(z.path(), &out.path().join("v"), None, &[]).expect_err("must fail");
        assert!(err.to_string().contains("escapes"), "{err}");
        assert!(!out.path().join("evil.txt").exists());
    }

    #[test]
    fn file_urls() {
        let ok = |u: &str| file_url_path(u).expect("file url").expect("usable");
        assert_eq!(
            ok("file:///tmp/reg/index.json"),
            PathBuf::from("/tmp/reg/index.json")
        );
        assert_eq!(
            ok("file:///C:/My%20Mirror/index.json"),
            PathBuf::from("C:/My Mirror/index.json")
        );
        assert_eq!(ok("file://localhost/srv/reg/"), PathBuf::from("/srv/reg/"));
        assert!(file_url_path("file:///bad%zz").expect("file url").is_err());
        assert!(file_url_path("https://x").is_none());
        #[cfg(unix)]
        assert!(
            file_url_path("file://server/share/")
                .expect("file url")
                .is_err()
        );
        #[cfg(windows)]
        assert_eq!(
            ok("file://server/share/reg/"),
            PathBuf::from(r"\\server\share\reg\")
        );
    }

    #[test]
    fn damaged_registry_state_is_an_error_not_a_reset() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("state.json");
        assert!(
            read_registry_state(&path)
                .expect("missing is fine")
                .serials
                .is_empty()
        );
        fs::write(&path, b"{ truncated").expect("write");
        let err = read_registry_state(&path).expect_err("damaged");
        assert_eq!(err.code(), code::REGISTRY);
    }

    #[test]
    fn sweep_removes_only_leftovers() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let tmp = paths.data_dir().join("tmp");
        for d in ["install-abc", "remove-php-1", "keep"] {
            fs::create_dir_all(tmp.join(d).join("x")).expect("mkdir");
        }
        fs::write(tmp.join("old-shim-1-php"), b"x").expect("write");
        sweep_tmp(&paths);
        assert!(!tmp.join("old-shim-1-php").exists());
        assert!(!tmp.join("install-abc").exists());
        assert!(!tmp.join("remove-php-1").exists());
        assert!(tmp.join("keep").exists());
    }

    #[test]
    fn plain_http_is_refused() {
        let err = open_url("http://example.test/a.zip", 10)
            .err()
            .expect("refused");
        assert_eq!(err.code(), code::INVALID_PARAMS);
    }
}
