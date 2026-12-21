//! The mounts are systemd user units, so they keep running when this app is closed.
//! The app only installs the template, starts/stops instances and reads their state.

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
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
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

fn template_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config/systemd/user")
}

/// What is installed: Some(None) = a file without a version line, None = no file.
pub fn installed_version() -> Option<Option<String>> {
    let text = std::fs::read_to_string(template_dir().join("rclone-gdrive@.service")).ok()?;
    Some(template_version(&text).map(str::to_string))
}

/// Installs the template when it is missing, or replaces it when it was written for another app version
/// (the old copy, possibly tuned by hand, is kept as `.bak`). A copy with the current version is left alone, so
/// hand edits survive until the next upgrade. A symlink is the user's own arrangement and is never touched.
/// Returns whether the file was written.
pub fn install_template_in(dir: &Path) -> io::Result<bool> {
    let path = dir.join("rclone-gdrive@.service");
    match path.symlink_metadata() {
        Ok(m) if m.file_type().is_symlink() => return Ok(false),
        Ok(_) => {
            let have = std::fs::read_to_string(&path)?;
            if template_version(&have) == template_version(UNIT_TEMPLATE) {
                return Ok(false);
            }
            std::fs::rename(&path, dir.join("rclone-gdrive@.service.bak"))?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::create_dir_all(dir)?,
        Err(e) => return Err(e),
    }
    std::fs::write(&path, UNIT_TEMPLATE)?;
    Ok(true)
}

pub fn install_template() -> Result<(), String> {
    let dir = template_dir();
    if install_template_in(&dir).map_err(|e| format!("nie można zainstalować usługi systemd: {e}"))? {
        if let Err(e) = systemctl(&["daemon-reload"]) {
            // Without this the next call would see the file, skip the reload, and the unit would never load.
            let _ = std::fs::remove_file(dir.join("rclone-gdrive@.service"));
            return Err(format!("systemd nie przeładował usług: {e}"));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UnitInfo {
    pub active: String,
    pub sub: String,
}

/// Parse `systemctl show -p Id,ActiveState,SubState a b ...` (blocks separated by blank lines).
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
    let mut args = vec!["show", "-p", "Id,ActiveState,SubState"];
    args.extend(units.iter().map(String::as_str));
    systemctl(&args).map(|o| parse_show(&o))
}

pub fn enable_now(account: &str) -> Result<(), String> {
    systemctl(&["enable", "--now", &unit(account)]).map(|_| ())
}

pub fn start(account: &str) -> Result<(), String> {
    install_template()?;
    let _ = systemctl(&["reset-failed", &unit(account)]);
    systemctl(&["enable", "--now", &unit(account)]).map(|_| ())
}

/// Used after a new login; also re-enables an account that had been stopped, since it is being used again.
pub fn restart(account: &str) -> Result<(), String> {
    install_template()?;
    systemctl(&["enable", &unit(account)])?;
    systemctl(&["restart", &unit(account)]).map(|_| ())
}

pub fn disable_now(account: &str) -> Result<(), String> {
    systemctl(&["disable", "--now", &unit(account)]).map(|_| ())
}

/// systemd's own bookkeeping lines say nothing about why rclone failed.
fn is_systemd_noise(line: &str) -> bool {
    ["rclone-gdrive@", "Started ", "Starting ", "Stopped ", "Failed to start "].iter().any(|p| line.starts_with(p))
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
        let out = "Id=rclone-gdrive@a.service\nActiveState=active\nSubState=running\n\nId=rclone-gdrive@b.service\nActiveState=failed\nSubState=failed\n";
        let m = parse_show(out);
        assert_eq!(m["a"], UnitInfo { active: "active".into(), sub: "running".into() });
        assert_eq!(m["b"].active, "failed");
        assert_eq!(m.len(), 2);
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
        assert!(install_template_in(&dir).unwrap());
        // same version, tuned by hand: untouched
        let tuned = format!("{VERSION_KEY}{APP_VERSION}\n# tuned by hand\n");
        std::fs::write(&f, &tuned).unwrap();
        assert!(!install_template_in(&dir).unwrap());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), tuned);
        // older version (or none): replaced, old copy kept
        std::fs::write(&f, format!("{VERSION_KEY}0.0.1\n# old\n")).unwrap();
        assert!(install_template_in(&dir).unwrap());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), UNIT_TEMPLATE);
        assert!(std::fs::read_to_string(&bak).unwrap().contains("# old"));
        std::fs::write(&f, "no version line\n").unwrap();
        assert!(install_template_in(&dir).unwrap());
        // a symlink is the user's own arrangement
        std::fs::remove_file(&f).unwrap();
        std::os::unix::fs::symlink(d.path().join("nowhere"), &f).unwrap();
        assert!(!install_template_in(&dir).unwrap());
    }

    #[test]
    fn unit_name_matches_template() {
        assert_eq!(unit("x"), "rclone-gdrive@x.service");
        assert!(UNIT_TEMPLATE.contains("--rc-addr unix://%t/rclone-gdrive-%i.sock"));
    }
}
