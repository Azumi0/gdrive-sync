//! The mounts are systemd user units, so they keep running when this app is closed.
//! The app only installs the template, starts/stops instances and reads their state.

use crate::conf;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const UNIT_TEMPLATE: &str = include_str!("../rclone-gdrive@.service");

pub fn unit(account: &str) -> String {
    format!("rclone-gdrive@{account}.service")
}

pub fn mount_dir(account: &str) -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("GoogleDrive").join(account)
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
    text.lines().find_map(|l| l.strip_prefix(VERSION_KEY)).map(str::trim)
}

pub fn template_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("systemd/user")
}

#[derive(Debug, Clone, PartialEq)]
pub enum TemplateStatus {
    Missing,
    Symlink(Option<String>),
    Installed(Option<String>),
}

pub fn installed_status_in(dir: &Path) -> TemplateStatus {
    let path = dir.join("rclone-gdrive@.service");
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => TemplateStatus::Missing,
        Ok(m) if m.file_type().is_symlink() => {
            let ver = std::fs::read_to_string(&path).ok().and_then(|t| template_version(&t).map(str::to_string));
            TemplateStatus::Symlink(ver)
        }
        Ok(_) => {
            let ver = std::fs::read_to_string(&path).ok().and_then(|t| template_version(&t).map(str::to_string));
            TemplateStatus::Installed(ver)
        }
        Err(_) => TemplateStatus::Installed(None),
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

/// `.bak`, or `.bak.1`, `.bak.2`, ... when earlier backups exist: a backup (maybe hand-tuned) is never overwritten.
fn free_backup_path(dir: &Path) -> PathBuf {
    let base = dir.join("rclone-gdrive@.service.bak");
    let mut p = base.clone();
    let mut n = 0;
    while p.symlink_metadata().is_ok() {
        n += 1;
        p = PathBuf::from(format!("{}.{n}", base.display()));
    }
    p
}

/// Installs the template when it is missing, or replaces it when it was written for another app version
/// (the old copy, possibly tuned by hand, is kept as `.bak`). A copy with the current version is left alone, so
/// hand edits survive until the next upgrade. A symlink is the user's own arrangement and is never touched.
/// The new file is written next to it first and renamed into place, so a failed write never leaves half a unit.
pub fn install_template_in(dir: &Path) -> io::Result<InstallAction> {
    let path = dir.join("rclone-gdrive@.service");
    let old = match path.symlink_metadata() {
        Ok(m) if m.file_type().is_symlink() => return Ok(InstallAction::Unchanged),
        Ok(_) => {
            let have = std::fs::read_to_string(&path)?;
            if template_version(&have) == template_version(UNIT_TEMPLATE) {
                return Ok(InstallAction::Unchanged);
            }
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir)?;
            false
        }
        Err(e) => return Err(e),
    };
    let tmp = dir.join(".rclone-gdrive@.service.tmp"); // no .service suffix: systemd ignores it
    std::fs::write(&tmp, UNIT_TEMPLATE)?;
    let action = if old {
        let bak = free_backup_path(dir);
        std::fs::rename(&path, &bak)?;
        InstallAction::Upgraded(bak)
    } else {
        InstallAction::Created
    };
    std::fs::rename(&tmp, &path)?;
    Ok(action)
}

pub fn install_template() -> Result<(), String> {
    let dir = template_dir();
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

pub fn enable_now(account: &str) -> Result<(), String> {
    require_valid_name(account)?;
    systemctl(&["enable", "--now", &unit(account)]).map(|_| ())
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

/// Parse `systemctl show-environment` (`KEY=value` lines; values with special characters come as `$'...'`,
/// which this keeps verbatim: it only matters for exotic paths).
pub fn parse_env(out: &str) -> HashMap<String, String> {
    out.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// The systemd user manager's environment, which the mount services inherit; None if it cannot be read.
pub fn manager_env() -> Option<HashMap<String, String>> {
    systemctl(&["show-environment"]).ok().map(|o| parse_env(&o))
}

pub fn disable_now(account: &str) -> Result<(), String> {
    require_valid_name(account)?;
    systemctl(&["disable", "--now", &unit(account)]).map(|_| ())
}

/// systemd's own bookkeeping lines say nothing about why rclone failed.
fn is_systemd_noise(line: &str) -> bool {
    ["rclone-gdrive@", "Started ", "Starting ", "Stopping ", "Stopped ", "Failed to start "]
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
        assert!(!is_systemd_noise("Failed to create file system: invalid_grant"));
    }

    #[test]
    fn template_version_is_the_app_version() {
        assert_eq!(template_version(UNIT_TEMPLATE), Some(APP_VERSION), "bump X-GdriveSync-Version in rclone-gdrive@.service together with Cargo.toml");
        assert_eq!(template_version("[Unit]\nDescription=x\n"), None);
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
        assert!(!dir.join(".rclone-gdrive@.service.tmp").exists());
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
        assert!(enable_now("a b").is_err());
        assert!(disable_now("").is_err());
    }

    #[test]
    fn unit_name_matches_template() {
        assert_eq!(unit("x"), "rclone-gdrive@x.service");
        assert!(UNIT_TEMPLATE.contains("--rc-addr unix://%t/rclone-gdrive-%i.sock"));
    }
}
