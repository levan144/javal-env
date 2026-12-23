//! Local HTTPS: a per-user certificate authority and one certificate per site.
//!
//! - The CA lives in `<data>/tls/ca.crt` + `ca.key` and is valid for 10 years.
//!   Its name constraints allow only `.test` and `.localhost` names, so even a
//!   stolen CA key cannot sign a certificate for a real website.
//! - Site certificates (`<data>/tls/sites/<site>.crt` + `.key`) cover the
//!   site's domain for 397 days. They are reissued when
//!   missing, within 30 days of expiry, after a domain change or when the CA
//!   changed. `default.crt` (for `localhost`) backs Nginx's default HTTPS
//!   server.
//! - Damaged CA files are never replaced silently: the user may trust that CA,
//!   so HTTPS stays off with an error until they remove the folder.
//! - Trusting the CA is an explicit step (`jve tls trust`). On Windows it goes
//!   into the current user's Root store through `certutil`, which shows the
//!   Windows confirmation dialog; nothing here needs admin rights.
//!
//! Small JSON files next to each certificate record what it was issued for,
//! so no X.509 parsing is needed to decide whether to reissue.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use javal_env_core::paths::Paths;
use javal_env_core::rpc::TlsStatus;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose,
    GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose, NameConstraints, SerialNumber,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::installer::InstallError;

type Result<T> = std::result::Result<T, InstallError>;

const DAY: u64 = 24 * 60 * 60;
const CA_DAYS: u64 = 3650;
/// Browsers refuse leaf certificates valid for longer than 398 days.
const SITE_DAYS: u64 = 397;
/// Reissue (or recreate the CA) when this close to expiry.
const RENEW_DAYS: u64 = 30;
/// DNS names the CA may sign for (RFC 5280: the name and every subdomain).
pub const PERMITTED: &[&str] = &["test", "localhost"];
/// Name served by Nginx's default HTTPS server.
const DEFAULT_DOMAIN: &str = "localhost";

/// One render at a time, so two callers never create two CAs.
static LOCK: Mutex<()> = Mutex::new(());

fn fail(what: &Path) -> impl Fn(std::io::Error) -> InstallError + '_ {
    move |e| InstallError::Failed(format!("{}: {e}", what.display()))
}

fn rc(what: &str) -> impl Fn(rcgen::Error) -> InstallError + '_ {
    move |e| InstallError::Failed(format!("{what}: {e}"))
}

pub fn tls_dir(paths: &Paths) -> PathBuf {
    paths.data_dir().join("tls")
}

pub fn ca_cert_path(paths: &Paths) -> PathBuf {
    tls_dir(paths).join("ca.crt")
}

fn sites_dir(paths: &Paths) -> PathBuf {
    tls_dir(paths).join("sites")
}

/// Certificate and key files of site `name`.
pub fn cert_files(paths: &Paths, name: &str) -> (PathBuf, PathBuf) {
    let dir = sites_dir(paths);
    (
        dir.join(format!("{name}.crt")),
        dir.join(format!("{name}.key")),
    )
}

/// Certificate and key of Nginx's default HTTPS server (`localhost`).
pub fn default_cert_files(paths: &Paths) -> (PathBuf, PathBuf) {
    let dir = tls_dir(paths);
    (dir.join("default.crt"), dir.join("default.key"))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn to_time(secs: u64) -> Result<OffsetDateTime> {
    let secs = i64::try_from(secs).map_err(|_| InstallError::Failed("time out of range".into()))?;
    OffsetDateTime::from_unix_timestamp(secs)
        .map_err(|e| InstallError::Failed(format!("time out of range: {e}")))
}

fn random_serial() -> Result<Vec<u8>> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|e| InstallError::Failed(format!("no randomness for a serial number: {e}")))?;
    // Positive, non-zero first byte: a clean 16-byte DER integer.
    bytes[0] = (bytes[0] & 0x7f) | 0x40;
    Ok(bytes.to_vec())
}

/// What the CA files hold; enough to rebuild the issuer without parsing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CaRecord {
    common_name: String,
    serial: String,
    fingerprint: String,
    not_after: u64,
    /// Serials of CAs this one replaced, so `untrust` can still remove
    /// them from the trust store.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    previous_serials: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CertRecord {
    domain: String,
    ca_fingerprint: String,
    not_after: u64,
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Write via a temporary file and rename, so readers never see half a file.
/// `private` files are created owner-only on Unix; on Windows the data
/// folder under `%LOCALAPPDATA%` is already private to the user.
pub(crate) fn write_atomic(path: &Path, data: &[u8], private: bool) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| InstallError::Failed(format!("{} has no folder", path.display())))?;
    fs::create_dir_all(dir).map_err(fail(dir))?;
    let tmp = dir.join(format!(
        ".{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    ));
    // A stale temp file could carry wider permissions; start fresh.
    let _ = fs::remove_file(&tmp);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut f = opts.open(&tmp).map_err(fail(&tmp))?;
    f.write_all(data).map_err(fail(&tmp))?;
    f.sync_all().map_err(fail(&tmp))?;
    drop(f);
    fs::rename(&tmp, path).map_err(fail(path))
}

fn ca_name(common_name: &str) -> DistinguishedName {
    let mut dn = DistinguishedName::new();
    dn.push(DnType::OrganizationName, "Javal Env");
    dn.push(DnType::CommonName, common_name);
    dn
}

/// CA parameters. The issuer is rebuilt from these, so they must stay the
/// same for a given record (name, key usages, key id method).
fn ca_params(common_name: &str) -> CertificateParams {
    let mut p = CertificateParams::default();
    p.distinguished_name = ca_name(common_name);
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.name_constraints = Some(NameConstraints {
        permitted_subtrees: PERMITTED
            .iter()
            .map(|d| GeneralSubtree::DnsName((*d).to_owned()))
            .collect(),
        excluded_subtrees: Vec::new(),
    });
    p
}

/// The loaded CA: key plus the record it was written with.
struct Ca {
    key: KeyPair,
    record: CaRecord,
}

impl Ca {
    fn issuer(&self) -> Issuer<'static, &KeyPair> {
        Issuer::new(ca_params(&self.record.common_name), &self.key)
    }
}

const CA_FILES: [&str; 3] = ["ca.json", "ca.key", "ca.crt"];

/// The CA, `None` when none was created yet. Damaged or partial files are
/// an error, never silently replaced: the user may trust that CA.
fn load_ca(paths: &Paths) -> Result<Option<Ca>> {
    let dir = tls_dir(paths);
    if CA_FILES.iter().all(|f| !dir.join(f).exists()) {
        return Ok(None);
    }
    let damaged = || {
        InstallError::Failed(format!(
            "the local CA files in {} are damaged; to start over, remove the old CA with \
             `jve tls untrust` (or Windows' certificate manager), delete that folder and run \
             `jve tls trust`",
            dir.display()
        ))
    };
    let record: CaRecord = read_json(&dir.join("ca.json")).ok_or_else(damaged)?;
    if !dir.join("ca.crt").is_file() {
        return Err(damaged());
    }
    let pem = fs::read_to_string(dir.join("ca.key")).map_err(|_| damaged())?;
    let key = KeyPair::from_pem(&pem).map_err(|_| damaged())?;
    Ok(Some(Ca { key, record }))
}

fn create_ca(paths: &Paths, previous_serials: Vec<String>) -> Result<Ca> {
    let dir = tls_dir(paths);
    let serial = random_serial()?;
    let common_name = format!("Javal Env Local CA {}", hex::encode(&serial[..4]));
    let mut p = ca_params(&common_name);
    let start = now().saturating_sub(DAY);
    let not_after = start + CA_DAYS * DAY;
    p.not_before = to_time(start)?;
    p.not_after = to_time(not_after)?;
    p.serial_number = Some(SerialNumber::from_slice(&serial));
    let key = KeyPair::generate().map_err(rc("creating the CA key"))?;
    let cert = p.self_signed(&key).map_err(rc("creating the CA"))?;
    let record = CaRecord {
        common_name,
        serial: hex::encode(&serial),
        fingerprint: hex::encode(Sha256::digest(cert.der())),
        not_after,
        previous_serials,
    };
    // The record goes last: until it is written the files count as damaged,
    // so an interrupted write is never mistaken for a working CA.
    remove_if_present(&dir.join("ca.json"))?;
    write_atomic(&dir.join("ca.key"), key.serialize_pem().as_bytes(), true)?;
    write_atomic(&dir.join("ca.crt"), cert.pem().as_bytes(), false)?;
    let json =
        serde_json::to_vec_pretty(&record).map_err(|e| InstallError::Failed(e.to_string()))?;
    write_atomic(&dir.join("ca.json"), &json, false)?;
    tracing::info!(fingerprint = %record.fingerprint, "created the local certificate authority");
    Ok(Ca { key, record })
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(fail(path)(e)),
        _ => Ok(()),
    }
}

/// The CA, created (or replaced, when it is close to expiry) if needed.
/// The flag says it was replaced: browsers do not trust the new one yet.
fn ensure_ca(paths: &Paths) -> Result<(Ca, bool)> {
    match load_ca(paths)? {
        Some(ca) if ca.record.not_after > now() + RENEW_DAYS * DAY => Ok((ca, false)),
        Some(old) => {
            let mut previous = old.record.previous_serials;
            previous.push(old.record.serial);
            Ok((create_ca(paths, previous)?, true))
        }
        None => Ok((create_ca(paths, Vec::new())?, false)),
    }
}

/// Said once, when an expiring CA is replaced.
pub const RENEWED: &str = "the local certificate authority was renewed because the old one was \
                           about to expire; run `jve tls trust` so browsers trust the new one";

/// Issue (or keep) the certificate in `files` for `domain`.
fn ensure_cert(paths: &Paths, ca: &Ca, files: (PathBuf, PathBuf), domain: &str) -> Result<()> {
    let (crt, key_path) = files;
    let meta = crt.with_extension("json");
    if let Some(r) = read_json::<CertRecord>(&meta)
        && r.domain == domain
        && r.ca_fingerprint == ca.record.fingerprint
        && r.not_after > now() + RENEW_DAYS * DAY
        && crt.is_file()
        && key_path.is_file()
    {
        return Ok(());
    }
    let mut p = CertificateParams::new(vec![domain.to_owned()]).map_err(rc("certificate names"))?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, domain);
    p.distinguished_name = dn;
    p.is_ca = IsCa::ExplicitNoCa;
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    p.use_authority_key_identifier_extension = true;
    let start = now().saturating_sub(DAY);
    let not_after = start + SITE_DAYS * DAY;
    p.not_before = to_time(start)?;
    p.not_after = to_time(not_after)?;
    p.serial_number = Some(SerialNumber::from_slice(&random_serial()?));
    let key = KeyPair::generate().map_err(rc("creating a site key"))?;
    let cert = p
        .signed_by(&key, &ca.issuer())
        .map_err(rc("signing a site certificate"))?;
    // Chain: leaf then CA, so clients that only trust the CA can build it.
    let ca_pem = fs::read_to_string(ca_cert_path(paths)).map_err(fail(&ca_cert_path(paths)))?;
    // Record first out, last in: a half-written pair is reissued next time.
    remove_if_present(&meta)?;
    write_atomic(&key_path, key.serialize_pem().as_bytes(), true)?;
    write_atomic(&crt, format!("{}{ca_pem}", cert.pem()).as_bytes(), false)?;
    let record = CertRecord {
        domain: domain.to_owned(),
        ca_fingerprint: ca.record.fingerprint.clone(),
        not_after,
    };
    let json =
        serde_json::to_vec_pretty(&record).map_err(|e| InstallError::Failed(e.to_string()))?;
    write_atomic(&meta, &json, false)?;
    tracing::info!(%domain, "issued a certificate");
    Ok(())
}

/// Make sure the CA, the default `localhost` certificate and one
/// certificate per `(site, domain)` exist and are current. Certificates of
/// sites not in the list are deleted. Returns warnings ([`RENEWED`]).
pub fn ensure(paths: &Paths, sites: &[(String, String)]) -> Result<Vec<String>> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (ca, renewed) = ensure_ca(paths)?;
    ensure_cert(paths, &ca, default_cert_files(paths), DEFAULT_DOMAIN)?;
    for (name, domain) in sites {
        ensure_cert(paths, &ca, cert_files(paths, name), domain)?;
    }
    let dir = sites_dir(paths);
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if !sites.iter().any(|(n, _)| n == stem) {
                let _ = fs::remove_file(&path);
            }
        }
    }
    Ok(if renewed {
        tracing::warn!("{RENEWED}");
        vec![RENEWED.to_owned()]
    } else {
        Vec::new()
    })
}

/// Where the CA is and whether it is trusted. Never creates anything.
pub fn status(paths: &Paths) -> TlsStatus {
    let ca_cert = ca_cert_path(paths);
    let (record, problem) = match load_ca(paths) {
        Ok(ca) => (ca.map(|ca| ca.record), None),
        Err(e) => (None, Some(e.to_string())),
    };
    let trusted = record.as_ref().and_then(|r| trust::is_trusted(&r.serial));
    TlsStatus {
        ca_cert: ca_cert.display().to_string(),
        exists: record.is_some() || problem.is_some(),
        fingerprint: record.as_ref().map(|r| r.fingerprint.clone()),
        expires: record.as_ref().map(|r| r.not_after),
        trusted,
        permitted: PERMITTED.iter().map(|d| format!(".{d}")).collect(),
        warnings: problem.into_iter().collect(),
    }
}

/// Add the CA (created if missing) to the user's trust store.
pub fn trust(paths: &Paths) -> Result<TlsStatus> {
    let record = {
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        ensure_ca(paths)?.0.record
    };
    trust::add(&ca_cert_path(paths), &record.serial)?;
    Ok(status(paths))
}

/// Remove the CA from the user's trust store. The files stay.
pub fn untrust(paths: &Paths) -> Result<TlsStatus> {
    let record = load_ca(paths)?
        .ok_or_else(|| InstallError::NotFound("there is no local CA yet".into()))?
        .record;
    // Also older CAs this one replaced; any of them may be the trusted one.
    for serial in std::iter::once(&record.serial).chain(&record.previous_serials) {
        if trust::is_trusted(serial) != Some(false) {
            trust::remove(serial)?;
        }
    }
    Ok(status(paths))
}

#[cfg(windows)]
mod trust {
    //! The current user's Root store, through `certutil` (ships with Windows).
    //! Adding or removing a root shows Windows' own confirmation dialog.

    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use crate::installer::InstallError;

    fn certutil() -> PathBuf {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        PathBuf::from(root).join("System32").join("certutil.exe")
    }

    fn run(args: &[&std::ffi::OsStr]) -> Result<std::process::Output, InstallError> {
        use std::os::windows::process::CommandExt;
        // The daemon has no console; without this a console window flashes.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        Command::new(certutil())
            .args(args)
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| InstallError::Failed(format!("running certutil: {e}")))
    }

    /// `serial` is lowercase hex from our own record, never user input.
    pub fn is_trusted(serial: &str) -> Option<bool> {
        let out = run(&[
            "-user".as_ref(),
            "-store".as_ref(),
            "Root".as_ref(),
            serial.as_ref(),
        ])
        .ok()?;
        Some(out.status.success())
    }

    pub fn add(ca: &Path, _serial: &str) -> Result<(), InstallError> {
        let out = run(&[
            "-user".as_ref(),
            "-addstore".as_ref(),
            "-f".as_ref(),
            "Root".as_ref(),
            ca.as_os_str(),
        ])?;
        if out.status.success() {
            Ok(())
        } else {
            Err(InstallError::Failed(
                "Windows did not add the certificate (was the dialog cancelled?)".into(),
            ))
        }
    }

    pub fn remove(serial: &str) -> Result<(), InstallError> {
        let out = run(&[
            "-user".as_ref(),
            "-delstore".as_ref(),
            "Root".as_ref(),
            serial.as_ref(),
        ])?;
        if out.status.success() {
            Ok(())
        } else {
            Err(InstallError::Failed(
                "Windows did not remove the certificate (was the dialog cancelled?)".into(),
            ))
        }
    }
}

#[cfg(not(windows))]
mod trust {
    //! No automatic trust yet outside Windows: say where the file is.

    use std::path::Path;

    use crate::installer::InstallError;

    pub fn is_trusted(_serial: &str) -> Option<bool> {
        None
    }

    pub fn add(ca: &Path, _serial: &str) -> Result<(), InstallError> {
        Err(InstallError::Failed(format!(
            "automatic trust is Windows only for now; add {} to your system or browser trust store",
            ca.display()
        )))
    }

    pub fn remove(_serial: &str) -> Result<(), InstallError> {
        Err(InstallError::Failed(
            "automatic trust is Windows only for now; remove the CA from your trust store by hand"
                .into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_site_named_localhost_does_not_clash_with_the_default() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let sites = [("localhost".to_owned(), "localhost.test".to_owned())];
        ensure(&paths, &sites).expect("ensure");
        let default = fs::read(default_cert_files(&paths).0).expect("default");
        let site = fs::read(cert_files(&paths, "localhost").0).expect("site");
        ensure(&paths, &sites).expect("ensure");
        assert_eq!(fs::read(default_cert_files(&paths).0).expect("d"), default);
        assert_eq!(
            fs::read(cert_files(&paths, "localhost").0).expect("s"),
            site
        );
    }

    #[test]
    fn damaged_ca_is_reported_not_replaced() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        ensure(&paths, &[]).expect("ensure");
        let ca = fs::read(ca_cert_path(&paths)).expect("ca");
        fs::write(tls_dir(&paths).join("ca.json"), b"{").expect("damage");
        let e = ensure(&paths, &[]).expect_err("damaged");
        assert!(e.to_string().contains("damaged"), "{e}");
        assert_eq!(fs::read(ca_cert_path(&paths)).expect("ca"), ca, "kept");
        let st = status(&paths);
        assert!(st.exists && st.fingerprint.is_none());
        assert_eq!(st.warnings.len(), 1);
    }

    #[test]
    fn interrupted_reissue_is_retried() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let sites = [("shop".to_owned(), "shop.test".to_owned())];
        ensure(&paths, &sites).expect("ensure");
        let (crt, key) = cert_files(&paths, "shop");
        // As if a write died after the key: record gone, new key, old cert.
        fs::remove_file(crt.with_extension("json")).expect("rm");
        fs::write(&key, b"new key").expect("key");
        ensure(&paths, &sites).expect("ensure");
        assert_ne!(fs::read(&key).expect("key"), b"new key");
        assert!(crt.with_extension("json").is_file());
    }

    fn record(paths: &Paths, name: &str) -> CertRecord {
        read_json(&cert_files(paths, name).0.with_extension("json")).expect("record")
    }

    #[test]
    fn creates_ca_and_certs_once() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        assert!(!status(&paths).exists, "status never creates the CA");

        ensure(&paths, &[("shop".into(), "shop.test".into())]).expect("ensure");
        let st = status(&paths);
        assert!(st.exists);
        let fp = st.fingerprint.clone().expect("fingerprint");
        assert_eq!(fp.len(), 64);
        assert_eq!(st.permitted, vec![".test", ".localhost"]);

        let (crt, key) = cert_files(&paths, "shop");
        let pem = fs::read_to_string(&crt).expect("crt");
        assert_eq!(pem.matches("BEGIN CERTIFICATE").count(), 2, "leaf + CA");
        assert!(key.is_file());
        assert!(default_cert_files(&paths).0.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for k in [key, tls_dir(&paths).join("ca.key")] {
                let mode = fs::metadata(&k).expect("meta").permissions().mode();
                assert_eq!(mode & 0o077, 0, "{} is private", k.display());
            }
        }

        // A second run keeps everything.
        let before = fs::read(&crt).expect("crt");
        ensure(&paths, &[("shop".into(), "shop.test".into())]).expect("ensure");
        assert_eq!(fs::read(&crt).expect("crt"), before);
        assert_eq!(status(&paths).fingerprint.as_deref(), Some(fp.as_str()));
    }

    #[test]
    fn reissues_on_domain_change_expiry_and_new_ca() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        ensure(&paths, &[("shop".into(), "shop.test".into())]).expect("ensure");
        let crt = cert_files(&paths, "shop").0;
        let first = fs::read(&crt).expect("crt");

        ensure(&paths, &[("shop".into(), "store.localhost".into())]).expect("ensure");
        assert_ne!(fs::read(&crt).expect("crt"), first);
        assert_eq!(record(&paths, "shop").domain, "store.localhost");

        // Close to expiry: reissued.
        let meta = crt.with_extension("json");
        let mut r = record(&paths, "shop");
        r.not_after = now() + DAY;
        fs::write(&meta, serde_json::to_vec(&r).expect("json")).expect("write");
        let second = fs::read(&crt).expect("crt");
        ensure(&paths, &[("shop".into(), "store.localhost".into())]).expect("ensure");
        assert_ne!(fs::read(&crt).expect("crt"), second);

        // A new CA: every certificate follows it.
        let old_fp = status(&paths).fingerprint.expect("fp");
        for f in ["ca.json", "ca.crt", "ca.key"] {
            fs::remove_file(tls_dir(&paths).join(f)).expect("rm");
        }
        ensure(&paths, &[("shop".into(), "store.localhost".into())]).expect("ensure");
        let new_fp = status(&paths).fingerprint.expect("fp");
        assert_ne!(old_fp, new_fp);
        assert_eq!(record(&paths, "shop").ca_fingerprint, new_fp);
    }

    #[test]
    fn expiring_ca_is_renewed_with_a_warning_once() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let sites = [("shop".into(), "shop.test".into())];
        assert!(ensure(&paths, &sites).expect("ensure").is_empty());
        let json = tls_dir(&paths).join("ca.json");
        let mut r: CaRecord =
            serde_json::from_slice(&fs::read(&json).expect("read")).expect("record");
        let old_serial = r.serial.clone();
        r.not_after = now() + DAY;
        fs::write(&json, serde_json::to_vec(&r).expect("json")).expect("write");

        assert_eq!(ensure(&paths, &sites).expect("ensure"), [RENEWED]);
        let r: CaRecord = serde_json::from_slice(&fs::read(&json).expect("read")).expect("record");
        assert_ne!(r.serial, old_serial);
        assert_eq!(r.previous_serials, [old_serial]);
        assert!(
            ensure(&paths, &sites).expect("ensure").is_empty(),
            "said once"
        );
    }

    #[test]
    fn prunes_certs_of_removed_sites() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        ensure(
            &paths,
            &[("a".into(), "a.test".into()), ("b".into(), "b.test".into())],
        )
        .expect("ensure");
        ensure(&paths, &[("a".into(), "a.test".into())]).expect("ensure");
        assert!(cert_files(&paths, "a").0.is_file());
        assert!(!cert_files(&paths, "b").0.exists());
        assert!(!cert_files(&paths, "b").1.exists());
        assert!(default_cert_files(&paths).0.is_file(), "default stays");
    }

    #[test]
    fn ca_is_name_constrained() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        ensure(&paths, &[]).expect("ensure");
        let pem = fs::read_to_string(ca_cert_path(&paths)).expect("ca");
        let der = pem_body(&pem);
        // id-ce-nameConstraints (2.5.29.30), then both permitted names.
        assert!(
            contains(&der, &[0x06, 0x03, 0x55, 0x1d, 0x1e]),
            "name constraints"
        );
        assert!(contains(&der, b"test"));
        assert!(contains(&der, b"localhost"));
    }

    #[cfg(not(windows))]
    #[test]
    fn trust_explains_itself_off_windows() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let e = trust(&paths).expect_err("unsupported");
        assert!(e.to_string().contains("ca.crt"), "{e}");
        assert!(status(&paths).exists, "trust creates the CA first");
        assert_eq!(status(&paths).trusted, None);
    }

    #[cfg(windows)]
    #[test]
    fn unknown_serial_is_not_trusted() {
        assert_eq!(
            trust::is_trusted("4a0e1f00deadbeef4a0e1f00deadbeef"),
            Some(false)
        );
    }

    fn pem_body(pem: &str) -> Vec<u8> {
        let b64: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        base64_decode(&b64)
    }

    fn base64_decode(s: &str) -> Vec<u8> {
        let val = |c: u8| match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            _ => 63,
        };
        let bytes: Vec<u8> = s.bytes().filter(|&c| c != b'=').collect();
        let mut out = Vec::new();
        for chunk in bytes.chunks(4) {
            let mut n = 0u32;
            for (i, &c) in chunk.iter().enumerate() {
                n |= u32::from(val(c)) << (18 - 6 * i);
            }
            for i in 0..chunk.len().saturating_sub(1) {
                out.push((n >> (16 - 8 * i)) as u8);
            }
        }
        out
    }

    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }
}
