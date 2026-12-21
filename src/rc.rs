//! Minimal client for rclone's remote-control API over the per-account unix socket.
//! The socket lives in $XDG_RUNTIME_DIR (mode 0700), so no auth and no TCP port are needed.

use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn socket_path(account: &str) -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let uid = std::fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(0);
            PathBuf::from(format!("/run/user/{uid}"))
        });
    dir.join(format!("rclone-gdrive-{account}.sock"))
}

pub fn call(sock: &Path, method: &str, params: &Value) -> io::Result<Value> {
    let mut s = UnixStream::connect(sock)?;
    s.set_read_timeout(Some(Duration::from_secs(3)))?;
    s.set_write_timeout(Some(Duration::from_secs(3)))?;
    let body = params.to_string();
    // HTTP/1.0 so the server closes the connection after the reply and we can read to EOF.
    let req = format!(
        "POST /{method} HTTP/1.0\r\nHost: rclone\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes())?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf)?;
    parse_response(&buf)
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

pub fn parse_response(buf: &[u8]) -> io::Result<Value> {
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| bad("incomplete HTTP response"))?;
    let head = String::from_utf8_lossy(&buf[..split]).to_ascii_lowercase();
    let body = &buf[split + 4..];
    let code: u16 = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or_else(|| bad("bad status line"))?;
    let body = if head.contains("transfer-encoding: chunked") { dechunk(body)? } else { body.to_vec() };
    if code != 200 {
        return Err(io::Error::other(format!("rc HTTP {code}: {}", String::from_utf8_lossy(&body).trim())));
    }
    serde_json::from_slice(&body).map_err(|e| bad(e.to_string()))
}

fn dechunk(mut b: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n").ok_or_else(|| bad("bad chunk"))?;
        let size = usize::from_str_radix(String::from_utf8_lossy(&b[..eol]).split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| bad("bad chunk size"))?;
        b = &b[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if b.len().saturating_sub(2) < size || &b[size..size + 2] != b"\r\n" {
            return Err(bad("short or malformed chunk"));
        }
        out.extend_from_slice(&b[..size]);
        b = &b[size + 2..];
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Uploading,
    Queued,
    Downloading,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Transfer {
    pub name: String,
    pub size: u64,
    pub bytes: u64,
    pub kind: Kind,
    /// Seconds until a queued upload starts.
    pub starts_in: Option<u64>,
}

/// Combine `vfs/queue` (pending and running uploads) with `core/stats` (byte progress, and downloads).
/// Fails closed if `vfs/queue` does not contain a `"queue"` array.
pub fn parse_transfers(queue: &Value, stats: &Value) -> io::Result<Vec<Transfer>> {
    let entries = queue.get("queue").and_then(Value::as_array).ok_or_else(|| bad("brak tablicy queue w odpowiedzi vfs/queue"))?;
    let moving = stats["transferring"].as_array().cloned().unwrap_or_default();
    let progress = |name: &str| moving.iter().find(|t| t["name"] == name).and_then(|t| t["bytes"].as_u64()).unwrap_or(0);
    let mut out = Vec::new();
    let mut queued_names = Vec::new();
    for q in entries {
        let name = q["name"].as_str().unwrap_or("?").to_string();
        let uploading = q["uploading"].as_bool().unwrap_or(false);
        let starts_in = if uploading {
            None
        } else {
            let exp = q["expiry"].as_f64().unwrap_or(0.0);
            (exp > 0.0).then(|| exp.ceil() as u64)
        };
        out.push(Transfer {
            size: q["size"].as_u64().unwrap_or(0),
            bytes: if uploading { progress(&name) } else { 0 },
            kind: if uploading { Kind::Uploading } else { Kind::Queued },
            starts_in,
            name: name.clone(),
        });
        queued_names.push(name);
    }
    for t in &moving {
        let name = t["name"].as_str().unwrap_or("?");
        if !queued_names.iter().any(|n| n == name) {
            out.push(Transfer {
                name: name.to_string(),
                size: t["size"].as_u64().unwrap_or(0),
                bytes: t["bytes"].as_u64().unwrap_or(0),
                kind: Kind::Downloading,
                starts_in: None,
            });
        }
    }
    Ok(out)
}

/// Active VFS cache `(data_dir, meta_dir)` from `vfs/stats`, or `None` if disk cache is off.
/// Fails closed if `diskCache` is present without valid non-empty `path` and `pathMeta`.
pub fn parse_cache_dirs(stats: &Value) -> io::Result<Option<(PathBuf, PathBuf)>> {
    let Some(dc) = stats.get("diskCache").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let data = dc.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| bad("brak diskCache.path w vfs/stats"))?;
    let meta = dc.get("pathMeta").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| bad("brak diskCache.pathMeta w vfs/stats"))?;
    Ok(Some((PathBuf::from(data), PathBuf::from(meta))))
}

pub fn fetch_transfers(account: &str) -> io::Result<Vec<Transfer>> {
    let sock = socket_path(account);
    let queue = call(&sock, "vfs/queue", &json!({}))?;
    let stats = call(&sock, "core/stats", &json!({}))?;
    parse_transfers(&queue, &stats)
}

pub fn fetch_cache_dirs(account: &str) -> io::Result<Option<(PathBuf, PathBuf)>> {
    let sock = socket_path(account);
    let stats = call(&sock, "vfs/stats", &json!({}))?;
    parse_cache_dirs(&stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_and_chunked_responses_parse() {
        let plain = b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"queue\": []}";
        assert_eq!(parse_response(plain).unwrap(), json!({"queue": []}));
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{\"a\":\r\n2\r\n1}\r\n0\r\n\r\n";
        assert_eq!(parse_response(chunked).unwrap(), json!({"a": 1}));
    }

    #[test]
    fn error_status_and_garbage_are_errors() {
        let e = parse_response(b"HTTP/1.0 404 Not Found\r\n\r\n{\"error\":\"nope\"}").unwrap_err();
        assert!(e.to_string().contains("404"));
        assert!(parse_response(b"nonsense").is_err());
    }

    #[test]
    fn queue_and_stats_become_transfers() {
        let queue = json!({"queue": [
            {"name": "big.bin", "size": 4000000, "expiry": -3.0, "uploading": true},
            {"name": "docs/a.txt", "size": 6, "expiry": 2.2, "uploading": false},
            {"name": "docs/b.txt", "size": 9, "expiry": -1.5, "uploading": false}
        ]});
        let stats = json!({"transferring": [
            {"name": "big.bin", "bytes": 3076096, "size": 4000000},
            {"name": "movie.mkv", "bytes": 10, "size": 100}
        ]});
        let t = parse_transfers(&queue, &stats).unwrap();
        assert_eq!(t.len(), 4);
        assert_eq!((t[0].kind.clone(), t[0].bytes, t[0].starts_in), (Kind::Uploading, 3076096, None));
        assert_eq!((t[1].kind.clone(), t[1].starts_in), (Kind::Queued, Some(3)));
        assert_eq!((t[2].kind.clone(), t[2].starts_in), (Kind::Queued, None));
        assert_eq!((t[3].name.as_str(), t[3].kind.clone()), ("movie.mkv", Kind::Downloading));
    }

    #[test]
    fn empty_replies_give_no_transfers_and_missing_queue_fails_closed() {
        assert!(parse_transfers(&json!({"queue": []}), &json!({})).unwrap().is_empty());
        assert!(parse_transfers(&json!({}), &json!({})).is_err());
        assert!(parse_transfers(&json!({"queue": null}), &json!({})).is_err());
    }

    #[test]
    fn cache_dirs_parse_or_fail_closed() {
        let stats = json!({"diskCache": {"path": "/c/vfs/acc{h}", "pathMeta": "/c/vfsMeta/acc{h}"}});
        assert_eq!(parse_cache_dirs(&stats).unwrap(), Some((PathBuf::from("/c/vfs/acc{h}"), PathBuf::from("/c/vfsMeta/acc{h}"))));
        assert_eq!(parse_cache_dirs(&json!({})).unwrap(), None);
        assert!(parse_cache_dirs(&json!({"diskCache": {"path": "/c/vfs/acc"}})).is_err());
    }

    #[test]
    fn call_round_trips_over_real_unix_socket() {
        use std::os::unix::net::UnixListener;
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("rc.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            for reply in [
                b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"queue\":[]}".as_slice(),
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n8\r\n{\"ok\":1}\r\n0\r\n\r\n".as_slice(),
                b"HTTP/1.0 500 Internal Server Error\r\n\r\nboom".as_slice(),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 512];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap();
                    assert!(n > 0);
                    req.extend_from_slice(&buf[..n]);
                }
                assert!(String::from_utf8_lossy(&req).starts_with("POST /"));
                stream.write_all(reply).unwrap();
            }
        });
        assert_eq!(call(&sock, "vfs/queue", &json!({})).unwrap(), json!({"queue": []}));
        assert_eq!(call(&sock, "vfs/stats", &json!({})).unwrap(), json!({"ok": 1}));
        assert!(call(&sock, "vfs/queue", &json!({})).unwrap_err().to_string().contains("500"));
        server.join().unwrap();
    }

    #[test]
    fn malformed_chunks_do_not_overflow_or_accept_bad_trailer() {
        let overflow = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nabcd\r\n0\r\n\r\n";
        assert!(parse_response(overflow).is_err());
        let bad_crlf = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}XX0\r\n\r\n";
        assert!(parse_response(bad_crlf).is_err());
    }
}
