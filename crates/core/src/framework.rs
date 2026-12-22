//! What a project folder holds: which framework, the folder to serve and
//! whether it needs PHP. Only looks at file names and a small
//! `package.json`; nothing of the project runs.

use std::io::Read;
use std::path::{Path, PathBuf};

/// Largest `package.json` read; a real one is a few KB.
const PACKAGE_MAX: u64 = 1 << 20;

/// Names of a folder looked at in search of PHP files.
const NAMES_MAX: usize = 2000;

/// Folders that a project serves or builds into, which say nothing about it.
const GENERIC: [&str; 6] = ["public", "web", "htdocs", "public_html", "www", "dist"];

/// A project recognised by files that only its framework has.
struct Rule {
    id: &'static str,
    label: &'static str,
    /// All must exist, relative to the project folder.
    files: &'static [&'static str],
    /// Folder to serve, relative to the project; empty for the project itself.
    serve: &'static str,
}

const fn rule(
    id: &'static str,
    label: &'static str,
    files: &'static [&'static str],
    serve: &'static str,
) -> Rule {
    Rule {
        id,
        label,
        files,
        serve,
    }
}

/// First match wins, so the plain PHP rules come last, and a project with an
/// `index.php` of its own is served as it is. A framework is one
/// line here.
const PHP: &[Rule] = &[
    rule(
        "laravel",
        "Laravel",
        &["artisan", "public/index.php"],
        "public",
    ),
    rule(
        "symfony",
        "Symfony",
        &["bin/console", "public/index.php"],
        "public",
    ),
    rule(
        "codeigniter",
        "CodeIgniter",
        &["spark", "public/index.php"],
        "public",
    ),
    rule(
        "magento",
        "Magento",
        &["bin/magento", "pub/index.php"],
        "pub",
    ),
    rule("craft", "Craft CMS", &["craft", "web/index.php"], "web"),
    rule("yii", "Yii", &["yii", "web/index.php"], "web"),
    rule("wordpress", "WordPress", &["web/wp-config.php"], "web"),
    rule(
        "wordpress",
        "WordPress",
        &["wp-includes", "wp-login.php"],
        "",
    ),
    rule("drupal", "Drupal", &["web/core/lib/Drupal.php"], "web"),
    rule("drupal", "Drupal", &["core/lib/Drupal.php"], ""),
    rule(
        "joomla",
        "Joomla",
        &["administrator/index.php", "libraries/src/Version.php"],
        "",
    ),
    rule("php", "PHP", &["index.php"], ""),
    rule("php", "PHP", &["public/index.php"], "public"),
];

/// Node frameworks by the package that marks them, with the port their dev
/// server uses. Those built on Vite come before Vite.
const NODE: &[(&str, &str, &str, u16)] = &[
    ("next", "nextjs", "Next.js", 3000),
    ("nuxt", "nuxt", "Nuxt", 3000),
    ("astro", "astro", "Astro", 4321),
    ("@angular/cli", "angular", "Angular", 4200),
    ("gatsby", "gatsby", "Gatsby", 8000),
    ("react-scripts", "react", "React", 3000),
    ("@vue/cli-service", "vue", "Vue", 8080),
    ("@sveltejs/kit", "sveltekit", "SvelteKit", 5173),
    ("vite", "vite", "Vite", 5173),
];

/// What [`detect`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    /// The project's own folder, the one to open in an editor.
    pub folder: PathBuf,
    /// The folder a web server should serve.
    pub root: PathBuf,
    /// `laravel`, `nextjs`...; none when nothing is recognised.
    pub kind: Option<&'static str>,
    /// `kind` for people: "Laravel".
    pub label: Option<&'static str>,
    pub php: bool,
    /// It runs its own server, on this port, instead of being served.
    pub port: Option<u16>,
}

impl Project {
    /// The framework's name; none for plain PHP or HTML files.
    pub fn framework(&self) -> Option<&'static str> {
        self.label
            .filter(|_| !matches!(self.kind, Some("php" | "static")))
    }
}

/// Look at `dir`: a project, or the folder a project serves (its `public`).
pub fn detect(dir: &Path) -> Project {
    // `C:\www\shop\public` belongs to the Laravel project above it.
    if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) {
        let served = |r: &&Rule| name.eq_ignore_ascii_case(r.serve) && matches(parent, r);
        if let Some(r) = PHP.iter().find(served) {
            return php_project(parent, dir.to_owned(), r);
        }
    }
    if let Some(r) = PHP.iter().find(|r| matches(dir, r)) {
        let root = if r.serve.is_empty() {
            dir.to_owned()
        } else {
            dir.join(r.serve)
        };
        return php_project(dir, root, r);
    }
    let (kind, label, port) = if let Some((kind, label, port)) = node_app(dir) {
        (Some(kind), Some(label), Some(port))
    } else if dir.join("manage.py").is_file() {
        (Some("django"), Some("Django"), Some(8000))
    } else if has_php_files(dir) {
        // Without PHP a web server would send their source.
        return Project {
            php: true,
            ..plain(dir, Some("php"), Some("PHP"), None)
        };
    } else if dir.join("index.html").is_file() {
        (Some("static"), Some("Static files"), None)
    } else {
        (None, None, None)
    };
    plain(dir, kind, label, port)
}

fn plain(
    dir: &Path,
    kind: Option<&'static str>,
    label: Option<&'static str>,
    port: Option<u16>,
) -> Project {
    Project {
        folder: dir.to_owned(),
        root: dir.to_owned(),
        kind,
        label,
        php: false,
        port,
    }
}

/// Whether PHP files lie directly in `dir`. Looks at a bounded number of
/// names: a folder of uploads can hold very many.
fn has_php_files(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|names| {
        names.take(NAMES_MAX).flatten().any(|e| {
            Path::new(&e.file_name())
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("php"))
        })
    })
}

fn matches(dir: &Path, r: &Rule) -> bool {
    r.files.iter().all(|f| dir.join(f).exists())
}

fn php_project(folder: &Path, root: PathBuf, r: &Rule) -> Project {
    Project {
        folder: folder.to_owned(),
        root,
        kind: Some(r.id),
        label: Some(r.label),
        php: true,
        port: None,
    }
}

fn node_app(dir: &Path) -> Option<(&'static str, &'static str, u16)> {
    let file = dir.join("package.json");
    // Never open a pipe or a device by that name.
    if !file.is_file() {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(file)
        .ok()?
        .take(PACKAGE_MAX)
        .read_to_string(&mut text)
        .ok()?;
    let v: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let has = |name: &str| {
        ["dependencies", "devDependencies"]
            .iter()
            .any(|k| v[*k].get(name).is_some())
    };
    let (_, kind, label, port) = NODE.iter().find(|(package, ..)| has(package))?;
    let script = v["scripts"]["dev"]
        .as_str()
        .or_else(|| v["scripts"]["start"].as_str());
    Some((kind, label, script.and_then(port_flag).unwrap_or(*port)))
}

/// The port in `next dev -p 4000`, `vite --port=4000`.
fn port_flag(script: &str) -> Option<u16> {
    let mut words = script.split_whitespace();
    while let Some(w) = words.next() {
        let port = match w.split_once('=') {
            Some(("--port", p)) => Some(p),
            None if w == "--port" || w == "-p" => words.next(),
            _ => None,
        };
        if let Some(p) = port.and_then(|p| p.parse().ok()).filter(|p| *p > 0) {
            return Some(p);
        }
    }
    None
}

/// A site name from a folder: `My Shop` gives `my-shop`, and so does
/// `My Shop/dist`. None when no letter or digit of it can be used.
pub fn site_name(folder: &Path) -> Option<String> {
    let own = folder
        .ancestors()
        .filter_map(Path::file_name)
        .find(|n| !GENERIC.iter().any(|g| n.eq_ignore_ascii_case(g)));
    let raw = own
        .or_else(|| folder.file_name())?
        .to_string_lossy()
        .to_ascii_lowercase();
    let mut name = String::new();
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c);
        } else if !name.is_empty() && !name.ends_with('-') {
            name.push('-');
        }
    }
    name.truncate(63);
    let name = name.trim_end_matches('-');
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tmp");
        for (f, text) in files {
            let path = dir.path().join(f);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            std::fs::write(path, text).expect("file");
        }
        dir
    }

    #[test]
    fn a_project_and_its_served_folder_are_the_same_project() {
        let dir = project(&[
            ("artisan", ""),
            ("public/index.php", ""),
            ("package.json", r#"{"devDependencies": {"vite": "7"}}"#),
        ]);
        let p = detect(dir.path());
        assert_eq!((p.kind, p.php, p.port), (Some("laravel"), true, None));
        assert_eq!(p.folder, dir.path());
        assert_eq!(p.framework(), Some("Laravel"));
        assert_eq!(p.root, dir.path().join("public"));
        assert_eq!(detect(&p.root), p);
        // Another folder of the project is not what it serves.
        std::fs::create_dir(dir.path().join("docs")).expect("docs");
        assert_eq!(detect(&dir.path().join("docs")).kind, None);
    }

    #[test]
    fn php_projects() {
        for (files, kind, serve) in [
            (
                &["bin/console", "public/index.php"][..],
                "symfony",
                "public",
            ),
            (&["bin/magento", "pub/index.php"], "magento", "pub"),
            (
                &["wp-includes/version.php", "wp-login.php", "index.php"],
                "wordpress",
                "",
            ),
            (&["web/wp-config.php", "web/index.php"], "wordpress", "web"),
            (&["core/lib/Drupal.php", "index.php"], "drupal", ""),
            (&["public/index.php"], "php", "public"),
            (&["index.php", "index.html"], "php", ""),
            (&["index.php", "public/index.php"], "php", ""),
            (&["index.html", "contact.PHP"], "php", ""),
        ] {
            let files: Vec<_> = files.iter().map(|f| (*f, "")).collect();
            let dir = project(&files);
            let p = detect(dir.path());
            assert_eq!(p.kind, Some(kind), "{files:?}");
            assert!(p.php, "{files:?}");
            assert_eq!(p.root.strip_prefix(dir.path()), Ok(Path::new(serve)));
        }
    }

    #[test]
    fn apps_with_their_own_server() {
        for (package, kind, port) in [
            (
                r#"{"dependencies": {"next": "16"}}"#,
                Some("nextjs"),
                Some(3000),
            ),
            (
                r#"{"dependencies": {"next": "16"}, "scripts": {"dev": "next dev -p 4000"}}"#,
                Some("nextjs"),
                Some(4000),
            ),
            (
                "\u{feff}{\"devDependencies\": {\"vite\": \"8\", \"@sveltejs/kit\": \"2\"}, \
                 \"scripts\": {\"dev\": \"vite --port=5200 --host\"}}",
                Some("sveltekit"),
                Some(5200),
            ),
            (r#"{"dependencies": {"left-pad": "1"}}"#, None, None),
            ("not json", None, None),
        ] {
            let p = detect(project(&[("package.json", package)]).path());
            assert_eq!((p.kind, p.port, p.php), (kind, port, false), "{package}");
        }
        let p = detect(project(&[("manage.py", "")]).path());
        assert_eq!((p.kind, p.port), (Some("django"), Some(8000)));
        let p = detect(project(&[("index.html", "")]).path());
        assert_eq!((p.kind, p.port), (Some("static"), None));
        assert_eq!(p.framework(), None);
        assert_eq!(detect(project(&[]).path()).kind, None);
        assert_eq!(detect(Path::new("/no/such/folder")).kind, None);
    }

    #[test]
    fn names_from_folders() {
        for (folder, name) in [
            ("/www/My Shop", Some("my-shop")),
            ("/www/api_v2.", Some("api-v2")),
            ("/www/My Shop/dist", Some("my-shop")),
            ("/www/blog/Public", Some("blog")),
            ("/www", Some("www")),
            ("/www/მაღაზია", None),
            ("/", None),
        ] {
            assert_eq!(site_name(Path::new(folder)).as_deref(), name, "{folder}");
        }
        let long = format!("/{}", "a".repeat(80));
        assert_eq!(site_name(Path::new(&long)).map(|n| n.len()), Some(63));
    }
}
