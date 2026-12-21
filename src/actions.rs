//! The account operations behind the GUI buttons. They only talk to rclone, rclone.conf and systemd,
//! never to the mounts themselves, so the mount services stay independent of the window.

use crate::rc::{self, Kind};
use crate::{conf, login, systemd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

/// Add a new account (`creds` = Some) or log an existing one in again (None).
/// Ok(true): a re-login whose mount was running and still uses the previous login.
pub fn add_account(name: &str, creds: Option<(String, String)>, on_url: impl Fn(String) + Send + 'static, cancel: &AtomicBool) -> Result<bool, String> {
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
        systemd::enable_now(name).map(|_| false).map_err(|e| format!("konto dodane, ale usługa nie wystartowała: {e}"))
    } else {
        systemd::restart_unless_running(name).map(|restarted| !restarted)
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

/// rclone's cache root for one environment: `$RCLONE_CACHE_DIR`, else `$XDG_CACHE_HOME/rclone`, else `~/.cache/rclone`.
fn cache_root_from(get: impl Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    let get = |k: &str| get(k).filter(|v| !v.is_empty());
    let root = if let Some(dir) = get("RCLONE_CACHE_DIR") {
        PathBuf::from(dir)
    } else if let Some(xdg) = get("XDG_CACHE_HOME") {
        PathBuf::from(xdg).join("rclone")
    } else {
        PathBuf::from(get("HOME").ok_or("brak HOME")?).join(".cache/rclone")
    };
    // systemctl show-environment prints values with special characters as $'...'; a path we cannot read back
    // must not turn into "nothing unsent" for a directory that does not exist.
    if root.to_string_lossy().contains("$'") || !root.is_absolute() {
        return Err(format!("nie umiem odczytać ścieżki cache rclone: {}", root.display()));
    }
    Ok(root)
}

/// Every place the account's cache may be: as this process sees it and as the mount service sees it (the systemd
/// user manager's environment, which can differ, e.g. XDG_CACHE_HOME set only in a shell profile).
fn cache_roots() -> Result<Vec<PathBuf>, String> {
    let mut roots = vec![cache_root_from(|k| std::env::var(k).ok())?];
    if let Some(env) = systemd::manager_env() {
        let r = cache_root_from(|k| env.get(k).cloned().or_else(|| if k == "HOME" { std::env::var(k).ok() } else { None }))?;
        if !roots.contains(&r) {
            roots.push(r);
        }
    }
    Ok(roots)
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
        let mut dirty = 0;
        for d in account_dirs(root, "vfsMeta", name)? {
            dirty += dirty_and_total(&d)?.0;
        }
        // Data and metadata are paired per directory: metadata under `acc{old}` says nothing about data in `acc{new}`.
        for d in account_dirs(root, "vfs", name)? {
            let meta = root.join("vfsMeta").join(d.file_name().unwrap_or_default());
            if has_files(&d)? && dirty_and_total(&meta)?.1 == 0 {
                return Ok(Pending::Unknown(format!("cache {} ma pliki, ale brak metadanych", d.display())));
            }
        }
        Ok(Pending::Files(dirty))
    };
    scan().unwrap_or_else(Pending::Unknown)
}

/// The cache answer over every root the account's cache may be in; unknown anywhere is unknown overall.
pub fn pending_in_default_cache(name: &str) -> Pending {
    let roots = match cache_roots() {
        Ok(r) => r,
        Err(e) => return Pending::Unknown(e),
    };
    let mut total = 0;
    for root in roots {
        match pending_in_cache(&root, name) {
            Pending::Files(n) => total += n,
            unknown => return unknown,
        }
    }
    Pending::Files(total)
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
    remove_with(name, &mut System)
}

/// The side effects of removing an account, behind a trait so the test can check their order.
trait RemoveSteps {
    fn pending_live(&mut self, name: &str) -> Pending;
    fn stop(&mut self, name: &str) -> Result<(), String>;
    fn pending_cache(&mut self, name: &str) -> Pending;
    fn delete_remote(&mut self, name: &str) -> Result<(), String>;
    fn clean_up(&mut self, name: &str);
}

struct System;

impl RemoveSteps for System {
    fn pending_live(&mut self, name: &str) -> Pending {
        pending_uploads(name)
    }
    fn stop(&mut self, name: &str) -> Result<(), String> {
        systemd::disable_now(name)
    }
    fn pending_cache(&mut self, name: &str) -> Pending {
        pending_in_default_cache(name)
    }
    fn delete_remote(&mut self, name: &str) -> Result<(), String> {
        let out = Command::new("rclone").args(["config", "delete", name]).output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(())
    }
    fn clean_up(&mut self, name: &str) {
        let _ = std::fs::remove_dir(systemd::mount_dir(name)); // only succeeds when empty
        let _ = std::fs::remove_file(rc::socket_path(name));
        // The account's cache (up to the 10G limit) is useless without the account; nothing in it is unsent (checked before).
        for root in cache_roots().unwrap_or_default() {
            for sub in ["vfs", "vfsMeta"] {
                for d in account_dirs(&root, sub, name).unwrap_or_default() {
                    let _ = std::fs::remove_dir_all(d);
                }
            }
        }
    }
}

fn remove_with(name: &str, s: &mut impl RemoveSteps) -> Result<(), String> {
    // Stopping the service does not flush the upload queue; unsent files would be stranded in the cache
    // once the token is gone. Check before stopping so we don't needlessly stop an active mount.
    may_remove(s.pending_live(name))?;
    s.stop(name)?;
    // Re-check the stopped cache after unmount: files open for writing or modified between the pre-check
    // and unmount only become visible as dirty entries once closed/unmounted.
    may_remove(s.pending_cache(name))?;
    s.delete_remote(name)?;
    s.clean_up(name);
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
        // data under a suffixed dir with no metadata of its own: unknown, even if another suffix has metadata
        let e = tempfile::tempdir().unwrap();
        write(e.path(), "vfs/acc{new}/doc.txt", "data");
        write(e.path(), "vfsMeta/acc{old}/x.txt", "{\"Dirty\": false}");
        assert!(matches!(pending_in_cache(e.path(), "acc"), Pending::Unknown(_)));
    }

    #[test]
    fn cache_root_follows_rclone_and_refuses_unreadable_paths() {
        fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
            move |k| pairs.iter().find(|(a, _)| *a == k).map(|(_, v)| v.to_string())
        }
        assert_eq!(cache_root_from(env(&[("HOME", "/h")])), Ok(PathBuf::from("/h/.cache/rclone")));
        assert_eq!(cache_root_from(env(&[("HOME", "/h"), ("XDG_CACHE_HOME", "/x")])), Ok(PathBuf::from("/x/rclone")));
        assert_eq!(cache_root_from(env(&[("HOME", "/h"), ("XDG_CACHE_HOME", "/x"), ("RCLONE_CACHE_DIR", "/r")])), Ok(PathBuf::from("/r")));
        assert!(cache_root_from(env(&[])).is_err());
        assert!(cache_root_from(env(&[("HOME", "$'/h\\nx'")])).is_err());
        assert!(cache_root_from(env(&[("HOME", "rel")])).is_err());
    }

    #[test]
    fn remove_is_allowed_only_when_nothing_is_unsent() {
        assert!(may_remove(Pending::Files(0)).is_ok());
        assert!(may_remove(Pending::Files(2)).is_err());
        assert!(may_remove(Pending::Unknown("x".into())).is_err());
    }

    /// Records each step; `fail` names the step that reports unsent files or an error.
    struct Fake {
        fail: &'static str,
        log: Vec<&'static str>,
    }

    impl Fake {
        fn step(&mut self, s: &'static str) -> bool {
            self.log.push(s);
            self.fail == s
        }
    }

    impl RemoveSteps for Fake {
        fn pending_live(&mut self, _: &str) -> Pending {
            Pending::Files(if self.step("pending_live") { 2 } else { 0 })
        }
        fn stop(&mut self, _: &str) -> Result<(), String> {
            if self.step("stop") { Err("x".into()) } else { Ok(()) }
        }
        fn pending_cache(&mut self, _: &str) -> Pending {
            if self.step("pending_cache") { Pending::Unknown("x".into()) } else { Pending::Files(0) }
        }
        fn delete_remote(&mut self, _: &str) -> Result<(), String> {
            if self.step("delete_remote") { Err("x".into()) } else { Ok(()) }
        }
        fn clean_up(&mut self, _: &str) {
            self.step("clean_up");
        }
    }

    #[test]
    fn remove_checks_before_each_destructive_step_and_stops_at_the_first_failure() {
        let all = ["pending_live", "stop", "pending_cache", "delete_remote", "clean_up"];
        let mut ok = Fake { fail: "", log: vec![] };
        assert!(remove_with("acc", &mut ok).is_ok());
        assert_eq!(ok.log, all);
        // A failing step is the last one run: the remote and the cache survive anything unsent or unknown.
        for (i, step) in all[..4].iter().enumerate() {
            let mut f = Fake { fail: step, log: vec![] };
            assert!(remove_with("acc", &mut f).is_err(), "{step}");
            assert_eq!(f.log, all[..=i], "{step}");
        }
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
