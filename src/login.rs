//! Browser login through `rclone config reconnect`, driven non-interactively.
//! rclone asks a few questions; all of them are answered with Enter (= the default).

use crate::conf;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// Does the pending output end in an rclone prompt ("y/n> ", "config> ")?
pub fn is_prompt(text: &str) -> bool {
    text.ends_with("> ")
}

/// The auth URL rclone prints for the user when the browser does not open by itself.
/// Ignores unrelated localhost URLs such as rclone's Redirect URL reminder ("http://127.0.0.1:53682/").
pub fn find_auth_url(line: &str) -> Option<String> {
    let mut rest = line;
    while let Some(start) = rest.find("http://127.0.0.1:") {
        let tail = &rest[start..];
        let token = tail.split_whitespace().next()?;
        let url = token.trim_end_matches(|c: char| matches!(c, '"' | '\'' | '.' | ',' | ')' | ']' | ';'));
        if url.contains("/auth?") {
            return Some(url.to_string());
        }
        rest = &tail[1..];
    }
    None
}

fn append_tail(t: &mut String, chunk: &str) {
    t.push_str(chunk);
    if t.len() > 600 {
        let mut drop_to = t.len() - 600;
        while !t.is_char_boundary(drop_to) {
            drop_to += 1;
        }
        t.drain(..drop_to);
    }
}

/// Runs the login and returns Ok once rclone succeeds and a token for `name` is stored in rclone.conf.
pub fn authorize(name: &str, on_url: impl Fn(String) + Send + 'static, cancel: &AtomicBool) -> Result<(), String> {
    if !conf::valid_name(name) {
        return Err("nieprawidłowa nazwa konta".into());
    }
    let mut child = Command::new("rclone")
        .args(["config", "reconnect", &format!("{name}:")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("nie można uruchomić rclone: {e}"))?;
    let stdin = Arc::new(Mutex::new(child.stdin.take()));
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();

    let answer = stdin.clone();
    thread::spawn(move || {
        let (mut seen, mut buf, mut answered) = (String::new(), [0u8; 512], 0);
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 {
                break;
            }
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            if is_prompt(&seen) && answered < 20 {
                answered += 1;
                seen.clear();
                if let Some(w) = answer.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                    let _ = w.write_all(b"\n");
                }
            }
        }
    });

    let tail = Arc::new(Mutex::new(String::new()));
    let tail_w = tail.clone();
    let stderr_handle = thread::spawn(move || {
        let mut text = String::new();
        let mut buf = [0u8; 1024];
        while let Ok(n) = stderr.read(&mut buf) {
            if n == 0 {
                break;
            }
            text.push_str(&String::from_utf8_lossy(&buf[..n]));
            if let Some(i) = text.rfind('\n') {
                let keep = text.split_off(i + 1);
                for line in text.lines() {
                    if let Some(url) = find_auth_url(line) {
                        on_url(url);
                    }
                }
                let mut t = tail_w.lock().unwrap_or_else(|e| e.into_inner());
                append_tail(&mut t, &text);
                text = keep;
            }
        }
        if !text.is_empty() {
            if let Some(url) = find_auth_url(&text) {
                on_url(url);
            }
            let mut t = tail_w.lock().unwrap_or_else(|e| e.into_inner());
            append_tail(&mut t, &text);
        }
    });

    let status = loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("anulowano".into());
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => thread::sleep(Duration::from_millis(200)),
            Err(e) => return Err(e.to_string()),
        }
    };
    let _ = stderr_handle.join();
    if status.success() && conf::has_token(&conf::read(), name) {
        Ok(())
    } else {
        let t = tail.lock().unwrap_or_else(|e| e.into_inner()).trim().to_string();
        Err(format!("logowanie nie powiodło się ({status}). {t}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_prompts_and_urls() {
        assert!(is_prompt("Use web browser?\ny/n> "));
        assert!(!is_prompt("Waiting for code...\n"));
        let l = "2026/12/21 00:26:10 NOTICE: If your browser doesn't open automatically go to the following link: http://127.0.0.1:53682/auth?state=abc";
        assert_eq!(find_auth_url(l).as_deref(), Some("http://127.0.0.1:53682/auth?state=abc"));
        let redirect_notice = r#"NOTICE: Make sure your Redirect URL is set to "http://127.0.0.1:53682/" in your custom config."#;
        assert_eq!(find_auth_url(redirect_notice), None);
        let quoted = r#"open "http://127.0.0.1:53682/auth?state=xyz"."#;
        assert_eq!(find_auth_url(quoted).as_deref(), Some("http://127.0.0.1:53682/auth?state=xyz"));
        assert_eq!(find_auth_url("nothing here"), None);
    }

    #[test]
    fn append_tail_handles_multibyte_utf8_without_panicking() {
        let mut tail = String::new();
        // Repeat a 2-byte Polish char across every possible byte boundary past 600 bytes.
        for _ in 0..50 {
            append_tail(&mut tail, "zażółć gęślą jaźń ");
        }
        assert!(tail.len() <= 600);
        assert!(tail.ends_with("jaźń "));
    }
}
