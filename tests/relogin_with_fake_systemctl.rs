//! `actions::add_account` against a fake `rclone` and a fake `systemctl` on PATH: which systemctl calls a login
//! makes, and whether a re-login reports that the mount kept running on the previous login.
//! One test function: it changes PATH, HOME, XDG_CONFIG_HOME and RCLONE_CONFIG for the whole process.

use gdrive_sync::actions;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::AtomicBool;

const FAKE_RCLONE: &str = r#"#!/bin/bash
printf 'Use web browser?\ny/n> '
read -t 5 answer || exit 3
case "$FAKE_MODE" in
  ok) printf '[acc]\ntype = drive\ntoken = {"a":1}\n' > "$RCLONE_CONFIG" ;;
  *) echo "Failed to configure token: access_denied" >&2; exit 1 ;;
esac
"#;

// Logs every call; `show` reports the unit in $FAKE_ACTIVE.
const FAKE_SYSTEMCTL: &str = r#"#!/bin/bash
echo "$*" >> "$FAKE_LOG"
if [ "$2" = show ]; then
  printf 'Id=rclone-gdrive@acc.service\nActiveState=%s\nSubState=x\nNRestarts=0\n' "$FAKE_ACTIVE"
fi
"#;

fn install(dir: &Path, name: &str, script: &str) {
    let p = dir.join(name);
    std::fs::write(&p, script).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn relogin_restarts_only_a_stopped_mount_and_reports_a_running_one() {
    let d = tempfile::tempdir().unwrap();
    install(d.path(), "rclone", FAKE_RCLONE);
    install(d.path(), "systemctl", FAKE_SYSTEMCTL);
    let conf_file = d.path().join("rclone.conf");
    let log = d.path().join("systemctl.log");
    // SAFETY: this is the only test in this binary, so nothing else reads the environment concurrently.
    unsafe {
        std::env::set_var("PATH", format!("{}:{}", d.path().display(), std::env::var("PATH").unwrap()));
        std::env::set_var("HOME", d.path());
        std::env::set_var("XDG_CONFIG_HOME", d.path().join("config"));
        std::env::set_var("RCLONE_CONFIG", &conf_file);
        std::env::set_var("FAKE_LOG", &log);
    }
    let run = |active: &str, login: &str, creds: Option<(String, String)>| {
        unsafe {
            std::env::set_var("FAKE_ACTIVE", active);
            std::env::set_var("FAKE_MODE", login);
        }
        let _ = std::fs::remove_file(&log);
        let r = actions::add_account("acc", creds, |_| {}, &AtomicBool::new(false));
        (r, std::fs::read_to_string(&log).unwrap_or_default())
    };

    // New account: started with enable --now, never reported as running on a previous login.
    std::fs::write(&conf_file, "").unwrap();
    let (r, calls) = run("inactive", "ok", Some(("id".into(), "secret".into())));
    assert_eq!(r, Ok(false), "{calls}");
    assert!(calls.contains("--user enable --now rclone-gdrive@acc.service"), "{calls}");
    assert!(calls.contains("daemon-reload"), "the template is installed first: {calls}");
    assert!(d.path().join("config/systemd/user/rclone-gdrive@.service").exists());

    // Re-login of a running mount: left alone, and the caller is told so (it shows the warning).
    let (r, calls) = run("active", "ok", None);
    assert_eq!(r, Ok(true), "{calls}");
    assert!(!calls.contains("restart"), "a running mount must not be restarted: {calls}");

    // Re-login of a failed or stopped mount: restarted, so there is nothing to warn about.
    for state in ["failed", "inactive", "activating"] {
        let (r, calls) = run(state, "ok", None);
        assert_eq!(r, Ok(false), "{state}: {calls}");
        assert!(calls.contains("--user reset-failed rclone-gdrive@acc.service"), "{state}: {calls}");
        assert!(calls.contains("--user restart rclone-gdrive@acc.service"), "{state}: {calls}");
    }

    // Failed re-login: systemd is not touched at all.
    let (r, calls) = run("failed", "fail", None);
    assert!(r.unwrap_err().contains("access_denied"));
    assert_eq!(calls, "", "a failed login must not restart anything");
}
