//! Filesystem locations used by Javal Env.
//!
//! | OS      | Data                              | Config                         |
//! |---------|-----------------------------------|--------------------------------|
//! | Windows | `%LOCALAPPDATA%\Javal\Env`        | `%APPDATA%\Javal\Env`          |
//! | macOS   | `~/Library/Application Support/Javal/Env` (both)                   |
//! | Linux   | `$XDG_DATA_HOME/javal-env`        | `$XDG_CONFIG_HOME/javal-env`   |
//!
//! Setting `JAVAL_ENV_HOME` puts everything under one folder (portable
//! installs and tests).

use std::env;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Environment variable that overrides every location.
pub const HOME_ENV: &str = "JAVAL_ENV_HOME";

#[derive(Debug, Error)]
pub enum PathsError {
    #[error("cannot determine the user's home or app-data folder")]
    NoHome,
}

/// Resolved locations for one user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    data: PathBuf,
    config: PathBuf,
    runtime: PathBuf,
}

impl Paths {
    /// Resolve locations from the environment of the current process.
    pub fn from_env() -> Result<Self, PathsError> {
        if let Some(home) = env::var_os(HOME_ENV).filter(|v| !v.is_empty()) {
            return Ok(Self::under(PathBuf::from(home)));
        }
        Self::platform_default()
    }

    /// Every location under one root folder.
    pub fn under(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            data: root.join("data"),
            config: root.join("config"),
            runtime: root.join("run"),
        }
    }

    #[cfg(windows)]
    fn platform_default() -> Result<Self, PathsError> {
        let local = env::var_os("LOCALAPPDATA").ok_or(PathsError::NoHome)?;
        let roaming = env::var_os("APPDATA").ok_or(PathsError::NoHome)?;
        let data = PathBuf::from(local).join("Javal").join("Env");
        Ok(Self {
            runtime: data.join("run"),
            data,
            config: PathBuf::from(roaming).join("Javal").join("Env"),
        })
    }

    #[cfg(target_os = "macos")]
    fn platform_default() -> Result<Self, PathsError> {
        let home = env::var_os("HOME").ok_or(PathsError::NoHome)?;
        let root = PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("Javal")
            .join("Env");
        Ok(Self {
            data: root.clone(),
            config: root.clone(),
            runtime: root.join("run"),
        })
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn platform_default() -> Result<Self, PathsError> {
        let home = env::var_os("HOME").map(PathBuf::from);
        let xdg = |var: &str, fallback: &[&str]| -> Result<PathBuf, PathsError> {
            match env::var_os(var).filter(|v| !v.is_empty()) {
                Some(v) => Ok(PathBuf::from(v)),
                None => {
                    let mut p = home.clone().ok_or(PathsError::NoHome)?;
                    p.extend(fallback);
                    Ok(p)
                }
            }
        };
        let data = xdg("XDG_DATA_HOME", &[".local", "share"])?.join(crate::PRODUCT_ID);
        let config = xdg("XDG_CONFIG_HOME", &[".config"])?.join(crate::PRODUCT_ID);
        let runtime = match env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            Some(v) => PathBuf::from(v).join(crate::PRODUCT_ID),
            None => data.join("run"),
        };
        Ok(Self {
            data,
            config,
            runtime,
        })
    }

    /// Root for installed versions, service data, logs and state.
    pub fn data_dir(&self) -> &Path {
        &self.data
    }

    /// Root for user-editable settings.
    pub fn config_dir(&self) -> &Path {
        &self.config
    }

    /// Folder for sockets and PID files.
    pub fn runtime_dir(&self) -> &Path {
        &self.runtime
    }

    /// `versions/<tool>/<version>/` lives here.
    pub fn versions_dir(&self) -> PathBuf {
        self.data.join("versions")
    }

    /// Generated config, pid files and temp files of a service.
    pub fn service_dir(&self, service: &str) -> PathBuf {
        self.data.join("services").join(service)
    }

    /// Folder of shim executables that is added to `PATH` once.
    pub fn shims_dir(&self) -> PathBuf {
        self.data.join("shims")
    }

    /// Installed plugins, one folder per id.
    pub fn plugins_dir(&self) -> PathBuf {
        self.data.join("plugins")
    }

    /// Compiled plugin code; safe to delete at any time.
    pub fn code_cache_dir(&self) -> PathBuf {
        self.data_dir().join("cache").join("wasm")
    }

    /// What the daemon notes down about services for itself. Kept out of the
    /// services' own folders, which plugin code can write to.
    pub fn records_dir(&self) -> PathBuf {
        self.data_dir().join("run")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data.join("logs")
    }

    /// Locked by the daemon for as long as it, or a service it is stopping,
    /// uses this data folder.
    pub fn daemon_lock(&self) -> PathBuf {
        self.data.join("daemon.lock")
    }

    /// Process id of the daemon that holds [`Self::daemon_lock`].
    pub fn daemon_pid(&self) -> PathBuf {
        self.data.join("daemon.pid")
    }

    /// Main settings file.
    pub fn config_file(&self) -> PathBuf {
        self.config.join("config.toml")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_root_keeps_everything_together() {
        let p = Paths::under("/tmp/je");
        assert_eq!(p.data_dir(), Path::new("/tmp/je/data"));
        assert_eq!(p.config_dir(), Path::new("/tmp/je/config"));
        assert_eq!(p.runtime_dir(), Path::new("/tmp/je/run"));
        assert_eq!(p.versions_dir(), PathBuf::from("/tmp/je/data/versions"));
        assert_eq!(p.config_file(), PathBuf::from("/tmp/je/config/config.toml"));
    }
}
