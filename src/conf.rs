//! Reading and extending rclone.conf. The OAuth client secret is written here directly
//! (never passed on a command line, where `ps` would show it); the token is added by rclone itself.

use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

pub fn conf_path() -> PathBuf {
    if let Some(p) = std::env::var_os("RCLONE_CONFIG") {
        return PathBuf::from(p);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("rclone").join("rclone.conf")
}

pub fn read() -> String {
    std::fs::read_to_string(conf_path()).unwrap_or_default()
}

type Section = (String, Vec<(String, String)>);

pub fn sections(text: &str) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            out.push((name.to_string(), Vec::new()));
        } else if let (Some((k, v)), Some(cur)) = (line.split_once('='), out.last_mut()) {
            cur.1.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    out
}

fn get<'a>(s: &'a Section, key: &str) -> Option<&'a str> {
    s.1.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

pub fn drive_remotes(text: &str) -> Vec<String> {
    sections(text).iter().filter(|s| get(s, "type") == Some("drive")).map(|s| s.0.clone()).collect()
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
        .find_map(|s| Some((get(s, "client_id").filter(|v| !v.is_empty())?.to_string(), get(s, "client_secret")?.to_string())))
}

pub fn new_section(name: &str, client_id: &str, client_secret: &str) -> String {
    format!("[{name}]\ntype = drive\nclient_id = {client_id}\nclient_secret = {client_secret}\nscope = drive\n{MARKER} = true\n")
}

pub fn append_section(section: &str) -> io::Result<()> {
    let path = conf_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut f = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(&path)?;
    // A file created earlier with looser rights keeps them unless we tighten them: it holds tokens.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let sep = if existing.is_empty() || existing.ends_with("\n\n") { "" } else if existing.ends_with('\n') { "\n" } else { "\n\n" };
    f.write_all(format!("{sep}{section}").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONF: &str = "[one]\ntype = drive\nclient_id = id1\nclient_secret = sec1\ntoken = {\"a\":1}\n\n[local]\ntype = alias\nremote = /tmp\n\n[two]\ntype = drive\nscope = drive\n";

    #[test]
    fn finds_only_drive_remotes_and_tokens() {
        assert_eq!(drive_remotes(CONF), vec!["one", "two"]);
        assert!(has_token(CONF, "one"));
        assert!(!has_token(CONF, "two"));
        assert!(exists(CONF, "local") && !exists(CONF, "nope"));
        assert_eq!(existing_client(CONF), Some(("id1".into(), "sec1".into())));
    }

    #[test]
    fn only_marked_remotes_with_safe_names_are_managed() {
        let text = "[mine]\ntype = drive\n\n[ok]\ntype = drive\ngdrive_sync = true\n\n[my drive]\ntype = drive\ngdrive_sync = true\n\n[alias]\ntype = alias\ngdrive_sync = true\n";
        assert_eq!(managed_remotes(text), vec!["ok"]);
        assert_eq!(managed_remotes(&new_section("n", "i", "s")), vec!["n"]);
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
        // SAFETY: tests in this module are the only users of RCLONE_CONFIG and run in one thread here.
        unsafe { std::env::set_var("RCLONE_CONFIG", &p) };
        append_section(&new_section("new", "i", "s")).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(drive_remotes(&text), vec!["old", "new"]);
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        unsafe { std::env::remove_var("RCLONE_CONFIG") };
    }
}
