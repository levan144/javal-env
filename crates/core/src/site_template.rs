//! What a new site can start from: Laravel, WordPress, an empty PHP project.
//! A template is one file in `site-templates/`; the daemon follows it.

use std::collections::BTreeMap;

use serde::Deserialize;

/// Ways to fill a new project folder. All optional, done in this order.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteTemplate {
    /// Name of its file, such as `laravel`.
    #[serde(skip)]
    pub id: String,
    pub name: String,
    pub description: String,
    /// Registry tool whose newest archive is unpacked into the folder.
    pub unpack: Option<String>,
    /// Text files, by path in the folder.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    /// A command of Javal Env (`composer`) with arguments, run in the folder.
    #[serde(default)]
    pub run: Vec<String>,
    /// Service that gets a database and a user for the site.
    pub database: Option<String>,
    /// Settings file made from a sample in the folder.
    pub config: Option<ConfigFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    pub from: String,
    pub to: String,
    /// Text in the sample to what replaces it, which may use `{database}`,
    /// `{user}`, `{password}`, `{host}` and `{port}`.
    #[serde(default)]
    pub replace: BTreeMap<String, String>,
    /// Text whose every place gets a random value of its own.
    pub secret: Option<String>,
}

const BUILTIN: &[(&str, &str)] = &[
    ("laravel", include_str!("../site-templates/laravel.toml")),
    (
        "wordpress",
        include_str!("../site-templates/wordpress.toml"),
    ),
    ("php", include_str!("../site-templates/php.toml")),
];

/// The templates of this build, in the order to show them.
pub fn all() -> Result<Vec<SiteTemplate>, String> {
    BUILTIN
        .iter()
        .map(|(id, text)| {
            let mut t: SiteTemplate =
                toml::from_str(text).map_err(|e| format!("site template {id}: {e}"))?;
            (*id).clone_into(&mut t.id);
            Ok(t)
        })
        .collect()
}

impl ConfigFile {
    /// The settings file for `sample`. `values` are plain names, ports and
    /// letters-and-digits passwords, so they need no quoting.
    pub fn fill(
        &self,
        sample: &str,
        values: &[(&str, &str)],
        mut random: impl FnMut() -> String,
    ) -> Result<String, String> {
        let mut text = sample.to_owned();
        let missing = |what: &str| format!("{} no longer has `{what}`", self.from);
        for (from, to) in &self.replace {
            if !text.contains(from) {
                return Err(missing(from));
            }
            let to = values
                .iter()
                .fold(to.clone(), |t, (k, v)| t.replace(&format!("{{{k}}}"), v));
            text = text.replace(from, &to);
        }
        if let Some(secret) = &self.secret {
            if !text.contains(secret) {
                return Err(missing(secret));
            }
            while text.contains(secret) {
                text = text.replacen(secret, &random(), 1);
            }
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_templates_load() {
        let all = all().expect("templates");
        let ids: Vec<_> = all.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["laravel", "wordpress", "php"]);
        for t in &all {
            let config_needs_db = t.config.is_none() || t.database.is_some();
            assert!(config_needs_db, "{}", t.id);
            assert!(t.files.keys().all(|f| !f.contains("..")), "{}", t.id);
        }
    }

    #[test]
    fn wordpress_settings_are_filled() {
        let all = all().expect("templates");
        let config = all[1].config.as_ref().expect("config");
        let sample = "define( 'DB_NAME', 'database_name_here' );\n\
                      define( 'DB_USER', 'username_here' );\n\
                      define( 'DB_PASSWORD', 'password_here' );\n\
                      define( 'DB_HOST', 'localhost' );\n\
                      define( 'AUTH_KEY',  'put your unique phrase here' );\n\
                      define( 'NONCE_KEY', 'put your unique phrase here' );\n";
        let values = [
            ("database", "shop"),
            ("user", "shop"),
            ("password", "s3cret"),
            ("host", "127.0.0.1"),
            ("port", "3307"),
        ];
        let mut n = 0;
        let mut random = || {
            n += 1;
            format!("random{n}")
        };
        let text = config.fill(sample, &values, &mut random).expect("filled");
        assert_eq!(
            text,
            "define( 'DB_NAME', 'shop' );\n\
             define( 'DB_USER', 'shop' );\n\
             define( 'DB_PASSWORD', 's3cret' );\n\
             define( 'DB_HOST', '127.0.0.1:3307' );\n\
             define( 'AUTH_KEY',  'random1' );\n\
             define( 'NONCE_KEY', 'random2' );\n"
        );
        let e = config
            .fill("<?php", &values, &mut random)
            .expect_err("another sample");
        assert!(e.contains("no longer has"), "{e}");
    }
}
