//! The global OAuth client set in the Settings dialog. rclone reads each account's client from its own section in
//! rclone.conf; this file only says which client accounts without their own key should be on.

use crate::conf;
use std::path::{Path, PathBuf};

/// `$XDG_CONFIG_HOME/gdrive-sync/settings` (default `~/.config/...`); None without HOME, never a relative path.
pub fn path() -> Option<PathBuf> {
    path_from(std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from), std::env::var_os("HOME").map(PathBuf::from))
}

/// A relative `$XDG_CONFIG_HOME` is ignored, as the XDG spec says; it would put the secret wherever the app was started.
fn path_from(xdg: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    let abs = |p: Option<PathBuf>| p.filter(|p| p.is_absolute());
    let base = abs(xdg).or_else(|| abs(home).map(|h| h.join(".config")))?;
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

/// Where a key switch in progress keeps the account's previous key (see `actions::recover_switches`).
pub fn switch_record(name: &str) -> Option<PathBuf> {
    Some(path()?.with_file_name(format!("switch-{name}")))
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
    fn path_ignores_relative_and_empty_bases() {
        let p = |x: Option<&str>, h: Option<&str>| path_from(x.map(PathBuf::from), h.map(PathBuf::from));
        assert_eq!(p(Some("/x"), Some("/h")), Some(PathBuf::from("/x/gdrive-sync/settings")));
        assert_eq!(p(Some("rel"), Some("/h")), Some(PathBuf::from("/h/.config/gdrive-sync/settings")));
        assert_eq!(p(Some(""), Some("/h")), Some(PathBuf::from("/h/.config/gdrive-sync/settings")));
        assert_eq!(p(None, Some("rel")), None);
        assert_eq!(p(None, None), None);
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
