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

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

/// Upper bound on one request line. Requests carry a path and a few short
/// parameters, so this is generous; the bound is applied while reading (see
/// `read_request`), not after the whole line is already in memory.
pub const MAX_REQUEST: u64 = 8192;
/// Replies (status dumps included) get more room than requests.
pub const MAX_REPLY: u64 = 64 * 1024;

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

/// Bind `path` with a owner-only umask for the duration of the call.
///
/// `umask` is process-global; this daemon is single-threaded at startup and
/// the previous mask is restored immediately, so nothing else observes it.
fn bind_socket(path: &std::path::Path) -> std::io::Result<UnixListener> {
    // SAFETY: `umask` takes any mode value; restoring the old mask is exact.
    let previous = unsafe { libc::umask(0o077) };
    let result = UnixListener::bind(path);
    // SAFETY: as above.
    unsafe { libc::umask(previous) };
    result
}

pub struct IpcListener {
    listener: UnixListener,
    path: PathBuf,
}

impl IpcListener {
    /// Take the socket for this session, failing if another daemon already owns it.
    ///
    /// The socket is created `0600` (owner-only): the umask is tightened around
    /// the bind so there is no window where another local user could talk to
    /// the daemon, and the mode is set explicitly afterwards as well.
    ///
    /// Stale-socket recovery: if the first bind reports the path taken, probe
    /// it — a live listener answers and we refuse to start; a dead path is
    /// removed and the bind retried exactly once, so a competing daemon that
    /// won the race in between yields "already running", never a stolen path.
    pub fn bind() -> Result<IpcListener, String> {
        let path = socket_path()?;
        let listener = match bind_socket(&path) {
            Ok(listener) => listener,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                if UnixStream::connect(&path).is_ok() {
                    return Err(format!(
                        "another welp daemon is already running ({})",
                        path.display()
                    ));
                }
                let _ = std::fs::remove_file(&path);
                bind_socket(&path).map_err(|e| {
                    if UnixStream::connect(&path).is_ok() {
                        format!(
                            "another welp daemon is already running ({})",
                            path.display()
                        )
                    } else {
                        format!("cannot bind {}: {e}", path.display())
                    }
                })?
            }
            Err(e) => return Err(format!("cannot bind {}: {e}", path.display())),
        };
        // Belt and braces: the umask should already have produced 0600.
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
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
    // Bound the read itself, not just the result: `take` stops the kernel
    // buffering unbounded input before the length check ever runs.
    let mut reader = BufReader::new(stream.take(MAX_REQUEST + 1));
    reader.read_line(&mut line).ok()?;
    if line.len() as u64 > MAX_REQUEST {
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
    let mut reader = BufReader::new(stream.take(MAX_REPLY + 1));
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
    fn oversized_request_line_is_rejected_without_buffering_it_all() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            let _ = client.write_all(&vec![b'a'; 200_000]);
        });
        assert!(read_request(&server).is_none());
        drop(writer.join());
    }

    #[test]
    fn bind_is_owner_only_takes_stale_and_refuses_live() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("welp-ipc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
        std::env::set_var("WAYLAND_DISPLAY", "welp-test-display");

        // A stale socket file (nobody listening) is taken over.
        let path = socket_path().unwrap();
        std::fs::write(&path, b"").unwrap();
        let listener = IpcListener::bind().unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "socket must be owner-only");

        // A second bind while the first lives is refused, not stolen.
        assert!(IpcListener::bind().is_err());

        drop(listener);
        std::env::remove_var("XDG_RUNTIME_DIR");
        std::env::remove_var("WAYLAND_DISPLAY");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_survives_a_daemon_style_reply() {
        // The client trims the trailing newline, the daemon adds it.
        let req = Request::parse("set path=/tmp/a.png output=DP-1").unwrap();
        assert_eq!(req.all("output").len(), 1);
    }
}
