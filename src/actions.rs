//! The account operations behind the GUI buttons. They only talk to rclone, rclone.conf and systemd,
//! never to the mounts themselves, so the mount services stay independent of the window.

use crate::rc::{self, Kind};
use crate::{conf, login, systemd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

/// Add a new account (`creds` = Some) or log an existing one in again (None).
pub fn add_account(name: &str, creds: Option<(String, String)>, on_url: impl Fn(String) + Send + 'static, cancel: &AtomicBool) -> Result<(), String> {
    let created = creds.is_some();
    if let Some((id, secret)) = creds {
        systemd::install_template().map_err(|e| format!("nie można zainstalować usługi systemd: {e}"))?;
        conf::append_section(&conf::new_section(name, &id, &secret)).map_err(|e| format!("nie można zapisać rclone.conf: {e}"))?;
    }
    if let Err(e) = login::authorize(name, on_url, cancel) {
        if created {
            // Roll back the half-made account so the name can be used again.
            let _ = Command::new("rclone").args(["config", "delete", name]).output();
        }
        return Err(e);
    }
    if created {
        systemd::enable_now(name).map_err(|e| format!("konto dodane, ale usługa nie wystartowała: {e}"))
    } else {
        systemd::restart(name)
    }
}

/// Uploads that stopping or removing an account would leave unsent.
#[derive(Debug, PartialEq)]
pub enum Pending {
    Files(usize),
    Unknown(String),
}

fn cache_root() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache"));
    base.join("rclone")
}

/// Files rclone has cached but not uploaded yet (`"Dirty": true` in vfsMeta). Works with the service stopped.
pub fn dirty_files(meta_dir: &Path) -> usize {
    let Ok(rd) = std::fs::read_dir(meta_dir) else { return 0 };
    rd.flatten()
        .map(|e| {
            let p = e.path();
            if p.is_dir() {
                dirty_files(&p)
            } else {
                usize::from(std::fs::read_to_string(&p).is_ok_and(|t| t.contains("\"Dirty\": true")))
            }
        })
        .sum()
}

/// One place that answers "is anything unsent?", for Remove (and the unknown case of Stop).
pub fn pending_uploads(name: &str) -> Pending {
    let active = match systemd::states(&[name.to_string()]) {
        Ok(m) => m.get(name).is_some_and(|i| i.active == "active"),
        Err(e) => return Pending::Unknown(e),
    };
    if active {
        match rc::fetch_transfers(name) {
            Ok(t) => Pending::Files(t.iter().filter(|t| t.kind != Kind::Downloading).count()),
            Err(e) => Pending::Unknown(e.to_string()),
        }
    } else {
        // Stopped, failed or restarting: nothing answers over rc, but the cache still holds unsent files.
        Pending::Files(dirty_files(&cache_root().join("vfsMeta").join(name)))
    }
}

pub fn remove_account(name: &str) -> Result<(), String> {
    if !conf::valid_name(name) || !conf::managed_remotes(&conf::read()).iter().any(|n| n == name) {
        return Err("To konto nie jest zarządzane przez tę aplikację; usuń je ręcznie przez rclone.".into());
    }
    // Stopping the service does not flush the upload queue; unsent files would be stranded in the cache
    // once the token is gone.
    match pending_uploads(name) {
        Pending::Files(0) => {}
        Pending::Files(n) => return Err(format!("Czeka {n} plików do wysłania — uruchom usługę i poczekaj, aż się wyślą.")),
        Pending::Unknown(e) => return Err(format!("Nie mogę sprawdzić kolejki wysyłania ({e}); konto nie zostało usunięte.")),
    }
    systemd::disable_now(name)?;
    let out = Command::new("rclone").args(["config", "delete", name]).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let _ = std::fs::remove_dir(systemd::mount_dir(name)); // only succeeds when empty
    let _ = std::fs::remove_file(rc::socket_path(name));
    // The account's cache (up to the 10G limit) is useless without the account; nothing in it is unsent (checked above).
    for sub in ["vfs", "vfsMeta"] {
        let _ = std::fs::remove_dir_all(cache_root().join(sub).join(name));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_only_dirty_cache_entries() {
        let d = tempfile::tempdir().unwrap();
        let sub = d.path().join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("up.txt"), "{\n\t\"Size\": 6,\n\t\"Dirty\": true\n}").unwrap();
        std::fs::write(d.path().join("a/clean.txt"), "{\n\t\"Dirty\": false\n}").unwrap();
        assert_eq!(dirty_files(d.path()), 1);
        assert_eq!(dirty_files(&d.path().join("missing")), 0);
    }
}
