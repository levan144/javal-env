//! `jve path`: puts the commands on the user's `PATH`. The installer runs
//! it, because an installer script cuts long values short.

use std::path::{Path, PathBuf};

use anyhow::Context;
use javal_env_core::paths::Paths;

/// The shims, before the programs of the app itself.
fn folders(paths: &Paths) -> anyhow::Result<Vec<PathBuf>> {
    let exe = std::env::current_exe().context("finding this program's folder")?;
    let own = exe.parent().context("this program has no folder")?;
    Ok(vec![paths.shims_dir(), own.to_owned()])
}

/// Add the folders to the front of the user's `PATH`, or take them out.
/// Returns whether it changed.
pub fn change(paths: &Paths, add: bool) -> anyhow::Result<bool> {
    let folders = folders(paths)?;
    let names: Vec<String> = folders.iter().map(|f| f.display().to_string()).collect();
    os::edit(|old| edited(old, &names, add))
}

/// What to do when the shims are not on `PATH`.
pub fn advice(shims: &Path) -> String {
    if cfg!(windows) {
        "run `jve path add` and open a new terminal".to_owned()
    } else {
        format!("add {} to PATH and open a new terminal", shims.display())
    }
}

/// `path` with `folders` in front, or without them. Everything else stays as
/// it is, `%VARIABLES%` and empty parts included.
#[cfg_attr(not(windows), allow(dead_code))]
fn edited(path: &str, folders: &[String], add: bool) -> String {
    let plain = |s: &str| {
        s.trim()
            .trim_matches('"')
            .trim_end_matches(['\\', '/'])
            .to_lowercase()
    };
    let ours: Vec<String> = folders.iter().map(|f| plain(f)).collect();
    let others = path.split(';').filter(|p| !ours.contains(&plain(p)));
    let mut parts: Vec<&str> = Vec::new();
    if add {
        parts.extend(folders.iter().map(String::as_str));
    }
    if !path.is_empty() {
        parts.extend(others);
    }
    parts.join(";")
}

#[cfg(windows)]
mod os {
    use std::io;

    use anyhow::{Context, bail};
    use winreg::enums::{HKEY_CURRENT_USER, REG_EXPAND_SZ, REG_SZ, RegType};
    use winreg::types::FromRegValue;
    use winreg::{RegKey, RegValue};

    /// Change the value with `f`, keeping its type.
    pub fn edit(f: impl FnOnce(&str) -> String) -> anyhow::Result<bool> {
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey("Environment")
            .context("opening the user's environment variables")?;
        let (old, kind): (String, RegType) = match key.get_raw_value("Path") {
            Ok(v) if matches!(v.vtype, REG_SZ | REG_EXPAND_SZ) => (
                String::from_reg_value(&v).context("reading the user's PATH")?,
                v.vtype,
            ),
            Ok(v) => bail!("the user's PATH has the unexpected type {:?}", v.vtype),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (String::new(), REG_EXPAND_SZ),
            Err(e) => return Err(e).context("reading the user's PATH"),
        };
        let new = f(&old);
        if new == old {
            return Ok(false);
        }
        let bytes = new
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<u8>>();
        key.set_raw_value(
            "Path",
            &RegValue {
                bytes: bytes.into(),
                vtype: kind,
            },
        )
        .context("saving the user's PATH")?;
        announce();
        Ok(true)
    }

    /// Tell the desktop, so that terminals opened from now on see it.
    #[allow(unsafe_code)]
    fn announce() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
        };
        let what: Vec<u16> = "Environment\0".encode_utf16().collect();
        // SAFETY: `what` is a null-terminated string that outlives the call,
        // and a null result pointer is allowed.
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                what.as_ptr() as isize,
                SMTO_ABORTIFHUNG,
                1000,
                std::ptr::null_mut(),
            );
        }
    }
}

#[cfg(not(windows))]
mod os {
    pub fn edit(_: impl FnOnce(&str) -> String) -> anyhow::Result<bool> {
        anyhow::bail!("only Windows keeps PATH in one place; add it to your shell's profile")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_keeps_what_is_not_ours() {
        let ours = [
            r"C:\u\Javal\Env\shims".to_owned(),
            r"C:\u\Javal Env".to_owned(),
        ];
        let old = r"%USERPROFILE%\bin;;C:\Tools\";
        let with = edited(old, &ours, true);
        assert_eq!(
            with,
            r"C:\u\Javal\Env\shims;C:\u\Javal Env;%USERPROFILE%\bin;;C:\Tools\"
        );
        assert_eq!(edited(&with, &ours, true), with, "twice is once");
        assert_eq!(edited(&with, &ours, false), old);
        // Written by hand, further back and in another way.
        let by_hand = r#"C:\Tools;"c:\U\javal\env\SHIMS\""#;
        assert_eq!(edited(by_hand, &ours, false), r"C:\Tools");
        assert_eq!(edited("", &ours[..1], true), ours[0]);
        assert_eq!(edited(&ours[0], &ours, false), "");
    }
}
