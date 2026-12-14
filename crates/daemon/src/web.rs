//! Web pages that modules' services serve (`[[web]]` in a manifest), such as
//! Mailpit's inbox. The front proxy gives each one a `.test` name, so the
//! user opens `https://mailpit.test/` instead of remembering a port.
//!
//! Names are shared with sites. The user's sites win, then built-in sites
//! (phpMyAdmin), then pages of built-in modules, official plugins and other
//! plugins, in that order; a page that loses keeps working on its port and
//! says why it has no name.

use std::collections::BTreeSet;

use javal_env_core::config::Config;
use javal_env_core::module::{Manifest, Origin};
use javal_env_core::paths::Paths;
use javal_env_core::rpc::WebPage;

use crate::installer::InstallError;

type Result<T> = std::result::Result<T, InstallError>;

/// One `[[web]]` page of an enabled module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub module: String,
    pub service: String,
    pub domain: String,
    pub port: u16,
    pub label: Option<String>,
    /// Why the name does not reach it (another site or page has it).
    pub problem: Option<String>,
}

impl Page {
    /// Key for its certificate files, which share a folder with sites'
    /// (named after the site). `_` cannot start a site name, so the two
    /// never clash.
    pub fn cert_key(&self) -> String {
        format!("_web-{}", self.domain)
    }

    pub fn info(&self) -> WebPage {
        WebPage {
            domain: self.domain.clone(),
            url: format!("https://{}/", self.domain),
            service: self.service.clone(),
            port: self.port,
            label: self.label.clone(),
            problem: self.problem.clone(),
        }
    }
}

fn rank(m: &Manifest) -> u8 {
    match m.origin {
        Origin::Builtin => 0,
        Origin::Plugin { official: true, .. } => 1,
        Origin::Plugin {
            official: false, ..
        } => 2,
    }
}

/// Pages of `m`, without checking names against anything else.
pub fn pages_of(m: &Manifest) -> Vec<Page> {
    m.web
        .iter()
        .filter_map(|w| {
            let service = w.service_of(m)?;
            Some(Page {
                module: m.id.clone(),
                service: service.name.clone(),
                domain: w.domain_of(m),
                port: w.port,
                label: w.label.as_ref().map(|l| l.get("en").to_owned()),
                problem: None,
            })
        })
        .collect()
}

/// Pages of every enabled module, with `problem` set on those whose name a
/// site or an earlier page already uses, and on all of them while the
/// front proxy is off (nothing serves the names then).
pub fn pages(paths: &Paths) -> Result<Vec<Page>> {
    let config =
        Config::load(&paths.config_file()).map_err(|e| InstallError::Invalid(e.to_string()))?;
    let enabled = config.enabled_modules();
    let catalog = crate::modules::catalog(paths)?;
    let mut modules: Vec<&Manifest> = catalog
        .all()
        .iter()
        .filter(|m| !m.web.is_empty() && enabled.contains(&m.id))
        .collect();
    modules.sort_by_key(|m| rank(m));
    let sites = crate::sites::load_sites(paths)?;
    let proxy_off = !config.front_proxy();
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for m in modules {
        for mut p in pages_of(m) {
            if proxy_off {
                p.problem = Some(
                    "the front proxy is off; turn it on with `jve settings --front-proxy on`"
                        .to_owned(),
                );
            } else if let Some(s) = sites.iter().find(|s| s.domain() == p.domain) {
                p.problem = Some(format!("site `{}` uses {}", s.name, p.domain));
            } else if !taken.insert(p.domain.clone()) {
                p.problem = Some(format!("another module's page uses {}", p.domain));
            }
            out.push(p);
        }
    }
    Ok(out)
}

/// Every name this machine serves, as `(certificate key, domain)`: sites
/// plus the web pages that got their name. Certificates and the hosts file
/// follow this list.
pub fn local_names(paths: &Paths) -> Result<Vec<(String, String)>> {
    let mut names: Vec<(String, String)> = crate::sites::load_sites(paths)?
        .iter()
        .map(|s| (s.name.clone(), s.domain()))
        .collect();
    names.extend(
        pages(paths)?
            .into_iter()
            .filter(|p| p.problem.is_none())
            .map(|p| (p.cert_key(), p.domain)),
    );
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn plugin(paths: &Paths, id: &str, tool: &str, domain: Option<&str>) {
        let dir = javal_env_core::plugin::plugin_dir(paths, id);
        fs::create_dir_all(&dir).expect("dir");
        let domain = domain
            .map(|d| format!("domain = \"{d}\"\n"))
            .unwrap_or_default();
        fs::write(
            dir.join("plugin.toml"),
            format!(
                "api = 1\nid = \"{id}\"\nname = \"{tool}\"\nversion = \"1.0.0\"\ntool = \"{tool}\"\n\
                 category = \"mail\"\n[[services]]\nname = \"{tool}\"\nbinary = \"{tool}\"\n\
                 ports = [8025]\n[[web]]\n{domain}port = 8025\n"
            ),
        )
        .expect("plugin.toml");
    }

    fn enable(paths: &Paths, ids: &[&str]) {
        fs::create_dir_all(paths.config_dir()).expect("config dir");
        let list: Vec<String> = ids.iter().map(|i| format!("\"{i}\"")).collect();
        fs::write(
            paths.config_file(),
            format!("[modules]\nenabled = [{}]\n", list.join(", ")),
        )
        .expect("config");
    }

    #[test]
    fn names_are_shared_with_sites() {
        let tmp = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(tmp.path());
        plugin(&paths, "com.example.inbox", "inbox", None);
        plugin(&paths, "com.example.other", "other", Some("inbox.test"));
        plugin(&paths, "com.example.off", "off", None);
        enable(&paths, &["com.example.inbox", "com.example.other"]);

        let found = pages(&paths).expect("pages");
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].domain, "inbox.test");
        assert_eq!(found[0].problem, None);
        assert_eq!(found[0].service, "inbox");
        assert!(
            found[1]
                .problem
                .as_deref()
                .unwrap_or("")
                .contains("another")
        );
        let names = local_names(&paths).expect("names");
        assert_eq!(
            names,
            vec![("_web-inbox.test".to_owned(), "inbox.test".to_owned())]
        );

        // A user site with the same name wins.
        let www = tmp.path().join("www");
        fs::create_dir_all(&www).expect("www");
        crate::sites::add(
            &paths,
            javal_env_core::rpc::SiteAddParams {
                name: "mine".into(),
                root: www.display().to_string(),
                domain: Some("inbox.test".into()),
                ..Default::default()
            },
        )
        .expect("site");
        let found = pages(&paths).expect("pages");
        assert!(found[0].problem.as_deref().unwrap_or("").contains("mine"));
        let names = local_names(&paths).expect("names");
        assert_eq!(names, vec![("mine".to_owned(), "inbox.test".to_owned())]);
    }

    #[test]
    fn pages_have_no_name_while_the_proxy_is_off() {
        let tmp = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(tmp.path());
        plugin(&paths, "com.example.inbox", "inbox", None);
        enable(&paths, &["com.example.inbox"]);
        let mut config = fs::read_to_string(paths.config_file()).expect("config");
        config.push_str("[services]\nfront_proxy = false\n");
        fs::write(paths.config_file(), config).expect("config");
        let found = pages(&paths).expect("pages");
        assert!(
            found[0]
                .problem
                .as_deref()
                .unwrap_or("")
                .contains("front proxy is off")
        );
        assert!(local_names(&paths).expect("names").is_empty());
    }
}
