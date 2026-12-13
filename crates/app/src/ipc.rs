//! Single-instance handoff: a launch from the terminal passes its paths to the instance that is
//! already running, over a Unix socket in the config directory, and exits.

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use vinner_core::default_config_dir;

const SOCKET_FILE_NAME: &str = "instance.sock";
const FORWARD_TIMEOUT: Duration = Duration::from_secs(5);

/// Paths to open in the running instance; empty just brings it to the front.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OpenRequest {
    pub paths: Vec<PathBuf>,
}

fn socket_path() -> Option<PathBuf> {
    default_config_dir().map(|dir| dir.join(SOCKET_FILE_NAME))
}

/// Hands `request` to a running instance. Returns false if no instance is listening.
pub fn forward(request: &OpenRequest) -> bool {
    let Some(path) = socket_path() else {
        return false;
    };
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(FORWARD_TIMEOUT));
    let _ = stream.set_write_timeout(Some(FORWARD_TIMEOUT));
    let Ok(mut line) = serde_json::to_string(request) else {
        return false;
    };
    line.push('\n');
    if stream.write_all(line.as_bytes()).is_err() {
        return false;
    }
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).is_ok() && reply.trim() == "ok"
}

/// Accepts requests from later launches on a background thread and passes each one to
/// `requests`. Call only after [`forward`] found no running instance, since this replaces
/// the socket file (a crashed instance leaves one behind that refuses connections).
pub fn listen(requests: async_channel::Sender<OpenRequest>) {
    let Some(path) = socket_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(err) => {
            tracing::warn!(error = %err, path = %path.display(), "failed to listen for launches");
            return;
        }
    };
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    let spawned = thread::Builder::new()
        .name("vinner-instance".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                serve(stream, &requests);
            }
        });
    if let Err(err) = spawned {
        tracing::warn!(error = %err, "failed to start the launch listener");
    }
}

fn serve(stream: UnixStream, requests: &async_channel::Sender<OpenRequest>) {
    let _ = stream.set_read_timeout(Some(FORWARD_TIMEOUT));
    let mut line = String::new();
    if BufReader::new(&stream).read_line(&mut line).is_err() {
        return;
    }
    let accepted = serde_json::from_str::<OpenRequest>(&line)
        .ok()
        .is_some_and(|request| requests.send_blocking(request).is_ok());
    let _ = (&stream).write_all(if accepted { b"ok\n" } else { b"err\n" });
}

/// Removes the socket so later launches start their own instance.
pub fn stop_listening() {
    if let Some(path) = socket_path() {
        let _ = fs::remove_file(path);
    }
}

/// Path of a `file://` URL from the platform's open-documents event.
pub fn path_from_file_url(url: &str) -> Option<PathBuf> {
    let encoded = url.strip_prefix("file://")?;
    let encoded = encoded.strip_prefix("localhost").unwrap_or(encoded);
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = bytes
                .get(i + 1..i + 3)
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            decoded.push(byte);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    let path = PathBuf::from(String::from_utf8(decoded).ok()?);
    path.is_absolute().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::{OpenRequest, path_from_file_url};
    use std::path::PathBuf;

    #[test]
    fn decodes_file_urls() {
        assert_eq!(
            path_from_file_url("file:///Users/me/My%20Notes/%E4%B8%AD%E6%96%87.txt"),
            Some(PathBuf::from("/Users/me/My Notes/中文.txt"))
        );
        assert_eq!(
            path_from_file_url("file://localhost/tmp/a.txt"),
            Some(PathBuf::from("/tmp/a.txt"))
        );
        assert_eq!(path_from_file_url("https://example.com"), None);
    }

    #[test]
    fn request_round_trips_as_one_json_line() {
        let request = OpenRequest {
            paths: vec![PathBuf::from("/tmp/a b.txt")],
        };
        let line = serde_json::to_string(&request).unwrap();
        assert!(!line.contains('\n'));
        assert_eq!(serde_json::from_str::<OpenRequest>(&line).unwrap(), request);
    }
}
