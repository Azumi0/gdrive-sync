//! One polling pass: accounts from rclone.conf + unit state from systemd + transfers from each rc socket.
//! Purely read-only; a missing socket just means the account has no data (stopped or starting).

use crate::actions::{self, Pending};
use crate::rc::{self, Kind, Transfer};
use crate::{conf, systemd};
use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::{Arc, Mutex};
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
    /// Pending uploads count when known (from RC while running, or from vfsMeta cache while offline),
    /// or `None` when queue state could not be determined.
    pub queued: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub accounts: Vec<Account>,
    pub conf_error: String,
}

pub fn health(info: &systemd::UnitInfo) -> Health {
    match (info.active.as_str(), info.sub.as_str()) {
        ("active", _) => Health::Running,
        // Restart=on-failure with RestartSec=10 never trips systemd's start limit, so a dead login
        // (invalid_grant) loops here forever: that is a failure, not "starting".
        ("activating", "auto-restart") => Health::Failed,
        // ...and between two failed tries it passes through "activating/start": still the same failure, not a new start.
        ("activating", _) if info.restarts > 0 => Health::Failed,
        ("activating" | "reloading", _) => Health::Starting,
        ("failed", _) => Health::Failed,
        _ => Health::Stopped,
    }
}

#[derive(Default)]
pub struct Collector {
    // Filled by short-lived threads: `rclone config userinfo` is a network call and must not stall the poll.
    emails: Arc<Mutex<HashMap<String, (String, Instant)>>>,
    // journalctl is a process per call; the last log line of a failed unit does not change every 2 s.
    logs: HashMap<String, (String, Instant)>,
    // Offline vfsMeta scans are throttled so stopped accounts don't walk cache dirs every 2 s.
    cache_pending: HashMap<String, (Option<usize>, Instant)>,
}

impl Collector {
    /// Clears cached logs and offline cache scans so the next poll reflects recent actions immediately.
    pub fn invalidate_transient(&mut self) {
        self.logs.clear();
        self.cache_pending.clear();
    }

    /// Drops the cached email for `name` (e.g. after re-login, which may switch Google accounts).
    pub fn invalidate_email(&mut self, name: &str) {
        self.emails.lock().unwrap_or_else(|e| e.into_inner()).remove(name);
    }

    pub fn collect(&mut self) -> Snapshot {
        let text = match conf::read_checked() {
            Ok(t) => t,
            Err(e) => {
                self.emails.lock().unwrap_or_else(|e| e.into_inner()).clear();
                self.logs.clear();
                self.cache_pending.clear();
                return Snapshot { accounts: Vec::new(), conf_error: e };
            }
        };
        let names = conf::managed_remotes(&text);
        let live: HashSet<&str> = names.iter().map(String::as_str).collect();
        self.emails.lock().unwrap_or_else(|e| e.into_inner()).retain(|k, _| live.contains(k.as_str()));
        self.logs.retain(|k, _| live.contains(k.as_str()));
        self.cache_pending.retain(|k, _| live.contains(k.as_str()));

        let (infos, problem) = match systemd::states(&names) {
            Ok(i) => (i, String::new()),
            Err(e) => (HashMap::new(), format!("nie można odczytać stanu usług systemd: {e}")),
        };
        let accounts = names
            .into_iter()
            .map(|name| {
                // If systemd cannot be read, the real state is unknown: say so loudly instead of "stopped".
                let h = if problem.is_empty() { infos.get(&name).map(health).unwrap_or(Health::Stopped) } else { Health::Failed };
                let (transfers, rc_ok, queued) = if h == Health::Running {
                    self.cache_pending.remove(&name);
                    match rc::fetch_transfers(&name) {
                        Ok(t) => {
                            let q = t.iter().filter(|tr| tr.kind != Kind::Downloading).count();
                            (t, true, Some(q))
                        }
                        Err(_) => (Vec::new(), false, None),
                    }
                } else {
                    let q = if !problem.is_empty() { None } else { self.offline_pending(&name) };
                    (Vec::new(), false, q)
                };
                let detail = match h {
                    _ if !problem.is_empty() => problem.clone(),
                    Health::Failed | Health::Starting => self.log_line(&name),
                    Health::Running if !rc_ok => "brak połączenia ze stanem rclone".into(),
                    _ => String::new(),
                };
                let email = if h == Health::Running {
                    self.email(&name)
                } else {
                    // Drop cached email when an account is not running so a reconnect or re-creation
                    // under the same name fetches the new Google account's address once it runs again.
                    self.emails.lock().unwrap_or_else(|e| e.into_inner()).remove(&name);
                    String::new()
                };
                Account { name, email, health: h, detail, transfers, rc_ok, queued }
            })
            .collect();
        Snapshot { accounts, conf_error: String::new() }
    }

    fn offline_pending(&mut self, name: &str) -> Option<usize> {
        if let Some((q, at)) = self.cache_pending.get(name) {
            if at.elapsed() < Duration::from_secs(10) {
                return *q;
            }
        }
        let q = match actions::pending_in_default_cache(name) {
            Pending::Files(n) => Some(n),
            Pending::Unknown(_) => None,
        };
        self.cache_pending.insert(name.to_string(), (q, Instant::now()));
        q
    }

    fn log_line(&mut self, name: &str) -> String {
        if let Some((l, at)) = self.logs.get(name) {
            if at.elapsed() < Duration::from_secs(10) {
                return l.clone();
            }
        }
        let l = systemd::last_log_line(name);
        self.logs.insert(name.to_string(), (l.clone(), Instant::now()));
        l
    }

    /// Looked up through rclone once, in the background, then cached; failures are retried after a minute.
    fn email(&mut self, name: &str) -> String {
        let mut cache = self.emails.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((e, at)) = cache.get(name) {
            if !e.is_empty() || at.elapsed() < Duration::from_secs(60) {
                return e.clone();
            }
        }
        // The placeholder doubles as "lookup in flight", so no second thread is started for this name.
        cache.insert(name.to_string(), (String::new(), Instant::now()));
        drop(cache);
        let (cache, name) = (self.emails.clone(), name.to_string());
        std::thread::spawn(move || {
            let e = fetch_email(&name).unwrap_or_default();
            let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
            // Only store if the entry wasn't invalidated/pruned while the lookup was in flight.
            if map.contains_key(&name) {
                map.insert(name, (e, Instant::now()));
            }
        });
        String::new()
    }
}

fn fetch_email(name: &str) -> Option<String> {
    let out = Command::new("timeout").args(["20", "rclone", "config", "userinfo", &format!("{name}:"), "--json"]).output().ok()?;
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
        systemd::UnitInfo { active: a.into(), sub: s.into(), restarts: 0 }
    }

    #[test]
    fn unit_state_maps_to_health() {
        assert_eq!(health(&info("active", "running")), Health::Running);
        assert_eq!(health(&info("activating", "auto-restart")), Health::Failed);
        assert_eq!(health(&info("activating", "start")), Health::Starting);
        let looping = systemd::UnitInfo { restarts: 2, ..info("activating", "start") };
        assert_eq!(health(&looping), Health::Failed);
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
