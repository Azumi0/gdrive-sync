//! Reading, extending and rewriting rclone.conf. The OAuth client secret is written here directly
//! (never passed on a command line, where `ps` would show it); the token is added by rclone itself.

use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn env_path(k: &str) -> Option<PathBuf> {
    std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn conf_path() -> PathBuf {
    conf_path_from(env_path("RCLONE_CONFIG"), env_path("XDG_CONFIG_HOME"), &env_path("HOME").unwrap_or_default())
}

fn conf_path_checked() -> Result<PathBuf, String> {
    let (rc, xdg, home) = (env_path("RCLONE_CONFIG"), env_path("XDG_CONFIG_HOME"), env_path("HOME"));
    if rc.is_none() && xdg.is_none() && home.is_none() {
        return Err("brak zmiennej HOME: nie można ustalić położenia rclone.conf".into());
    }
    Ok(conf_path_from(rc, xdg, &home.unwrap_or_default()))
}

/// rclone's own lookup: $RCLONE_CONFIG, else the XDG file, else a legacy `~/.rclone.conf` if only that exists
/// (writing a new XDG file next to it would hide the user's other remotes from rclone).
pub fn conf_path_from(rclone_config: Option<PathBuf>, xdg_config: Option<PathBuf>, home: &Path) -> PathBuf {
    if let Some(p) = rclone_config {
        return p;
    }
    let xdg = xdg_config.unwrap_or_else(|| home.join(".config")).join("rclone").join("rclone.conf");
    if !xdg.exists() && !home.as_os_str().is_empty() {
        let legacy = home.join(".rclone.conf");
        if legacy.exists() {
            return legacy;
        }
    }
    xdg
}

/// Reads a config file as lossy UTF-8 (tolerating stray non-UTF-8 bytes in unrelated comments/remotes);
/// a missing file is treated as empty, while other I/O errors are returned.
pub fn read_raw(path: &Path) -> io::Result<String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

pub fn is_encrypted(text: &str) -> bool {
    text.lines().any(|l| l.trim() == "RCLONE_ENCRYPT_V0:")
}

pub fn read_checked() -> Result<String, String> {
    let path = conf_path_checked()?;
    let text = read_raw(&path).map_err(|e| format!("nie można odczytać {}: {e}", path.display()))?;
    if is_encrypted(&text) {
        return Err("zaszyfrowany plik rclone.conf nie jest obsługiwany przez tę aplikację".into());
    }
    Ok(text)
}

pub fn read() -> String {
    read_raw(&conf_path()).unwrap_or_default()
}

type Section = (String, Vec<(String, String)>);

pub fn sections(text: &str) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    let mut current: Option<usize> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            // Merge duplicate [name] sections (matching rclone's INI parser, where later keys win)
            // so duplicate sections never produce duplicate rows in the UI.
            if let Some(idx) = out.iter().position(|(n, _)| n == name) {
                current = Some(idx);
            } else {
                out.push((name.to_string(), Vec::new()));
                current = Some(out.len() - 1);
            }
        } else if let (Some((k, v)), Some(idx)) = (line.split_once('='), current) {
            out[idx].1.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    out
}

fn get<'a>(s: &'a Section, key: &str) -> Option<&'a str> {
    // rclone's INI parser takes the last occurrence when a key is repeated.
    s.1.iter().rfind(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// Key written into every section this app creates. Remotes without it (the user's own) are never listed,
/// started, or deleted by the GUI.
pub const MARKER: &str = "gdrive_sync";

/// The accounts this app manages: Drive remotes it created, whose names are safe to use as a unit/dir/argument.
pub fn managed_remotes(text: &str) -> Vec<String> {
    sections(text)
        .iter()
        .filter(|s| get(s, "type") == Some("drive") && get(s, MARKER) == Some("true") && valid_name(&s.0))
        .map(|s| s.0.clone())
        .collect()
}

pub fn has_token(text: &str, name: &str) -> bool {
    sections(text).iter().any(|s| s.0 == name && get(s, "token").is_some_and(|t| !t.is_empty()))
}

pub fn token(text: &str, name: &str) -> Option<String> {
    sections(text).iter().find(|s| s.0 == name).and_then(|s| get(s, "token")).map(str::to_string)
}

pub fn exists(text: &str, name: &str) -> bool {
    sections(text).iter().any(|s| s.0 == name)
}

/// The account name becomes a systemd instance, a directory name and a CLI argument.
pub fn valid_name(n: &str) -> bool {
    let mut c = n.chars();
    n.len() <= 32
        && c.next().is_some_and(|f| f.is_ascii_alphanumeric())
        && c.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

pub fn valid_cred(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && s.chars().all(|c| c.is_ascii_graphic())
}

/// Client id/secret of an existing Drive remote, to prefill the form for the next account.
pub fn existing_client(text: &str) -> Option<(String, String)> {
    sections(text)
        .iter()
        .filter(|s| get(s, "type") == Some("drive"))
        .find_map(|s| {
            Some((
                get(s, "client_id").filter(|v| !v.is_empty())?.to_string(),
                get(s, "client_secret").filter(|v| !v.is_empty())?.to_string(),
            ))
        })
}

/// Key marking an account on its own OAuth client; accounts without it follow the global key from Settings.
pub const OWN_CLIENT: &str = "gdrive_sync_own_client";

/// The OAuth client of an account. Empty id/secret = none set, i.e. rclone's built-in client (an adopted remote).
#[derive(Debug, Clone, PartialEq)]
pub struct Client {
    pub id: String,
    pub secret: String,
    pub own: bool,
}

pub fn account_client(text: &str, name: &str) -> Option<Client> {
    sections(text).iter().find(|s| s.0 == name).map(|s| Client {
        id: get(s, "client_id").unwrap_or_default().to_string(),
        secret: get(s, "client_secret").unwrap_or_default().to_string(),
        own: get(s, OWN_CLIENT) == Some("true"),
    })
}

/// An account that follows the global key but was logged in with another client (an older global key): it keeps
/// working on its old token until re-logged.
pub fn is_stale(c: &Client, global: Option<&(String, String)>) -> bool {
    !c.own && global.is_some_and(|(id, secret)| !same_key(c, id, secret))
}

/// The one rule for "same OAuth client": a new id or a rotated secret both need a new login.
pub fn same_key(c: &Client, id: &str, secret: &str) -> bool {
    c.id == id && c.secret == secret
}

pub fn new_section(name: &str, c: &Client) -> String {
    let own = if c.own { format!("{OWN_CLIENT} = true\n") } else { String::new() };
    format!("[{name}]\ntype = drive\nclient_id = {}\nclient_secret = {}\nscope = drive\n{MARKER} = true\n{own}", c.id, c.secret)
}

/// `text` with `keys` set in section `name`, or None when there is no such section. An empty or missing value removes
/// the key. Every occurrence is dropped from every `[name]` block (rclone merges duplicate sections, last key wins),
/// and the new lines go after the last key line of the last block; comments and line endings stay as they are.
pub fn rewrite_section(text: &str, name: &str, keys: &[(&str, Option<&str>)]) -> Option<String> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let text = if text.is_empty() || text.ends_with('\n') { text.to_string() } else { format!("{text}{eol}") };
    let mut out: Vec<&str> = Vec::new();
    let mut in_target = false;
    let mut insert_at = None;
    for line in text.split_inclusive('\n') {
        let t = line.trim();
        if let Some(h) = t.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            in_target = h == name;
            out.push(line);
            if in_target {
                insert_at = Some(out.len());
            }
            continue;
        }
        if in_target && !t.starts_with('#') && !t.starts_with(';') {
            if let Some((k, _)) = t.split_once('=') {
                if keys.iter().any(|(key, _)| *key == k.trim()) {
                    continue;
                }
                out.push(line);
                insert_at = Some(out.len());
                continue;
            }
        }
        out.push(line);
    }
    let at = insert_at?;
    let new: Vec<String> = keys.iter().filter_map(|(k, v)| v.filter(|v| !v.is_empty()).map(|v| format!("{k} = {v}{eol}"))).collect();
    let mut result: Vec<&str> = out[..at].to_vec();
    result.extend(new.iter().map(String::as_str));
    result.extend_from_slice(&out[at..]);
    Some(result.concat())
}

pub fn append_section_to(path: &Path, section: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    let existing = read_raw(path)?;
    if is_encrypted(&existing) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "zaszyfrowany plik rclone.conf nie jest obsługiwany",
        ));
    }
    let mut f = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(path)?;
    // A file created earlier with looser rights keeps them unless we tighten them: it holds tokens.
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    let sep = if existing.is_empty() || existing.ends_with("\n\n") { "" } else if existing.ends_with('\n') { "\n" } else { "\n\n" };
    f.write_all(format!("{sep}{section}").as_bytes())
}

pub fn append_section(section: &str) -> io::Result<()> {
    let path = conf_path_checked().map_err(|e| io::Error::new(io::ErrorKind::NotFound, e))?;
    append_section_to(&path, section)
}

/// Replaces `path` with `text` atomically, readable only by the user: a crash mid-write never truncates the file that
/// holds every account's token. A symlink is written through to its target (as rclone does), not replaced.
pub fn write_private(path: &Path, text: &str) -> io::Result<()> {
    write_private_if(path, text, |_| true).map(|_| ())
}

/// `write_private`, asking `still(path)` right before the rename: false leaves the file alone and returns Ok(false).
fn write_private_if(path: &Path, text: &str, still: impl Fn(&Path) -> bool) -> io::Result<bool> {
    let path = match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(e) if e.kind() == io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => return Err(e),
    };
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{file}.gdrive-sync-{}.tmp", std::process::id()));
    let open = || std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp);
    let written = (|| -> io::Result<bool> {
        // Never opened through whatever sits at the temp name (a crash's leftover, or a planted link): it is removed
        // (a link itself, not its target) and created afresh.
        let mut f = match open() {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                std::fs::remove_file(&tmp)?;
                open()?
            }
            r => r?,
        };
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        // shortcut: a save renamed in between this check and our rename is still lost; only a lock shared with rclone
        // (which has none) would close that window.
        if !still(&path) {
            return Ok(false);
        }
        std::fs::rename(&tmp, &path)?;
        Ok(true)
    })();
    if !matches!(written, Ok(true)) {
        let _ = std::fs::remove_file(&tmp);
    } else if let Ok(d) = std::fs::File::open(dir) {
        // Best effort: the rename is done, so an error here must not read as a failed write.
        let _ = d.sync_all();
    }
    written
}

/// What changes when another process (a mount saving a refreshed token: rclone writes a temp file and renames it)
/// rewrites the file.
fn stamp(path: &Path) -> Option<(u64, i64, i64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.ino(), m.mtime(), m.mtime_nsec(), m.size()))
}

/// Puts account `name` on client `c`: written straight into the file (never via `rclone config update`, whose
/// arguments `ps` would show), an empty id/secret removing the key and `own` setting or removing the marker.
/// A file rewritten meanwhile (by a mount saving its token) is read again, so that write is not lost.
pub fn set_client_in(path: &Path, name: &str, c: &Client) -> Result<(), String> {
    for _ in 0..3 {
        let before = stamp(path);
        let bytes = std::fs::read(path).map_err(|e| format!("nie można odczytać {}: {e}", path.display()))?;
        // The whole file is written back: a lossy read would turn other remotes' non-UTF-8 bytes into U+FFFD for good.
        let text = String::from_utf8(bytes).map_err(|_| format!("{} zawiera bajty spoza UTF-8; aplikacja go nie zmieni, żeby ich nie uszkodzić", path.display()))?;
        if is_encrypted(&text) {
            return Err("zaszyfrowany plik rclone.conf nie jest obsługiwany przez tę aplikację".into());
        }
        let keys = [("client_id", Some(c.id.as_str())), ("client_secret", Some(c.secret.as_str())), (OWN_CLIENT, c.own.then_some("true"))];
        let new = rewrite_section(&text, name, &keys).ok_or_else(|| format!("brak konta [{name}] w rclone.conf"))?;
        if write_private_if(path, &new, |p| stamp(p) == before).map_err(|e| format!("nie można zapisać {}: {e}", path.display()))? {
            return Ok(());
        }
    }
    Err(format!("{} zmieniał się w trakcie zapisu; spróbuj ponownie", path.display()))
}

pub fn set_client(name: &str, c: &Client) -> Result<(), String> {
    set_client_in(&conf_path_checked()?, name, c)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONF: &str = "[one]\ntype = drive\nclient_id = id1\nclient_secret = sec1\ntoken = {\"a\":1}\n\n[local]\ntype = alias\nremote = /tmp\n\n[two]\ntype = drive\nscope = drive\n";

    #[test]
    fn finds_tokens_and_existing_client() {
        assert!(managed_remotes(CONF).is_empty()); // no marker: not ours
        assert!(has_token(CONF, "one"));
        assert!(!has_token(CONF, "two"));
        assert!(exists(CONF, "local") && !exists(CONF, "nope"));
        assert_eq!(existing_client(CONF), Some(("id1".into(), "sec1".into())));
    }

    #[test]
    fn only_marked_remotes_with_safe_names_are_managed() {
        let text = "[mine]\ntype = drive\n\n[ok]\ntype = drive\ngdrive_sync = true\n\n[my drive]\ntype = drive\ngdrive_sync = true\n\n[alias]\ntype = alias\ngdrive_sync = true\n";
        assert_eq!(managed_remotes(text), vec!["ok"]);
        assert_eq!(managed_remotes(&new_section("n", &client("i", "s", false))), vec!["n"]);
    }

    #[test]
    fn comments_ignored_and_last_duplicate_key_wins() {
        let text = "# [commented]\n; comment = ignored\n[acc]\ntype = drive\n# gdrive_sync = true\ngdrive_sync = false\ngdrive_sync = true\n; token = fake\n";
        assert_eq!(managed_remotes(text), vec!["acc"]);
        assert!(!has_token(text, "acc"));
    }

    #[test]
    fn duplicate_sections_merge_and_empty_secret_is_skipped() {
        let dup = "[acc]\ntype = drive\ngdrive_sync = true\n\n[acc]\ngdrive_sync = true\n";
        assert_eq!(managed_remotes(dup), vec!["acc"]);
        let empty_sec = "[a]\ntype = drive\nclient_id = id1\nclient_secret = \n\n[b]\ntype = drive\nclient_id = id2\nclient_secret = sec2\n";
        assert_eq!(existing_client(empty_sec), Some(("id2".into(), "sec2".into())));
    }

    #[test]
    fn name_validation_blocks_unsafe_names() {
        for ok in ["gdrive1", "Praca-2", "a_b"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "-x", "a b", "a/b", "a:b", "a.b", "zażółć", "../x", &"x".repeat(33)] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(valid_cred("123-abc.apps.googleusercontent.com") && !valid_cred("a b") && !valid_cred("a\nb") && !valid_cred(""));
    }

    #[test]
    fn appended_section_round_trips_with_private_mode() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("rclone.conf");
        std::fs::write(&p, "[old]\ntype = drive").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        append_section_to(&p, &new_section("new", &client("i", "s", false))).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(exists(&text, "old"));
        assert_eq!(managed_remotes(&text), vec!["new"]);
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn encrypted_config_is_rejected_without_modification() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("rclone.conf");
        let orig = "# Encrypted rclone configuration File\n\nRCLONE_ENCRYPT_V0:\nYWJjZGVm\n";
        std::fs::write(&p, orig).unwrap();
        assert!(is_encrypted(orig));
        let err = append_section_to(&p, &new_section("new", &client("i", "s", false))).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), orig);
    }

    #[test]
    fn conf_path_follows_rclone_lookup_order() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path();
        let xdg = h.join(".config/rclone/rclone.conf");
        assert_eq!(conf_path_from(Some("/x.conf".into()), None, h), PathBuf::from("/x.conf"));
        assert_eq!(conf_path_from(None, None, h), xdg); // nothing yet: new file in the XDG place
        std::fs::write(h.join(".rclone.conf"), "").unwrap();
        assert_eq!(conf_path_from(None, None, h), h.join(".rclone.conf"));
        std::fs::create_dir_all(xdg.parent().unwrap()).unwrap();
        std::fs::write(&xdg, "").unwrap();
        assert_eq!(conf_path_from(None, None, h), xdg);
        // Empty HOME with explicit XDG_CONFIG_HOME must never probe relative `./.rclone.conf`.
        assert_eq!(conf_path_from(None, Some(d.path().join("xdg")), Path::new("")), d.path().join("xdg/rclone/rclone.conf"));
    }

    #[test]
    fn read_raw_tolerates_non_utf8_bytes() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("rclone.conf");
        std::fs::write(&p, b"# \xff comment\n[ok]\ntype = drive\ngdrive_sync = true\n").unwrap();
        let text = read_raw(&p).unwrap();
        assert_eq!(managed_remotes(&text), vec!["ok"]);
    }

    fn client(id: &str, secret: &str, own: bool) -> Client {
        Client { id: id.into(), secret: secret.into(), own }
    }

    #[test]
    fn account_client_reads_key_and_own_marker() {
        let text = "[a]\ntype = drive\nclient_id = id1\nclient_secret = s1\ngdrive_sync = true\n\n[b]\ntype = drive\ngdrive_sync = true\ngdrive_sync_own_client = true\nclient_id = id2\nclient_secret = s2\n\n[c]\ntype = drive\n";
        assert_eq!(account_client(text, "a"), Some(client("id1", "s1", false)));
        assert_eq!(account_client(text, "b"), Some(client("id2", "s2", true)));
        assert_eq!(account_client(text, "c"), Some(client("", "", false))); // rclone's built-in client
        assert_eq!(account_client(text, "nope"), None);
    }

    #[test]
    fn stale_only_for_global_accounts_on_another_key() {
        let g = ("new".to_string(), "s".to_string());
        assert!(is_stale(&client("old", "s", false), Some(&g)));
        assert!(is_stale(&client("", "", false), Some(&g)));
        assert!(is_stale(&client("new", "rotated", false), Some(&g)), "a rotated secret needs a re-login too");
        assert!(!is_stale(&client("new", "s", false), Some(&g)));
        assert!(!is_stale(&client("old", "s", true), Some(&g)));
        assert!(!is_stale(&client("old", "s", false), None));
    }

    #[test]
    fn new_section_writes_own_marker_only_for_own_key() {
        let global = new_section("g", &client("i", "s", false));
        let own = new_section("o", &client("i", "s", true));
        assert_eq!(account_client(&global, "g"), Some(client("i", "s", false)));
        assert_eq!(account_client(&own, "o"), Some(client("i", "s", true)));
        assert_eq!(managed_remotes(&format!("{global}\n{own}")), vec!["g", "o"]);
    }

    #[test]
    fn rewrite_section_replaces_keys_in_every_duplicate_block() {
        let text = "[acc]\ntype = drive\nclient_id = old\n# client_id = commented\ntoken = t\n\n[other]\nclient_id = keep\n\n[acc]\nclient_secret = olds\ngdrive_sync_own_client = true\n\n";
        let out = rewrite_section(text, "acc", &[("client_id", Some("new")), ("client_secret", Some("news")), (OWN_CLIENT, None)]).unwrap();
        assert_eq!(account_client(&out, "acc"), Some(client("new", "news", false)));
        assert_eq!(account_client(&out, "other").unwrap().id, "keep");
        assert!(has_token(&out, "acc"));
        assert!(out.contains("# client_id = commented"), "comments stay: {out}");
        assert_eq!(out.matches("client_id").count(), 3, "new, the comment and [other]: {out}");
        assert!(rewrite_section(text, "nope", &[("client_id", Some("x"))]).is_none());
        // An empty value removes the key: an adopted account goes back to rclone's built-in client.
        let back = rewrite_section(&out, "acc", &[("client_id", Some("")), ("client_secret", Some(""))]).unwrap();
        assert_eq!(account_client(&back, "acc"), Some(client("", "", false)));
    }

    #[test]
    fn set_client_rewrites_atomically_through_a_symlink() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real.conf");
        let link = d.path().join("rclone.conf");
        std::fs::write(&real, new_section("acc", &client("old", "olds", false))).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        set_client_in(&link, "acc", &client("new", "news", true)).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link stays a link");
        let text = std::fs::read_to_string(&real).unwrap();
        assert_eq!(account_client(&text, "acc"), Some(client("new", "news", true)));
        assert_eq!(std::fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 2, "no temp file left behind");
        assert!(set_client_in(&link, "nope", &client("x", "y", false)).is_err());
    }

    #[test]
    fn set_client_refuses_an_encrypted_config() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("rclone.conf");
        let orig = "RCLONE_ENCRYPT_V0:\nYWJj\n";
        std::fs::write(&p, orig).unwrap();
        assert!(set_client_in(&p, "acc", &client("i", "s", false)).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), orig);
    }

    #[test]
    fn set_client_refuses_non_utf8_and_leaves_the_file_byte_identical() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("rclone.conf");
        let orig = [b"[other]\ntype = local\n# \xff legacy\n\n".as_slice(), new_section("acc", &client("i", "s", false)).as_bytes()].concat();
        std::fs::write(&p, &orig).unwrap();
        let err = set_client_in(&p, "acc", &client("new", "news", true)).unwrap_err();
        assert!(err.contains("UTF-8"), "{err}");
        assert_eq!(std::fs::read(&p).unwrap(), orig);
    }

    #[test]
    fn rewrite_section_keeps_crlf_and_handles_a_last_line_without_newline() {
        let crlf = "[acc]\r\nclient_id = old\r\n\r\n[b]\r\ntype = local\r\n";
        let out = rewrite_section(crlf, "acc", &[("client_id", Some("new"))]).unwrap();
        assert_eq!(out, "[acc]\r\nclient_id = new\r\n\r\n[b]\r\ntype = local\r\n");
        let tail = "[b]\ntype = local\n\n[acc]\ntype = drive";
        let out = rewrite_section(tail, "acc", &[("client_id", Some("new"))]).unwrap();
        assert_eq!(out, "[b]\ntype = local\n\n[acc]\ntype = drive\nclient_id = new\n");
    }

    #[test]
    fn write_private_replaces_whatever_sits_at_the_temp_name() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("rclone.conf");
        let target = d.path().join("elsewhere");
        std::fs::write(&target, "keep").unwrap();
        let tmp = d.path().join(format!(".rclone.conf.gdrive-sync-{}.tmp", std::process::id()));
        std::os::unix::fs::symlink(&target, &tmp).unwrap();
        write_private(&p, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep", "the link was not followed");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(std::fs::symlink_metadata(&tmp).is_err(), "no temp file left behind");
    }

    #[test]
    fn a_file_rewritten_meanwhile_is_not_overwritten() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("rclone.conf");
        std::fs::write(&p, "old").unwrap();
        let before = stamp(&p);
        // A mount saving its token the way rclone does: same length, new file renamed over the old one.
        let other = d.path().join("other");
        std::fs::write(&other, "new").unwrap();
        std::fs::rename(&other, &p).unwrap();
        assert!(!write_private_if(&p, "ours", |q| stamp(q) == before).unwrap());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1, "no temp file left behind");
    }
}
