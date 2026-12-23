//! User settings from `config.toml`, with environment overrides.
//!
//! ```toml
//! [registry]
//! url = "https://env.javal.ge/registry/v1/"
//! trusted_keys = ["<64 hex chars>"]   # in addition to the built-in keys
//! ```

use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::registry::{DEFAULT_REGISTRY_URL, OFFICIAL_KEYS};

/// Registry URL override.
pub const REGISTRY_ENV: &str = "JAVAL_ENV_REGISTRY";
/// Extra trusted registry keys, comma separated hex.
pub const TRUSTED_KEYS_ENV: &str = "JAVAL_ENV_TRUSTED_KEYS";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("invalid {path}: {source}")]
    Parse {
        path: String,
        source: Box<toml::de::Error>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub registry: RegistryConfig,
    #[serde(default)]
    pub modules: ModulesConfig,
    #[serde(default)]
    pub php: PhpConfig,
    #[serde(default)]
    pub services: ServicesConfig,
    /// Plugin sources added by the user, each with the one key that must
    /// sign its index.
    #[serde(default)]
    pub plugin_sources: Vec<PluginSource>,
    /// Values chosen for module settings, by module id:
    /// `[module_settings."dev.example.mailpit"] smtp_port = 2525`.
    #[serde(default)]
    pub module_settings: std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, crate::plugin::SettingValue>,
    >,
    /// Services that start on the first request and stop when idle, by
    /// service name: `[on_demand.nginx] idle_minutes = 15`.
    #[serde(default)]
    pub on_demand: std::collections::BTreeMap<String, OnDemandConfig>,
    /// Version a service runs instead of the newest installed, by service
    /// name: `[service_versions] mariadb = "11.4"`.
    #[serde(default)]
    pub service_versions: std::collections::BTreeMap<String, String>,
}

/// Idle time before an on-demand service stops when nothing names one.
pub const DEFAULT_IDLE_MINUTES: u16 = 15;
/// Longest idle time (one day).
pub const MAX_IDLE_MINUTES: u16 = 1440;

/// One on-demand service: `[on_demand.<service>]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnDemandConfig {
    /// Minutes without requests before it stops (1-1440, default 15).
    pub idle_minutes: Option<u16>,
}

/// A third-party plugin registry: `[[plugin_sources]] url, key, name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginSource {
    /// Base URL (`https://` or `file://`); `index.json` lives under it.
    pub url: String,
    /// Hex Ed25519 public key that signs this source's index.
    pub key: String,
    /// Name shown next to its plugins.
    #[serde(default)]
    pub name: Option<String>,
}

impl PluginSource {
    /// The URL with exactly one trailing `/`.
    pub fn base(&self) -> String {
        format!("{}/", self.url.trim().trim_end_matches('/'))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServicesConfig {
    /// Leave databases running when the daemon exits, for the next daemon
    /// to take over. Default off: exiting stops every service.
    pub keep_databases_running: Option<bool>,
    /// Put the front proxy on ports 80/443 in front of Nginx and Apache.
    /// Default on; off gives each server its own public ports.
    pub front_proxy: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhpConfig {
    /// php-cgi workers per PHP version (1-8, default 4).
    pub workers: Option<u16>,
    /// Settings by minor version: `[php.versions."8.4"]`.
    #[serde(default)]
    pub versions: std::collections::BTreeMap<String, PhpSettings>,
}

/// Settings of one PHP minor version; what is missing has a default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhpSettings {
    /// `memory_limit` in MB.
    pub memory_mb: Option<u32>,
    /// Largest uploaded file in MB.
    pub upload_mb: Option<u32>,
    /// `max_execution_time` in seconds; 0 for no limit.
    pub max_seconds: Option<u32>,
    /// Extensions turned on or off: `{ xdebug = true, intl = false }`.
    #[serde(default)]
    pub extensions: std::collections::BTreeMap<String, bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModulesConfig {
    /// Module ids that are switched on. Missing means
    /// [`crate::module::DEFAULT_ENABLED`]; an empty list means none.
    pub enabled: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryConfig {
    /// Base URL of the registry; `index.json` and `index.json.sig` live under it.
    pub url: Option<String>,
    /// Extra Ed25519 public keys (hex) trusted to sign the index.
    #[serde(default)]
    pub trusted_keys: Vec<String>,
}

impl Config {
    /// Load `path`; a missing file means defaults.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.display().to_string(),
                    source,
                });
            }
        };
        crate::format::from_toml(&text).map_err(|source| ConfigError::Parse {
            path: path.display().to_string(),
            source: Box::new(source),
        })
    }

    /// See [`ServicesConfig::keep_databases_running`].
    pub fn keep_databases_running(&self) -> bool {
        self.services.keep_databases_running.unwrap_or(false)
    }

    /// See [`ServicesConfig::front_proxy`].
    pub fn front_proxy(&self) -> bool {
        self.services.front_proxy.unwrap_or(true)
    }

    /// How browsers reach the site servers.
    pub fn site_layout(&self) -> crate::site::Layout {
        if self.front_proxy() {
            crate::site::Layout::Proxied
        } else {
            crate::site::Layout::Direct
        }
    }

    /// Idle minutes of `service` when it runs on demand (clamped to
    /// 1..=[`MAX_IDLE_MINUTES`]); `None` when it does not.
    pub fn on_demand(&self, service: &str) -> Option<u16> {
        self.on_demand.get(service).map(|o| {
            o.idle_minutes
                .unwrap_or(DEFAULT_IDLE_MINUTES)
                .clamp(1, MAX_IDLE_MINUTES)
        })
    }

    /// php-cgi workers per PHP version, clamped to 1..=8.
    pub fn php_workers(&self) -> u16 {
        self.php
            .workers
            .unwrap_or(4)
            .clamp(1, crate::site::MAX_PHP_WORKERS)
    }

    /// Enabled module ids, sorted.
    pub fn enabled_modules(&self) -> Vec<String> {
        let mut ids: Vec<String> = match &self.modules.enabled {
            Some(list) => list.iter().map(|s| s.trim().to_ascii_lowercase()).collect(),
            None => crate::module::DEFAULT_ENABLED
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        };
        ids.sort();
        ids.dedup();
        ids
    }

    /// Registry URL after applying the environment override. Always ends with `/`.
    pub fn registry_url(&self) -> String {
        self.registry_url_with(std::env::var(REGISTRY_ENV).ok())
    }

    /// [`Self::registry_url`] with the environment value passed in.
    pub fn registry_url_with(&self, env: Option<String>) -> String {
        let url = env
            .filter(|v| !v.trim().is_empty())
            .or_else(|| self.registry.url.clone())
            .unwrap_or_else(|| DEFAULT_REGISTRY_URL.to_owned());
        let url = url.trim().to_owned();
        if url.ends_with('/') {
            url
        } else {
            format!("{url}/")
        }
    }

    /// Built-in keys, keys from the file and keys from the environment.
    pub fn trusted_keys(&self) -> Vec<String> {
        self.trusted_keys_with(std::env::var(TRUSTED_KEYS_ENV).ok())
    }

    /// [`Self::trusted_keys`] with the environment value passed in.
    pub fn trusted_keys_with(&self, env: Option<String>) -> Vec<String> {
        let mut keys: Vec<String> = OFFICIAL_KEYS.iter().map(|k| (*k).to_owned()).collect();
        keys.extend(
            self.registry
                .trusted_keys
                .iter()
                .map(|k| k.trim().to_owned()),
        );
        if let Some(extra) = env {
            keys.extend(
                extra
                    .split(',')
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
                    .map(str::to_owned),
            );
        }
        keys.sort();
        keys.dedup();
        keys
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_proxy_defaults_to_on() {
        assert!(Config::default().front_proxy());
        assert_eq!(
            Config::default().site_layout(),
            crate::site::Layout::Proxied
        );
        let c: Config = toml::from_str("[services]\nfront_proxy = false\n").expect("parse");
        assert_eq!(c.site_layout(), crate::site::Layout::Direct);
    }

    #[test]
    fn on_demand_services_and_idle_minutes() {
        assert_eq!(Config::default().on_demand("nginx"), None);
        let c: Config = toml::from_str(
            "[on_demand.nginx]\n[on_demand.mailpit]\nidle_minutes = 5\n\
             [on_demand.big]\nidle_minutes = 9999\n[on_demand.zero]\nidle_minutes = 0\n",
        )
        .expect("parse");
        assert_eq!(c.on_demand("nginx"), Some(DEFAULT_IDLE_MINUTES));
        assert_eq!(c.on_demand("mailpit"), Some(5));
        assert_eq!(c.on_demand("big"), Some(MAX_IDLE_MINUTES));
        assert_eq!(c.on_demand("zero"), Some(1));
        assert_eq!(c.on_demand("apache"), None);
        assert!(toml::from_str::<Config>("[on_demand.nginx]\nidle = 5\n").is_err());
    }

    #[test]
    fn keep_databases_running_defaults_to_off() {
        assert!(!Config::default().keep_databases_running());
        let c: Config =
            toml::from_str("[services]\nkeep_databases_running = true\n").expect("parse");
        assert!(c.keep_databases_running());
    }

    #[test]
    fn enabled_modules_default_and_explicit() {
        let mut c = Config::default();
        assert_eq!(
            c.enabled_modules().len(),
            crate::module::DEFAULT_ENABLED.len()
        );
        c.modules.enabled = Some(vec![]);
        assert!(c.enabled_modules().is_empty());
        let c: Config =
            toml::from_str("[modules]\nenabled = [\"ge.javal.env.php\", \"GE.JAVAL.ENV.PHP\"]\n")
                .expect("parse");
        assert_eq!(c.enabled_modules(), vec!["ge.javal.env.php"]);
    }

    #[test]
    fn env_overrides_registry_url_and_adds_slash() {
        let mut c = Config::default();
        assert_eq!(c.registry_url_with(None), DEFAULT_REGISTRY_URL);
        c.registry.url = Some("https://mirror.test/reg".into());
        assert_eq!(c.registry_url_with(None), "https://mirror.test/reg/");
        assert_eq!(
            c.registry_url_with(Some("".into())),
            "https://mirror.test/reg/"
        );
        assert_eq!(c.registry_url_with(Some("file:///x/".into())), "file:///x/");
    }

    #[test]
    fn env_keys_are_merged_split_and_deduplicated() {
        let mut c = Config::default();
        c.registry.trusted_keys = vec!["bb".into(), " aa ".into()];
        // The official keys are always among them.
        let with_official = |own: &[&'static str]| {
            let mut keys = [OFFICIAL_KEYS, own].concat();
            keys.sort_unstable();
            keys
        };
        assert_eq!(
            c.trusted_keys_with(Some(" cc, ,aa".into())),
            with_official(&["aa", "bb", "cc"])
        );
        assert_eq!(c.trusted_keys_with(None), with_official(&["aa", "bb"]));
    }

    #[test]
    fn missing_file_is_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = Config::load(&tmp.path().join("config.toml")).expect("load");
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn parses_registry_section() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[registry]\nurl = \"https://example.test/r\"\ntrusted_keys = [\"ab\"]\n",
        )
        .expect("write");
        let cfg = Config::load(&path).expect("load");
        assert_eq!(cfg.registry.url.as_deref(), Some("https://example.test/r"));
        assert!(cfg.trusted_keys().contains(&"ab".to_owned()));
    }

    #[test]
    fn rejects_unknown_keys() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[registri]\n").expect("write");
        assert!(matches!(
            Config::load(&path),
            Err(ConfigError::Parse { .. })
        ));
    }
}
