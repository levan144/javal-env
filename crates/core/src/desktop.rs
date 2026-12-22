//! Open a folder in the user's file manager, terminal or code editor, for
//! clients that run in the user's session (CLI, desktop app).
//!
//! Only programs from the tables below run, by full path and without a
//! shell. The folder is passed as one argument or as the working folder,
//! never inside a command line another program would parse: Windows Terminal
//! reads `;` in its arguments as a new command.

use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::launch::{Console, spawn_detached};

/// A program found on this computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Tool {
    /// `folder`, `terminal`, or an editor such as `vscode`.
    pub id: &'static str,
    /// For people: "VS Code".
    pub label: &'static str,
    #[serde(skip)]
    exe: PathBuf,
    #[serde(skip)]
    run: Run,
}

/// How a program is told the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run {
    /// These arguments, then the folder.
    Argument(&'static [&'static str]),
    /// These arguments, started in the folder.
    Inside(&'static [&'static str]),
    /// As `Inside`, in a new console window (Windows).
    #[cfg_attr(not(windows), allow(dead_code))]
    Console(&'static [&'static str]),
}

/// Where a program may be: a base folder's variable and the path below it.
/// Several entries with one id are tried in order.
struct Known {
    id: &'static str,
    label: &'static str,
    base: &'static str,
    /// Parts separated by `/`. One ending in `*` matches any ending, the
    /// highest version first.
    path: &'static str,
    run: Run,
}

const fn known(
    id: &'static str,
    label: &'static str,
    base: &'static str,
    path: &'static str,
    run: Run,
) -> Known {
    Known {
        id,
        label,
        base,
        path,
        run,
    }
}

const ARG: Run = Run::Argument(&[]);

#[cfg(windows)]
const KNOWN: &[Known] = &[
    known(
        "folder",
        "Folder",
        "SystemRoot",
        "explorer.exe",
        Run::Inside(&["."]),
    ),
    known(
        "terminal",
        "Terminal",
        "LOCALAPPDATA",
        "Microsoft/WindowsApps/wt.exe",
        Run::Inside(&["-d", "."]),
    ),
    known(
        "terminal",
        "Terminal",
        "SystemRoot",
        "System32/WindowsPowerShell/v1.0/powershell.exe",
        Run::Console(&["-NoLogo"]),
    ),
    known(
        "vscode",
        "VS Code",
        "LOCALAPPDATA",
        "Programs/Microsoft VS Code/Code.exe",
        ARG,
    ),
    known(
        "vscode",
        "VS Code",
        "ProgramFiles",
        "Microsoft VS Code/Code.exe",
        ARG,
    ),
    known(
        "cursor",
        "Cursor",
        "LOCALAPPDATA",
        "Programs/cursor/Cursor.exe",
        ARG,
    ),
    known("cursor", "Cursor", "ProgramFiles", "cursor/Cursor.exe", ARG),
    known(
        "phpstorm",
        "PhpStorm",
        "LOCALAPPDATA",
        "Programs/PhpStorm*/bin/phpstorm64.exe",
        ARG,
    ),
    known(
        "phpstorm",
        "PhpStorm",
        "ProgramFiles",
        "JetBrains/PhpStorm*/bin/phpstorm64.exe",
        ARG,
    ),
    known(
        "windsurf",
        "Windsurf",
        "LOCALAPPDATA",
        "Programs/Windsurf/Windsurf.exe",
        ARG,
    ),
    known(
        "vscodium",
        "VSCodium",
        "LOCALAPPDATA",
        "Programs/VSCodium/VSCodium.exe",
        ARG,
    ),
    known(
        "vscodium",
        "VSCodium",
        "ProgramFiles",
        "VSCodium/VSCodium.exe",
        ARG,
    ),
    known(
        "sublime",
        "Sublime Text",
        "ProgramFiles",
        "Sublime Text/sublime_text.exe",
        ARG,
    ),
    known("zed", "Zed", "LOCALAPPDATA", "Programs/Zed/Zed.exe", ARG),
];

#[cfg(target_os = "macos")]
const KNOWN: &[Known] = &[
    known("folder", "Folder", "/", "usr/bin/open", ARG),
    known(
        "terminal",
        "Terminal",
        "/",
        "usr/bin/open",
        Run::Argument(&["-a", "Terminal"]),
    ),
    known(
        "vscode",
        "VS Code",
        "/",
        "Applications/Visual Studio Code.app/Contents/Resources/app/bin/code",
        ARG,
    ),
    known(
        "phpstorm",
        "PhpStorm",
        "/",
        "Applications/PhpStorm.app/Contents/MacOS/phpstorm",
        ARG,
    ),
];

#[cfg(all(unix, not(target_os = "macos")))]
const KNOWN: &[Known] = &[
    known("folder", "Folder", "PATH", "xdg-open", ARG),
    known(
        "terminal",
        "Terminal",
        "PATH",
        "x-terminal-emulator",
        Run::Inside(&[]),
    ),
    known(
        "terminal",
        "Terminal",
        "PATH",
        "gnome-terminal",
        Run::Inside(&[]),
    ),
    known("terminal", "Terminal", "PATH", "konsole", Run::Inside(&[])),
    known("terminal", "Terminal", "PATH", "xterm", Run::Inside(&[])),
    known("vscode", "VS Code", "PATH", "code", ARG),
    known("cursor", "Cursor", "PATH", "cursor", ARG),
    known("phpstorm", "PhpStorm", "PATH", "phpstorm", ARG),
    known("vscodium", "VSCodium", "PATH", "codium", ARG),
    known("sublime", "Sublime Text", "PATH", "subl", ARG),
    known("zed", "Zed", "PATH", "zed", ARG),
];

/// Programs on this computer that can open a folder: the file manager, a
/// terminal, then editors.
pub fn tools() -> Vec<Tool> {
    find(KNOWN, &bases)
}

/// Open `folder` with the tool `id`.
pub fn open(id: &str, folder: &Path) -> io::Result<()> {
    let all = tools();
    let Some(tool) = all.iter().find(|t| t.id == id) else {
        let ids: Vec<_> = all.iter().map(|t| t.id).collect();
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "`{id}` was not found on this computer; found: {}",
                ids.join(", ")
            ),
        ));
    };
    if !folder.is_absolute() || !folder.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("folder {} does not exist", folder.display()),
        ));
    }
    let (args, cwd, console) = match tool.run {
        Run::Argument(args) => (args, None, Console::None),
        Run::Inside(args) => (args, Some(folder), Console::None),
        Run::Console(args) => (args, Some(folder), Console::New),
    };
    let mut args: Vec<&std::ffi::OsStr> = args.iter().map(AsRef::as_ref).collect();
    if cwd.is_none() {
        args.push(folder.as_os_str());
    }
    spawn_detached(&tool.exe, &args, cwd, console)
        .map_err(|e| io::Error::new(e.kind(), format!("starting {}: {e}", tool.exe.display())))
}

/// Folders a table's `base` stands for.
fn bases(base: &str) -> Vec<PathBuf> {
    if base == "/" {
        return vec![PathBuf::from("/")];
    }
    std::env::var_os(base)
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default()
}

fn find(known: &[Known], bases: &dyn Fn(&str) -> Vec<PathBuf>) -> Vec<Tool> {
    let mut found: Vec<Tool> = Vec::new();
    for k in known {
        if found.iter().any(|t| t.id == k.id) {
            continue;
        }
        let exe = bases(k.base)
            .into_iter()
            // A relative entry would depend on the folder we run in.
            .filter(|b| b.is_absolute())
            .find_map(|b| locate(b, k.path));
        if let Some(exe) = exe {
            found.push(Tool {
                id: k.id,
                label: k.label,
                exe,
                run: k.run,
            });
        }
    }
    found
}

/// The program at `path` (see [`Known::path`]) below `base`.
fn locate(base: PathBuf, path: &str) -> Option<PathBuf> {
    let (part, rest) = match path.split_once('/') {
        Some((part, rest)) => (part, Some(rest)),
        None => (path, None),
    };
    let candidates = match part.strip_suffix('*') {
        Some(prefix) => {
            let mut names: Vec<String> = std::fs::read_dir(&base)
                .ok()?
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .filter(|n| n.starts_with(prefix))
                .collect();
            names.sort_by_key(|n| std::cmp::Reverse(numbers(n)));
            names.into_iter().map(|n| base.join(n)).collect()
        }
        None => vec![base.join(part)],
    };
    candidates.into_iter().find_map(|c| match rest {
        Some(rest) => locate(c, rest),
        // Windows Terminal's file is a store link that `metadata` cannot
        // follow, so ask about the link itself.
        None => c.symlink_metadata().is_ok_and(|m| !m.is_dir()).then_some(c),
    })
}

/// The numbers in a name, to order `2024.10` after `2024.9`.
fn numbers(name: &str) -> Vec<u64> {
    name.split(|c: char| !c.is_ascii_digit())
        .filter_map(|n| n.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, "").expect("file");
    }

    #[test]
    fn finds_the_first_place_and_the_newest_version() {
        const TABLE: &[Known] = &[
            known("vscode", "VS Code", "USER", "Code/code.exe", ARG),
            known("vscode", "VS Code", "ALL", "Code/code.exe", ARG),
            known(
                "phpstorm",
                "PhpStorm",
                "ALL",
                "Jet/PhpStorm*/bin/ps.exe",
                ARG,
            ),
            known("zed", "Zed", "ALL", "Zed/zed.exe", ARG),
        ];
        let dir = tempfile::tempdir().expect("tmp");
        let base = dir.path().to_owned();
        for f in [
            "Code/code.exe",
            "Jet/PhpStorm 2024.9/bin/ps.exe",
            "Jet/PhpStorm 2024.10/bin/ps.exe",
            // Left over by an uninstall.
            "Jet/PhpStorm 2025.1/bin/old.txt",
            "Jet/WebStorm 2026.1/bin/ps.exe",
        ] {
            touch(&base.join(f));
        }
        let bases = |b: &str| match b {
            "ALL" => vec![PathBuf::from("relative"), base.clone()],
            _ => Vec::new(),
        };
        let found = find(TABLE, &bases);
        let ids: Vec<_> = found.iter().map(|t| t.id).collect();
        assert_eq!(ids, ["vscode", "phpstorm"]);
        assert_eq!(found[1].exe, base.join("Jet/PhpStorm 2024.10/bin/ps.exe"));
    }

    #[test]
    fn unknown_tools_and_folders_are_refused() {
        let dir = tempfile::tempdir().expect("tmp");
        let e = open("cmd /c calc", dir.path()).expect_err("unknown tool");
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        if let Some(t) = tools().first() {
            assert!(open(t.id, &dir.path().join("gone")).is_err());
            assert!(open(t.id, Path::new(".")).is_err());
        }
    }

    /// The file manager and a terminal ship with Windows.
    #[cfg(windows)]
    #[test]
    fn windows_has_a_folder_and_a_terminal() {
        let ids: Vec<_> = tools().iter().map(|t| t.id).collect();
        assert_eq!(ids[..2], ["folder", "terminal"]);
    }
}
