//! The account operations behind the GUI buttons. They only talk to rclone, rclone.conf and systemd,
//! never to the mounts themselves, so the mount services stay independent of the window.

use crate::rc::{self, Kind};
use crate::{conf, login, systemd};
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

pub fn remove_account(name: &str) -> Result<(), String> {
    let active = systemd::states(&[name.to_string()]).get(name).is_some_and(|i| i.active == "active");
    if active {
        // Stopping the service does not flush the upload queue; unsent files would be stranded in the cache.
        match rc::fetch_transfers(name) {
            Ok(t) if t.iter().any(|t| t.kind != Kind::Downloading) => return Err("W kolejce są pliki do wysłania — poczekaj, aż się wyślą.".into()),
            Ok(_) => {}
            Err(e) => return Err(format!("Nie mogę sprawdzić kolejki wysyłania ({e}); konto nie zostało usunięte.")),
        }
    }
    systemd::disable_now(name)?;
    let out = Command::new("rclone").args(["config", "delete", name]).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let _ = std::fs::remove_dir(systemd::mount_dir(name)); // only succeeds when empty
    let _ = std::fs::remove_file(rc::socket_path(name));
    Ok(())
}
