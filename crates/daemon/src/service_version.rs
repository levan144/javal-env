//! Which installed version a service runs: the one the user chose
//! (`[service_versions]` in config.toml), otherwise the newest.
//!
//! Database files only move forward. PostgreSQL's need the major version that
//! made them. Those of other databases remember the newest release that used
//! them: without a choice the service stays on it, so that installing a newer
//! one does not upgrade the files for good, and an older one is refused.

use std::fs;
use std::path::{Path, PathBuf};

use javal_env_core::module::{Category, Manifest, ServiceTemplate};
use javal_env_core::paths::Paths;
use javal_env_core::rpc::ServiceVersionParams;
use javal_env_core::version::{Version, VersionRequest, installed_versions};
use tracing::info;

use crate::installer::InstallError;
use crate::services;

type Result<T> = std::result::Result<T, InstallError>;

/// Newest release that used a data folder, kept inside it so that it goes
/// where the data goes.
const USED_BY: &str = ".javal-env-version";

/// The version the service runs when it starts now.
pub(crate) fn resolve(paths: &Paths, m: &Manifest, t: &ServiceTemplate) -> Result<String> {
    pick(paths, m, t, choice(paths, &t.name)?.as_deref())
}

/// The version the user chose for `service`, as written.
pub(crate) fn choice(paths: &Paths, service: &str) -> Result<Option<String>> {
    Ok(crate::modules::load_config(paths)?
        .service_versions
        .get(service)
        .cloned())
}

/// Save the choice, as `services.set_version`. A version that is not
/// installed or cannot open the data is refused; going back to the newest
/// always works.
pub(crate) fn set(paths: &Paths, p: &ServiceVersionParams) -> Result<()> {
    if services::is_pool(&p.service) || p.service == "php" {
        return Err(InstallError::Invalid(
            "PHP has a version per site; change it with `jve site set <site> --php 8.3`".into(),
        ));
    }
    let wanted = match p.version.as_deref().map(str::trim) {
        None => None,
        Some(v) => match VersionRequest::parse(v) {
            None => {
                return Err(InstallError::Invalid(format!("`{v}` is not a version")));
            }
            Some(VersionRequest::Latest) => None,
            Some(VersionRequest::Prefix(_)) => Some(v),
        },
    };
    let had = choice(paths, &p.service)?;
    // A service that is gone (its plugin was removed) can still be cleared.
    if wanted.is_some() || had.is_none() {
        let catalog = crate::modules::catalog(paths)?;
        let (m, t) = services::lookup(&catalog, &p.service)?;
        if wanted.is_some() {
            pick(paths, m, t, wanted)?;
        }
    }
    if wanted == had.as_deref() {
        return Ok(());
    }
    crate::settings::edit(&paths.config_file(), |doc| {
        let entry = doc
            .entry("service_versions")
            .or_insert_with(toml_edit::table);
        let Some(all) = entry.as_table_like_mut() else {
            return Err(InstallError::Invalid(
                "`service_versions` in config.toml must be a table".into(),
            ));
        };
        match wanted {
            Some(v) => {
                all.insert(&p.service, toml_edit::value(v));
            }
            None => {
                all.remove(&p.service);
            }
        }
        Ok(())
    })?;
    info!(service = %p.service, version = wanted.unwrap_or("newest"), "service version");
    Ok(())
}

/// Remember that `version` used the data of `service`. Call it once the
/// service has started: from then on its files may have a newer format.
pub(crate) fn note_used(paths: &Paths, service: &str, version: &str) -> Result<()> {
    let catalog = crate::modules::catalog(paths)?;
    let (m, t) = services::lookup(&catalog, service)?;
    let Some(file) = used_by_file(paths, m, t) else {
        return Ok(());
    };
    let newer = match (used_by(&file), Version::parse(version)) {
        (Some(before), Some(now)) => now > before,
        (None, Some(_)) => true,
        (_, None) => false,
    };
    if newer {
        crate::installer::write_atomic(&file, version.as_bytes())?;
    }
    Ok(())
}

fn pick(paths: &Paths, m: &Manifest, t: &ServiceTemplate, choice: Option<&str>) -> Result<String> {
    let request = match choice {
        None => VersionRequest::Latest,
        Some(c) => VersionRequest::parse(c).ok_or_else(|| {
            InstallError::Invalid(format!(
                "`{c}` in [service_versions] of config.toml is not a version"
            ))
        })?,
    };
    let installed: Vec<Version> = installed_versions(&paths.versions_dir(), &m.tool)
        .map_err(|e| InstallError::Failed(format!("reading versions of {}: {e}", m.tool)))?
        .iter()
        .filter_map(|v| Version::parse(v))
        .collect();
    let data = services::state_dir(paths, &t.name).join("data");
    let major = data_major(t, &data);
    let used = used_by_file(paths, m, t).and_then(|f| used_by(&f));
    let fitting = || {
        installed
            .iter()
            .filter(|v| request.matches(v))
            .filter(|v| major.is_none_or(|major| v.parts().first() == Some(&major)))
    };
    let same_release = used
        .as_ref()
        .filter(|_| choice.is_none())
        .and_then(|used| fitting().filter(|v| release(v) == release(used)).max());
    let Some(found) = same_release.or_else(|| fitting().max()) else {
        return Err(InstallError::NotFound(match (major, choice) {
            (Some(major), Some(c)) if installed.iter().any(|v| request.matches(v)) => format!(
                "{name} {c} cannot open the data folder {}, which {name} {major} created \
                 (newer majors need a data upgrade)",
                data.display(),
                name = m.name,
            ),
            (Some(major), None) => format!(
                "the {name} data folder {} was created by {name} {major}, which is not installed; \
                 install it with `jve install {} {major}` (newer majors need a data upgrade)",
                data.display(),
                m.tool,
                name = m.name,
            ),
            (_, Some(c)) => format!(
                "{} {c} is not installed; try `jve install {} {c}`, or run the newest with \
                 `jve use {} latest`",
                m.name, m.tool, t.name
            ),
            (None, None) => format!(
                "no version of {} is installed; try `jve install {}`",
                m.name, m.tool
            ),
        }));
    };
    if let Some(used) = used
        && release(found) < release(&used)
    {
        let line = release(&used).map(|n| n.to_string()).join(".");
        return Err(InstallError::Invalid(format!(
            "{name} {found} cannot open the data folder {}: {name} {used} used it, and database \
             files cannot go back to an older release. Install that release with \
             `jve install {} {line}`, or move the folder away to start with an empty one",
            data.display(),
            m.tool,
            name = m.name,
        )));
    }
    Ok(found.to_string())
}

/// The first two numbers: releases that differ only after them can open each
/// other's files.
fn release(v: &Version) -> [u64; 2] {
    let part = |i: usize| v.parts().get(i).copied().unwrap_or(0);
    [part(0), part(1)]
}

/// Where the newest release that used the data is noted; `None` for services
/// without such data (or PostgreSQL, whose folder says it itself).
fn used_by_file(paths: &Paths, m: &Manifest, t: &ServiceTemplate) -> Option<PathBuf> {
    if m.category != Category::Database || is_postgresql(t) {
        return None;
    }
    let data = services::state_dir(paths, &t.name).join("data");
    data.is_dir().then(|| data.join(USED_BY))
}

fn used_by(file: &Path) -> Option<Version> {
    Version::parse(&fs::read_to_string(file).ok()?)
}

fn is_postgresql(t: &ServiceTemplate) -> bool {
    t.config.as_deref() == Some("postgresql")
}

/// The major version recorded in an existing PostgreSQL data folder.
fn data_major(t: &ServiceTemplate, data: &Path) -> Option<u64> {
    if !is_postgresql(t) {
        return None;
    }
    let text = fs::read_to_string(data.join("PG_VERSION")).ok()?;
    text.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install(paths: &Paths, tool: &str, versions: &[&str]) {
        for v in versions {
            fs::create_dir_all(paths.versions_dir().join(tool).join(v)).expect("mkdir");
        }
    }

    fn data(paths: &Paths, service: &str) -> PathBuf {
        let dir = services::state_dir(paths, service).join("data");
        fs::create_dir_all(&dir).expect("data");
        dir
    }

    fn runs(paths: &Paths, service: &str) -> std::result::Result<String, String> {
        let catalog = crate::modules::catalog(paths).expect("catalog");
        let (m, t) = services::lookup(&catalog, service).expect("service");
        resolve(paths, m, t).map_err(|e| e.to_string())
    }

    fn choose(paths: &Paths, service: &str, version: Option<&str>) -> Result<()> {
        set(
            paths,
            &ServiceVersionParams {
                service: service.into(),
                version: version.map(str::to_owned),
            },
        )
    }

    #[test]
    fn newest_unless_another_is_chosen() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        assert!(
            runs(&paths, "nginx")
                .expect_err("none")
                .contains("jve install nginx")
        );
        install(&paths, "nginx", &["1.28.0", "1.28.3", "1.30.9"]);
        assert_eq!(runs(&paths, "nginx").as_deref(), Ok("1.30.9"));
        choose(&paths, "nginx", Some("1.28")).expect("choose");
        assert_eq!(runs(&paths, "nginx").as_deref(), Ok("1.28.3"));
        // Refused choices keep the one before.
        for bad in ["1.26", "new"] {
            assert!(choose(&paths, "nginx", Some(bad)).is_err(), "{bad}");
        }
        assert!(choose(&paths, "nothing", Some("1")).is_err());
        assert!(choose(&paths, "php-8.3", Some("8.3")).is_err());
        assert_eq!(runs(&paths, "nginx").as_deref(), Ok("1.28.3"));
        // A chosen version that is gone is not replaced behind the user's back.
        for v in ["1.28.0", "1.28.3"] {
            fs::remove_dir_all(paths.versions_dir().join("nginx").join(v)).expect("remove");
        }
        let e = runs(&paths, "nginx").expect_err("gone");
        assert!(e.contains("jve install nginx 1.28"), "{e}");
        choose(&paths, "nginx", Some("latest")).expect("clear");
        assert_eq!(choice(&paths, "nginx").expect("choice"), None);
        assert_eq!(runs(&paths, "nginx").as_deref(), Ok("1.30.9"));
    }

    #[test]
    fn databases_never_go_back() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        install(&paths, "mariadb", &["11.4.4", "11.4.9"]);
        let data = data(&paths, "mariadb");
        note_used(&paths, "mariadb", "11.4.9").expect("note");
        // A patch release back is fine, and does not lower the note.
        choose(&paths, "mariadb", Some("11.4.4")).expect("patch");
        note_used(&paths, "mariadb", "11.4.4").expect("note");
        assert_eq!(
            fs::read_to_string(data.join(USED_BY)).expect("note"),
            "11.4.9"
        );
        choose(&paths, "mariadb", None).expect("clear");
        // A newer release waits until it is chosen.
        install(&paths, "mariadb", &["11.8.2"]);
        assert_eq!(runs(&paths, "mariadb").as_deref(), Ok("11.4.9"));
        choose(&paths, "mariadb", Some("11.8")).expect("up");
        note_used(&paths, "mariadb", "11.8.2").expect("note");
        let e = choose(&paths, "mariadb", Some("11.4"))
            .expect_err("down")
            .to_string();
        assert!(
            e.contains("cannot go back") && e.contains("jve install mariadb 11.8"),
            "{e}"
        );
        assert_eq!(runs(&paths, "mariadb").as_deref(), Ok("11.8.2"));
        // Nor when the release that used it is removed.
        choose(&paths, "mariadb", None).expect("clear");
        fs::remove_dir_all(paths.versions_dir().join("mariadb/11.8.2")).expect("remove");
        assert!(
            runs(&paths, "mariadb")
                .expect_err("only older")
                .contains("cannot go back")
        );
        // An empty data folder has no history.
        fs::remove_dir_all(&data).expect("start over");
        assert_eq!(runs(&paths, "mariadb").as_deref(), Ok("11.4.9"));
    }

    #[test]
    fn postgresql_keeps_the_major_of_its_data() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        install(&paths, "postgresql", &["16.3", "16.6", "17.2"]);
        let data = data(&paths, "postgresql");
        fs::write(data.join("PG_VERSION"), "16\n").expect("PG_VERSION");
        assert_eq!(runs(&paths, "postgresql").as_deref(), Ok("16.6"));
        choose(&paths, "postgresql", Some("16.3")).expect("minor");
        assert_eq!(runs(&paths, "postgresql").as_deref(), Ok("16.3"));
        let e = choose(&paths, "postgresql", Some("17"))
            .expect_err("major")
            .to_string();
        assert!(e.contains("PostgreSQL 16 created"), "{e}");
        assert!(!data.join(USED_BY).exists());
    }
}
