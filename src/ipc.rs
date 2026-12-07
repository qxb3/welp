//! Tiny line-based IPC over a Unix socket in `$XDG_RUNTIME_DIR`.
//!
//! One request per connection, one response line back:
//!
//! ```text
//! set path=%2Fhome%2Fme%2Fwall.png transition=circle duration=600 plane=desktop origin=cursor output=DP-1
//! ok painting DP-1
//! ```
//!
//! Values are percent-encoded so paths with spaces or newlines are safe.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub command: String,
    pub params: Vec<(String, String)>,
}

impl Request {
    pub fn parse(line: &str) -> Option<Request> {
        let mut tokens = line.split_whitespace();
        let command = tokens.next()?.to_ascii_lowercase();
        let mut params = Vec::new();
        for token in tokens {
            let (key, value) = match token.split_once('=') {
                Some((k, v)) => (k.to_ascii_lowercase(), decode(v)?),
                None => continue,
            };
            params.push((key, value));
        }
        Some(Request { command, params })
    }

    pub fn param(&self, key: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn all(&self, key: &str) -> Vec<&str> {
        self.params
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

pub fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = value.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `$XDG_RUNTIME_DIR/welp-<display>.sock`
pub fn socket_path() -> Result<PathBuf, String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| "XDG_RUNTIME_DIR is not set".to_string())?;
    let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
    let safe: String = display
        .chars()
        .map(|c| if c == '/' || c == ':' { '_' } else { c })
        .collect();
    Ok(runtime.join(format!("welp-{safe}.sock")))
}

pub struct IpcListener {
    listener: UnixListener,
    path: PathBuf,
}

impl IpcListener {
    /// Take the socket for this session, failing if another daemon already owns it.
    pub fn bind() -> Result<IpcListener, String> {
        let path = socket_path()?;
        if path.exists() {
            // A live listener answers; a stale socket file does not.
            match UnixStream::connect(&path) {
                Ok(_) => {
                    return Err(format!(
                        "another welp daemon is already running ({})",
                        path.display()
                    ))
                }
                Err(_) => {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        let listener = UnixListener::bind(&path)
            .map_err(|e| format!("cannot bind {}: {e}", path.display()))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("cannot configure listening socket: {e}"))?;
        Ok(IpcListener { listener, path })
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Raw fd for `poll(2)`.
    pub fn raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.listener.as_raw_fd()
    }

    /// Accept every pending connection without blocking.
    pub fn accept_ready(&self) -> Vec<UnixStream> {
        let mut out = Vec::new();
        while let Ok((stream, _)) = self.listener.accept() {
            out.push(stream);
        }
        out
    }
}

impl Drop for IpcListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub fn read_request(stream: &UnixStream) -> Option<Request> {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut line).ok()?;
    if line.len() > 8192 {
        return None;
    }
    Request::parse(&line)
}

pub fn respond(stream: &mut UnixStream, body: &str) {
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.write_all(b"\n");
    let _ = stream.flush();
}

/// Client side: send one request line and return the daemon's reply.
pub fn call(line: &str) -> Result<String, String> {
    let path = socket_path()?;
    let mut stream = UnixStream::connect(&path).map_err(|e| {
        format!(
            "cannot reach a welp daemon at {} ({e}); start one with `welp daemon`",
            path.display()
        )
    })?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    stream
        .write_all(format!("{line}\n").as_bytes())
        .map_err(|e| format!("cannot send request: {e}"))?;
    stream.flush().ok();
    let mut reply = String::new();
    let mut reader = BufReader::new(stream);
    reader
        .read_line(&mut reply)
        .map_err(|e| format!("cannot read reply: {e}"))?;
    Ok(reply.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_set_with_params() {
        let req = Request::parse("set path=/tmp/a.png transition=wipe duration=600").unwrap();
        assert_eq!(req.command, "set");
        assert_eq!(req.param("path"), Some("/tmp/a.png"));
        assert_eq!(req.param("transition"), Some("wipe"));
        assert_eq!(req.param("duration"), Some("600"));
        assert_eq!(req.param("missing"), None);
    }

    #[test]
    fn repeated_params_are_kept() {
        let req = Request::parse("set path=/tmp/a.png output=DP-1 output=HDMI-A-1").unwrap();
        assert_eq!(req.all("output"), vec!["DP-1", "HDMI-A-1"]);
    }

    #[test]
    fn command_is_case_insensitive() {
        assert_eq!(Request::parse("PING").unwrap().command, "ping");
    }

    #[test]
    fn empty_or_garbage_lines_are_rejected() {
        assert!(Request::parse("").is_none());
        assert!(Request::parse("   ").is_none());
    }

    #[test]
    fn paths_with_spaces_round_trip() {
        let path = "/home/me/My Wallpapers/city at night.png";
        let encoded = encode(path);
        assert!(!encoded.contains(' '), "encoded value still holds a space: {encoded}");
        let line = format!("set path={encoded}");
        let req = Request::parse(&line).unwrap();
        assert_eq!(req.param("path"), Some(path));
    }

    #[test]
    fn encoding_escapes_percent_and_newlines() {
        assert_eq!(encode("a%b"), "a%25b");
        assert_eq!(encode("a\nb"), "a%0Ab");
        assert_eq!(decode("a%0Ab"), Some("a\nb".to_string()));
        assert_eq!(decode("%ZZ"), None);
        assert_eq!(decode("%4"), None);
    }

    #[test]
    fn all_bytes_round_trip() {
        let sample = "ünïcode ✓ /tmp/x.png\t=\"quoted\"";
        assert_eq!(decode(&encode(sample)).as_deref(), Some(sample));
    }

    #[test]
    fn request_survives_a_daemon_style_reply() {
        // The client trims the trailing newline, the daemon adds it.
        let req = Request::parse("set path=/tmp/a.png output=DP-1").unwrap();
        assert_eq!(req.all("output").len(), 1);
    }
}
