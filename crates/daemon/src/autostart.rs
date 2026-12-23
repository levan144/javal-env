//! Start with Windows: the app's entry in the user's `Run` key, which is
//! also where Task Manager shows it. The entry itself is the setting.

use std::io;

/// Whether the app starts when the user signs in; `None` where that is not
/// offered.
pub fn get() -> io::Result<Option<bool>> {
    os::get()
}

pub fn set(on: bool) -> io::Result<()> {
    os::set(on)
}

#[cfg(windows)]
mod os {
    use std::io;

    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    /// Task Manager notes here what the user switched off.
    const APPROVED: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    /// The uninstaller deletes the entry with this name.
    const NAME: &str = "Javal Env";

    fn missing<T>(r: io::Result<T>) -> io::Result<Option<T>> {
        match r {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn get() -> io::Result<Option<bool>> {
        let user = RegKey::predef(HKEY_CURRENT_USER);
        let Some(run) = missing(user.open_subkey(RUN))? else {
            return Ok(Some(false));
        };
        if missing(run.get_raw_value(NAME))?.is_none() {
            return Ok(Some(false));
        }
        let off = match missing(user.open_subkey(APPROVED))? {
            // An odd first byte means switched off.
            Some(k) => missing(k.get_raw_value(NAME))?
                .is_some_and(|v| v.bytes.first().is_some_and(|b| b % 2 == 1)),
            None => false,
        };
        Ok(Some(!off))
    }

    pub fn set(on: bool) -> io::Result<()> {
        let user = RegKey::predef(HKEY_CURRENT_USER);
        let (run, _) = user.create_subkey(RUN)?;
        if !on {
            return missing(run.delete_value(NAME)).map(drop);
        }
        let app = std::env::current_exe()?.with_file_name("javal-env-app.exe");
        if !app.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("the app is not installed: {} is missing", app.display()),
            ));
        }
        if let Some(k) = missing(user.open_subkey_with_flags(APPROVED, KEY_READ | KEY_WRITE))? {
            missing(k.delete_value(NAME))?;
        }
        run.set_value(NAME, &format!("\"{}\" --tray", app.display()))
    }
}

#[cfg(not(windows))]
mod os {
    use std::io;

    pub fn get() -> io::Result<Option<bool>> {
        Ok(None)
    }

    pub fn set(_: bool) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "starting with the system is only for Windows",
        ))
    }
}
