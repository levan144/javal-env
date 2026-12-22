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

/// The newest version that used the data of a built-in database, as noted.
pub(crate) fn data_version(paths: &Paths, m: &Manifest, t: &ServiceTemplate) -> Option<Version> {
    Version::parse(&fs::read_to_string(note_file(paths, m, t)?).ok()?)
}

/// [`data_version`] of `service` when `version` is of a newer release: its
/// first start on this data.
pub(crate) fn moved_up_from(paths: &Paths, service: &str, version: &str) -> Result<Option<String>> {
    let catalog = crate::modules::catalog(paths)?;
    let (m, t) = services::lookup(&catalog, service)?;
    Ok(data_version(paths, m, t)
        .filter(|used| Version::parse(version).is_some_and(|v| release(&v) > release(used)))
        .map(|used| used.to_string()))
}

/// Remember that `version` used the data of `service`. Call it once the
/// server is up: one that dies at once must not keep the user from going
/// back to the version that worked.
pub(crate) fn note_used(paths: &Paths, service: &str, version: &str) -> Result<()> {
    let catalog = crate::modules::catalog(paths)?;
    let (m, t) = services::lookup(&catalog, service)?;
    let Some(file) = note_file(paths, m, t) else {
        return Ok(());
    };
    let newer = Version::parse(version)
        .is_some_and(|now| data_version(paths, m, t).is_none_or(|before| now > before));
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
    // Unless the choice names another release, stay on the one of the data.
    let used = data_version(paths, m, t);
    let stay = used.as_ref().filter(|used| request.matches(used));
    let fitting = || {
        installed
            .iter()
            .filter(|v| request.matches(v))
            .filter(|v| major.is_none_or(|major| v.parts().first() == Some(&major)))
            .filter(|v| stay.is_none_or(|used| release(v) == release(used)))
    };
    // By its full name first: `8.4.0` and `8.4.0-rc1` compare as equal.
    let named = fitting().find(|v| Some(v.to_string().as_str()) == choice);
    let Some(found) = named.or_else(|| fitting().max()) else {
        if let Some(used) = stay
            && installed.iter().any(|v| request.matches(v))
        {
            return Err(InstallError::NotFound(format!(
                "{name} {used} used the data folder {}, and that release is not installed. \
                 Install it with `jve install {} {}`, or move the data to a newer one for good \
                 with `jve use {} <version>`",
                data.display(),
                m.tool,
                release_name(used),
                t.name,
                name = m.name,
            )));
        }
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
        return Err(InstallError::Invalid(format!(
            "{name} {found} cannot open the data folder {}: {name} {used} used it, and database \
             files cannot go back to an older release. Install that release with \
             `jve install {} {}`, or move the folder away to start with an empty one",
            data.display(),
            m.tool,
            release_name(&used),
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

fn release_name(v: &Version) -> String {
    release(v).map(|n| n.to_string()).join(".")
}

/// Where [`note_used`] writes; `None` without data. Only for built-in
/// databases: a plugin's code can put links into its folder, which the
/// daemon must not follow. PostgreSQL's folder names its version itself.
fn note_file(paths: &Paths, m: &Manifest, t: &ServiceTemplate) -> Option<PathBuf> {
    if m.category != Category::Database || m.is_plugin() || is_postgresql(t) {
        return None;
    }
    let data = services::state_dir(paths, &t.name).join("data");
    data.is_dir().then(|| data.join(USED_BY))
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
        assert_eq!(runs(&paths, "mariadb").as_deref(), Ok("11.4.4"));
        note_used(&paths, "mariadb", "11.4.4").expect("note");
        assert_eq!(
            fs::read_to_string(data.join(USED_BY)).expect("note"),
            "11.4.9"
        );
        // A newer release waits until the choice names it.
        install(&paths, "mariadb", &["11.8.2", "11.9.1"]);
        for broad in [None, Some("11")] {
            choose(&paths, "mariadb", broad).expect("broad");
            assert_eq!(runs(&paths, "mariadb").as_deref(), Ok("11.4.9"));
        }
        choose(&paths, "mariadb", Some("11.8")).expect("up");
        let moved = |v| moved_up_from(&paths, "mariadb", v).expect("moved");
        assert_eq!(moved("11.8.2").as_deref(), Some("11.4.9"));
        assert_eq!(moved("11.4.4"), None);
        note_used(&paths, "mariadb", "11.8.2").expect("note");
        let down = |v| {
            choose(&paths, "mariadb", Some(v))
                .expect_err("down")
                .to_string()
        };
        let e = down("11.4");
        assert!(e.contains("cannot go back"), "{e}");
        assert!(e.contains("jve install mariadb 11.8"), "{e}");
        assert_eq!(runs(&paths, "mariadb").as_deref(), Ok("11.8.2"));
        // Removing the release that used it moves it neither up nor down.
        choose(&paths, "mariadb", None).expect("clear");
        fs::remove_dir_all(paths.versions_dir().join("mariadb/11.8.2")).expect("remove");
        let e = runs(&paths, "mariadb").expect_err("its release is gone");
        assert!(e.contains("jve install mariadb 11.8"), "{e}");
        assert!(down("11.4").contains("cannot go back"));
        // An empty data folder has no history.
        fs::remove_dir_all(&data).expect("start over");
        assert_eq!(runs(&paths, "mariadb").as_deref(), Ok("11.9.1"));
    }

    #[test]
    fn a_full_name_beats_an_equal_version() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        install(&paths, "nginx", &["1.30.0", "1.30.0-rc1"]);
        for v in ["1.30.0", "1.30.0-rc1"] {
            choose(&paths, "nginx", Some(v)).expect("choose");
            assert_eq!(runs(&paths, "nginx").as_deref(), Ok(v));
        }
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
