//! Reading the TOML files people keep: `config.toml`, the sites and
//! `javal-env.toml`.
//!
//! A file without `version` has format 1. A later format says so with
//! `version = 2`, and then this release names the reason instead of
//! tripping over a field it does not know, or worse, misreading one.

use serde::de::{DeserializeOwned, Error as _};

/// The format this release reads.
pub const FORMAT: u32 = 1;

/// Parse a file, checking its `version` first.
pub fn from_toml<T: DeserializeOwned>(text: &str) -> Result<T, toml::de::Error> {
    #[derive(serde::Deserialize)]
    struct Head {
        version: Option<u32>,
    }
    // What is wrong with an unreadable file is said by the full parse.
    match toml::from_str::<Head>(text).ok().and_then(|h| h.version) {
        None => toml::from_str(text),
        Some(FORMAT) => {
            let mut table: toml::Table = toml::from_str(text)?;
            table.remove("version");
            table.try_into()
        }
        Some(v) => Err(toml::de::Error::custom(format!(
            "the file has format version {v}, and this release reads version {FORMAT}; \
             update Javal Env"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::ProjectFile;

    #[test]
    fn version_is_optional_and_checked_first() {
        let plain: ProjectFile = from_toml("[tools]\nphp = \"8.3\"\n").expect("no version");
        let one: ProjectFile = from_toml("version = 1\n[tools]\nphp = \"8.3\"\n").expect("1");
        assert_eq!(plain, one);
        let e = from_toml::<ProjectFile>("version = 2\nnew = true\n").expect_err("newer");
        assert!(e.to_string().contains("update Javal Env"), "{e}");
        let e = from_toml::<ProjectFile>("version = \"x\"\n").expect_err("not a number");
        assert!(e.to_string().contains("version"), "{e}");
        assert!(from_toml::<ProjectFile>("version = 1\nnew = true\n").is_err());
    }
}
