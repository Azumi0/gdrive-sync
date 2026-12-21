//! `actions::add_account` against a fake `rclone` and a fake `systemctl` on PATH: which systemctl calls a login
//! makes, and whether a re-login reports that the mount kept running on the previous login.
//! One test function: it changes PATH, HOME, XDG_CONFIG_HOME and RCLONE_CONFIG for the whole process.
//! Its blocks run in order and share state (rclone.conf, the FAKE_* variables): each block sets what it relies on.

use gdrive_sync::actions::{self, AddOutcome, Login, Pending};
use gdrive_sync::conf::Client;
use gdrive_sync::{conf, settings, systemd};
use std::os::unix::fs::PermissionsExt;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

const FAKE_RCLONE: &str = r#"#!/bin/bash
if [ "$1" = version ]; then
  echo "rclone v1.69.3"
  exit 0
fi
if [ "$1" = config ] && [ "$2" = delete ]; then
  [ -n "$FAKE_DELETE_FAIL" ] && { echo "delete refused" >&2; exit 1; }
  : > "$RCLONE_CONFIG"
  exit 0
fi
printf 'Use web browser?\ny/n> '
read -t 5 answer || exit 3
[ -n "$FAKE_SEEN" ] && grep '^client_id' "$RCLONE_CONFIG" > "$FAKE_SEEN"
case "$FAKE_MODE" in
  ok) printf 'token = {"access_token":"a","refresh_token":"r1"}\n' >> "$RCLONE_CONFIG" ;;
  hang) exec sleep 30 ;;
  late) printf 'token = {"access_token":"b","refresh_token":"r2"}\n' >> "$RCLONE_CONFIG"; exec sleep 30 ;;
  refresh) printf 'token = {"access_token":"a2","refresh_token":"r1"}\n' >> "$RCLONE_CONFIG"; exit 1 ;;
  corrupt) printf '# \xff\n' >> "$RCLONE_CONFIG"; exit 1 ;;
  *) echo "Failed to configure token: access_denied" >&2; exit 1 ;;
esac
"#;

// Logs every call; `show` reports the unit in $FAKE_ACTIVE / $FAKE_SUB (plus the lines in $FAKE_SHOW_EXTRA), `show-environment` reports this process's HOME,
// XDG_CONFIG_HOME and RCLONE_CONFIG (or $FAKE_SERVICE_RCLONE_CONFIG / $FAKE_SERVICE_XDG_CONFIG_HOME when set),
// `show -p UnitPath` reports the XDG unit directory (or $FAKE_UNIT_PATH when set), and fails when $FAKE_FAIL_CMD matches $2.
const FAKE_SYSTEMCTL: &str = r#"#!/bin/bash
echo "$*" >> "$FAKE_LOG"
if [ "$2" = "$FAKE_FAIL_CMD" ]; then
  echo "Unit file rclone-gdrive@acc.service does not exist." >&2
  exit 1
fi
if [ "$2" = show ] && [ "$4" = UnitPath ]; then
  echo "${FAKE_UNIT_PATH-$XDG_CONFIG_HOME/systemd/user} /etc/systemd/user"
elif [ "$2" = show ]; then
  printf 'Id=rclone-gdrive@acc.service\nActiveState=%s\nSubState=%s\nNRestarts=0\n%b' "$FAKE_ACTIVE" "${FAKE_SUB:-x}" "${FAKE_SHOW_EXTRA:-}"
elif [ "$2" = show-environment ]; then
  printf 'HOME=%s\nXDG_CONFIG_HOME=%s\nRCLONE_CONFIG=%s\n' "$HOME" "${FAKE_SERVICE_XDG_CONFIG_HOME-$XDG_CONFIG_HOME}" "${FAKE_SERVICE_RCLONE_CONFIG-$RCLONE_CONFIG}"
fi
"#;

/// A stand-in for the running mount's rc socket: an upload queue of one file and `vfs/stats` pointing at `cache`.
fn serve_rc(sock: &Path, cache: Arc<Mutex<String>>) {
    let listener = UnixListener::bind(sock).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 512];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap();
                req.extend_from_slice(&buf[..n]);
            }
            let req = String::from_utf8_lossy(&req);
            let body = if req.starts_with("POST /vfs/queue") {
                r#"{"queue":[{"name":"a.txt","size":1,"expiry":1.0,"uploading":false}]}"#.to_string()
            } else if req.starts_with("POST /vfs/stats") {
                let c = cache.lock().unwrap();
                format!(r#"{{"diskCache":{{"path":"{c}/vfs/acc{{h}}","pathMeta":"{c}/vfsMeta/acc{{h}}"}}}}"#)
            } else {
                "{}".to_string()
            };
            let _ = stream.write_all(format!("HTTP/1.0 200 OK\r\n\r\n{body}").as_bytes());
        }
    });
}

fn install(dir: &Path, name: &str, script: &str) {
    let p = dir.join(name);
    std::fs::write(&p, script).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn client(id: &str, own: bool) -> Client {
    Client { id: id.into(), secret: format!("{id}-secret"), own }
}

#[test]
fn relogin_restarts_only_a_stopped_mount_and_reports_a_running_one() {
    let d = tempfile::tempdir().unwrap();
    install(d.path(), "rclone", FAKE_RCLONE);
    install(d.path(), "fusermount3", "#!/bin/bash\nexit 0\n");
    install(d.path(), "systemctl", FAKE_SYSTEMCTL);
    let fake_rclone = d.path().join("rclone");
    let fake_fusermount3 = d.path().join("fusermount3");
    let conf_file = d.path().join("rclone.conf");
    let log = d.path().join("systemctl.log");
    let orig_path = std::env::var("PATH").unwrap();
    // SAFETY: this is the only test in this binary, so nothing else reads the environment concurrently.
    unsafe {
        std::env::set_var("PATH", format!("{}:{orig_path}", d.path().display()));
        std::env::set_var("GDRIVE_SYNC_RCLONE", &fake_rclone);
        std::env::set_var("GDRIVE_SYNC_FUSERMOUNT3", &fake_fusermount3);
        std::env::set_var("HOME", d.path());
        std::env::set_var("XDG_CONFIG_HOME", d.path().join("config"));
        // remove_account cleans the cache and the rc socket: keep it inside the temp dir.
        std::env::set_var("XDG_CACHE_HOME", d.path().join("cache"));
        std::env::set_var("XDG_RUNTIME_DIR", d.path().join("run"));
        std::env::remove_var("RCLONE_CACHE_DIR");
        std::env::set_var("RCLONE_CONFIG", &conf_file);
        std::env::set_var("FAKE_LOG", &log);
        std::env::set_var("FAKE_FAIL_CMD", "");
        std::env::set_var("FAKE_SUB", "x");
    }
    let run = |active: &str, mode: &str, login: Login| {
        unsafe {
            std::env::set_var("FAKE_ACTIVE", active);
            std::env::set_var("FAKE_MODE", mode);
        }
        let _ = std::fs::remove_file(&log);
        let r = actions::add_account("acc", login, |_| {}, &AtomicBool::new(false));
        (r, std::fs::read_to_string(&log).unwrap_or_default())
    };

    // New account: started with enable --now, never reported as running on a previous login.
    std::fs::write(&conf_file, "").unwrap();
    let (r, calls) = run("inactive", "ok", Login::New(client("id", false)));
    assert_eq!(r, Ok(AddOutcome::Ready), "{calls}");
    assert!(calls.contains("--user enable --now rclone-gdrive@acc.service"), "{calls}");
    assert!(calls.contains("daemon-reload"), "the template is installed first: {calls}");
    assert!(d.path().join("config/systemd/user/rclone-gdrive@.service").exists());

    // Re-login of a running mount: left alone, and the caller is told so (it shows the warning).
    let (r, calls) = run("active", "ok", Login::Again(None));
    assert_eq!(r, Ok(AddOutcome::KeptRunning), "{calls}");
    assert!(!calls.contains("restart"), "a running mount must not be restarted: {calls}");

    // Re-login of a failed or stopped mount: restarted, so there is nothing to warn about.
    for state in ["failed", "inactive", "activating"] {
        let (r, calls) = run(state, "ok", Login::Again(None));
        assert_eq!(r, Ok(AddOutcome::Ready), "{state}: {calls}");
        assert!(calls.contains("--user reset-failed rclone-gdrive@acc.service"), "{state}: {calls}");
        assert!(calls.contains("--user restart rclone-gdrive@acc.service"), "{state}: {calls}");
    }

    // The first account's key became the global key.
    assert_eq!(settings::load(), Some(("id".into(), "id-secret".into())));

    // A switch whose restart fails: the new login is kept and the service error is reported (no account was created).
    unsafe { std::env::set_var("FAKE_FAIL_CMD", "restart") };
    let (r, calls) = run("active", "ok", Login::Again(Some(client("id2", true))));
    unsafe { std::env::set_var("FAKE_FAIL_CMD", "") };
    assert!(matches!(&r, Ok(AddOutcome::ServiceError { created: false, .. })), "{r:?} {calls}");
    assert_eq!(conf::account_client(&conf::read(), "acc"), Some(client("id2", true)));

    // Switching to another key: written before rclone runs (rclone takes it from rclone.conf), then the mount is
    // restarted although it runs, since it holds the old client and could not refresh the new token.
    let seen = d.path().join("seen");
    unsafe { std::env::set_var("FAKE_SEEN", &seen) };
    let (r, calls) = run("active", "ok", Login::Again(Some(client("new", true))));
    assert_eq!(r, Ok(AddOutcome::Ready), "{calls}");
    assert!(calls.contains("--user restart rclone-gdrive@acc.service"), "{calls}");
    assert_eq!(std::fs::read_to_string(&seen).unwrap().trim(), "client_id = new");
    assert_eq!(conf::account_client(&conf::read(), "acc"), Some(client("new", true)));
    assert!(!settings::switch_record("acc").unwrap().exists(), "a settled switch leaves no record");

    // The same key again is a plain re-login: a running mount is left alone.
    let (r, calls) = run("active", "ok", Login::Again(Some(client("new", true))));
    assert_eq!(r, Ok(AddOutcome::KeptRunning), "{calls}");
    assert!(!calls.contains("restart"), "{calls}");

    // Only the marker changes (same key either way): a plain re-login with the marker written, no restart.
    for own in [false, true] {
        let (r, calls) = run("active", "ok", Login::Again(Some(client("new", own))));
        assert_eq!(r, Ok(AddOutcome::KeptRunning), "{calls}");
        assert!(!calls.contains("restart"), "{calls}");
        assert_eq!(conf::account_client(&conf::read(), "acc"), Some(client("new", own)));
    }
    // The marker is written only after the login: a failed one leaves it as it was.
    let (r, _) = run("active", "fail", Login::Again(Some(client("new", false))));
    assert!(r.is_err(), "{r:?}");
    assert_eq!(conf::account_client(&conf::read(), "acc"), Some(client("new", true)));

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

    // A mount refreshing its old token meanwhile (same refresh token, new access token) is no new login: the old key
    // is put back and nothing restarts.
    let (r, calls) = run("active", "refresh", Login::Again(Some(client("id", false))));
    assert!(r.is_err(), "{r:?}");
    assert!(!calls.contains("restart"), "{calls}");
    assert_eq!(conf::account_client(&conf::read(), "acc"), Some(client("new", true)));

    // A cancel after rclone stored the new client's token (a new refresh token) finishes the switch: the new key
    // stays with that token and the mount restarts onto it.
    unsafe { std::env::set_var("FAKE_MODE", "late") };
    let _ = std::fs::remove_file(&log);
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        // Cancel only once the token is written, so the test never races the fake rclone.
        while conf::token(&conf::read(), "acc").as_deref() != Some(r#"{"access_token":"b","refresh_token":"r2"}"#) {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        c.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let r = actions::add_account("acc", Login::Again(Some(client("id", false))), |_| {}, &cancel);
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(r, Ok(AddOutcome::Ready), "{calls}");
    assert!(calls.contains("--user restart rclone-gdrive@acc.service"), "{calls}");
    assert_eq!(conf::account_client(&conf::read(), "acc"), Some(client("id", false)));
    assert_eq!(conf::token(&conf::read(), "acc").as_deref(), Some(r#"{"access_token":"b","refresh_token":"r2"}"#));

    // A restore that fails (here: rclone left a non-UTF-8 byte the rewrite refuses) is said in the error, which the
    // GUI shows even after a cancel.
    let (r, _) = run("active", "corrupt", Login::Again(Some(client("new", true))));
    assert!(r.as_ref().is_err_and(|e| e.contains(actions::RESTORE_FAILED)), "{r:?}");
    unsafe { std::env::remove_var("FAKE_SEEN") };
    // Its record of the previous key stays, private, for the next start to settle.
    let record = settings::switch_record("acc").unwrap();
    assert_eq!(std::fs::metadata(&record).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(std::fs::read_to_string(&record).unwrap().contains("client_id = id\n"));
    // A later switch of that account goes back to the key in the record (the one its token belongs to), not to the key
    // rclone.conf was left on. The token is still the one from before (r2, recorded with the "id" key).
    let section = conf::new_section("acc", &client("new", true));
    std::fs::write(&conf_file, format!("{section}token = {{\"access_token\":\"b\",\"refresh_token\":\"r2\"}}\n")).unwrap();
    let (r, _) = run("active", "fail", Login::Again(Some(client("other", false))));
    assert!(r.is_err(), "{r:?}");
    assert_eq!(conf::account_client(&conf::read(), "acc"), Some(client("id", false)));
    assert!(!record.exists());

    // An app killed mid-switch: the next start settles it like a cancel. Here the new key ("new") is in rclone.conf.
    let killed = |refresh: &str, pid: &str| {
        std::fs::write(&record, format!("pid = {pid}\nclient_id = id\nclient_secret = id-secret\nown = false\nrefresh_token = {refresh}\n")).unwrap();
        let section = conf::new_section("acc", &client("new", true));
        std::fs::write(&conf_file, format!("{section}token = {{\"access_token\":\"a\",\"refresh_token\":\"r1\"}}\n")).unwrap();
        let _ = std::fs::remove_file(&log);
        let errors = actions::recover_switches();
        (errors, std::fs::read_to_string(&log).unwrap_or_default())
    };
    // No new token: the previous key comes back and nothing restarts.
    let (errors, calls) = killed("r1", "4194305");
    assert!(errors.is_empty(), "{errors:?}");
    assert!(!calls.contains("restart"), "{calls}");
    assert_eq!(conf::account_client(&conf::read(), "acc"), Some(client("id", false)));
    assert!(!record.exists());
    // The new key's token landed: the key stays and the mount restarts onto it.
    let (errors, calls) = killed("r0", "4194305");
    assert!(errors.is_empty(), "{errors:?}");
    assert!(calls.contains("--user restart rclone-gdrive@acc.service"), "{calls}");
    assert_eq!(conf::account_client(&conf::read(), "acc"), Some(client("new", true)));
    assert!(!record.exists());
    // Another live process still in that login (pid 1 always runs): left alone.
    let (errors, calls) = killed("r1", "1");
    assert!(errors.is_empty() && calls.is_empty(), "{errors:?} {calls}");
    assert!(record.exists());
    // ... and a switch of that account from this window is refused meanwhile, changing nothing.
    let (r, calls) = run("active", "ok", Login::Again(Some(client("other", false))));
    assert!(r.as_ref().is_err_and(|e| e.contains("innym oknie")), "{r:?}");
    assert!(calls.is_empty() || !calls.contains("restart"), "{calls}");
    assert_eq!(conf::account_client(&conf::read(), "acc"), Some(client("new", true)));
    std::fs::remove_file(&record).unwrap();

    // A later new account never replaces the global key.
    std::fs::write(&conf_file, "").unwrap();
    let (r, calls) = run("inactive", "ok", Login::New(client("other", false)));
    assert_eq!(r, Ok(AddOutcome::Ready), "{calls}");
    assert_eq!(settings::load(), Some(("id".into(), "id-secret".into())));

    // Failed re-login: systemd is only read (its environment), nothing is started or restarted.
    let (r, calls) = run("failed", "fail", Login::Again(None));
    assert!(r.unwrap_err().contains("access_denied"));
    assert_eq!(calls.trim(), "--user show-environment", "a failed login must not restart anything");

    // New account where login succeeds but `enable --now` fails: reported as ServiceError (account is saved).
    std::fs::write(&conf_file, "").unwrap();
    unsafe { std::env::set_var("FAKE_FAIL_CMD", "enable") };
    let (r, _) = run("inactive", "ok", Login::New(client("id", false)));
    assert!(matches!(r, Ok(AddOutcome::ServiceError { created: true, .. })), "{r:?}");

    // Removing a stopped imported account when the unit template is missing still succeeds (`README.md` workflow).
    std::fs::remove_file(d.path().join("config/systemd/user/rclone-gdrive@.service")).unwrap();
    unsafe {
        std::env::set_var("FAKE_ACTIVE", "inactive");
        std::env::set_var("FAKE_FAIL_CMD", "disable");
    }
    assert_eq!(actions::remove_account("acc"), Ok(()));
    assert!(!conf::exists(&conf::read(), "acc"));

    // RCLONE_CONFIG set for the app but not for systemd: refused before rclone.conf or systemd are touched,
    // since the service would read another file and fail forever.
    std::fs::write(&conf_file, "").unwrap();
    unsafe { std::env::set_var("FAKE_SERVICE_RCLONE_CONFIG", "") };
    let (r, calls) = run("inactive", "ok", Login::New(client("id", false)));
    assert!(r.as_ref().is_err_and(|e| e.contains("import-environment")), "{r:?}");
    assert_eq!(calls.trim(), "--user show-environment", "only the environment is read: {calls}");
    assert_eq!(std::fs::read_to_string(&conf_file).unwrap(), "");
    unsafe { std::env::remove_var("FAKE_SERVICE_RCLONE_CONFIG") };

    // systemd searches another unit directory (it fixed its path at startup): refused before rclone.conf is touched,
    // since the template would be installed where systemd never finds it.
    unsafe { std::env::set_var("FAKE_UNIT_PATH", "/elsewhere/systemd/user") };
    let (r, calls) = run("inactive", "ok", Login::New(client("id", false)));
    assert!(r.as_ref().is_err_and(|e| e.contains("nie szuka usług")), "{r:?}");
    assert!(!calls.contains("enable") && !calls.contains("daemon-reload"), "{calls}");
    assert_eq!(std::fs::read_to_string(&conf_file).unwrap(), "");
    unsafe { std::env::remove_var("FAKE_UNIT_PATH") };

    // Adding an account when rclone or fusermount3 is missing fails cleanly without polluting rclone.conf.
    let missing_bin = d.path().join("no_such_bin");
    std::fs::write(&conf_file, "").unwrap();
    unsafe {
        std::env::set_var("GDRIVE_SYNC_RCLONE", &missing_bin);
        std::env::set_var("FAKE_FAIL_CMD", "");
    }
    let r = actions::add_account("acc", Login::New(client("id", false)), |_| {}, &AtomicBool::new(false));
    assert!(r.is_err(), "{r:?}");
    assert!(!conf::exists(&conf::read(), "acc"), "missing rclone must not leave a half-made section behind");
    unsafe {
        std::env::set_var("GDRIVE_SYNC_RCLONE", &fake_rclone);
        std::env::set_var("GDRIVE_SYNC_FUSERMOUNT3", &missing_bin);
    }
    let r = actions::add_account("acc", Login::New(client("id", false)), |_| {}, &AtomicBool::new(false));
    assert!(r.as_ref().is_err_and(|e| e.contains("no_such_bin")), "{r:?}");
    assert!(!conf::exists(&conf::read(), "acc"), "missing fusermount3 must not leave a half-made section behind");
    unsafe { std::env::set_var("GDRIVE_SYNC_FUSERMOUNT3", &fake_fusermount3) };

    // New-account OAuth failure rolls back the appended section via `rclone config delete`.
    std::fs::write(&conf_file, "").unwrap();
    let (r, _) = run("inactive", "fail", Login::New(client("id", false)));
    assert!(r.as_ref().is_err_and(|e| e.contains("access_denied")), "{r:?}");
    assert!(!conf::exists(&conf::read(), "acc"), "failed new-account OAuth must roll back [acc]");

    // A rollback that fails is said in the error, which the GUI shows even after a cancel.
    std::fs::write(&conf_file, "").unwrap();
    unsafe { std::env::set_var("FAKE_DELETE_FAIL", "1") };
    let (r, _) = run("inactive", "fail", Login::New(client("id", false)));
    unsafe { std::env::remove_var("FAKE_DELETE_FAIL") };
    assert!(r.as_ref().is_err_and(|e| e.contains(actions::ROLLBACK_FAILED) && e.contains("delete refused")), "{r:?}");

    // `install_template` rolls back both Created and Upgraded when `daemon-reload` fails.
    let tpl_path = d.path().join("config/systemd/user/rclone-gdrive@.service");
    let bak_path = d.path().join("config/systemd/user/rclone-gdrive@.service.bak");
    let _ = std::fs::remove_file(&tpl_path);
    let _ = std::fs::remove_file(&bak_path);
    unsafe { std::env::set_var("FAKE_FAIL_CMD", "daemon-reload") };
    assert!(systemd::install_template().is_err());
    assert!(!tpl_path.exists(), "Created template must be removed when daemon-reload fails");
    let old_tpl = "[Unit]\nX-GdriveSync-Version=0.0.1\n# custom\n";
    std::fs::write(&tpl_path, old_tpl).unwrap();
    assert!(systemd::install_template().is_err());
    assert_eq!(std::fs::read_to_string(&tpl_path).unwrap(), old_tpl, "Upgraded template must restore backup on daemon-reload failure");
    assert!(!bak_path.exists(), "restored backup must not be left behind");
    unsafe { std::env::set_var("FAKE_FAIL_CMD", "") };

    // XDG_CONFIG_HOME mismatch (with RCLONE_CONFIG unset) must not suggest `import-environment RCLONE_CONFIG`,
    // and `$'`-escaped paths from systemd must be rejected explicitly.
    unsafe {
        std::env::remove_var("RCLONE_CONFIG");
        std::env::set_var("FAKE_SERVICE_XDG_CONFIG_HOME", d.path().join("other_config"));
    }
    let (r, _) = run("inactive", "ok", Login::New(client("id", false)));
    let err = r.unwrap_err();
    assert!(!err.contains("import-environment"), "XDG mismatch should not suggest RCLONE_CONFIG import: {err}");
    unsafe {
        std::env::set_var("FAKE_SERVICE_XDG_CONFIG_HOME", "$'/weird\\npath'");
    }
    let (r, _) = run("inactive", "ok", Login::New(client("id", false)));
    assert!(r.as_ref().is_err_and(|e| e.contains("XDG_CONFIG_HOME")), "{r:?}");
    unsafe {
        std::env::remove_var("FAKE_SERVICE_XDG_CONFIG_HOME");
        std::env::set_var("RCLONE_CONFIG", &conf_file);
    }

    // pending_uploads fails closed while unit is genuinely starting, but scans cache in auto-restart (Failed).
    unsafe {
        std::env::set_var("FAKE_ACTIVE", "activating");
        std::env::set_var("FAKE_SUB", "start");
    }
    assert!(matches!(actions::pending_uploads("acc"), Pending::Unknown(_)));
    unsafe { std::env::set_var("FAKE_SUB", "auto-restart") };
    assert_eq!(actions::pending_uploads("acc"), Pending::Files(0));

    // A stopped unit that keeps its cache elsewhere (--cache-dir, cache environment): the scan cannot see it.
    unsafe {
        std::env::set_var("FAKE_ACTIVE", "inactive");
        std::env::set_var("FAKE_SUB", "dead");
        std::env::set_var("FAKE_SHOW_EXTRA", "Environment=XDG_CACHE_HOME=/data\\n");
    }
    assert!(matches!(actions::pending_uploads("acc"), Pending::Unknown(e) if e.contains("położenie cache")));
    unsafe { std::env::remove_var("FAKE_SHOW_EXTRA") };

    // The user's own remote (no marker) is never removed, even when everything else would allow it.
    std::fs::write(&conf_file, "[acc]\ntype = drive\ntoken = {\"a\":1}\n").unwrap();
    assert!(actions::remove_account("acc").is_err());
    assert!(conf::exists(&conf::read(), "acc"));

    // Running mount: the live queue counts, its own cache dir is skipped, an older `{hash}` dir counts as stale,
    // and a cache outside every scanned root is unknown.
    let cache = d.path().join("cache/rclone");
    let active = Arc::new(Mutex::new(cache.display().to_string()));
    std::fs::create_dir_all(d.path().join("run")).unwrap();
    std::fs::create_dir_all(cache.join("vfs/acc{h}")).unwrap();
    std::fs::create_dir_all(cache.join("vfsMeta/acc{h}")).unwrap();
    std::fs::write(cache.join("vfsMeta/acc{h}/a.txt"), "{\"Dirty\": true}").unwrap();
    serve_rc(&d.path().join("run/rclone-gdrive-acc.sock"), active.clone());
    unsafe {
        std::env::set_var("FAKE_ACTIVE", "active");
        std::env::set_var("FAKE_SUB", "running");
    }
    assert_eq!(actions::pending_uploads("acc"), Pending::Files(1));
    std::fs::create_dir_all(cache.join("vfsMeta/acc{old}")).unwrap();
    std::fs::write(cache.join("vfsMeta/acc{old}/b.txt"), "{\"Dirty\": true}").unwrap();
    assert_eq!(actions::pending_uploads("acc"), Pending::Stale(2));
    // Unit settings that move the cache are refused while running too, so Remove never stops and then refuses.
    unsafe { std::env::set_var("FAKE_SHOW_EXTRA", "EnvironmentFiles=/etc/proxy.conf (ignore_errors=no)\\n") };
    assert!(matches!(actions::pending_uploads("acc"), Pending::Unknown(e) if e.contains("położenie cache")));
    unsafe { std::env::remove_var("FAKE_SHOW_EXTRA") };
    *active.lock().unwrap() = "/data/rc".into();
    assert!(matches!(actions::pending_uploads("acc"), Pending::Unknown(e) if e.contains("/data/rc")));
}
