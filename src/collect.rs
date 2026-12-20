//! One polling pass: accounts from rclone.conf + unit state from systemd + transfers from each rc socket.
//! Purely read-only; a missing socket just means the account has no data (stopped or starting).

use crate::rc::{self, Transfer};
use crate::{conf, systemd};
use std::collections::HashMap;
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Health {
    Running,
    Starting,
    Stopped,
    Failed,
}

#[derive(Debug, Clone)]
pub struct Account {
    pub name: String,
    pub email: String,
    pub health: Health,
    pub detail: String,
    pub transfers: Vec<Transfer>,
    pub rc_ok: bool,
}

pub fn health(info: &systemd::UnitInfo) -> Health {
    match (info.active.as_str(), info.sub.as_str()) {
        ("active", _) => Health::Running,
        ("activating" | "reloading", _) => Health::Starting,
        ("failed", _) => Health::Failed,
        _ => Health::Stopped,
    }
}

#[derive(Default)]
pub struct Collector {
    emails: HashMap<String, (String, Instant)>,
}

impl Collector {
    pub fn collect(&mut self) -> Vec<Account> {
        let names = conf::drive_remotes(&conf::read());
        let infos = systemd::states(&names);
        names
            .into_iter()
            .map(|name| {
                let h = infos.get(&name).map(health).unwrap_or(Health::Stopped);
                let (transfers, rc_ok) = if h == Health::Running {
                    match rc::fetch_transfers(&name) {
                        Ok(t) => (t, true),
                        Err(_) => (Vec::new(), false),
                    }
                } else {
                    (Vec::new(), false)
                };
                let detail = match h {
                    Health::Failed | Health::Starting => systemd::last_log_line(&name),
                    Health::Running if !rc_ok => "brak połączenia ze stanem rclone".into(),
                    _ => String::new(),
                };
                let email = if h == Health::Running { self.email(&name) } else { String::new() };
                Account { name, email, health: h, detail, transfers, rc_ok }
            })
            .collect()
    }

    /// Looked up through rclone once (a network call), then cached; failures are retried after a minute.
    fn email(&mut self, name: &str) -> String {
        if let Some((e, at)) = self.emails.get(name) {
            if !e.is_empty() || at.elapsed() < Duration::from_secs(60) {
                return e.clone();
            }
        }
        let e = fetch_email(name).unwrap_or_default();
        self.emails.insert(name.to_string(), (e.clone(), Instant::now()));
        e
    }
}

fn fetch_email(name: &str) -> Option<String> {
    let out = Command::new("rclone").args(["config", "userinfo", &format!("{name}:"), "--json"]).output().ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v.as_object()?.iter().find(|(k, _)| k.to_ascii_lowercase().contains("mail"))?.1.as_str().map(str::to_string)
}

pub fn human_size(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{b} B") } else { format!("{v:.1} {}", U[i]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(a: &str, s: &str) -> systemd::UnitInfo {
        systemd::UnitInfo { active: a.into(), sub: s.into() }
    }

    #[test]
    fn unit_state_maps_to_health() {
        assert_eq!(health(&info("active", "running")), Health::Running);
        assert_eq!(health(&info("activating", "auto-restart")), Health::Starting);
        assert_eq!(health(&info("failed", "failed")), Health::Failed);
        assert_eq!(health(&info("inactive", "dead")), Health::Stopped);
    }

    #[test]
    fn sizes_are_human_readable() {
        assert_eq!(human_size(6), "6 B");
        assert_eq!(human_size(3_000_000), "2.9 MB");
        assert_eq!(human_size(5 * 1024 * 1024 * 1024), "5.0 GB");
    }
}
