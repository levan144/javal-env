//! Global settings (`settings.get` / `settings.set`), kept in `config.toml`.

use std::fs;
use std::io;
use std::path::Path;

use javal_env_core::config::Config;
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{Settings, SettingsPatch};
use tracing::{info, warn};

use crate::autostart;
use crate::installer::InstallError;

type Result<T> = std::result::Result<T, InstallError>;

fn load(paths: &Paths) -> Result<Config> {
    Config::load(&paths.config_file()).map_err(|e| InstallError::Invalid(e.to_string()))
}

/// Current settings.
pub fn get(paths: &Paths) -> Result<Settings> {
    let c = load(paths)?;
    Ok(Settings {
        keep_databases_running: c.keep_databases_running(),
        front_proxy: c.front_proxy(),
        // Not worth losing the other settings for.
        start_with_windows: autostart::get().unwrap_or_else(|e| {
            warn!(error = %e, "reading the start with Windows");
            None
        }),
        warnings: Vec::new(),
    })
}

/// Apply `patch`, save it and return the new settings.
pub fn set(paths: &Paths, patch: &SettingsPatch) -> Result<Settings> {
    // First, because it can be refused: then nothing else has changed.
    if let Some(on) = patch.start_with_windows {
        autostart::set(on)
            .map_err(|e| InstallError::Invalid(format!("changing the start with Windows: {e}")))?;
        info!(on, "start with Windows");
    }
    if let Some(keep) = patch.keep_databases_running {
        write_value(
            &paths.config_file(),
            "services",
            "keep_databases_running",
            toml_edit::value(keep),
        )?;
        info!(keep, "keep databases running after exit");
    }
    if let Some(on) = patch.front_proxy {
        write_value(
            &paths.config_file(),
            "services",
            "front_proxy",
            toml_edit::value(on),
        )?;
        info!(on, "front proxy");
    }
    get(paths)
}

/// Whether databases stay up when the daemon exits; off if the config
/// cannot be read, so exiting stops everything.
pub fn keep_databases_running(paths: &Paths) -> bool {
    load(paths).is_ok_and(|c| c.keep_databases_running())
}

/// Set `[table] key = value` in the config file, keeping the rest of the
/// file (comments included) as it is.
pub(crate) fn write_value(
    path: &Path,
    table: &str,
    key: &str,
    value: toml_edit::Item,
) -> Result<()> {
    edit(path, |doc| {
        let entry = doc
            .entry(table)
            .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
        let Some(t) = entry.as_table_like_mut() else {
            return Err(InstallError::Invalid(format!(
                "`{table}` in {} must be a table",
                path.display()
            )));
        };
        t.insert(key, value);
        Ok(())
    })
}

/// Change the config file with `f`, keeping the rest of it (comments
/// included) as it is. Nothing is saved that the loader would reject.
pub(crate) fn edit(
    path: &Path,
    f: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<()>,
) -> Result<()> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(InstallError::Failed(format!(
                "reading {}: {e}",
                path.display()
            )));
        }
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| InstallError::Invalid(format!("invalid {}: {e}", path.display())))?;
    f(&mut doc)?;
    let out = doc.to_string();
    // Never save something that the loader would reject.
    javal_env_core::format::from_toml::<Config>(&out)
        .map_err(|e| InstallError::Failed(format!("updated config would not load: {e}")))?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| InstallError::Failed(format!("creating {}: {e}", dir.display())))?;
    }
    crate::installer::write_atomic(path, out.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_keeps_other_config_and_comments() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let file = paths.config_file();
        fs::create_dir_all(file.parent().expect("dir")).expect("mkdir");
        fs::write(&file, "# mine\nversion = 1\n[php]\nworkers = 2\n").expect("write");

        assert!(
            !get(&paths).expect("get").keep_databases_running,
            "off by default"
        );
        let s = set(
            &paths,
            &SettingsPatch {
                keep_databases_running: Some(true),
                ..SettingsPatch::default()
            },
        )
        .expect("set");
        assert!(s.keep_databases_running);
        assert!(s.front_proxy, "front proxy on by default");
        let s = set(
            &paths,
            &SettingsPatch {
                front_proxy: Some(false),
                ..SettingsPatch::default()
            },
        )
        .expect("set");
        assert!(!s.front_proxy && s.keep_databases_running);
        assert_eq!(
            crate::services::site_layout(&paths).expect("layout"),
            javal_env_core::site::Layout::Direct
        );
        assert!(keep_databases_running(&paths));
        let text = fs::read_to_string(&file).expect("read");
        assert!(
            text.contains("# mine") && text.contains("workers = 2"),
            "{text}"
        );

        // An empty patch changes nothing.
        assert!(
            set(&paths, &SettingsPatch::default())
                .expect("noop")
                .keep_databases_running
        );
    }
}
