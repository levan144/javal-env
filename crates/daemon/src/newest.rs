//! Whether a newer Javal Env is out. The signed version list names the
//! newest release. It is read when someone asks; nothing is downloaded or
//! installed here (see [`crate::update`]).

use std::path::Path;

use javal_env_core::paths::Paths;
use javal_env_core::registry::AppRelease;
use javal_env_core::rpc::NewestResult;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::installer::{self, InstallError};

const DAY_SECS: u64 = 24 * 60 * 60;
/// After a list that could not be read, such as before the network is up.
const RETRY_SECS: u64 = 10 * 60;

/// What the last look at the list found, in `<data>/newest.json`.
#[derive(Debug, Serialize, Deserialize)]
struct Seen {
    /// The list it comes from.
    registry: String,
    release: Option<AppRelease>,
    /// Good enough until then (unix seconds).
    until: u64,
}

impl Seen {
    fn read(file: &Path, registry: &str) -> Option<Self> {
        let seen: Self = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
        (seen.registry == registry).then_some(seen)
    }

    /// More than a day ahead, the clock was wrong when it was written.
    fn is_fresh(&self, now: u64) -> bool {
        now < self.until && self.until - now <= DAY_SECS
    }
}

/// With `refresh` the list is read now, and must be readable. Without, one
/// look a day is enough, and what is known is the answer.
pub fn get(paths: &Paths, refresh: bool) -> Result<NewestResult, InstallError> {
    let file = paths.data_dir().join("newest.json");
    let registry = installer::load_config(paths)?.registry_url();
    let fresh =
        Seen::read(&file, &registry).filter(|s| !refresh && s.is_fresh(installer::now_secs()));
    let release = match fresh {
        Some(s) => s.release,
        None => look(paths, &file, registry, refresh)?,
    };
    let current = javal_env_core::VERSION.to_owned();
    let newer = release.as_ref().filter(|r| r.is_newer_than(&current));
    Ok(NewestResult {
        newer: newer.is_some(),
        can_install: newer.is_some_and(crate::update::can_install),
        current,
        release,
    })
}

fn look(
    paths: &Paths,
    file: &Path,
    registry: String,
    refresh: bool,
) -> Result<Option<AppRelease>, InstallError> {
    let found = installer::load_index(paths);
    let now = installer::now_secs();
    let (release, wait) = match found {
        Ok((index, _)) => (index.app, DAY_SECS),
        Err(e) if refresh => return Err(e),
        Err(e) => {
            debug!("looking for a newer version: {e}");
            // Read now: someone else may have been luckier meanwhile.
            match Seen::read(file, &registry) {
                Some(s) if s.is_fresh(now) => return Ok(s.release),
                last => (last.and_then(|s| s.release), RETRY_SECS),
            }
        }
    };
    let seen = Seen {
        registry,
        release,
        until: now + wait,
    };
    // Cut short it reads as no answer, so a plain write will do. It makes no
    // folder: after an uninstall there must be none.
    if let Err(e) = serde_json::to_vec(&seen)
        .map_err(std::io::Error::from)
        .and_then(|b| std::fs::write(file, b))
    {
        debug!("keeping {}: {e}", file.display());
    }
    Ok(seen.release)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_ends_and_a_wrong_clock_does_not_keep_it() {
        let seen = Seen {
            registry: String::new(),
            release: None,
            until: 1_000_000,
        };
        assert!(seen.is_fresh(999_999) && seen.is_fresh(1_000_000 - DAY_SECS));
        assert!(!seen.is_fresh(1_000_000));
        assert!(!seen.is_fresh(1_000_000 - DAY_SECS - 1));
    }

    #[test]
    fn a_failed_look_is_repeated_soon_and_another_list_forgets() {
        let tmp = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(tmp.path());
        std::fs::create_dir_all(paths.config_dir()).expect("folder");
        std::fs::create_dir_all(paths.data_dir()).expect("folder");
        let set = |name: &str| {
            let text = format!("[registry]\nurl = \"file:///{name}/\"\n");
            std::fs::write(paths.config_file(), text).expect("config");
        };
        set("no-such-list");
        let file = paths.data_dir().join("newest.json");
        let registry = installer::load_config(&paths)
            .expect("config")
            .registry_url();
        let old = Seen {
            registry: registry.clone(),
            release: Some(AppRelease {
                version: "999.0".into(),
                url: "https://env.javal.ge".into(),
                platforms: Default::default(),
            }),
            until: 1,
        };
        std::fs::write(&file, serde_json::to_vec(&old).expect("json")).expect("file");
        assert!(get(&paths, true).is_err());
        assert!(get(&paths, false).expect("last known").newer);
        let kept = Seen::read(&file, &registry).expect("kept");
        let now = installer::now_secs();
        assert!(kept.is_fresh(now) && !kept.is_fresh(now + RETRY_SECS));
        set("another-list");
        assert_eq!(get(&paths, false).expect("nothing known").release, None);
    }
}
