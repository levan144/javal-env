//! The tray icon: open the window, start or stop each service, quit.
//!
//! The menu is rebuilt from the same pushed status events the window gets,
//! so it costs nothing while nothing changes. The menu text lives in plain
//! functions ([`entries`], [`Action::parse`]) so it is tested without a
//! desktop.

use std::collections::BTreeMap;
use std::sync::Mutex as StdMutex;

use javal_env_core::rpc::ServiceInfo;

/// What a menu item does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Open,
    Quit,
    StartDaemon,
    Start(String),
    Stop(String),
}

impl Action {
    pub fn id(&self) -> String {
        match self {
            Self::Open => "open".into(),
            Self::Quit => "quit".into(),
            Self::StartDaemon => "daemon:start".into(),
            Self::Start(s) => format!("svc:start:{s}"),
            Self::Stop(s) => format!("svc:stop:{s}"),
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "open" => Some(Self::Open),
            "quit" => Some(Self::Quit),
            "daemon:start" => Some(Self::StartDaemon),
            _ => match id.strip_prefix("svc:")?.split_once(':')? {
                ("start", s) if !s.is_empty() => Some(Self::Start(s.into())),
                ("stop", s) if !s.is_empty() => Some(Self::Stop(s.into())),
                _ => None,
            },
        }
    }
}

/// One line of the menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Item {
        action: Action,
        label: String,
    },
    /// Text that does nothing when clicked.
    Note(String),
    Separator,
}

/// `php-8.3` -> `PHP 8.3`, `mariadb` -> `MariaDB` (as the window shows them).
pub fn service_label(name: &str) -> String {
    match name {
        "nginx" => "Nginx".into(),
        "apache" => "Apache".into(),
        "mariadb" => "MariaDB".into(),
        "postgresql" => "PostgreSQL".into(),
        _ => match name.strip_prefix("php-") {
            Some(v)
                if v.split_once('.').is_some_and(|(a, b)| {
                    [a, b]
                        .iter()
                        .all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))
                }) =>
            {
                format!("PHP {v}")
            }
            _ => name.into(),
        },
    }
}

/// Status of each service the tray offers, by name.
type Statuses = BTreeMap<String, String>;

#[derive(Debug, Default)]
enum State {
    #[default]
    Disconnected,
    /// `services.list` number `load` is in flight. Events that arrive
    /// meanwhile wait in `pending` and are applied on top of the list, so a
    /// list older than an event cannot undo it. `shown` is what the menu
    /// keeps showing until then.
    Loading {
        load: u64,
        shown: Option<Statuses>,
        pending: Vec<ServiceInfo>,
    },
    Ready(Statuses),
}

/// What the tray knows about the services.
#[derive(Debug, Default)]
pub struct Services {
    state: StdMutex<State>,
    loads: std::sync::atomic::AtomicU64,
}

fn apply(map: &mut Statuses, s: &ServiceInfo) -> bool {
    if !s.module_enabled {
        return map.remove(&s.name).is_some();
    }
    map.insert(s.name.clone(), s.status.clone()).as_deref() != Some(s.status.as_str())
}

impl Services {
    /// Start a (re)load; pass the number to [`Services::set_all`].
    pub fn begin_load(&self) -> u64 {
        let load = self
            .loads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let mut state = self.lock();
        let shown = match std::mem::take(&mut *state) {
            State::Ready(m) => Some(m),
            State::Loading { shown, .. } => shown,
            State::Disconnected => None,
        };
        *state = State::Loading {
            load,
            shown,
            pending: Vec::new(),
        };
        load
    }

    /// The reply to load `load`. Ignored when a newer load started or the
    /// connection dropped since. Returns whether it was used.
    pub fn set_all(&self, load: u64, list: &[ServiceInfo]) -> bool {
        let mut state = self.lock();
        let State::Loading {
            load: current,
            pending,
            ..
        } = &*state
        else {
            return false;
        };
        if *current != load {
            return false;
        }
        let mut map: Statuses = list
            .iter()
            .filter(|s| s.module_enabled)
            .map(|s| (s.name.clone(), s.status.clone()))
            .collect();
        for s in pending {
            apply(&mut map, s);
        }
        *state = State::Ready(map);
        true
    }

    /// Apply one pushed change. Returns whether the menu changes.
    pub fn update(&self, s: &ServiceInfo) -> bool {
        match &mut *self.lock() {
            State::Disconnected => false,
            State::Loading { pending, .. } => {
                pending.push(s.clone());
                false
            }
            State::Ready(map) => apply(map, s),
        }
    }

    /// Returns whether the menu changes.
    pub fn disconnected(&self) -> bool {
        !matches!(
            std::mem::replace(&mut *self.lock(), State::Disconnected),
            State::Disconnected
        )
    }

    pub fn entries(&self) -> Vec<Entry> {
        match &*self.lock() {
            State::Disconnected => entries(None),
            State::Loading { shown: None, .. } => entries(Some(&Statuses::new())),
            State::Loading { shown: Some(m), .. } | State::Ready(m) => entries(Some(m)),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The menu for `services` (`None` = not connected).
pub fn entries(services: Option<&Statuses>) -> Vec<Entry> {
    let mut out = vec![
        Entry::Item {
            action: Action::Open,
            label: "Open Javal Env".into(),
        },
        Entry::Separator,
    ];
    match services {
        None => {
            out.push(Entry::Note("Not connected".into()));
            out.push(Entry::Item {
                action: Action::StartDaemon,
                label: "Start service".into(),
            });
        }
        Some(map) if map.is_empty() => out.push(Entry::Note("No services".into())),
        Some(map) => {
            for (name, status) in map {
                let label = service_label(name);
                let (action, text) = match status.as_str() {
                    "running" | "restarting" => {
                        (Action::Stop(name.clone()), format!("Stop {label}"))
                    }
                    "stopping" => (
                        Action::Start(name.clone()),
                        format!("Start {label} (stopping)"),
                    ),
                    "failed" => (
                        Action::Start(name.clone()),
                        format!("Start {label} (failed)"),
                    ),
                    // On demand: the next request would start it anyway.
                    "sleeping" => (
                        Action::Start(name.clone()),
                        format!("Start {label} (sleeping)"),
                    ),
                    _ => (Action::Start(name.clone()), format!("Start {label}")),
                };
                out.push(Entry::Item {
                    action,
                    label: text,
                });
            }
        }
    }
    out.push(Entry::Separator);
    out.push(Entry::Item {
        action: Action::Quit,
        label: "Quit Javal Env".into(),
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str, status: &str, enabled: bool) -> ServiceInfo {
        ServiceInfo {
            name: name.into(),
            module: format!("ge.javal.env.{name}"),
            module_enabled: enabled,
            status: status.into(),
            pid: None,
            since: None,
            version: None,
            chosen_version: None,
            data_version: None,
            ports: Vec::new(),
            message: None,
            log: String::new(),
            on_demand: None,
            on_demand_capable: false,
        }
    }

    fn labels(e: &[Entry]) -> Vec<String> {
        e.iter()
            .map(|e| match e {
                Entry::Item { label, .. } => label.clone(),
                Entry::Note(n) => format!("({n})"),
                Entry::Separator => "-".into(),
            })
            .collect()
    }

    #[test]
    fn ids_round_trip() {
        for a in [
            Action::Open,
            Action::Quit,
            Action::StartDaemon,
            Action::Start("php-8.3".into()),
            Action::Stop("nginx".into()),
        ] {
            assert_eq!(Action::parse(&a.id()), Some(a));
        }
        for bad in ["", "svc:", "svc:start:", "svc:kill:nginx", "nope"] {
            assert_eq!(Action::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn labels_match_the_window() {
        assert_eq!(service_label("php-8.3"), "PHP 8.3");
        assert_eq!(service_label("mariadb"), "MariaDB");
        assert_eq!(service_label("php-8.3-w1"), "php-8.3-w1");
        assert_eq!(service_label("custom"), "custom");
    }

    #[test]
    fn menu_follows_status() {
        let s = Services::default();
        assert_eq!(
            labels(&s.entries()),
            [
                "Open Javal Env",
                "-",
                "(Not connected)",
                "Start service",
                "-",
                "Quit Javal Env"
            ]
        );
        // Changes while disconnected are ignored.
        assert!(!s.update(&info("nginx", "running", true)));

        let load = s.begin_load();
        assert!(s.set_all(
            load,
            &[
                info("nginx", "running", true),
                info("mariadb", "failed", true),
                info("apache", "stopped", false),
            ]
        ));
        assert_eq!(
            labels(&s.entries())[2..4],
            ["Start MariaDB (failed)", "Stop Nginx"]
        );

        assert!(s.update(&info("nginx", "sleeping", true)));
        assert!(
            labels(&s.entries()).contains(&"Start Nginx (sleeping)".to_owned()),
            "{:?}",
            labels(&s.entries())
        );
        assert!(s.update(&info("nginx", "stopped", true)));
        assert!(!s.update(&info("nginx", "stopped", true)), "no change");
        assert!(
            s.update(&info("apache", "running", true)),
            "module turned on"
        );
        assert!(
            s.update(&info("mariadb", "stopped", false)),
            "module turned off"
        );
        assert_eq!(labels(&s.entries())[2..4], ["Stop Apache", "Start Nginx"]);
        let Entry::Item { action, .. } = &s.entries()[3] else {
            panic!("item expected");
        };
        assert_eq!(action, &Action::Start("nginx".into()));

        assert!(s.disconnected());
        assert!(!s.disconnected(), "already disconnected");
        assert!(labels(&s.entries()).contains(&"(Not connected)".to_string()));
    }

    #[test]
    fn a_list_never_undoes_a_newer_event() {
        let s = Services::default();
        let load = s.begin_load();
        // Arrives after the daemon answered the list, before we read it.
        assert!(!s.update(&info("nginx", "running", true)));
        assert!(s.set_all(load, &[info("nginx", "stopped", true)]));
        assert_eq!(labels(&s.entries())[2], "Stop Nginx");
    }

    #[test]
    fn stale_loads_are_ignored() {
        let s = Services::default();
        let first = s.begin_load();
        let second = s.begin_load();
        assert!(s.set_all(second, &[info("nginx", "running", true)]));
        assert!(
            !s.set_all(first, &[info("nginx", "stopped", true)]),
            "older load"
        );
        assert_eq!(labels(&s.entries())[2], "Stop Nginx");

        // A reload keeps showing the old list until its reply.
        let third = s.begin_load();
        assert_eq!(labels(&s.entries())[2], "Stop Nginx");
        assert!(s.disconnected());
        assert!(!s.set_all(third, &[]), "reply after the connection dropped");
        assert!(labels(&s.entries()).contains(&"(Not connected)".to_string()));
    }
}
