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
        systemd::install_template()?;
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
/// Fails closed: a directory or file that cannot be read or parsed is an error, never "nothing unsent".
pub fn dirty_files(meta_dir: &Path) -> Result<usize, String> {
    let rd = match std::fs::read_dir(meta_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("{}: {e}", meta_dir.display())),
    };
    let mut n = 0;
    for entry in rd {
        let path = entry.map_err(|e| format!("{}: {e}", meta_dir.display()))?.path();
        if path.is_dir() {
            n += dirty_files(&path)?;
        } else {
            let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            n += usize::from(v["Dirty"] == true);
        }
    }
    Ok(n)
}

/// The answer for an account whose service is not answering over rc, read from rclone's cache under `root`.
fn pending_in_cache(root: &Path, name: &str) -> Pending {
    let meta = root.join("vfsMeta").join(name);
    let has_data = root.join("vfs").join(name).read_dir().is_ok_and(|mut d| d.next().is_some());
    if has_data && !meta.exists() {
        return Pending::Unknown(format!("cache {name} ma pliki, ale brak metadanych"));
    }
    dirty_files(&meta).map_or_else(Pending::Unknown, Pending::Files)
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
        pending_in_cache(&cache_root(), name)
    }
}

/// Remove is only allowed when it is certain that nothing is waiting to be uploaded.
fn may_remove(p: Pending) -> Result<(), String> {
    match p {
        Pending::Files(0) => Ok(()),
        Pending::Files(n) => Err(format!(
            "Czeka {n} plików do wysłania. Uruchom usługę i poczekaj, aż się wyślą (jeśli konto jest w błędzie, najpierw „Zaloguj ponownie”: bez ważnego logowania nic się nie wyśle)."
        )),
        Pending::Unknown(e) => Err(format!("Nie mogę sprawdzić kolejki wysyłania ({e}); konto nie zostało usunięte.")),
    }
}

pub fn remove_account(name: &str) -> Result<(), String> {
    if !conf::valid_name(name) || !conf::managed_remotes(&conf::read()).iter().any(|n| n == name) {
        return Err("To konto nie jest zarządzane przez tę aplikację; usuń je ręcznie przez rclone.".into());
    }
    // Stopping the service does not flush the upload queue; unsent files would be stranded in the cache
    // once the token is gone.
    may_remove(pending_uploads(name))?;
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

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn counts_only_dirty_cache_entries() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "a/b/up.txt", "{\n\t\"Size\": 6,\n\t\"Dirty\": true\n}");
        write(d.path(), "a/clean.txt", "{\"Dirty\": false}");
        write(d.path(), "compact.txt", "{\"Dirty\":true}"); // spacing must not matter
        assert_eq!(dirty_files(d.path()), Ok(2));
        assert_eq!(dirty_files(&d.path().join("missing")), Ok(0));
    }

    #[test]
    fn unreadable_cache_is_unknown_not_zero() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "vfsMeta/acc/x.json", "not json at all");
        assert!(matches!(pending_in_cache(d.path(), "acc"), Pending::Unknown(_)));
        // data without metadata: cannot tell what is unsent
        let e = tempfile::tempdir().unwrap();
        write(e.path(), "vfs/acc/file.bin", "data");
        assert!(matches!(pending_in_cache(e.path(), "acc"), Pending::Unknown(_)));
        // never used: nothing to lose
        assert_eq!(pending_in_cache(tempfile::tempdir().unwrap().path(), "acc"), Pending::Files(0));
    }

    #[test]
    fn remove_is_allowed_only_when_nothing_is_unsent() {
        assert!(may_remove(Pending::Files(0)).is_ok());
        assert!(may_remove(Pending::Files(2)).is_err());
        assert!(may_remove(Pending::Unknown("x".into())).is_err());
    }
}
