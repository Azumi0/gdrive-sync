//! `login::authorize` against a fake `rclone` on PATH (no Google, no browser, no systemd).
//! One test function: it changes PATH and RCLONE_CONFIG for the whole process.

use gdrive_sync::{conf, login};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const FAKE: &str = r#"#!/bin/bash
printf 'Use web browser?\ny/n> '
read -t 5 answer || exit 3
echo 'NOTICE: Make sure your Redirect URL is set to "http://127.0.0.1:53682/" in your custom config.' >&2
echo "NOTICE: go to http://127.0.0.1:53682/auth?state=abc" >&2
case "$FAKE_MODE" in
  ok) printf '[acc]\ntype = drive\ntoken = {"a":1}\n' > "$RCLONE_CONFIG" ;;
  fail) echo "Failed to configure token: access_denied" >&2; exit 1 ;;
  fail_utf8_no_nl)
    for i in $(seq 1 40); do
      printf 'zażółć gęślą jaźń %02d\n' "$i" >&2
    done
    printf 'końcowy_błąd_bez_nowej_linii' >&2
    exit 1
    ;;
  hang) exec sleep 30 ;;
esac
"#;

#[test]
fn authorize_reports_token_failure_and_cancel() {
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("rclone");
    std::fs::write(&bin, FAKE).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let conf_file = d.path().join("rclone.conf");
    std::fs::write(&conf_file, "[acc]\ntype = drive\n").unwrap();
    // SAFETY: this is the only test in this binary, so nothing else reads the environment concurrently.
    unsafe {
        std::env::set_var("PATH", format!("{}:{}", d.path().display(), std::env::var("PATH").unwrap()));
        std::env::set_var("RCLONE_CONFIG", &conf_file);
    }
    let run = |mode: &str, cancel: &AtomicBool| {
        unsafe { std::env::set_var("FAKE_MODE", mode) };
        let urls = Arc::new(Mutex::new(Vec::new()));
        let u = urls.clone();
        let r = login::authorize("acc", move |url| u.lock().unwrap().push(url), cancel);
        (r, urls.lock().unwrap().clone())
    };

    let (r, urls) = run("ok", &AtomicBool::new(false));
    assert!(r.is_ok(), "{r:?}");
    // Redirect URL reminder must be ignored; only the real /auth? link is reported.
    assert_eq!(urls, vec!["http://127.0.0.1:53682/auth?state=abc"]);
    assert!(conf::has_token(&conf::read(), "acc"));

    // Re-login failure when an old expired token already exists in rclone.conf MUST still fail!
    let (r, _) = run("fail", &AtomicBool::new(false));
    let e = r.unwrap_err();
    assert!(e.contains("access_denied"), "{e}");

    // Long multi-byte UTF-8 stderr without trailing newline must not panic and must preserve the final chunk.
    let (r, _) = run("fail_utf8_no_nl", &AtomicBool::new(false));
    let e = r.unwrap_err();
    assert!(e.contains("końcowy_błąd_bez_nowej_linii"), "{e}");

    std::fs::write(&conf_file, "[acc]\ntype = drive\n").unwrap();
    let (r, _) = run("fail", &AtomicBool::new(false));
    let e = r.unwrap_err();
    assert!(e.contains("access_denied"), "{e}");

    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(600));
        c.store(true, Ordering::SeqCst);
    });
    let t = std::time::Instant::now();
    let (r, _) = run("hang", &cancel);
    assert_eq!(r.unwrap_err(), "anulowano");
    assert!(t.elapsed().as_secs() < 5, "cancel must kill the child instead of waiting for it");
}
