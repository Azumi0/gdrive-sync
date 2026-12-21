//! The global OAuth client set in the Settings dialog. rclone reads each account's client from its own section in
//! rclone.conf; this file only says which client accounts without their own key should be on.

use crate::conf;
use std::path::{Path, PathBuf};

/// `$XDG_CONFIG_HOME/gdrive-sync/settings` (default `~/.config/...`); None without HOME, never a relative path.
pub fn path() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|h| h.join(".config")))?;
    Some(base.join("gdrive-sync").join("settings"))
}

/// The global key; None when unset, unreadable or damaged (the Settings dialog then prefills from an account, and
/// saving repairs the file).
pub fn load_from(p: &Path) -> Option<(String, String)> {
    let text = std::fs::read_to_string(p).ok()?;
    let get = |key: &str| {
        text.lines()
            .rev()
            .find_map(|l| l.split_once('=').filter(|(k, _)| k.trim() == key).map(|(_, v)| v.trim().to_string()))
    };
    let (id, secret) = (get("client_id")?, get("client_secret")?);
    (conf::valid_cred(&id) && conf::valid_cred(&secret)).then_some((id, secret))
}

pub fn save_to(p: &Path, id: &str, secret: &str) -> Result<(), String> {
    if !(conf::valid_cred(id) && conf::valid_cred(secret)) {
        return Err("Client ID i Client secret są wymagane (bez spacji).".into());
    }
    conf::write_private(p, &format!("client_id = {id}\nclient_secret = {secret}\n"))
        .map_err(|e| format!("nie można zapisać {}: {e}", p.display()))
}

pub fn load() -> Option<(String, String)> {
    load_from(&path()?)
}

pub fn save(id: &str, secret: &str) -> Result<(), String> {
    save_to(&path().ok_or("brak zmiennej HOME: nie można ustalić położenia ustawień")?, id, secret)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn saves_privately_and_loads_back() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("gdrive-sync/settings");
        assert_eq!(load_from(&p), None, "no file yet");
        save_to(&p, "id.apps.googleusercontent.com", "sec").unwrap();
        assert_eq!(load_from(&p), Some(("id.apps.googleusercontent.com".into(), "sec".into())));
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(save_to(&p, "a b", "sec").is_err());
        assert_eq!(load_from(&p).unwrap().0, "id.apps.googleusercontent.com", "a refused save leaves the file alone");
    }

    #[test]
    fn damaged_file_reads_as_unset() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("settings");
        for bad in ["", "client_id = only\n", "client_id = a b\nclient_secret = s\n", "garbage"] {
            std::fs::write(&p, bad).unwrap();
            assert_eq!(load_from(&p), None, "{bad:?}");
        }
    }
}
