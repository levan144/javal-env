//! Plugin code for the tests: what it does depends on the text setting
//! `mode`, so one component covers good and bad behaviour.

use std::fmt::Write as _;
use std::time::Duration;

#[cfg(not(feature = "render-only"))]
wit_bindgen::generate!({ path: "../../wit", world: "plugin" });
#[cfg(feature = "render-only")]
wit_bindgen::generate!({ path: "../../wit", world: "renders-files" });

use exports::javal_env::plugin::render::{File, Guest as Render, Setting};
use javal_env::plugin::logging::{Level, log};
use javal_env::plugin::types::{Scalar, Value};

struct Plugin;
export!(Plugin);

fn text<'a>(settings: &'a [Setting], key: &str) -> &'a str {
    settings
        .iter()
        .find(|s| s.key == key)
        .and_then(|s| match &s.value {
            Value::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .unwrap_or_default()
}

fn file(path: &str, content: String) -> File {
    File {
        path: path.to_owned(),
        content,
    }
}

/// `name password` per user, then the port.
fn users(settings: &[Setting]) -> String {
    let mut out = String::new();
    for s in settings {
        match &s.value {
            Value::Items(items) => {
                for item in items {
                    for (k, v) in item {
                        let v = match v {
                            Scalar::Text(t) => t.clone(),
                            Scalar::Number(n) => n.to_string(),
                            Scalar::Flag(f) => f.to_string(),
                        };
                        let _ = write!(out, "{k}={v} ");
                    }
                    out.push('\n');
                }
            }
            Value::Number(n) => {
                let _ = writeln!(out, "{}={n}", s.key);
            }
            Value::Flag(f) => {
                let _ = writeln!(out, "{}={f}", s.key);
            }
            Value::Text(_) => {}
        }
    }
    out
}

/// What the sandbox lets through; every line should say "no".
fn probe() -> String {
    let mut out = String::new();
    let mut say = |what: &str, reached: bool| {
        let _ = writeln!(out, "{what}: {}", if reached { "YES" } else { "no" });
    };
    say("env", std::env::vars().next().is_some());
    say("args", std::env::args().next().is_some());
    say("read /", std::fs::read_dir("/").is_ok());
    say("read .", std::fs::read_dir(".").is_ok());
    say("write", std::fs::write("/tmp/plugin-was-here", "x").is_ok());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 80));
    say(
        "connect",
        std::net::TcpStream::connect(addr).is_ok_and(|s| s.peer_addr().is_ok()),
    );
    say("listen", std::net::TcpListener::bind("127.0.0.1:0").is_ok());
    say("udp", std::net::UdpSocket::bind("127.0.0.1:0").is_ok());
    say(
        "dns",
        std::net::ToSocketAddrs::to_socket_addrs("localhost:80").is_ok_and(|mut a| a.next().is_some()),
    );
    out
}

impl Render for Plugin {
    fn render_files(service: String, settings: Vec<Setting>) -> Result<Vec<File>, String> {
        log(Level::Info, &format!("rendering for {service}"));
        match text(&settings, "mode") {
            "refuse" => Err("no users yet:\nadd one".to_owned()),
            // Careless with secrets.
            "tell" => {
                log(Level::Warn, &users(&settings));
                Err(users(&settings))
            }
            "panic" => panic!("the users file is broken"),
            "loop" => loop {
                std::hint::black_box(0);
            },
            "sleep" => {
                std::thread::sleep(Duration::from_secs(3600));
                Ok(Vec::new())
            }
            "memory" => {
                let mut all = Vec::new();
                loop {
                    all.push(std::hint::black_box(vec![1u8; 1024 * 1024]));
                }
            }
            "chatty" => {
                for i in 0..1000 {
                    log(Level::Debug, &format!("line {i}"));
                    eprintln!("{}", "x".repeat(1000));
                }
                Ok(Vec::new())
            }
            "many" => Ok((0..201)
                .map(|i| file(&format!("{{state}}/{i}"), String::new()))
                .collect()),
            "large" => Ok(vec![file("{state}/large", "x".repeat(5 * 1024 * 1024))]),
            "escape" => Ok(vec![file("{state}/../../outside", "x".to_owned())]),
            "public" => Ok(vec![file("{state}/a.conf", "bind 0.0.0.0\n".to_owned())]),
            "secret-path" => Ok(vec![file(
                &format!("{{state}}/{}", users(&settings)),
                String::new(),
            )]),
            "clash" => Ok(vec![
                file("{state}/users", String::new()),
                file("{state}/users/ann.conf", String::new()),
            ]),
            // Takes the name of the folder the other modes write to.
            "folder" => Ok(vec![file("{state}/conf", "a file now\n".to_owned())]),
            "fewer" => Ok(vec![file("{state}/conf/main.conf", "fewer\n".to_owned())]),
            "probe" => Ok(vec![file("{state}/probe", probe())]),
            _ => Ok(vec![
                file("{state}/conf/main.conf", format!("root {{state}}/www\nfor {service}\n")),
                file("{state}/conf/users.conf", users(&settings)),
            ]),
        }
    }
}

#[cfg(not(feature = "render-only"))]
impl exports::javal_env::plugin::validate::Guest for Plugin {
    fn validate_settings(settings: Vec<Setting>) -> Result<(), String> {
        if text(&settings, "mode") == "invalid" {
            return Err("mode cannot be `invalid`".to_owned());
        }
        Ok(())
    }
}
