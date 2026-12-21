//! The account operations behind the GUI buttons. They only talk to rclone, rclone.conf and systemd,
//! never to the mounts themselves, so the mount services stay independent of the window.

use crate::collect::{Health, health};
use crate::rc::{self, Kind};
use crate::{conf, login, settings, systemd};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::AtomicBool;

/// Outcome of `add_account` once OAuth login has succeeded.
#[derive(Debug, PartialEq)]
pub enum AddOutcome {
    /// Account added and started, re-logged in and restarted, or switched to another key and restarted.
    Ready,
    /// Re-logged in while the mount was running; mount keeps the previous login until restarted/refreshed.
    KeptRunning,
    /// Login succeeded (config saved), but starting/restarting the systemd service failed.
    ServiceError { created: bool, error: String },
}

fn cmd_err(out: &Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if err.is_empty() { out.status.to_string() } else { err }
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

fn check_service_binaries() -> Result<(), String> {
    let fusermount3 = systemd::fusermount3_bin();
    if !is_executable(&fusermount3) {
        return Err(format!(
            "brak {} (wymagany przez usługę rclone-gdrive@.service; zob. README)",
            fusermount3.display()
        ));
    }
    let rclone = systemd::rclone_bin();
    let out = Command::new(&rclone)
        .arg("version")
        .output()
        .map_err(|e| format!("nie można uruchomić {} (wymagany przez usługę rclone-gdrive@.service; zob. README): {e}", rclone.display()))?;
    if !out.status.success() {
        return Err(format!("{} zwrócił błąd: {}", rclone.display(), cmd_err(&out)));
    }
    Ok(())
}

/// The mount service runs with the systemd user manager's environment, not this process's. If rclone.conf resolves
/// elsewhere there (e.g. `RCLONE_CONFIG` set only in a shell profile), the account would be written where the
/// service never looks. (The unit directory is checked against systemd itself in `install_template`.)
fn check_service_sees_same_conf() -> Result<(), String> {
    let env = systemd::manager_env().map_err(|e| format!("nie można odczytać środowiska systemd: {e}"))?;
    for key in ["RCLONE_CONFIG", "XDG_CONFIG_HOME", "HOME"] {
        if let Some(v) = env.get(key) {
            if v.contains("$'") {
                return Err(format!("nie umiem odczytać zmiennej {key} ze środowiska systemd: {v}"));
            }
        }
    }
    let var = |k: &str| env.get(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let home = var("HOME").or_else(|| std::env::var_os("HOME").map(PathBuf::from)).unwrap_or_default();
    let (here, there) = (conf::conf_path(), conf::conf_path_from(var("RCLONE_CONFIG"), var("XDG_CONFIG_HOME"), &home));
    if !here.is_absolute() || !there.is_absolute() {
        return Err(format!(
            "ścieżka rclone.conf musi być bezwzględna (aplikacja: {}, systemd: {})",
            here.display(),
            there.display()
        ));
    }
    if here != there {
        let hint = if std::env::var_os("RCLONE_CONFIG").is_some_and(|v| !v.is_empty()) {
            "Uruchom aplikację z menu albo przekaż zmienną do systemd: systemctl --user import-environment RCLONE_CONFIG"
        } else {
            "Uruchom aplikację z menu (bez nadpisanego XDG_CONFIG_HOME)."
        };
        return Err(format!("aplikacja używa {}, a usługi systemd {}. {hint}", here.display(), there.display()));
    }
    Ok(())
}

/// What the add / re-login form asks for.
#[derive(Debug, PartialEq)]
pub enum Login {
    /// A new account on this OAuth client.
    New(conf::Client),
    /// A re-login. Some = the client the account should be on; when its id or secret differs from the current one, the account is switched.
    Again(Option<conf::Client>),
}

/// What the add / re-login form submits, and whether it switches the account's key (the form confirms that first: it
/// restarts the mount). `form` is the key typed in the form, `current` the account's key in rclone.conf.
pub fn form_login(locked: bool, global: Option<(String, String)>, own: bool, form: (&str, &str), current: Option<&conf::Client>) -> (Login, bool) {
    let typed = |own| conf::Client { id: form.0.to_string(), secret: form.1.to_string(), own };
    let global_client = |(id, secret): (String, String)| conf::Client { id, secret, own: false };
    // Without a global key the form's key is used (the first account's then becomes global), and a re-login keeps
    // the account's key, as before Settings existed.
    let login = match (locked, global, own) {
        (false, None, _) => Login::New(typed(false)),
        (false, Some(g), false) => Login::New(global_client(g)),
        (false, Some(_), true) => Login::New(typed(true)),
        (true, None, _) => Login::Again(None),
        (true, Some(g), false) => Login::Again(Some(global_client(g))),
        (true, Some(_), true) => Login::Again(Some(typed(true))),
    };
    let switches = matches!((&login, current), (Login::Again(Some(c)), Some(cur)) if !conf::same_key(cur, &c.id, &c.secret));
    (login, switches)
}

pub fn add_account(
    name: &str,
    login: Login,
    on_url: impl Fn(String) + Send + 'static,
    cancel: &AtomicBool,
) -> Result<AddOutcome, String> {
    if !conf::valid_name(name) {
        return Err("nieprawidłowa nazwa konta".into());
    }
    if let Login::New(c) | Login::Again(Some(c)) = &login {
        if !(conf::valid_cred(&c.id) && conf::valid_cred(&c.secret)) {
            return Err("nieprawidłowy Client ID lub Client secret".into());
        }
    }
    check_service_sees_same_conf()?;
    match login {
        Login::New(c) => new_account(name, &c, on_url, cancel),
        Login::Again(Some(c)) => {
            let current = conf::account_client(&conf::read_checked()?, name).ok_or_else(|| format!("brak konta [{name}] w rclone.conf"))?;
            if !conf::same_key(&current, &c.id, &c.secret) {
                return switch_client(name, &current, &c, on_url, cancel);
            }
            // Only the marker differs: the token still matches the key, so nothing needs a restart. Written after the
            // login, so a failed or cancelled one changes nothing.
            let outcome = relogin(name, on_url, cancel)?;
            if current.own != c.own {
                conf::set_client(name, &c)?;
            }
            Ok(outcome)
        }
        Login::Again(None) => relogin(name, on_url, cancel),
    }
}

/// Marks an error whose rollback of a new account's section failed: the GUI shows it even after a cancel.
pub const ROLLBACK_FAILED: &str = " (uwaga: nie udało się wycofać wpisu";

fn new_account(name: &str, c: &conf::Client, on_url: impl Fn(String) + Send + 'static, cancel: &AtomicBool) -> Result<AddOutcome, String> {
    // Checked here, not only in the form: the rollback below deletes the remote, which must never be the user's own.
    if conf::exists(&conf::read_checked()?, name) {
        return Err("konto o takiej nazwie już istnieje w rclone".into());
    }
    // Check required service binaries before mutating systemd or rclone.conf so a missing binary never leaves a broken section behind.
    check_service_binaries()?;
    systemd::install_template()?;
    conf::append_section(&conf::new_section(name, c)).map_err(|e| format!("nie można zapisać rclone.conf: {e}"))?;
    if let Err(mut e) = login::authorize(name, on_url, cancel) {
        // Roll back the half-made account so the name can be used again.
        match Command::new(systemd::rclone_bin()).args(["config", "delete", name]).output() {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                e.push_str(&format!("{ROLLBACK_FAILED} [{name}] z rclone.conf: {})", cmd_err(&out)));
            }
            Err(del_err) => {
                e.push_str(&format!("{ROLLBACK_FAILED} [{name}] z rclone.conf: {del_err})"));
            }
        }
        return Err(e);
    }
    if !c.own && settings::load().is_none() {
        // The first account's key becomes the global one. Best effort: the account works either way, and Settings prefill from it.
        let _ = settings::save(&c.id, &c.secret);
    }
    match systemd::start(name) {
        Ok(()) => Ok(AddOutcome::Ready),
        Err(error) => Ok(AddOutcome::ServiceError { created: true, error }),
    }
}

fn relogin(name: &str, on_url: impl Fn(String) + Send + 'static, cancel: &AtomicBool) -> Result<AddOutcome, String> {
    login::authorize(name, on_url, cancel)?;
    match systemd::restart_unless_running(name) {
        Ok(true) => Ok(AddOutcome::Ready),
        Ok(false) => Ok(AddOutcome::KeptRunning),
        Err(error) => Ok(AddOutcome::ServiceError { created: false, error }),
    }
}

fn refresh_token(text: &str, name: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(&conf::token(text, name)?).ok()?;
    v["refresh_token"].as_str().filter(|r| !r.is_empty()).map(str::to_string)
}

/// Whether the new client's login landed although `authorize` failed (a cancel after rclone stored the token). Only that
/// brings a new refresh token: a running mount's hourly refresh keeps it, and the old key would not match it.
fn landed(text: &str, name: &str, old_refresh: Option<&str>) -> bool {
    refresh_token(text, name).is_some_and(|r| Some(r.as_str()) != old_refresh)
}

fn switch_record_text(old: &conf::Client, old_refresh: Option<&str>) -> String {
    format!(
        "pid = {}\nclient_id = {}\nclient_secret = {}\nown = {}\nrefresh_token = {}\n",
        std::process::id(),
        old.id,
        old.secret,
        old.own,
        old_refresh.unwrap_or_default()
    )
}

/// Settles key switches an app killed mid-login left behind (new key written, previous key in the record), as a cancel
/// would: the previous key comes back unless the new key's login landed, which restarts the mount instead. Returns what
/// could not be settled; those records stay for the next start.
pub fn recover_switches() -> Vec<String> {
    let Some(dir) = settings::path().and_then(|p| p.parent().map(Path::to_path_buf)) else { return Vec::new() };
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut errors = Vec::new();
    for entry in entries.flatten() {
        let file = entry.file_name();
        let Some(name) = file.to_str().and_then(|f| f.strip_prefix("switch-")).filter(|n| conf::valid_name(n)) else { continue };
        if let Err(e) = recover_switch(name, &entry.path()) {
            errors.push(format!("[{name}]: {e}"));
        }
    }
    errors
}

/// A switch record: the key to go back to, its refresh token, and whether another live process is still in that switch.
fn parse_switch_record(text: &str) -> (conf::Client, Option<String>, bool) {
    let get = |key: &str| text.lines().find_map(|l| l.split_once('=').filter(|(k, _)| k.trim() == key).map(|(_, v)| v.trim().to_string()));
    let old = conf::Client { id: get("client_id").unwrap_or_default(), secret: get("client_secret").unwrap_or_default(), own: get("own").as_deref() == Some("true") };
    // shortcut: a reused pid of a live unrelated process reads as busy until that process ends; a lock file would be exact.
    let busy = get("pid").is_some_and(|pid| pid != std::process::id().to_string() && Path::new(&format!("/proc/{pid}")).exists());
    (old, get("refresh_token").filter(|r| !r.is_empty()), busy)
}

fn recover_switch(name: &str, record: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(record).map_err(|e| format!("nie można odczytać {}: {e}", record.display()))?;
    let (old, refresh, busy) = parse_switch_record(&text);
    if busy {
        return Ok(()); // another window is still in that login
    }
    let conf_text = conf::read_checked()?;
    if conf::exists(&conf_text, name) {
        if landed(&conf_text, name, refresh.as_deref()) {
            systemd::restart(name)?;
        } else {
            conf::set_client(name, &old)?;
        }
    }
    std::fs::remove_file(record).map_err(|e| format!("nie można usunąć {}: {e}", record.display()))
}

/// Starts the note a failed key switch adds when the old key could not be put back; the GUI shows it even after a cancel.
pub const RESTORE_FAILED: &str = " (uwaga: nie udało się przywrócić poprzedniego klucza";

/// The refresh token belongs to the OAuth client, so a new client needs a new login, and the mount a restart (it holds
/// the old client). A failed or cancelled login leaves rclone's old token in place, so putting the old client back
/// keeps the account working as before; if the new client's token did land, the switch is finished instead.
fn switch_client(
    name: &str,
    old: &conf::Client,
    new: &conf::Client,
    on_url: impl Fn(String) + Send + 'static,
    cancel: &AtomicBool,
) -> Result<AddOutcome, String> {
    // Kept until the switch is settled, so an app killed meanwhile settles it at its next start.
    let record = settings::switch_record(name).ok_or("brak zmiennej HOME: nie można ustalić położenia ustawień")?;
    let (old, old_refresh) = match std::fs::read_to_string(&record) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let old_refresh = refresh_token(&conf::read_checked()?, name);
            conf::write_private(&record, &switch_record_text(old, old_refresh.as_deref()))
                .map_err(|e| format!("nie można zapisać {}: {e}", record.display()))?;
            (old.clone(), old_refresh)
        }
        Err(e) => return Err(format!("nie można odczytać {}: {e}", record.display())),
        Ok(text) => {
            // Left by a switch whose restore failed: its key is the one the token belongs to, so it stays the way back.
            let (kept, refresh, busy) = parse_switch_record(&text);
            if busy {
                return Err(format!("Klucz konta {name} jest właśnie zmieniany w innym oknie aplikacji."));
            }
            (kept, refresh)
        }
    };
    let old = &old;
    let settled = || {
        let _ = std::fs::remove_file(&record);
    };
    if let Err(e) = conf::set_client(name, new) {
        settled();
        return Err(e);
    }
    if let Err(mut e) = login::authorize(name, on_url, cancel) {
        if !conf::read_checked().is_ok_and(|t| landed(&t, name, old_refresh.as_deref())) {
            match conf::set_client(name, old) {
                Ok(()) => settled(),
                // The record stays: the next start tries again.
                Err(re) => e.push_str(&format!("{RESTORE_FAILED} w [{name}]: {re})")),
            }
            return Err(e);
        }
    }
    // Removed only after the restart ran (its failure is shown): until then the old mount, which holds the old client, is
    // still up, so an app killed before it leaves the record for the next start to restart the mount.
    let restarted = systemd::restart(name);
    settled();
    match restarted {
        Ok(()) => Ok(AddOutcome::Ready),
        Err(error) => Ok(AddOutcome::ServiceError { created: false, error }),
    }
}

/// Uploads that stopping or removing an account would leave unsent.
#[derive(Debug, PartialEq)]
pub enum Pending {
    Files(usize),
    /// Unsent files found in another cache directory (e.g. an old `<name>{hash}` dir or alternate `$XDG_CACHE_HOME`)
    /// that the currently running mount will not upload on its own.
    Stale(usize),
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

fn dedup_cache_roots(own: Result<PathBuf, String>, service: Result<PathBuf, String>) -> Vec<Result<PathBuf, String>> {
    match (&own, &service) {
        (Ok(a), Ok(b)) if same_dir(a, b) => vec![own],
        _ if service == own => vec![own],
        _ => vec![own, service],
    }
}

/// Every place the account's cache may be: as this process sees it and as the mount service sees it (the systemd
/// user manager's environment, which can differ, e.g. XDG_CACHE_HOME set only in a shell profile).
/// An entry is an error when that environment cannot be read: the scan fails closed, the clean-up skips it.
fn cache_roots() -> Vec<Result<PathBuf, String>> {
    let own = cache_root_from(|k| std::env::var(k).ok());
    let service = systemd::manager_env()
        .map_err(|e| format!("nie można odczytać środowiska systemd: {e}"))
        .and_then(|env| cache_root_from(|k| env.get(k).cloned().or_else(|| if k == "HOME" { std::env::var(k).ok() } else { None })));
    dedup_cache_roots(own, service)
}

/// The account's directories under `root/sub`. rclone names them `<name>` or, when backend flags are given on the
/// command line (the template's `--drive-*`), `<name>{hash}`; the hash changes with those flags, so all are taken.
/// `{` is not allowed in account names, so another account never matches.
/// Fails closed on symlinks (neither `root/sub` nor any matching entry may be a symlink).
fn account_dirs(root: &Path, sub: &str, name: &str) -> Result<Vec<PathBuf>, String> {
    let dir = root.join(sub);
    match dir.symlink_metadata() {
        Ok(m) if m.file_type().is_symlink() => return Err(format!("nieoczekiwane dowiązanie symboliczne: {}", dir.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
        Ok(_) => {}
    }
    let rd = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut out = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let file = entry.file_name();
        let f = file.to_string_lossy();
        let ours = f == name || f.strip_prefix(name).is_some_and(|r| r.starts_with('{') && r.ends_with('}'));
        if ours {
            let path = entry.path();
            let ft = entry.file_type().map_err(|e| format!("{}: {e}", path.display()))?;
            if ft.is_symlink() {
                return Err(format!("nieoczekiwane dowiązanie symboliczne: {}", path.display()));
            }
            out.push(path);
        }
    }
    Ok(out)
}

/// Walks `vfs_dir` without following symlinks and returns the first relative path of a non-directory file
/// that has no matching entry in `meta_paths`. Fails closed on symlinks or unreadable entries.
fn find_unpaired_vfs_file(vfs_dir: &Path, rel: &Path, meta_paths: &HashSet<PathBuf>) -> Result<Option<PathBuf>, String> {
    let meta = vfs_dir.symlink_metadata().map_err(|e| format!("{}: {e}", vfs_dir.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("nieoczekiwane dowiązanie symboliczne: {}", vfs_dir.display()));
    }
    let rd = std::fs::read_dir(vfs_dir).map_err(|e| format!("{}: {e}", vfs_dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("{}: {e}", vfs_dir.display()))?;
        let path = entry.path();
        let ft = entry.file_type().map_err(|e| format!("{}: {e}", path.display()))?;
        if ft.is_symlink() {
            return Err(format!("nieoczekiwane dowiązanie symboliczne: {}", path.display()));
        }
        let child_rel = rel.join(entry.file_name());
        if ft.is_dir() {
            if let Some(unpaired) = find_unpaired_vfs_file(&path, &child_rel, meta_paths)? {
                return Ok(Some(unpaired));
            }
        } else if !meta_paths.contains(&child_rel) {
            return Ok(Some(child_rel));
        }
    }
    Ok(None)
}

fn walk_meta(meta_dir: &Path, rel: &Path, dirty: &mut usize, paths: &mut HashSet<PathBuf>) -> Result<(), String> {
    match meta_dir.symlink_metadata() {
        Ok(m) if m.file_type().is_symlink() => return Err(format!("nieoczekiwane dowiązanie symboliczne: {}", meta_dir.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", meta_dir.display())),
        Ok(_) => {}
    }
    let rd = std::fs::read_dir(meta_dir).map_err(|e| format!("{}: {e}", meta_dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("{}: {e}", meta_dir.display()))?;
        let path = entry.path();
        let ft = entry.file_type().map_err(|e| format!("{}: {e}", path.display()))?;
        if ft.is_symlink() {
            return Err(format!("nieoczekiwane dowiązanie symboliczne: {}", path.display()));
        }
        let child_rel = rel.join(entry.file_name());
        if ft.is_dir() {
            walk_meta(&path, &child_rel, dirty, paths)?;
        } else {
            let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            *dirty += usize::from(v["Dirty"] == true);
            paths.insert(child_rel);
        }
    }
    Ok(())
}

/// Walks `meta_dir` without following symlinks and returns `(dirty_count, relative_paths)`.
/// Fails closed: a symlink, unreadable directory/file, or malformed JSON is an error.
fn dirty_and_paths(meta_dir: &Path) -> Result<(usize, HashSet<PathBuf>), String> {
    let mut dirty = 0;
    let mut paths = HashSet::new();
    walk_meta(meta_dir, Path::new(""), &mut dirty, &mut paths)?;
    Ok((dirty, paths))
}

fn same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Scans an account's cache under `root`, optionally skipping the active mount's own `(vfs, vfsMeta)` directories.
fn pending_in_cache_excluding(
    root: &Path,
    name: &str,
    exclude_vfs: Option<&Path>,
    exclude_meta: Option<&Path>,
) -> Pending {
    let scan = || -> Result<Pending, String> {
        let mut dirty = 0;
        // Record metadata relative paths per directory name in one pass so we never re-parse vfsMeta in the vfs loop.
        let mut meta_files: HashMap<OsString, HashSet<PathBuf>> = HashMap::new();
        for d in account_dirs(root, "vfsMeta", name)? {
            if exclude_meta.is_some_and(|ex| same_dir(&d, ex)) {
                continue;
            }
            let (d_dirty, d_paths) = dirty_and_paths(&d)?;
            dirty += d_dirty;
            if let Some(fname) = d.file_name() {
                meta_files.insert(fname.to_os_string(), d_paths);
            }
        }
        // Data and metadata are paired 1-to-1 per file under the same cache dir: a data file without its own
        // metadata file (e.g. after a crash mid-write) must fail closed even when other clean files exist.
        let empty = HashSet::new();
        for d in account_dirs(root, "vfs", name)? {
            if exclude_vfs.is_some_and(|ex| same_dir(&d, ex)) {
                continue;
            }
            let meta_paths = d.file_name().and_then(|f| meta_files.get(f)).unwrap_or(&empty);
            if let Some(unpaired) = find_unpaired_vfs_file(&d, Path::new(""), meta_paths)? {
                return Ok(Pending::Unknown(format!(
                    "cache {} ma plik bez metadanych: {}",
                    d.display(),
                    unpaired.display()
                )));
            }
        }
        Ok(Pending::Files(dirty))
    };
    scan().unwrap_or_else(Pending::Unknown)
}

/// The cache answer over every root the account's cache may be in; unknown anywhere is unknown overall.
pub fn pending_in_default_cache(name: &str) -> Pending {
    pending_in_other_cache_dirs(name, None)
}

/// Does `systemctl show -p ExecStart,Environment,EnvironmentFiles` say the unit keeps its cache somewhere of its own?
/// Then the scan below would look in the wrong place and report nothing unsent.
fn unit_moves_cache(show: &str) -> bool {
    show.lines().any(|l| match l.split_once('=') {
        Some(("ExecStart", v)) => v.contains("--cache-dir"),
        Some(("Environment", v)) => v.contains("RCLONE_CACHE_DIR=") || v.contains("HOME="), // HOME= also matches XDG_CACHE_HOME=
        Some(("EnvironmentFiles", v)) => !v.trim().is_empty(),
        _ => false,
    })
}

fn under_any(p: &Path, roots: &[PathBuf]) -> bool {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    roots.iter().any(|r| canon(p).starts_with(canon(r)))
}

/// Scans every cache root for `name`, optionally excluding the running mount's active `(vfs, vfsMeta)` directories.
/// Unknown when the cache may live where the scan does not look (a custom `--cache-dir` or cache environment).
pub fn pending_in_other_cache_dirs(name: &str, active_dirs: Option<&(PathBuf, PathBuf)>) -> Pending {
    let roots = match cache_roots().into_iter().collect::<Result<Vec<_>, _>>() {
        Ok(r) => r,
        Err(e) => return Pending::Unknown(e),
    };
    // Checked while running too: otherwise Remove would pass its first check, stop the service, then refuse.
    match systemd::cache_settings(name) {
        Ok(s) if unit_moves_cache(&s) => {
            return Pending::Unknown(
                "usługa ma własne położenie cache (--cache-dir, RCLONE_CACHE_DIR, HOME/XDG_CACHE_HOME albo EnvironmentFile)".into(),
            );
        }
        Ok(_) => {}
        Err(e) => return Pending::Unknown(e),
    }
    // The running mount says where its cache is: it must be under a root we scan.
    if let Some((v, m)) = active_dirs {
        if !(under_any(v, &roots) && under_any(m, &roots)) {
            return Pending::Unknown(format!("cache usługi ({}) jest poza sprawdzanymi katalogami", v.display()));
        }
    }
    let (ex_vfs, ex_meta) = match active_dirs {
        Some((v, m)) => (Some(v.as_path()), Some(m.as_path())),
        None => (None, None),
    };
    let mut total = 0;
    for root in roots {
        match pending_in_cache_excluding(&root, name, ex_vfs, ex_meta) {
            Pending::Files(n) => total += n,
            unknown => return unknown,
        }
    }
    Pending::Files(total)
}

/// One place that answers "is anything unsent?", for Remove and Stop.
pub fn pending_uploads(name: &str) -> Pending {
    let h = match systemd::states(&[name.to_string()]) {
        Ok(m) => m.get(name).map(health).unwrap_or(Health::Stopped),
        Err(e) => return Pending::Unknown(e),
    };
    match h {
        Health::Running => {
            let live = match rc::fetch_transfers(name) {
                Ok(t) => t.iter().filter(|t| t.kind != Kind::Downloading).count(),
                Err(e) => return Pending::Unknown(e.to_string()),
            };
            let active_dirs = match rc::fetch_cache_dirs(name) {
                Ok(d) => d,
                Err(e) => return Pending::Unknown(e.to_string()),
            };
            match pending_in_other_cache_dirs(name, active_dirs.as_ref()) {
                Pending::Files(0) => Pending::Files(live),
                Pending::Files(stale) => Pending::Stale(live + stale),
                unknown => unknown,
            }
        }
        Health::Starting => Pending::Unknown("usługa jest w trakcie uruchamiania".into()),
        Health::Stopping => Pending::Unknown("usługa jest w trakcie zatrzymywania".into()),
        Health::Stopped | Health::Failed => {
            // Stopped or failed (including auto-restart loop): nothing answers over rc, but the cache still holds unsent files.
            pending_in_default_cache(name)
        }
    }
}

/// Remove is only allowed when it is certain that nothing is waiting to be uploaded; the error is shown to the user.
pub fn may_remove(p: Pending) -> Result<(), String> {
    match p {
        Pending::Files(0) => Ok(()),
        Pending::Files(n) => Err(format!(
            "{}. Poczekaj na zakończenie wysyłania; usługa musi przy tym działać (jeśli konto jest w błędzie, najpierw „Zaloguj ponownie”: bez ważnego logowania nic się nie wyśle).",
            polish_waiting(n)
        )),
        Pending::Stale(n) => Err(format!(
            "{} w innym katalogu cache rclone (np. sprzed zmiany flag mountu lub w innym $XDG_CACHE_HOME). Bieżąca usługa nie wyśle ich sama — sprawdź pamięć podręczną rclone przed usunięciem konta.",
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
        let out = Command::new(systemd::rclone_bin()).args(["config", "delete", name]).output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(cmd_err(&out));
        }
        Ok(())
    }
    fn clean_up(&mut self, name: &str) {
        let mount = systemd::mount_dir(name);
        // If a file manager/terminal kept the mountpoint busy on stop, ExecStop's `fusermount3 -u` failed and left a
        // dead FUSE mount; lazily detach it before trying to remove the empty mount directory.
        let _ = Command::new(systemd::fusermount3_bin()).args(["-uz"]).arg(&mount).output();
        let _ = std::fs::remove_dir(&mount); // only succeeds when empty
        let _ = std::fs::remove_file(rc::socket_path(name));
        // The account's cache (up to the 10G limit) is useless without the account; nothing in it is unsent (checked before).
        for root in cache_roots().into_iter().flatten() {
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
    may_remove(s.pending_cache(name)).map_err(|e| format!("{e} Usługa jest już zatrzymana: uruchom ją przyciskiem Uruchom."))?;
    s.delete_remote(name)?;
    s.clean_up(name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending_in_cache(root: &Path, name: &str) -> Pending {
        pending_in_cache_excluding(root, name, None, None)
    }

    fn dirty_files(meta_dir: &Path) -> Result<usize, String> {
        dirty_and_paths(meta_dir).map(|(d, _)| d)
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn form_login_picks_the_key_and_flags_only_a_real_switch() {
        let c = |id: &str, secret: &str, own| conf::Client { id: id.into(), secret: secret.into(), own };
        let g = || Some(("g".to_string(), "gs".to_string()));
        let form = ("f", "fs");
        // New accounts never switch.
        assert_eq!(form_login(false, None, true, form, None), (Login::New(c("f", "fs", false)), false));
        assert_eq!(form_login(false, g(), false, form, None), (Login::New(c("g", "gs", false)), false));
        assert_eq!(form_login(false, g(), true, form, None), (Login::New(c("f", "fs", true)), false));
        // Re-login without a global key keeps the account's key.
        assert_eq!(form_login(true, None, false, form, Some(&c("x", "xs", false))), (Login::Again(None), false));
        // Re-login onto the global key: a switch only when the id or the secret differs.
        assert_eq!(form_login(true, g(), false, form, Some(&c("x", "xs", false))), (Login::Again(Some(c("g", "gs", false))), true));
        assert_eq!(form_login(true, g(), false, form, Some(&c("g", "old", false))).1, true, "a rotated secret switches");
        assert_eq!(form_login(true, g(), false, form, Some(&c("g", "gs", true))).1, false, "a marker-only change does not");
        // Re-login onto its own key.
        assert_eq!(form_login(true, g(), true, form, Some(&c("g", "gs", false))), (Login::Again(Some(c("f", "fs", true))), true));
        assert_eq!(form_login(true, g(), true, form, Some(&c("f", "fs", true))).1, false);
        assert_eq!(form_login(true, g(), true, form, None).1, false, "no account to compare with");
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
        // top-level symlink at vfsMeta/acc or vfs/acc: also fail closed without following
        let top = tempfile::tempdir().unwrap();
        let target = top.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(top.path().join("vfsMeta")).unwrap();
        std::os::unix::fs::symlink(&target, top.path().join("vfsMeta/acc")).unwrap();
        assert!(matches!(pending_in_cache(top.path(), "acc"), Pending::Unknown(_)));
        // empty leftover directories without metadata: nothing to lose
        let l = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(l.path().join("vfs/acc/sub/dir")).unwrap();
        assert_eq!(pending_in_cache(l.path(), "acc"), Pending::Files(0));
        // partial metadata loss: one clean paired file alongside an unpaired data file must still fail closed
        let p = tempfile::tempdir().unwrap();
        write(p.path(), "vfs/acc/clean.txt", "ok");
        write(p.path(), "vfsMeta/acc/clean.txt", "{\"Dirty\": false}");
        write(p.path(), "vfs/acc/sub/orphan.txt", "unsent?");
        assert!(matches!(pending_in_cache(p.path(), "acc"), Pending::Unknown(_)));
        // once the nested file has matching metadata, the cache is clean
        write(p.path(), "vfsMeta/acc/sub/orphan.txt", "{\"Dirty\": false}");
        assert_eq!(pending_in_cache(p.path(), "acc"), Pending::Files(0));
        // symlink inside vfs data tree: fail closed
        let vs = tempfile::tempdir().unwrap();
        write(vs.path(), "vfsMeta/acc/clean.txt", "{\"Dirty\": false}");
        std::fs::create_dir_all(vs.path().join("vfs/acc")).unwrap();
        std::os::unix::fs::symlink(vs.path().join("elsewhere"), vs.path().join("vfs/acc/link")).unwrap();
        assert!(matches!(pending_in_cache(vs.path(), "acc"), Pending::Unknown(_)));
        // never used: nothing to lose
        assert_eq!(pending_in_cache(tempfile::tempdir().unwrap().path(), "acc"), Pending::Files(0));
    }

    #[test]
    fn dedup_cache_roots_collapses_symlink_aliases() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        let alias = d.path().join("alias");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        assert_eq!(dedup_cache_roots(Ok(real.clone()), Ok(alias)), vec![Ok(real)]);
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
        // excluding the active cache dir still surfaces dirty files left in an older hash dir
        let active_vfs = d.path().join("vfs/acc{abcde}");
        let active_meta = d.path().join("vfsMeta/acc{abcde}");
        assert_eq!(pending_in_cache_excluding(d.path(), "acc", Some(&active_vfs), Some(&active_meta)), Pending::Files(1));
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
        assert!(may_remove(Pending::Stale(1)).is_err());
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
            let e = remove_with("acc", &mut f).unwrap_err();
            assert_eq!(f.log, all[..=i], "{step}");
            // Refused after the stop: the user must learn the service is no longer running.
            assert_eq!(e.contains("Uruchom"), *step == "pending_cache", "{step}: {e}");
        }
    }

    #[test]
    fn unit_settings_that_move_the_cache_are_spotted() {
        let plain = "ExecStart={ path=/usr/bin/rclone ; argv[]=/usr/bin/rclone mount acc: /h/GoogleDrive/acc --vfs-cache-mode full ; }\nEnvironment=\nEnvironmentFiles=\n";
        assert!(!unit_moves_cache(plain));
        assert!(unit_moves_cache("ExecStart={ argv[]=/usr/bin/rclone mount --cache-dir=/data/rc ; }"));
        assert!(unit_moves_cache("Environment=FOO=1 XDG_CACHE_HOME=/data"));
        assert!(unit_moves_cache("Environment=RCLONE_CACHE_DIR=/data"));
        assert!(unit_moves_cache("EnvironmentFiles=/home/u/rc.vars (ignore_errors=no)"));
    }

    #[test]
    fn active_cache_must_be_under_a_scanned_root() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("rclone");
        std::fs::create_dir_all(root.join("vfs/acc{h}")).unwrap();
        assert!(under_any(&root.join("vfs/acc{h}"), &[d.path().join("x"), root.clone()]));
        assert!(!under_any(Path::new("/data/rc/vfs/acc{h}"), &[root]));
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
        assert!(add_account("../bad", Login::Again(None), |_| {}, &cancel).is_err());
        assert!(add_account("ok", Login::New(conf::Client { id: "bad id".into(), secret: "sec".into(), own: false }), |_| {}, &cancel).is_err());
    }
}
