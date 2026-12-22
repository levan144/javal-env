//! `jve plugin new`: a folder to start a plugin from. The files are in
//! `templates/`, written for a plugin called `mything`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use javal_env_core::module::{Catalog, Manifest, Origin, is_valid_id};
use javal_env_core::plugin::PLUGIN_FILE;

/// Files of a plugin without code.
const PLAIN: &[(&str, &str)] = &[
    (
        "plugin.toml",
        include_str!("../templates/plugin/plugin.toml"),
    ),
    ("README.md", include_str!("../templates/plugin/README.md")),
    (
        "templates/mything.conf",
        include_str!("../templates/plugin/templates/mything.conf"),
    ),
];

/// Files of a plugin with code, and the source of that code.
const CODE: &[(&str, &str)] = &[
    (
        "README.md",
        include_str!("../templates/plugin-code/README.md"),
    ),
    (
        "plugin/plugin.toml",
        include_str!("../templates/plugin-code/plugin/plugin.toml"),
    ),
    (
        "plugin/README.md",
        include_str!("../templates/plugin-code/plugin/README.md"),
    ),
    (
        "code/Cargo.toml",
        include_str!("../templates/plugin-code/code/Cargo.toml"),
    ),
    ("code/.gitignore", "/target\n"),
    (
        "code/src/lib.rs",
        include_str!("../templates/plugin-code/code/src/lib.rs"),
    ),
    (
        "code/wit/plugin.wit",
        include_str!("../../wasm/wit/plugin.wit"),
    ),
];

/// Write a new plugin with this id and return its folder: `dir`, or one
/// named after the last part of the id.
pub fn create(id: &str, dir: Option<&Path>, code: bool) -> anyhow::Result<PathBuf> {
    if !is_valid_id(id) {
        bail!(
            "`{id}` is not a plugin id; use a reverse domain of yours in lower case, like \
             dev.example.mything"
        );
    }
    let short = id.rsplit('.').next().unwrap_or(id);
    let dir = std::path::absolute(dir.unwrap_or(Path::new(short)))?;
    if dir.exists() {
        let mut entries =
            fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?;
        if entries.next().is_some() {
            bail!("{} already exists and is not empty", dir.display());
        }
    }
    let name = display_name(short);
    let fill = |text: &str| {
        // The id holds the short name, so it goes first.
        text.replace("dev.example.mything", "\0")
            .replace("mything", short)
            .replace("My Thing", &name)
            .replace('\0', id)
    };
    let files = if code { CODE } else { PLAIN };
    // Refuse a name that could never be installed before writing anything.
    for (_, text) in files.iter().filter(|(p, _)| p.ends_with(PLUGIN_FILE)) {
        check(&fill(text), &dir).with_context(|| format!("`{id}` cannot be used"))?;
    }
    for (path, text) in files {
        let to = dir.join(fill(path));
        // The interface is not ours to change.
        let text = if path.ends_with(".wit") {
            (*text).to_owned()
        } else {
            fill(text)
        };
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        fs::write(&to, text).with_context(|| format!("writing {}", to.display()))?;
    }
    Ok(dir)
}

/// The checks an install makes on a manifest: its own rules, and no clash with
/// a built-in module.
fn check(manifest: &str, dir: &Path) -> anyhow::Result<()> {
    let origin = Origin::Plugin {
        dir: dir.to_path_buf(),
        official: false,
    };
    let m = Manifest::parse_as(PLUGIN_FILE, manifest, origin, &BTreeMap::new())?;
    let mut modules = Catalog::builtin()?.all().to_vec();
    modules.push(m);
    Catalog::from_manifests(modules)?;
    Ok(())
}

/// `my-thing` as `My Thing`.
fn display_name(short: &str) -> String {
    let words = short.split('-').filter(|w| !w.is_empty()).map(|w| {
        let mut chars = w.chars();
        chars
            .next()
            .map(|c| c.to_ascii_uppercase().to_string() + chars.as_str())
            .unwrap_or_default()
    });
    words.collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use javal_env_core::plugin;

    use super::*;

    #[test]
    fn a_new_plugin_lints_and_carries_its_name() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = create("com.acme.mail-box2", Some(&tmp.path().join("p")), false).expect("new");
        let m = plugin::lint(&dir, false).expect("lint");
        assert_eq!(
            (m.id.as_str(), m.name.as_str()),
            ("com.acme.mail-box2", "Mail Box2")
        );
        assert_eq!(m.services[0].name, "mail-box2");
        assert!(dir.join("templates/mail-box2.conf").is_file());
        for f in ["plugin.toml", "README.md"] {
            let text = fs::read_to_string(dir.join(f)).expect("read");
            assert!(!text.to_lowercase().contains("mything"), "{f}");
        }
    }

    #[test]
    fn an_id_may_hold_the_template_name() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = create("org.mything.app", Some(tmp.path()), false).expect("empty folder is fine");
        assert_eq!(
            plugin::lint(&dir, false).expect("lint").id,
            "org.mything.app"
        );
    }

    #[test]
    fn bad_ids_and_full_folders_are_refused() {
        let tmp = tempfile::tempdir().expect("tmp");
        for id in ["mything", "../a.b.c", "Dev.Example.Thing", "a.b."] {
            let e = create(id, Some(&tmp.path().join("x")), false).expect_err(id);
            assert!(e.to_string().contains("is not a plugin id"), "{e}");
        }
        let long = format!("dev.example.{}", "a".repeat(65));
        for (id, why) in [
            ("dev.example.php-tools", "reserved for PHP pools"),
            ("dev.example.nginx", "nginx"),
            ("ge.javal.env.thing", "reserved for official modules"),
            (long.as_str(), "invalid tool"),
        ] {
            let e = create(id, Some(&tmp.path().join("x")), true).expect_err(id);
            assert!(format!("{e:#}").contains(why), "{e:#}");
        }
        assert!(!tmp.path().join("x").exists());
        fs::write(tmp.path().join("mine"), "x").expect("write");
        let e = create("dev.example.a", Some(tmp.path()), true).expect_err("full");
        assert!(e.to_string().contains("not empty"), "{e}");
        assert_eq!(fs::read_dir(tmp.path()).expect("read").count(), 1);
    }
}
