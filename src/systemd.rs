//! The mounts are systemd user units, so they keep running when this app is closed.
//! The app only installs the template, starts/stops instances and reads their state.

use crate::conf;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

// Serialises installs within this process; the pid in the temp name separates processes.
static TEMPLATE_LOCK: Mutex<()> = Mutex::new(());

pub const UNIT_TEMPLATE: &str = include_str!("../rclone-gdrive@.service");

pub fn unit(account: &str) -> String {
    format!("rclone-gdrive@{account}.service")
}

pub fn mount_dir(account: &str) -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("GoogleDrive").join(account)
}

/// Binary paths required by `rclone-gdrive@.service` (overridable via env vars in tests).
pub fn rclone_bin() -> PathBuf {
    std::env::var_os("GDRIVE_SYNC_RCLONE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/bin/rclone"))
}

pub fn fusermount3_bin() -> PathBuf {
    std::env::var_os("GDRIVE_SYNC_FUSERMOUNT3")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/bin/fusermount3"))
}

fn run(prog: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(prog).args(args).output().map_err(|e| format!("{prog}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { out.status.to_string() } else { err })
    }
}

fn systemctl(args: &[&str]) -> Result<String, String> {
    let mut a = vec!["--user"];
    a.extend_from_slice(args);
    run("systemctl", &a)
}

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const VERSION_KEY: &str = "X-GdriveSync-Version=";

/// The version a unit file was written for (`X-GdriveSync-Version=` in [Unit]); None for files without one.
pub fn template_version(text: &str) -> Option<&str> {
    text.lines().find_map(|l| l.strip_prefix(VERSION_KEY)).map(str::trim).filter(|v| !v.is_empty())
}

pub fn template_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("systemd/user")
}

/// An installed template is replaced only when it has no (readable) version or an older one. A newer one comes from
/// a newer build of the app: replacing it would make two builds swap it back and forth, piling up `.bak` files.
pub fn should_replace(installed: Option<&str>) -> bool {
    if installed == Some(APP_VERSION) {
        return false;
    }
    let parse = |v: &str| v.split('.').map(str::parse::<u64>).collect::<Result<Vec<_>, _>>().ok();
    match (installed.and_then(parse), parse(APP_VERSION)) {
        (Some(have), Some(want)) => have < want,
        _ => true,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TemplateStatus {
    Missing,
    Symlink(Option<String>),
    Installed(Option<String>),
    Error(String),
}

pub fn installed_status_in(dir: &Path) -> TemplateStatus {
    let path = dir.join("rclone-gdrive@.service");
    let ver = || std::fs::read_to_string(&path).ok().and_then(|t| template_version(&t).map(str::to_string));
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => TemplateStatus::Missing,
        Ok(m) if m.file_type().is_symlink() => TemplateStatus::Symlink(ver()),
        Ok(_) => TemplateStatus::Installed(ver()),
        Err(e) => TemplateStatus::Error(e.to_string()),
    }
}

pub fn installed_status() -> TemplateStatus {
    installed_status_in(&template_dir())
}

#[derive(Debug, Clone, PartialEq)]
pub enum InstallAction {
    Unchanged,
    Created,
    /// The old copy was moved to this path.
    Upgraded(PathBuf),
}

/// Copies `src` to a fresh `.bak`, `.bak.1`, `.bak.2`, ... using `create_new` so an existing backup
/// (maybe hand-tuned) is never overwritten, and `src` remains intact until atomically replaced.
fn write_backup(dir: &Path, src: &[u8]) -> io::Result<PathBuf> {
    use std::io::Write;
    let mut n = 0u64;
    loop {
        let name = if n == 0 { "rclone-gdrive@.service.bak".to_string() } else { format!("rclone-gdrive@.service.bak.{n}") };
        let bak = dir.join(name);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&bak) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(src) {
                    let _ = std::fs::remove_file(&bak);
                    return Err(e);
                }
                return Ok(bak);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    }
}

/// Installs the template when it is missing, or replaces it when it was written for an older app version or none
/// (the old copy, possibly tuned by hand, is kept as `.bak`). A copy with the current or a newer version is left
/// alone, so hand edits survive until the next upgrade. A symlink is the user's own arrangement and is never touched.
/// The backup is written and the new file is staged beside the target before an atomic rename, so there is
/// never a window where `rclone-gdrive@.service` is missing.
pub fn install_template_in(dir: &Path) -> io::Result<InstallAction> {
    let path = dir.join("rclone-gdrive@.service");
    let old_bytes = match path.symlink_metadata() {
        Ok(m) if m.file_type().is_symlink() => return Ok(InstallAction::Unchanged),
        Ok(_) => {
            let bytes = std::fs::read(&path)?;
            let have = String::from_utf8_lossy(&bytes);
            if !should_replace(template_version(&have)) {
                return Ok(InstallAction::Unchanged);
            }
            Some(bytes)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir)?;
            None
        }
        Err(e) => return Err(e),
    };
    let tmp = dir.join(format!(".rclone-gdrive@.service.tmp.{}", std::process::id())); // no .service suffix: systemd ignores it
    if let Err(e) = std::fs::write(&tmp, UNIT_TEMPLATE) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let bak = match old_bytes {
        Some(bytes) => match write_backup(dir, &bytes) {
            Ok(b) => Some(b),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        },
        None => None,
    };
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        if let Some(b) = bak {
            let _ = std::fs::remove_file(b);
        }
        return Err(e);
    }
    Ok(match bak {
        Some(b) => InstallAction::Upgraded(b),
        None => InstallAction::Created,
    })
}

pub fn install_template() -> Result<(), String> {
    let _lock = TEMPLATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = template_dir();
    if !dir.is_absolute() {
        return Err("brak zmiennej HOME: nie można ustalić katalogu usług systemd".into());
    }
    // systemd fixes its unit search path from its own environment at startup (import-environment does not move
    // it), so ask it: a template installed anywhere else is never found (e.g. XDG_CONFIG_HOME set only in a shell).
    let unit_path = systemctl(&["show", "-p", "UnitPath", "--value"])?;
    if !unit_path.split_whitespace().any(|p| Path::new(p) == dir) {
        return Err(format!(
            "systemd nie szuka usług w {} (aplikacja ma inne XDG_CONFIG_HOME niż systemd). Uruchom aplikację z menu.",
            dir.display()
        ));
    }
    let action = install_template_in(&dir).map_err(|e| format!("nie można zainstalować usługi systemd: {e}"))?;
    if action != InstallAction::Unchanged {
        if let Err(e) = systemctl(&["daemon-reload"]) {
            let path = dir.join("rclone-gdrive@.service");
            // Roll back so the next call retries the install/reload and does not leave a broken state.
            match action {
                InstallAction::Created => {
                    let _ = std::fs::remove_file(&path);
                }
                InstallAction::Upgraded(bak) => {
                    let _ = std::fs::rename(bak, &path);
                }
                InstallAction::Unchanged => {}
            }
            return Err(format!("systemd nie przeładował usług: {e}"));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UnitInfo {
    pub active: String,
    pub sub: String,
    /// Automatic restarts since the unit was last started by hand (systemd's NRestarts).
    pub restarts: u32,
}

/// Parse `systemctl show -p Id,ActiveState,SubState,NRestarts a b ...` (blocks separated by blank lines).
pub fn parse_show(out: &str) -> HashMap<String, UnitInfo> {
    let mut map = HashMap::new();
    for block in out.split("\n\n") {
        let mut id = String::new();
        let mut info = UnitInfo::default();
        for line in block.lines() {
            match line.split_once('=') {
                Some(("Id", v)) => id = v.to_string(),
                Some(("ActiveState", v)) => info.active = v.to_string(),
                Some(("SubState", v)) => info.sub = v.to_string(),
                Some(("NRestarts", v)) => info.restarts = v.parse().unwrap_or(0),
                _ => {}
            }
        }
        if let Some(name) = id.strip_prefix("rclone-gdrive@").and_then(|r| r.strip_suffix(".service")) {
            map.insert(name.to_string(), info);
        }
    }
    map
}

/// Unit state per account. A failure (no systemctl, no user session) is returned, not hidden as "stopped".
/// The names must already be valid (see `conf::managed_remotes`): one odd name would make systemctl fail for all.
pub fn states(accounts: &[String]) -> Result<HashMap<String, UnitInfo>, String> {
    if accounts.is_empty() {
        return Ok(HashMap::new());
    }
    let units: Vec<String> = accounts.iter().map(|a| unit(a)).collect();
    let mut args = vec!["show", "-p", "Id,ActiveState,SubState,NRestarts"];
    args.extend(units.iter().map(String::as_str));
    systemctl(&args).map(|o| parse_show(&o))
}

fn require_valid_name(account: &str) -> Result<(), String> {
    if conf::valid_name(account) {
        Ok(())
    } else {
        Err(format!("nieprawidłowa nazwa konta: {account}"))
    }
}

pub fn start(account: &str) -> Result<(), String> {
    require_valid_name(account)?;
    install_template()?;
    let _ = systemctl(&["reset-failed", &unit(account)]);
    systemctl(&["enable", "--now", &unit(account)]).map(|_| ())
}

/// Used after a new login; also re-enables an account that had been stopped, since it is being used again.
/// A running mount is not restarted: that would unmount under open files, and rclone re-reads the token from
/// rclone.conf by itself once the one it holds stops working. Ok(false) = it was running and left alone.
pub fn restart_unless_running(account: &str) -> Result<bool, String> {
    require_valid_name(account)?;
    install_template()?;
    systemctl(&["enable", &unit(account)])?;
    if states(&[account.to_string()])?.get(account).is_some_and(|i| i.active == "active") {
        return Ok(false);
    }
    let _ = systemctl(&["reset-failed", &unit(account)]);
    systemctl(&["restart", &unit(account)]).map(|_| true)
}

/// After the OAuth client changed: a running mount holds the old client and could not refresh the new token, so it is
/// restarted whatever its state (and re-enabled, like after any login).
pub fn restart(account: &str) -> Result<(), String> {
    require_valid_name(account)?;
    install_template()?;
    systemctl(&["enable", &unit(account)])?;
    let _ = systemctl(&["reset-failed", &unit(account)]);
    systemctl(&["restart", &unit(account)]).map(|_| ())
}

/// The unit settings that can move rclone's cache: its command line and its environment.
pub fn cache_settings(account: &str) -> Result<String, String> {
    require_valid_name(account)?;
    systemctl(&["show", "-p", "ExecStart,Environment,EnvironmentFiles", &unit(account)])
}

/// Parse `systemctl show-environment` (`KEY=value` lines; values with special characters come as `$'...'`,
/// which this keeps verbatim: it only matters for exotic paths).
pub fn parse_env(out: &str) -> HashMap<String, String> {
    out.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// The systemd user manager's environment, which the mount services inherit.
pub fn manager_env() -> Result<HashMap<String, String>, String> {
    systemctl(&["show-environment"]).map(|o| parse_env(&o))
}

pub fn disable_now(account: &str) -> Result<(), String> {
    require_valid_name(account)?;
    match systemctl(&["disable", "--now", &unit(account)]) {
        Ok(_) => Ok(()),
        Err(e) => {
            // An account imported via `rclone config update ... gdrive_sync true` may have no unit template
            // installed yet; if the template is missing and the unit is not running, nothing needs stopping.
            let not_running = states(&[account.to_string()]).is_ok_and(|m| {
                !m.get(account)
                    .is_some_and(|i| matches!(i.active.as_str(), "active" | "activating" | "deactivating" | "reloading"))
            });
            if installed_status() == TemplateStatus::Missing && not_running {
                Ok(())
            } else {
                Err(e)
            }
        }
    }
}

/// systemd's own bookkeeping lines and benign `ExecStartPre` unmount noise say nothing about why rclone failed.
fn is_systemd_noise(line: &str) -> bool {
    [
        "rclone-gdrive@",
        "Started ",
        "Starting ",
        "Stopping ",
        "Stopped ",
        "Failed to start ",
        "fusermount3:",
        "/usr/bin/fusermount3:",
    ]
    .iter()
    .any(|p| line.starts_with(p))
}

fn journal(account: &str, n: &str) -> Vec<String> {
    run("journalctl", &["--user", "-u", &unit(account), "-n", n, "-o", "cat", "--no-pager"])
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// The last `n` log lines that come from rclone itself (falls back to the raw tail if there are none).
pub fn log_tail(account: &str, n: usize) -> Vec<String> {
    let all = journal(account, "60");
    let own: Vec<String> = all.iter().filter(|l| !is_systemd_noise(l)).cloned().collect();
    let src = if own.is_empty() { all } else { own };
    src[src.len().saturating_sub(n)..].to_vec()
}

pub fn last_log_line(account: &str) -> String {
    log_tail(account, 1).pop().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_unit_show_output() {
        let out = "Id=rclone-gdrive@a.service\nActiveState=active\nSubState=running\nNRestarts=0\n\nId=rclone-gdrive@b.service\nActiveState=failed\nSubState=failed\nNRestarts=3\n";
        let m = parse_show(out);
        assert_eq!(m["a"], UnitInfo { active: "active".into(), sub: "running".into(), restarts: 0 });
        assert_eq!(m["b"].restarts, 3);
        assert_eq!(m["b"].active, "failed");
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn parses_manager_environment() {
        let m = parse_env("HOME=/home/u\nXDG_CACHE_HOME=/c\nEMPTY=\n");
        assert_eq!(m["HOME"], "/home/u");
        assert_eq!(m["XDG_CACHE_HOME"], "/c");
        assert_eq!(m["EMPTY"], "");
    }

    #[test]
    fn systemd_noise_is_not_taken_for_the_error() {
        assert!(is_systemd_noise("rclone-gdrive@x.service: Failed with result 'exit-code'."));
        assert!(is_systemd_noise("Started rclone-gdrive@x.service - rclone mount"));
        assert!(is_systemd_noise("/usr/bin/fusermount3: entry for /home/u/GoogleDrive/x not found in /etc/mtab"));
        assert!(is_systemd_noise("fusermount3: entry for /home/u/GoogleDrive/x not found in /etc/mtab"));
        assert!(!is_systemd_noise("Failed to create file system: invalid_grant"));
    }

    #[test]
    fn template_version_is_the_app_version() {
        assert_eq!(template_version(UNIT_TEMPLATE), Some(APP_VERSION), "bump X-GdriveSync-Version in rclone-gdrive@.service together with Cargo.toml");
        assert_eq!(template_version("[Unit]\nDescription=x\n"), None);
        assert_eq!(template_version("[Unit]\nX-GdriveSync-Version=   \n"), None);
    }

    #[test]
    fn template_is_installed_upgraded_with_backup_and_otherwise_left_alone() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("user");
        let f = dir.join("rclone-gdrive@.service");
        let bak = dir.join("rclone-gdrive@.service.bak");
        assert_eq!(installed_status_in(&dir), TemplateStatus::Missing);
        assert_eq!(install_template_in(&dir).unwrap(), InstallAction::Created);
        assert_eq!(installed_status_in(&dir), TemplateStatus::Installed(Some(APP_VERSION.into())));
        // same version, tuned by hand: untouched
        let tuned = format!("{VERSION_KEY}{APP_VERSION}\n# tuned by hand\n");
        std::fs::write(&f, &tuned).unwrap();
        assert_eq!(install_template_in(&dir).unwrap(), InstallAction::Unchanged);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), tuned);
        // older version (or none): replaced, old copy kept
        std::fs::write(&f, format!("{VERSION_KEY}0.0.1\n# old\n")).unwrap();
        assert_eq!(installed_status_in(&dir), TemplateStatus::Installed(Some("0.0.1".into())));
        assert_eq!(install_template_in(&dir).unwrap(), InstallAction::Upgraded(bak.clone()));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), UNIT_TEMPLATE);
        assert!(std::fs::read_to_string(&bak).unwrap().contains("# old"));
        let leftover_tmps: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".rclone-gdrive@.service.tmp"))
            .collect();
        assert!(leftover_tmps.is_empty(), "temp file leaked: {leftover_tmps:?}");
        // newer version (from a newer build): untouched, so two builds don't keep swapping it
        let newer = format!("{VERSION_KEY}999.0.0\n# newer\n");
        std::fs::write(&f, &newer).unwrap();
        assert_eq!(install_template_in(&dir).unwrap(), InstallAction::Unchanged);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), newer);
        assert!(should_replace(Some("0.0.9")) && should_replace(None) && should_replace(Some("x.y")));
        assert!(!should_replace(Some(APP_VERSION)) && !should_replace(Some("999.0")));
        // a second upgrade keeps the first backup
        std::fs::write(&f, "no version line\n").unwrap();
        assert_eq!(installed_status_in(&dir), TemplateStatus::Installed(None));
        let bak1 = dir.join("rclone-gdrive@.service.bak.1");
        assert_eq!(install_template_in(&dir).unwrap(), InstallAction::Upgraded(bak1.clone()));
        assert!(std::fs::read_to_string(&bak).unwrap().contains("# old"));
        assert_eq!(std::fs::read_to_string(&bak1).unwrap(), "no version line\n");
        // a symlink (dangling or pointing to a file) is the user's own arrangement
        std::fs::remove_file(&f).unwrap();
        std::os::unix::fs::symlink(d.path().join("nowhere"), &f).unwrap();
        assert_eq!(installed_status_in(&dir), TemplateStatus::Symlink(None));
        assert_eq!(install_template_in(&dir).unwrap(), InstallAction::Unchanged);
        std::fs::remove_file(&f).unwrap();
        let target = d.path().join("custom.service");
        std::fs::write(&target, format!("{VERSION_KEY}0.0.1\n")).unwrap();
        std::os::unix::fs::symlink(&target, &f).unwrap();
        assert_eq!(installed_status_in(&dir), TemplateStatus::Symlink(Some("0.0.1".into())));
        assert_eq!(install_template_in(&dir).unwrap(), InstallAction::Unchanged);
    }

    #[test]
    fn boundary_rejects_unsafe_account_names() {
        assert!(start("../bad").is_err());
        assert!(restart_unless_running("-bad").is_err());
        assert!(disable_now("").is_err());
    }

    #[test]
    fn unit_name_matches_template() {
        assert_eq!(unit("x"), "rclone-gdrive@x.service");
        assert!(UNIT_TEMPLATE.contains("--rc-addr unix://%t/rclone-gdrive-%i.sock"));
    }
}
