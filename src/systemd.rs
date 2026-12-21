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

/// Writes the template only when it is missing: an installed copy may have been tuned by hand
/// (see "Ustawienia mountu" in the README) and must not be silently reverted.
pub fn install_template_in(dir: &Path) -> io::Result<bool> {
    let path = dir.join("rclone-gdrive@.service");
    if path.exists() {
        return Ok(false);
    }
    std::fs::create_dir_all(dir)?;
    std::fs::write(&path, UNIT_TEMPLATE)?;
    Ok(true)
}

pub fn install_template() -> io::Result<()> {
    let dir = PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config/systemd/user");
    if install_template_in(&dir)? {
        systemctl(&["daemon-reload"]).map_err(io::Error::other)?;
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
    install_template().map_err(|e| format!("nie można zainstalować usługi systemd: {e}"))?;
    let _ = systemctl(&["reset-failed", &unit(account)]);
    systemctl(&["enable", "--now", &unit(account)]).map(|_| ())
}

/// Used after a new login; also re-enables an account that had been stopped, since it is being used again.
pub fn restart(account: &str) -> Result<(), String> {
    install_template().map_err(|e| format!("nie można zainstalować usługi systemd: {e}"))?;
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
    fn template_is_installed_once_and_never_overwritten() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("user");
        assert!(install_template_in(&dir).unwrap());
        let f = dir.join("rclone-gdrive@.service");
        std::fs::write(&f, "# tuned by hand\n").unwrap();
        assert!(!install_template_in(&dir).unwrap());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "# tuned by hand\n");
    }

    #[test]
    fn unit_name_matches_template() {
        assert_eq!(unit("x"), "rclone-gdrive@x.service");
        assert!(UNIT_TEMPLATE.contains("--rc-addr unix://%t/rclone-gdrive-%i.sock"));
    }
}
