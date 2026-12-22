//! What `plugin.wasm` does. Javal Env calls one function per hook, each time
//! in a fresh sandbox: nothing stays in memory between two calls.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, TcpStream};

// `plugin` is the world with all hooks. For a few of them, write your own
// world in `wit/` that includes theirs, such as `include renders-files;`.
wit_bindgen::generate!({ path: "wit", world: "plugin" });

use exports::javal_env::plugin::{actions, after_stop, before_start, health, render, validate};
use javal_env::plugin::logging::{Level, log};
use javal_env::plugin::types::{Scalar, Setting, Value};

struct Plugin;
export!(Plugin);

/// Version of the data this plugin's service keeps, in a file of its own.
const FORMAT: &str = "1";
const FORMAT_FILE: &str = "/state/data/format";
const FORMAT_TMP: &str = "/state/data/format.tmp";

impl validate::Guest for Plugin {
    /// Before changed settings are saved. The error is shown to the user.
    fn validate_settings(settings: Vec<Setting>) -> Result<(), String> {
        let mut seen = BTreeSet::new();
        for user in users(&settings) {
            if user.name.contains([':', '\n']) {
                return Err(format!("user name `{}` may not contain `:`", user.name));
            }
            if !seen.insert(user.name.clone()) {
                return Err(format!("user `{}` is listed twice", user.name));
            }
        }
        Ok(())
    }
}

impl render::Guest for Plugin {
    /// Before a start, and to try out changed settings.
    fn render_files(_service: String, settings: Vec<Setting>) -> Result<Vec<render::File>, String> {
        let mut content = String::new();
        for user in users(&settings) {
            content.push_str(&format!("{}:{}\n", user.name, user.password));
        }
        Ok(vec![render::File {
            path: "{state}/conf/users.conf".to_owned(),
            content,
        }])
    }
}

impl before_start::Guest for Plugin {
    /// Right before each start. `/state` is the service's folder.
    fn before_start(_service: String, _settings: Vec<Setting>) -> Result<(), String> {
        match fs::read_to_string(FORMAT_FILE) {
            Ok(found) if found == FORMAT => return Ok(()),
            Ok(found) => return Err(format!("the data has the unknown format {found}")),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                log(Level::Info, "first start: preparing the data folder");
            }
            Err(e) => return Err(format!("reading the data format: {e}")),
        }
        // Renamed into place, so a start that is cut off leaves no half file.
        fs::create_dir_all("/state/data")
            .and_then(|()| fs::write(FORMAT_TMP, FORMAT))
            .and_then(|()| fs::rename(FORMAT_TMP, FORMAT_FILE))
            .map_err(|e| format!("preparing the data folder: {e}"))
    }
}

impl health::Guest for Plugin {
    /// While the service starts, until this returns `Ok`.
    fn check_health(_service: String, settings: Vec<Setting>) -> Result<(), String> {
        let port = port(&settings)?;
        // Better: ask the service something that only works when it is ready.
        TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .map(|_| ())
            .map_err(|e| format!("port {port} does not answer: {e}"))
    }
}

impl after_stop::Guest for Plugin {
    /// After the service was stopped or crashed too often.
    fn after_stop(_service: String, _settings: Vec<Setting>) -> Result<(), String> {
        match fs::remove_dir_all("/state/cache") {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(format!("deleting the cache: {e}")),
            _ => Ok(()),
        }
    }
}

impl actions::Guest for Plugin {
    /// For the actions in `plugin.toml` with `code = true`.
    fn run_action(
        id: String,
        _service: Option<String>,
        _inputs: Vec<Setting>,
        _settings: Vec<Setting>,
    ) -> Result<String, String> {
        match id.as_str() {
            "info" => match fs::read_to_string(FORMAT_FILE) {
                Ok(format) => Ok(format!("The data has format {format}.")),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok("There is no data yet.".to_owned()),
                Err(e) => Err(format!("reading the data format: {e}")),
            },
            _ => Err(format!("unknown action `{id}`")),
        }
    }
}

struct User {
    name: String,
    password: String,
}

/// The rows of the list setting `users`.
fn users(settings: &[Setting]) -> Vec<User> {
    let rows = settings.iter().find(|s| s.key == "users");
    let Some(Value::Items(rows)) = rows.map(|s| &s.value) else {
        return Vec::new();
    };
    rows.iter()
        .map(|row| {
            let text = |key: &str| {
                row.iter()
                    .find_map(|(k, v)| match v {
                        Scalar::Text(t) if k == key => Some(t.clone()),
                        _ => None,
                    })
                    .unwrap_or_default()
            };
            User {
                name: text("name"),
                password: text("password"),
            }
        })
        .collect()
}

fn port(settings: &[Setting]) -> Result<u16, String> {
    settings
        .iter()
        .find_map(|s| match s.value {
            Value::Number(n) if s.key == "port" => u16::try_from(n).ok(),
            _ => None,
        })
        .ok_or_else(|| "there is no setting `port`".to_owned())
}
