# Global OAuth key with per-account override: Implementation Plan

> **For agentic workers:** Use the subagent-driven-development skill (recommended)
> or the executing-plans skill to implement this plan task-by-task. Steps use
> checkbox (`- [ ]`) syntax for tracking.

**Goal:** A Settings dialog holds a global OAuth client (Client ID and secret). New accounts use it unless "Własny klucz dla tego konta" is ticked. "Zaloguj ponownie" can move an account to another key: it writes the key, logs in, and restarts the mount, or puts the old key back when the login fails.
**Architecture:** The global key lives in its own `0600` file (`src/settings.rs`). Each account keeps its key in its `rclone.conf` section, as rclone needs, plus a new `gdrive_sync_own_client = true` marker when the key is its own. Keys change through an atomic rewrite of `rclone.conf` (`conf::set_client`), never through `rclone config update`, which would put the secret in argv. `actions::add_account` takes a `Login` enum, so it can tell a new account from a re-login with or without a key switch.
**Tech Stack:** Rust 2024, Slint 1.18 (`std-widgets.slint`, `fluent-dark`), rclone v1.69, systemd user units. Tests: `cargo test` with fake `rclone`/`systemctl` scripts on PATH.

Spec: [docs/specs/2026-12-21-client-key-settings-design.md](../specs/2026-12-21-client-key-settings-design.md)

## Global Constraints

- The client secret never goes on a command line, where `ps` would show it (README "Bezpieczeństwo").
- Every file holding a secret is written with mode `0600`.
- User-facing text is Polish. Code comments are English and say only the why.
- No new dependencies.
- Do not run `cargo fmt`. The repo is not rustfmt-formatted and the long lines are deliberate; match the surrounding style by hand.
- `cargo` lives in `~/.cargo/bin`: run `export PATH=$HOME/.cargo/bin:$PATH` first in every shell. Clippy is not installed; `cargo build` must show no warnings.
- Commit messages: one plain English sentence in the imperative, like the existing history ("Add …", "Fix …"), ending with the trailer `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Work on branch `client-key-settings`.

## File map

| File | Change |
|---|---|
| `src/conf.rs` | `Client`, `OWN_CLIENT`, `account_client`, `is_stale`, `new_section(&Client)`, `rewrite_section`, `write_private`, `set_client_in`/`set_client` |
| `src/settings.rs` (new) | global key file: `path`, `load_from`/`save_to`, `load`/`save` |
| `src/lib.rs` | `pub mod settings;` |
| `src/systemd.rs` | `restart` (unconditional restart) |
| `src/actions.rs` | `Login` enum; `add_account` splits into `new_account` / `relogin` / `switch_client`; first account saves the global key |
| `src/collect.rs` | "stary klucz" note in an account's detail line |
| `ui/state.slint`, `ui/dialogs.slint`, `ui/app-window.slint` | Settings dialog and header button; checkbox, fields and warning in the add dialog |
| `src/main.rs` | Settings callbacks; add/re-login form builds a `Login` and asks before switching a key |
| `tests/relogin_with_fake_systemctl.rs` | `Login` call sites, a fake rclone that only appends the token, key-switch cases |
| `README.md` | Settings, checkbox, restart on switch, the settings file in "Bezpieczeństwo" |

Already verified (spec, "Zweryfikowane"): a killed or denied `rclone config reconnect` leaves `rclone.conf`, old token included, untouched. Putting the old key back is therefore enough to undo a failed switch.

---

### Task 1: rclone.conf client model and atomic key rewrite

**Files:**
- Modify: `src/conf.rs` (after `existing_client`, replace `new_section`, add after `append_section`; tests module)
- Modify: `src/actions.rs:111` (keep the `new_section` caller compiling)

**Interfaces:**
- Produces:
  - `pub const OWN_CLIENT: &str = "gdrive_sync_own_client";`
  - `#[derive(Debug, Clone, PartialEq)] pub struct Client { pub id: String, pub secret: String, pub own: bool }`
  - `pub fn account_client(text: &str, name: &str) -> Option<Client>`
  - `pub fn is_stale(c: &Client, global: Option<&(String, String)>) -> bool`
  - `pub fn new_section(name: &str, c: &Client) -> String`
  - `pub fn rewrite_section(text: &str, name: &str, keys: &[(&str, Option<&str>)]) -> Option<String>`
  - `pub fn write_private(path: &Path, text: &str) -> io::Result<()>`
  - `pub fn set_client_in(path: &Path, name: &str, c: &Client) -> Result<(), String>`
  - `pub fn set_client(name: &str, c: &Client) -> Result<(), String>`

- [ ] **Step 1: Write the failing tests.** In `src/conf.rs`, inside `mod tests`, add this helper and tests:

```rust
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
        assert!(!is_stale(&client("new", "other-secret", false), Some(&g)));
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
```

In the same module, update the three existing calls `new_section("n", "i", "s")` / `new_section("new", "i", "s")` (in `only_marked_remotes_with_safe_names_are_managed`, `appended_section_round_trips_with_private_mode` and `encrypted_config_is_rejected_without_modification`) to `new_section("n", &client("i", "s", false))` and `new_section("new", &client("i", "s", false))`.

- [ ] **Step 2: Run the tests to confirm they fail.**
Run: `cargo test --lib conf::`  Expected: compile errors (`Client`, `account_client`, `rewrite_section`, … not found).

- [ ] **Step 3: Implement.** In `src/conf.rs`, update the module doc's first line to mention rewriting: `//! Reading, extending and rewriting rclone.conf. The OAuth client secret is written here directly` (keep the second line). Then replace `new_section` with:

```rust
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
    !c.own && global.is_some_and(|(id, _)| *id != c.id)
}

pub fn new_section(name: &str, c: &Client) -> String {
    let own = if c.own { format!("{OWN_CLIENT} = true\n") } else { String::new() };
    format!("[{name}]\ntype = drive\nclient_id = {}\nclient_secret = {}\nscope = drive\n{MARKER} = true\n{own}", c.id, c.secret)
}

/// `text` with `keys` set in section `name`, or None when there is no such section. An empty or missing value removes
/// the key. Every occurrence is dropped from every `[name]` block (rclone merges duplicate sections, last key wins),
/// and the new lines go after the last key line of the last block; comments stay where they are.
pub fn rewrite_section(text: &str, name: &str, keys: &[(&str, Option<&str>)]) -> Option<String> {
    let mut out: Vec<String> = Vec::new();
    let mut in_target = false;
    let mut insert_at = None;
    for line in text.lines() {
        let t = line.trim();
        if let Some(h) = t.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            in_target = h == name;
            out.push(line.to_string());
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
                out.push(line.to_string());
                insert_at = Some(out.len());
                continue;
            }
        }
        out.push(line.to_string());
    }
    let at = insert_at?;
    let new = keys.iter().filter_map(|(k, v)| v.filter(|v| !v.is_empty()).map(|v| format!("{k} = {v}")));
    out.splice(at..at, new);
    Some(out.join("\n") + "\n")
}
```

After `append_section`, add:

```rust
/// Replaces `path` with `text` atomically, readable only by the user: a crash mid-write never truncates the file that
/// holds every account's token. A symlink is written through to its target (as rclone does), not replaced.
pub fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let path = match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(e) if e.kind() == io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => return Err(e),
    };
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{file}.gdrive-sync-{}.tmp", std::process::id()));
    let written = (|| -> io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        // A temp file left by a crash keeps its old mode unless tightened.
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Puts account `name` on client `c`: written straight into the file (never via `rclone config update`, whose
/// arguments `ps` would show), an empty id/secret removing the key and `own` setting or removing the marker.
pub fn set_client_in(path: &Path, name: &str, c: &Client) -> Result<(), String> {
    let text = read_raw(path).map_err(|e| format!("nie można odczytać {}: {e}", path.display()))?;
    if is_encrypted(&text) {
        return Err("zaszyfrowany plik rclone.conf nie jest obsługiwany przez tę aplikację".into());
    }
    let keys = [("client_id", Some(c.id.as_str())), ("client_secret", Some(c.secret.as_str())), (OWN_CLIENT, c.own.then_some("true"))];
    let new = rewrite_section(&text, name, &keys).ok_or_else(|| format!("brak konta [{name}] w rclone.conf"))?;
    write_private(path, &new).map_err(|e| format!("nie można zapisać {}: {e}", path.display()))
}

pub fn set_client(name: &str, c: &Client) -> Result<(), String> {
    set_client_in(&conf_path_checked()?, name, c)
}
```

In `src/actions.rs:111`, keep the caller compiling until Task 3 replaces it:

```rust
        conf::append_section(&conf::new_section(name, &conf::Client { id, secret, own: false })).map_err(|e| format!("nie można zapisać rclone.conf: {e}"))?;
```

- [ ] **Step 4: Run the tests to confirm they pass.**
Run: `cargo test --lib conf::`  Expected: all `conf::tests::*` PASS. Then `cargo test`: everything PASS.

- [ ] **Step 5: Commit.**
```bash
git add src/conf.rs src/actions.rs
git commit -m "Add the account client model and an atomic rclone.conf key rewrite

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2: Global key settings file

**Files:**
- Create: `src/settings.rs`
- Modify: `src/lib.rs` (add `pub mod settings;`, keeping the list alphabetical: after `pub mod rc;`)

**Interfaces:**
- Consumes: `conf::valid_cred(&str) -> bool`, `conf::write_private(&Path, &str) -> io::Result<()>` (Task 1)
- Produces:
  - `pub fn path() -> Option<PathBuf>`
  - `pub fn load_from(p: &Path) -> Option<(String, String)>`
  - `pub fn save_to(p: &Path, id: &str, secret: &str) -> Result<(), String>`
  - `pub fn load() -> Option<(String, String)>`
  - `pub fn save(id: &str, secret: &str) -> Result<(), String>`

- [ ] **Step 1: Write the failing tests.** Create `src/settings.rs` containing only the tests for now:

```rust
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
```

Add `pub mod settings;` to `src/lib.rs`.

- [ ] **Step 2: Run the tests to confirm they fail.**
Run: `cargo test --lib settings::`  Expected: compile errors (`load_from`, `save_to` not found).

- [ ] **Step 3: Implement.** Put this above the tests module in `src/settings.rs`:

```rust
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
```

- [ ] **Step 4: Run the tests to confirm they pass.**
Run: `cargo test --lib settings::`  Expected: 2 PASS. Then `cargo test`: everything PASS.

- [ ] **Step 5: Commit.**
```bash
git add src/settings.rs src/lib.rs
git commit -m "Store the global OAuth client in a private settings file

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 3: Login enum, key switch with rollback, first account sets the global key

**Files:**
- Modify: `src/systemd.rs` (add `restart` after `restart_unless_running`, ~line 293)
- Modify: `src/actions.rs:6` (imports), `:86-140` (`add_account`), `:730-733` (unit test)
- Modify: `tests/relogin_with_fake_systemctl.rs` (fake rclone, call sites, new cases)

**Interfaces:**
- Consumes: `conf::{Client, account_client, new_section, set_client}` (Task 1), `settings::{load, save}` (Task 2)
- Produces:
  - `pub enum Login { New(conf::Client), Again(Option<conf::Client>) }` in `actions`
  - `pub fn add_account(name: &str, login: Login, on_url: impl Fn(String) + Send + 'static, cancel: &AtomicBool) -> Result<AddOutcome, String>`
  - `pub fn restart(account: &str) -> Result<(), String>` in `systemd`

- [ ] **Step 1: Update the integration test and write the failing cases.** In `tests/relogin_with_fake_systemctl.rs`:

1. Imports become:

```rust
use gdrive_sync::actions::{self, AddOutcome, Login, Pending};
use gdrive_sync::conf::Client;
use gdrive_sync::{conf, settings, systemd};
```

2. In `FAKE_RCLONE`, the real rclone only adds the token to the existing section, so the fake must stop overwriting the whole file (it would wipe `client_id`, `client_secret` and the marker and make every key assertion meaningless). It also records the key rclone saw and gains a `hang` mode. Replace the lines from `read -t 5 answer || exit 3` to the closing `esac` with:

```bash
read -t 5 answer || exit 3
[ -n "$FAKE_SEEN" ] && grep '^client_id' "$RCLONE_CONFIG" > "$FAKE_SEEN"
case "$FAKE_MODE" in
  ok) printf 'token = {"a":1}\n' >> "$RCLONE_CONFIG" ;;
  hang) exec sleep 30 ;;
  *) echo "Failed to configure token: access_denied" >&2; exit 1 ;;
esac
```

3. Below `fn install`, add:

```rust
fn client(id: &str, own: bool) -> Client {
    Client { id: id.into(), secret: format!("{id}-secret"), own }
}
```

4. Rename the `run` closure's `login: &str` parameter to `mode` and give it a `Login`:

```rust
    let run = |active: &str, mode: &str, login: Login| {
        unsafe {
            std::env::set_var("FAKE_ACTIVE", active);
            std::env::set_var("FAKE_MODE", mode);
        }
        let _ = std::fs::remove_file(&log);
        let r = actions::add_account("acc", login, |_| {}, &AtomicBool::new(false));
        (r, std::fs::read_to_string(&log).unwrap_or_default())
    };
```

5. Convert the existing call sites (checked: this covers all of them):

```bash
sed -i 's/Some(("id".into(), "secret".into()))/Login::New(client("id", false))/g; s/run(\("[a-z]*"\|state\), \("[a-z]*"\), None)/run(\1, \2, Login::Again(None))/g' tests/relogin_with_fake_systemctl.rs
```

6. Insert the new cases right after the `for state in ["failed", "inactive", "activating"] { … }` loop and before `// Failed re-login: systemd is only read`:

```rust
    // The first account's key became the global key.
    assert_eq!(settings::load(), Some(("id".into(), "id-secret".into())));

    // Switching to another key: written before rclone runs (rclone takes it from rclone.conf), then the mount is
    // restarted although it runs, since it holds the old client and could not refresh the new token.
    let seen = d.path().join("seen");
    unsafe { std::env::set_var("FAKE_SEEN", &seen) };
    let (r, calls) = run("active", "ok", Login::Again(Some(client("new", true))));
    assert_eq!(r, Ok(AddOutcome::Ready), "{calls}");
    assert!(calls.contains("--user restart rclone-gdrive@acc.service"), "{calls}");
    assert_eq!(std::fs::read_to_string(&seen).unwrap().trim(), "client_id = new");
    assert_eq!(conf::account_client(&conf::read(), "acc"), Some(client("new", true)));

    // The same key again is a plain re-login: a running mount is left alone.
    let (r, calls) = run("active", "ok", Login::Again(Some(client("new", true))));
    assert_eq!(r, Ok(AddOutcome::KeptRunning), "{calls}");
    assert!(!calls.contains("restart"), "{calls}");

    // A failed or cancelled switch puts the previous key and marker back and restarts nothing.
    let (r, calls) = run("active", "fail", Login::Again(Some(client("id", false))));
    assert!(r.unwrap_err().contains("access_denied"));
    assert!(!calls.contains("restart"), "{calls}");
    assert_eq!(std::fs::read_to_string(&seen).unwrap().trim(), "client_id = id", "rclone was given the new key");
    assert_eq!(conf::account_client(&conf::read(), "acc"), Some(client("new", true)));
    unsafe { std::env::set_var("FAKE_MODE", "hang") };
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(600));
        c.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let r = actions::add_account("acc", Login::Again(Some(client("id", false))), |_| {}, &cancel);
    assert_eq!(r.unwrap_err(), "anulowano");
    assert_eq!(conf::account_client(&conf::read(), "acc"), Some(client("new", true)));
    unsafe { std::env::remove_var("FAKE_SEEN") };

    // A later new account never replaces the global key.
    std::fs::write(&conf_file, "").unwrap();
    let (r, calls) = run("inactive", "ok", Login::New(client("other", false)));
    assert_eq!(r, Ok(AddOutcome::Ready), "{calls}");
    assert_eq!(settings::load(), Some(("id".into(), "id-secret".into())));
```

In `src/actions.rs`, update the unit test `add_account_rejects_bad_name_before_touching_anything`:

```rust
        assert!(add_account("../bad", Login::Again(None), |_| {}, &cancel).is_err());
        assert!(add_account("ok", Login::New(conf::Client { id: "bad id".into(), secret: "sec".into(), own: false }), |_| {}, &cancel).is_err());
```

- [ ] **Step 2: Run the tests to confirm they fail.**
Run: `cargo test --test relogin_with_fake_systemctl`  Expected: compile errors (`Login` not found in `actions`).

- [ ] **Step 3: Implement.** In `src/systemd.rs`, after `restart_unless_running`, add:

```rust
/// After the OAuth client changed: a running mount holds the old client and could not refresh the new token, so it is
/// restarted whatever its state (and re-enabled, like after any login).
pub fn restart(account: &str) -> Result<(), String> {
    require_valid_name(account)?;
    install_template()?;
    systemctl(&["enable", &unit(account)])?;
    let _ = systemctl(&["reset-failed", &unit(account)]);
    systemctl(&["restart", &unit(account)]).map(|_| ())
}
```

In `src/actions.rs`, change the import to `use crate::{conf, login, settings, systemd};`, then replace everything from the doc line `/// Add a new account (\`creds\` = Some) or log an existing one in again (None).` through the end of `add_account` with:

```rust
/// What the add / re-login form asks for.
#[derive(Debug)]
pub enum Login {
    /// A new account on this OAuth client.
    New(conf::Client),
    /// A re-login. Some = the client the account should be on; when it differs from the current one, the account is switched.
    Again(Option<conf::Client>),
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
            if current == c { relogin(name, on_url, cancel) } else { switch_client(name, &current, &c, on_url, cancel) }
        }
        Login::Again(None) => relogin(name, on_url, cancel),
    }
}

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
                e.push_str(&format!(" (uwaga: nie udało się wycofać wpisu [{name}] z rclone.conf: {})", cmd_err(&out)));
            }
            Err(del_err) => {
                e.push_str(&format!(" (uwaga: nie udało się wycofać wpisu [{name}] z rclone.conf: {del_err})"));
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

/// The refresh token belongs to the OAuth client, so a new client needs a new login, and the mount a restart (it holds
/// the old client). A failed or cancelled login leaves rclone's old token in place, so putting the old client back
/// keeps the account working as before.
fn switch_client(
    name: &str,
    old: &conf::Client,
    new: &conf::Client,
    on_url: impl Fn(String) + Send + 'static,
    cancel: &AtomicBool,
) -> Result<AddOutcome, String> {
    conf::set_client(name, new)?;
    if let Err(mut e) = login::authorize(name, on_url, cancel) {
        if let Err(re) = conf::set_client(name, old) {
            e.push_str(&format!(" (uwaga: nie udało się przywrócić poprzedniego klucza w [{name}]: {re})"));
        }
        return Err(e);
    }
    match systemd::restart(name) {
        Ok(()) => Ok(AddOutcome::Ready),
        Err(error) => Ok(AddOutcome::ServiceError { created: false, error }),
    }
}
```

Also update the `AddOutcome::Ready` doc to `/// Account added and started, re-logged in and restarted, or switched to another key and restarted.`

`src/main.rs` does not compile after this step (its `add_account` call still passes a tuple); Task 6 rewires it. To keep the build green until then, change `src/main.rs:275` now to:

```rust
                    actions::add_account(&name, if locked { actions::Login::Again(None) } else { actions::Login::New(conf::Client { id, secret, own: false }) }, on_url, &cancel)
```

- [ ] **Step 4: Run the tests to confirm they pass.**
Run: `cargo test`  Expected: everything PASS, including `relogin_restarts_only_a_stopped_mount_and_reports_a_running_one`. `cargo build` shows no warnings.

- [ ] **Step 5: Commit.**
```bash
git add src/systemd.rs src/actions.rs src/main.rs tests/relogin_with_fake_systemctl.rs
git commit -m "Switch an account's OAuth key on re-login, restoring it when the login fails

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: Flag accounts on an old global key

**Files:**
- Modify: `src/collect.rs` (imports, `collect`, new helper, tests module at ~line 185)

**Interfaces:**
- Consumes: `conf::{account_client, is_stale}` (Task 1), `settings::load` (Task 2)
- Produces: nothing new for other tasks; `Account.detail` now carries the note.

- [ ] **Step 1: Write the failing test.** Add to `mod tests` in `src/collect.rs`:

```rust
    #[test]
    fn stale_note_joins_other_details() {
        assert_eq!(with_stale_note("".into(), false), "");
        assert_eq!(with_stale_note("log".into(), false), "log");
        assert_eq!(with_stale_note("".into(), true), STALE_KEY);
        assert_eq!(with_stale_note("log".into(), true), format!("log · {STALE_KEY}"));
    }
```

- [ ] **Step 2: Run the test to confirm it fails.**
Run: `cargo test --lib collect::`  Expected: compile error (`with_stale_note`, `STALE_KEY` not found).

- [ ] **Step 3: Implement.** Change the import to `use crate::{conf, settings, systemd};`. Above `impl Collector`, add:

```rust
const STALE_KEY: &str = "Stary klucz OAuth: konto używa poprzedniego klucza globalnego. „Zaloguj ponownie” przełączy je na klucz z Ustawień.";

fn with_stale_note(detail: String, stale: bool) -> String {
    match (stale, detail.is_empty()) {
        (false, _) => detail,
        (true, true) => STALE_KEY.to_string(),
        (true, false) => format!("{detail} · {STALE_KEY}"),
    }
}
```

In `collect`, right before `let accounts = names`, add `let global = settings::load();`. Inside the closure, after the `let detail = match h { … };` block and before `Account { name, … }`, add:

```rust
                let stale = conf::account_client(&text, &name).is_some_and(|c| conf::is_stale(&c, global.as_ref()));
                let detail = with_stale_note(detail, stale);
```

- [ ] **Step 4: Run the tests to confirm they pass.**
Run: `cargo test --lib collect::`  Expected: PASS. Then `cargo test`: everything PASS.

- [ ] **Step 5: Commit.**
```bash
git add src/collect.rs
git commit -m "Show which accounts are still on an old global OAuth key

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 5: Settings dialog

**Files:**
- Modify: `ui/state.slint` (properties and callbacks)
- Modify: `ui/dialogs.slint` (new `SettingsDialog`)
- Modify: `ui/app-window.slint:4` (import), header (~line 357, before the "Dodaj konto" button), `:494` (mount)
- Modify: `src/main.rs` (imports, `any_modal_open`, `close_modals`, three callbacks)

**Interfaces:**
- Consumes: `settings::{load, save}` (Task 2), `conf::existing_client` (existing)
- Produces: Slint `AppState` members `settings-visible`, `settings-client-id`, `settings-client-secret`, `settings-error`, `settings-open()`, `settings-save()`, `settings-cancel()`

There is no UI test harness: `cargo build` checks the Slint code, and Task 7 checks the dialog by hand.

- [ ] **Step 1: State.** In `ui/state.slint`, after the `// about / info dialog` block, add:

```slint
    // settings dialog: the global OAuth client
    in property <bool> settings-visible;
    in-out property <string> settings-client-id;
    in-out property <string> settings-client-secret;
    in property <string> settings-error;
    callback settings-open();
    callback settings-save();
    callback settings-cancel();
```

- [ ] **Step 2: Dialog.** In `ui/dialogs.slint`, after `InfoDialog`, add:

```slint
export component SettingsDialog inherits Modal {
    card-width: 520px;
    escape => { AppState.settings-cancel(); }
    Text {
        text: "Ustawienia";
        font-size: Theme.font-heading;
        font-weight: 600;
        color: Theme.text;
    }
    Text {
        text: "Klucz globalny (klient OAuth) dostają nowe konta. Jego zmiana nie przełącza istniejących kont: konta na kluczu globalnym przełączysz przyciskiem „Zaloguj ponownie”. Jak utworzyć klucz: sekcja „Klient OAuth” w README.";
        wrap: word-wrap;
        color: Theme.text-muted;
        font-size: Theme.font-small;
    }
    Field {
        label: "Client ID";
        placeholder: "123-abc.apps.googleusercontent.com";
        value <=> AppState.settings-client-id;
    }
    Field {
        label: "Client secret";
        secret: true;
        value <=> AppState.settings-client-secret;
    }
    if AppState.settings-error != "" : Text {
        text: AppState.settings-error;
        wrap: word-wrap;
        color: Theme.error;
        font-size: Theme.font-small;
    }
    HorizontalLayout {
        spacing: Theme.space-s;
        alignment: end;
        Button {
            text: "Anuluj";
            clicked => { AppState.settings-cancel(); }
        }
        Button {
            text: "Zapisz";
            primary: true;
            clicked => { AppState.settings-save(); }
        }
    }
}
```

- [ ] **Step 3: Window.** In `ui/app-window.slint`, add `SettingsDialog` to the import on line 4. In the header, insert before the `VerticalLayout` that holds the "Dodaj konto" button:

```slint
                    VerticalLayout {
                        alignment: start;
                        Button {
                            text: "Ustawienia";
                            clicked => { AppState.settings-open(); }
                        }
                    }
```

After `if AppState.info-visible : InfoDialog { }`, add `if AppState.settings-visible : SettingsDialog { }`.

- [ ] **Step 4: Wiring.** In `src/main.rs`:
  - Change the import to `use gdrive_sync::{conf, diag, settings, systemd};`.
  - `any_modal_open`: append `|| st.get_settings_visible()`.
  - `close_modals`: add `st.set_settings_visible(false);`.
  - Right after `let (wake_tx, wake_rx) = mpsc::channel::<()>();`, add:

```rust
    // --- settings: the global OAuth client -------------------------------------------
    {
        let w = ui.as_weak();
        st.on_settings_open(move || {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            if st.get_add_busy() {
                return;
            }
            close_modals(&st);
            let (id, secret) = settings::load().or_else(|| conf::existing_client(&conf::read())).unwrap_or_default();
            st.set_settings_client_id(id.into());
            st.set_settings_client_secret(secret.into());
            st.set_settings_error("".into());
            st.set_settings_visible(true);
        });
    }
    {
        let w = ui.as_weak();
        let wake = wake_tx.clone();
        st.on_settings_save(move || {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            let (id, secret) = (st.get_settings_client_id().trim().to_string(), st.get_settings_client_secret().trim().to_string());
            match settings::save(&id, &secret) {
                Ok(()) => {
                    st.set_settings_visible(false);
                    let _ = wake.send(()); // re-poll now, so accounts on the old key say so at once
                }
                Err(e) => st.set_settings_error(e.into()),
            }
        });
    }
    {
        let w = ui.as_weak();
        st.on_settings_cancel(move || w.upgrade().unwrap().global::<AppState>().set_settings_visible(false));
    }
```

- [ ] **Step 5: Build and test.**
Run: `cargo build && cargo test`  Expected: no warnings, everything PASS.

- [ ] **Step 6: Commit.**
```bash
git add ui/state.slint ui/dialogs.slint ui/app-window.slint src/main.rs
git commit -m "Add a Settings dialog for the global OAuth client

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: Own-key checkbox and switch warning in the add / re-login dialog; README

**Files:**
- Modify: `ui/state.slint` (add-dialog properties)
- Modify: `ui/dialogs.slint` (import `CheckBox`; `AddDialog`)
- Modify: `src/main.rs` (imports, `on_add_open`, `on_add_submit`, `on_reconnect`)
- Modify: `README.md`

**Interfaces:**
- Consumes: `actions::Login`, `actions::add_account` (Task 3), `conf::{Client, account_client}` (Task 1), `settings::load` (Task 2)
- Produces: Slint `AppState` members `add-has-global`, `add-own-client`, `add-warning`

- [ ] **Step 1: State.** In `ui/state.slint`, in the `// add / reconnect dialog` block, add:

```slint
    in property <bool> add-has-global;
    in-out property <bool> add-own-client;
    // set when the chosen key differs from the account's: the next click switches it and restarts the mount
    in property <string> add-warning;
```

- [ ] **Step 2: Dialog.** In `ui/dialogs.slint`, change the first import to `import { Button, CheckBox, LineEdit, ScrollView } from "std-widgets.slint";`. In `AddDialog`:
  - The intro text condition becomes `if !AppState.add-name-locked && !AppState.add-has-global : Text {`.
  - Insert after the "Nazwa konta" `Field`:

```slint
        if AppState.add-has-global : CheckBox {
            text: "Własny klucz dla tego konta";
            checked <=> AppState.add-own-client;
        }
```

  - Both client fields' condition `if !AppState.add-name-locked : Field {` becomes `if (AppState.add-has-global ? AppState.add-own-client : !AppState.add-name-locked) : Field {`.
  - After the `add-error` text, add:

```slint
        if AppState.add-warning != "" : Text {
            text: AppState.add-warning;
            wrap: word-wrap;
            color: Theme.warning;
            font-size: Theme.font-small;
        }
```

  - The primary button's text becomes `text: AppState.add-warning != "" ? "Zmień klucz i zaloguj" : "Zaloguj w przeglądarce";`.

- [ ] **Step 3: Wiring.** In `src/main.rs`:
  - Import: `use gdrive_sync::actions::{self, AddOutcome, Login, Pending};`.
  - `on_add_open`: after `st.set_add_client_secret(secret.into());`, add:

```rust
            st.set_add_has_global(settings::load().is_some());
            st.set_add_own_client(false);
            st.set_add_warning("".into());
```

  - `on_reconnect`: replace its body after `close_modals(&st);` with:

```rust
            let current = conf::account_client(&conf::read(), &name);
            st.set_add_has_global(settings::load().is_some());
            st.set_add_own_client(current.as_ref().is_some_and(|c| c.own));
            let (id, secret) = current.map(|c| (c.id, c.secret)).unwrap_or_default();
            st.set_add_client_id(id.into());
            st.set_add_client_secret(secret.into());
            st.set_add_warning("".into());
            st.set_add_title(format!("Zaloguj ponownie: {name}").into());
            st.set_add_name(name);
            st.set_add_name_locked(true);
            st.set_add_error("".into());
            st.set_add_busy(false);
            st.set_add_visible(true);
```

  - `on_add_submit`: replace everything from `let (id, secret) = (st.get_add_client_id()…` through the `if let Some(e) = err { … return; }` block with:

```rust
            let (id, secret) = (st.get_add_client_id().trim().to_string(), st.get_add_client_secret().trim().to_string());
            let form = |own| conf::Client { id: id.clone(), secret: secret.clone(), own };
            let global = |(id, secret): (String, String)| conf::Client { id, secret, own: false };
            // Without a global key the form's key is used (the first account's then becomes global), and a re-login keeps
            // the account's key, as before Settings existed.
            let login = match (locked, settings::load(), st.get_add_own_client()) {
                (false, None, _) => Login::New(form(false)),
                (false, Some(g), false) => Login::New(global(g)),
                (false, Some(_), true) => Login::New(form(true)),
                (true, None, _) => Login::Again(None),
                (true, Some(g), false) => Login::Again(Some(global(g))),
                (true, Some(_), true) => Login::Again(Some(form(true))),
            };
            let text = match conf::read_checked() {
                Ok(t) => t,
                Err(e) => {
                    st.set_add_error(e.into());
                    return;
                }
            };
            let bad_cred = matches!(&login, Login::New(c) | Login::Again(Some(c)) if !(conf::valid_cred(&c.id) && conf::valid_cred(&c.secret)));
            let err = if !conf::valid_name(&name) {
                Some("Nazwa: 1–32 znaków, zaczyna się od litery lub cyfry, dalej litery, cyfry, _ lub -.")
            } else if !locked && conf::exists(&text, &name) {
                Some("Konto o takiej nazwie już istnieje w rclone.")
            } else if bad_cred {
                Some("Client ID i Client secret są wymagane (bez spacji).")
            } else {
                None
            };
            if let Some(e) = err {
                st.set_add_error(e.into());
                return;
            }
            // Switching the key restarts the mount: say so once, and go on at the second click.
            if let Login::Again(Some(c)) = &login {
                let switches = conf::account_client(&text, &name).is_some_and(|cur| cur != *c);
                if switches && st.get_add_warning().is_empty() {
                    st.set_add_error("".into());
                    st.set_add_warning(format!("Zmiana klucza OAuth: po zalogowaniu usługa {name} zostanie zrestartowana, a pliki otwarte w ~/GoogleDrive/{name} zostaną zamknięte. Niewysłane pliki wyślą się po restarcie.").into());
                    return;
                }
            }
```

  - In the same callback, the thread call set up in Task 3 becomes `actions::add_account(&name, login, on_url, &cancel)`; `id` and `secret` are no longer used inside the thread.

- [ ] **Step 4: README.** Make these edits in `README.md`:
  1. In "Klient OAuth (jednorazowo)", between step 3 and the paragraph "Dopóki aplikacja jest w trybie „Testowanie”…", add the paragraph: `Klucz wpisujesz raz: przy pierwszym koncie zapisuje się jako klucz globalny (przycisk „Ustawienia”), a kolejne konta używają go same.`
  2. In "Użycie" item 1, replace `Dla drugiego konta Client ID i secret są podpowiadane.` with `Klucz pierwszego konta zapisuje się jako klucz globalny; kolejne konta używają go same, chyba że zaznaczysz „Własny klucz dla tego konta” i podasz inny.`
  3. In item 3, after `…gdy stary przestanie działać.`, add: ` Wyjątek: gdy przy ponownym logowaniu zmieniasz klucz (przełączasz „Własny klucz dla tego konta” albo konto jest jeszcze na poprzednim kluczu globalnym), okno najpierw o tym ostrzega, a po zalogowaniu usługa jest zawsze restartowana, bo działająca trzyma stary klucz.`
  4. After item 4, add item 5: `5. **Ustawienia** (przycisk w nagłówku): klucz globalny. Zmiana nie rusza istniejących kont, bo token Google jest przypisany do klucza: konta na poprzednim kluczu globalnym działają dalej i mają dopisek „Stary klucz OAuth”, a „Zaloguj ponownie” przełącza je na nowy klucz. Klucz globalny leży w \`~/.config/gdrive-sync/settings\` (albo \`$XDG_CONFIG_HOME/gdrive-sync/settings\`).`
  5. In "Bezpieczeństwo", after the `rclone.conf` bullet, add: `- Klucz globalny (Client ID i Client secret, bez tokenu) leży jawnym tekstem w \`~/.config/gdrive-sync/settings\`, też z prawami \`600\`.`

- [ ] **Step 5: Build and test.**
Run: `cargo build && cargo test`  Expected: no warnings, everything PASS.

- [ ] **Step 6: Commit.**
```bash
git add ui/state.slint ui/dialogs.slint src/main.rs README.md
git commit -m "Let accounts use the global OAuth key or their own, and warn before switching

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 7: Verification

- [ ] **Step 1: Full suite.** Run `cargo build 2>&1 | grep -c '^warning'` (expected `0`) and `cargo test` (expected: everything PASS).
- [ ] **Step 2: Secret never in argv.** Run `grep -rn "client_secret" src/ | grep -v "^src/conf.rs\|^src/settings.rs\|^src/diag.rs"`. Expected: no `Command` argument carries a secret; only `main.rs` getters and setters show up.
- [ ] **Step 3: Manual check in the app** (needs a desktop session and, for the login steps, the user's Google account). Back up `rclone.conf` and `~/.config/gdrive-sync/settings` first, then run `cargo run`:
  1. "Ustawienia" opens prefilled; saving an invalid ID shows the error; a valid save closes the dialog.
  2. After changing the global key, accounts without their own key show "Stary klucz OAuth" in their detail line within about 2 s.
  3. "Dodaj konto" with a global key shows the checkbox; ticking it shows the fields.
  4. "Zaloguj ponownie" on a stale account: the first click shows the warning and the button reads "Zmień klucz i zaloguj"; cancelling the login in the browser leaves `client_id` in `rclone.conf` unchanged; a completed login restarts the service and the note disappears.
  5. Escape closes the Settings dialog; it never opens while a login is running.
- [ ] **Step 4: Report** what passed, and which manual steps the user still has to do because they need a real Google login.
