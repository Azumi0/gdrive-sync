//! One polling pass: accounts from rclone.conf + unit state from systemd + transfers from each rc socket.
//! Purely read-only; a missing socket just means the account has no data (stopped or starting).

use crate::actions::{self, Pending};
use crate::rc::{self, Kind, Transfer};
use crate::{conf, settings, systemd};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Health {
    Running,
    Starting,
    Stopping,
    Stopped,
    Failed,
}

#[derive(Debug, Clone)]
pub struct Account {
    pub name: String,
    pub health: Health,
    pub detail: String,
    pub transfers: Vec<Transfer>,
    pub rc_ok: bool,
    /// Pending uploads count when known (from RC + any stale cache dirs while running,
    /// or from vfsMeta cache while offline), or `None` when queue state could not be determined.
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
        ("deactivating", _) => Health::Stopping,
        ("failed", _) => Health::Failed,
        _ => Health::Stopped,
    }
}

#[derive(Default)]
pub struct Collector {
    // journalctl is a process per call; the last log line of a failed unit does not change every 2 s.
    logs: HashMap<String, (String, Instant)>,
    // Cache scans are throttled so stopped accounts and stale `{hash}` cache dirs don't walk disk every 2 s.
    // Keyed by `(name, is_running)` so transitioning between running and stopped immediately re-scans.
    cache_pending: HashMap<(String, bool), (Option<usize>, Instant)>,
}

const STALE_KEY: &str = "Stary klucz OAuth: konto używa poprzedniego klucza globalnego. „Zaloguj ponownie” przełączy je na klucz z Ustawień.";

fn with_stale_note(detail: String, stale: bool) -> String {
    match (stale, detail.is_empty()) {
        (false, _) => detail,
        (true, true) => STALE_KEY.to_string(),
        (true, false) => format!("{detail} · {STALE_KEY}"),
    }
}

impl Collector {
    /// Clears cached logs and cache scans so the next poll reflects recent actions immediately.
    pub fn invalidate_transient(&mut self) {
        self.logs.clear();
        self.cache_pending.clear();
    }

    pub fn collect(&mut self) -> Snapshot {
        let text = match conf::read_checked() {
            Ok(t) => t,
            Err(e) => {
                self.logs.clear();
                self.cache_pending.clear();
                return Snapshot { accounts: Vec::new(), conf_error: e };
            }
        };
        let names = conf::managed_remotes(&text);
        let live: HashSet<&str> = names.iter().map(String::as_str).collect();
        self.logs.retain(|k, _| live.contains(k.as_str()));
        self.cache_pending.retain(|(k, _), _| live.contains(k.as_str()));

        let (infos, problem) = match systemd::states(&names) {
            Ok(i) => (i, String::new()),
            Err(e) => (HashMap::new(), format!("nie można odczytać stanu usług systemd: {e}")),
        };
        let global = settings::load();
        let accounts = names
            .into_iter()
            .map(|name| {
                // If systemd cannot be read, the real state is unknown: say so loudly instead of "stopped".
                let h = if problem.is_empty() { infos.get(&name).map(health).unwrap_or(Health::Stopped) } else { Health::Failed };
                let (transfers, rc_ok, queued) = if h == Health::Running {
                    self.cache_pending.remove(&(name.clone(), false));
                    match rc::fetch_transfers(&name) {
                        Ok(t) => {
                            let live_q = t.iter().filter(|tr| tr.kind != Kind::Downloading).count();
                            let stale_q = self.stale_pending(&name);
                            (t, true, stale_q.map(|s| live_q + s))
                        }
                        Err(_) => (Vec::new(), false, None),
                    }
                } else if matches!(h, Health::Starting | Health::Stopping) {
                    // rclone is starting up or shutting down and may be touching vfsMeta; don't read or cache it mid-transition.
                    self.cache_pending.remove(&(name.clone(), true));
                    self.cache_pending.remove(&(name.clone(), false));
                    (Vec::new(), false, None)
                } else {
                    self.cache_pending.remove(&(name.clone(), true));
                    let q = if !problem.is_empty() { None } else { self.offline_pending(&name) };
                    (Vec::new(), false, q)
                };
                let detail = match h {
                    _ if !problem.is_empty() => problem.clone(),
                    Health::Failed => self.log_line(&name),
                    Health::Running if !rc_ok => "brak połączenia ze stanem rclone".into(),
                    _ => String::new(),
                };
                let stale = conf::account_client(&text, &name).is_some_and(|c| conf::is_stale(&c, global.as_ref()));
                let detail = with_stale_note(detail, stale);
                Account { name, health: h, detail, transfers, rc_ok, queued }
            })
            .collect();
        Snapshot { accounts, conf_error: String::new() }
    }

    fn offline_pending(&mut self, name: &str) -> Option<usize> {
        let key = (name.to_string(), false);
        // Nothing writes to a stopped account's cache, and every action clears this (invalidate_transient),
        // so a long TTL only spares re-parsing every vfsMeta file.
        if let Some((q, at)) = self.cache_pending.get(&key) {
            let ttl = if q.is_some() { Duration::from_secs(60) } else { Duration::from_secs(10) };
            if at.elapsed() < ttl {
                return *q;
            }
        }
        let q = match actions::pending_in_default_cache(name) {
            Pending::Files(n) => Some(n),
            _ => None,
        };
        self.cache_pending.insert(key, (q, Instant::now()));
        q
    }

    /// Throttled scan of cache directories other than the running mount's own active cache dir
    /// (e.g. an older `<name>{hash}` dir after a template flag change, or an alternate cache root).
    fn stale_pending(&mut self, name: &str) -> Option<usize> {
        let key = (name.to_string(), true);
        if let Some((q, at)) = self.cache_pending.get(&key) {
            if at.elapsed() < Duration::from_secs(10) {
                return *q;
            }
        }
        let q = match rc::fetch_cache_dirs(name) {
            Ok(active_dirs) => match actions::pending_in_other_cache_dirs(name, active_dirs.as_ref()) {
                Pending::Files(n) => Some(n),
                _ => None,
            },
            Err(_) => None,
        };
        self.cache_pending.insert(key, (q, Instant::now()));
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
    fn stale_note_joins_other_details() {
        assert_eq!(with_stale_note("".into(), false), "");
        assert_eq!(with_stale_note("log".into(), false), "log");
        assert_eq!(with_stale_note("".into(), true), STALE_KEY);
        assert_eq!(with_stale_note("log".into(), true), format!("log · {STALE_KEY}"));
    }

    #[test]
    fn unit_state_maps_to_health() {
        assert_eq!(health(&info("active", "running")), Health::Running);
        assert_eq!(health(&info("activating", "auto-restart")), Health::Failed);
        assert_eq!(health(&info("activating", "start")), Health::Starting);
        assert_eq!(health(&info("deactivating", "stop-sigterm")), Health::Stopping);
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
