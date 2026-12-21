//! The account operations behind the GUI buttons. They only talk to rclone, rclone.conf and systemd,
//! never to the mounts themselves, so the mount services stay independent of the window.

use crate::rc::{self, Kind};
use crate::{conf, login, systemd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

/// Add a new account (`creds` = Some) or log an existing one in again (None).
pub fn add_account(name: &str, creds: Option<(String, String)>, on_url: impl Fn(String) + Send + 'static, cancel: &AtomicBool) -> Result<(), String> {
    if !conf::valid_name(name) {
        return Err("nieprawidłowa nazwa konta".into());
    }
    let created = creds.is_some();
    if let Some((id, secret)) = creds {
        if !(conf::valid_cred(&id) && conf::valid_cred(&secret)) {
            return Err("nieprawidłowy Client ID lub Client secret".into());
        }
        // Checked here, not only in the form: the rollback below deletes the remote, which must never be the user's own.
        if conf::exists(&conf::read_checked()?, name) {
            return Err("konto o takiej nazwie już istnieje w rclone".into());
        }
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
        systemd::restart_unless_running(name)
    }
}

/// Uploads that stopping or removing an account would leave unsent.
#[derive(Debug, PartialEq)]
pub enum Pending {
    Files(usize),
    Unknown(String),
}

/// Polish pluralization for queued uploads: "1 plik czeka na wysłanie", "2 pliki czekają na wysłanie", "5 plików czeka na wysłanie".
pub fn polish_waiting(n: usize) -> String {
    let last2 = n % 100;
    let last1 = n % 10;
    if n == 1 {
        "1 plik czeka na wysłanie".into()
    } else if !(12..=14).contains(&last2) && (2..=4).contains(&last1) {
        format!("{n} pliki czekają na wysłanie")
    } else {
        format!("{n} plików czeka na wysłanie")
    }
}

/// rclone's cache root as the mount service sees it: the service gets the systemd user manager's environment,
/// which can differ from this process's (e.g. XDG_CACHE_HOME set only in a shell profile).
fn cache_root() -> PathBuf {
    let env = systemd::manager_env();
    let get = |k: &str| match &env {
        Some(m) => m.get(k).cloned(),
        None => std::env::var(k).ok(),
    }
    .filter(|v| !v.is_empty());
    if let Some(dir) = get("RCLONE_CACHE_DIR") {
        return PathBuf::from(dir);
    }
    get("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(get("HOME").unwrap_or_default()).join(".cache"))
        .join("rclone")
}

/// The account's directories under `root/sub`. rclone names them `<name>` or, when backend flags are given on the
/// command line (the template's `--drive-*`), `<name>{hash}`; the hash changes with those flags, so all are taken.
/// `{` is not allowed in account names, so another account never matches.
fn account_dirs(root: &Path, sub: &str, name: &str) -> Result<Vec<PathBuf>, String> {
    let dir = root.join(sub);
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let file = entry.file_name();
        let f = file.to_string_lossy();
        let ours = f == name || f.strip_prefix(name).is_some_and(|r| r.starts_with('{') && r.ends_with('}'));
        if ours {
            out.push(entry.path());
        }
    }
    Ok(out)
}

/// Whether `dir` holds anything but (empty) directories. Fails closed: unreadable means "yes" via the error.
fn has_files(dir: &Path) -> Result<bool, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let ft = entry.file_type().map_err(|e| format!("{}: {e}", entry.path().display()))?;
        if !ft.is_dir() || has_files(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Walks `meta_dir` without following symlinks and returns `(dirty_count, total_metadata_files)`.
/// Fails closed: a symlink, unreadable directory/file, or malformed JSON is an error.
fn dirty_and_total(meta_dir: &Path) -> Result<(usize, usize), String> {
    let rd = match std::fs::read_dir(meta_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(format!("{}: {e}", meta_dir.display())),
    };
    let (mut dirty, mut total) = (0, 0);
    for entry in rd {
        let entry = entry.map_err(|e| format!("{}: {e}", meta_dir.display()))?;
        let path = entry.path();
        let ft = entry.file_type().map_err(|e| format!("{}: {e}", path.display()))?;
        if ft.is_symlink() {
            return Err(format!("nieoczekiwane dowiązanie symboliczne: {}", path.display()));
        }
        if ft.is_dir() {
            let (d, t) = dirty_and_total(&path)?;
            dirty += d;
            total += t;
        } else {
            let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            dirty += usize::from(v["Dirty"] == true);
            total += 1;
        }
    }
    Ok((dirty, total))
}

/// Files rclone has cached but not uploaded yet (`"Dirty": true` in vfsMeta). Works with the service stopped.
/// Fails closed: a directory or file that cannot be read or parsed is an error, never "nothing unsent".
pub fn dirty_files(meta_dir: &Path) -> Result<usize, String> {
    dirty_and_total(meta_dir).map(|(d, _)| d)
}

/// The answer for an account whose service is not answering over rc, read from rclone's cache under `root`.
pub fn pending_in_cache(root: &Path, name: &str) -> Pending {
    let scan = || -> Result<Pending, String> {
        let mut has_data = false;
        for d in account_dirs(root, "vfs", name)? {
            has_data |= has_files(&d)?;
        }
        let (mut dirty, mut total) = (0, 0);
        for d in account_dirs(root, "vfsMeta", name)? {
            let (d, t) = dirty_and_total(&d)?;
            dirty += d;
            total += t;
        }
        Ok(if total == 0 && has_data { Pending::Unknown(format!("cache {name} ma pliki, ale brak metadanych")) } else { Pending::Files(dirty) })
    };
    scan().unwrap_or_else(Pending::Unknown)
}

pub fn pending_in_default_cache(name: &str) -> Pending {
    pending_in_cache(&cache_root(), name)
}

/// One place that answers "is anything unsent?", for Remove and Stop.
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
        pending_in_default_cache(name)
    }
}

/// Remove is only allowed when it is certain that nothing is waiting to be uploaded.
fn may_remove(p: Pending) -> Result<(), String> {
    match p {
        Pending::Files(0) => Ok(()),
        Pending::Files(n) => Err(format!(
            "{}. Uruchom usługę i poczekaj na zakończenie wysyłania (jeśli konto jest w błędzie, najpierw „Zaloguj ponownie”: bez ważnego logowania nic się nie wyśle).",
            polish_waiting(n)
        )),
        Pending::Unknown(e) => Err(format!("Nie mogę sprawdzić kolejki wysyłania ({e}); konto nie zostało usunięte.")),
    }
}

pub fn remove_account(name: &str) -> Result<(), String> {
    let text = conf::read_checked()?;
    if !conf::valid_name(name) || !conf::managed_remotes(&text).iter().any(|n| n == name) {
        return Err("To konto nie jest zarządzane przez tę aplikację; usuń je ręcznie przez rclone.".into());
    }
    // Stopping the service does not flush the upload queue; unsent files would be stranded in the cache
    // once the token is gone. Check before stopping so we don't needlessly stop an active mount.
    may_remove(pending_uploads(name))?;
    systemd::disable_now(name)?;
    // Re-check the stopped cache after unmount: files open for writing or modified between the pre-check
    // and unmount only become visible as dirty entries once closed/unmounted.
    may_remove(pending_in_default_cache(name))?;
    let out = Command::new("rclone").args(["config", "delete", name]).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let _ = std::fs::remove_dir(systemd::mount_dir(name)); // only succeeds when empty
    let _ = std::fs::remove_file(rc::socket_path(name));
    // The account's cache (up to the 10G limit) is useless without the account; nothing in it is unsent (checked above).
    let root = cache_root();
    for sub in ["vfs", "vfsMeta"] {
        for d in account_dirs(&root, sub, name).unwrap_or_default() {
            let _ = std::fs::remove_dir_all(d);
        }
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
        // empty vfsMeta directory while vfs has data: still cannot tell what is unsent
        std::fs::create_dir_all(e.path().join("vfsMeta/acc")).unwrap();
        assert!(matches!(pending_in_cache(e.path(), "acc"), Pending::Unknown(_)));
        // symlink inside vfsMeta (e.g. loop): fail closed instead of recursing forever
        let s = tempfile::tempdir().unwrap();
        let meta = s.path().join("vfsMeta/acc");
        std::fs::create_dir_all(&meta).unwrap();
        std::os::unix::fs::symlink(&meta, meta.join("loop")).unwrap();
        assert!(matches!(pending_in_cache(s.path(), "acc"), Pending::Unknown(_)));
        // empty leftover directories without metadata: nothing to lose
        let l = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(l.path().join("vfs/acc/sub/dir")).unwrap();
        assert_eq!(pending_in_cache(l.path(), "acc"), Pending::Files(0));
        // never used: nothing to lose
        assert_eq!(pending_in_cache(tempfile::tempdir().unwrap().path(), "acc"), Pending::Files(0));
    }

    #[test]
    fn cache_dirs_with_rclone_hash_suffix_are_the_accounts() {
        // rclone names the cache `acc{hash}` when backend flags are on the command line, as in the template
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "vfs/acc{abcde}/doc.txt", "data");
        write(d.path(), "vfsMeta/acc{abcde}/doc.txt", "{\"Dirty\": true}");
        write(d.path(), "vfsMeta/acc/old.txt", "{\"Dirty\": true}");
        write(d.path(), "vfsMeta/acc-2{abcde}/x.txt", "{\"Dirty\": true}"); // another account
        write(d.path(), "vfsMeta/accx/x.txt", "{\"Dirty\": true}"); // another account
        assert_eq!(pending_in_cache(d.path(), "acc"), Pending::Files(2));
        let dirs = account_dirs(d.path(), "vfsMeta", "acc").unwrap();
        assert_eq!(dirs.len(), 2);
        // data under a suffixed dir with no metadata anywhere: unknown, not zero
        let e = tempfile::tempdir().unwrap();
        write(e.path(), "vfs/acc{zz}/doc.txt", "data");
        assert!(matches!(pending_in_cache(e.path(), "acc"), Pending::Unknown(_)));
    }

    #[test]
    fn remove_is_allowed_only_when_nothing_is_unsent() {
        assert!(may_remove(Pending::Files(0)).is_ok());
        assert!(may_remove(Pending::Files(2)).is_err());
        assert!(may_remove(Pending::Unknown("x".into())).is_err());
    }

    #[test]
    fn polish_pluralization_covers_all_forms() {
        assert_eq!(polish_waiting(1), "1 plik czeka na wysłanie");
        assert_eq!(polish_waiting(2), "2 pliki czekają na wysłanie");
        assert_eq!(polish_waiting(4), "4 pliki czekają na wysłanie");
        assert_eq!(polish_waiting(5), "5 plików czeka na wysłanie");
        assert_eq!(polish_waiting(12), "12 plików czeka na wysłanie");
        assert_eq!(polish_waiting(14), "14 plików czeka na wysłanie");
        assert_eq!(polish_waiting(22), "22 pliki czekają na wysłanie");
        assert_eq!(polish_waiting(25), "25 plików czeka na wysłanie");
    }

    #[test]
    fn add_account_rejects_bad_name_before_touching_anything() {
        let cancel = AtomicBool::new(false);
        assert!(add_account("../bad", None, |_| {}, &cancel).is_err());
        assert!(add_account("ok", Some(("bad id".into(), "sec".into())), |_| {}, &cancel).is_err());
    }
}
