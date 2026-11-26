//! Choosing the daemon's local listening endpoint.
//!
//! Unix binds a socket file; Windows has no socket files, so the same
//! `--socket` value is used only as an installation identity and the transport
//! hashes it into a named pipe. Both cases stay in one function so `main` and
//! `server::run` cannot disagree about which one they mean.

use std::path::Path;

use anyhow::Result;
use eix_core::Endpoint;

/// True for a value that names a Windows pipe rather than a filesystem path.
///
/// A Unix caller cannot open a pipe, so this is rejected by name instead of
/// being created as a file literally called `\\.\pipe\...`.
pub fn is_pipe_name(value: &Path) -> bool {
    let text = value.to_string_lossy();
    text.starts_with(r"\\.\pipe\") || text.starts_with(r"\\?\pipe\")
}

/// The local endpoint for `socket`.
///
/// `--socket` keeps its meaning on both platforms: the value identifies this
/// installation. On Unix it *is* the socket path; on Windows it only seeds the
/// pipe name, which the transport hashes.
pub fn local_endpoint(socket: &Path) -> Result<Endpoint> {
    #[cfg(not(windows))]
    if is_pipe_name(socket) {
        anyhow::bail!(
            "{} names a Windows named pipe, which this build cannot listen on; \
             pass a Unix socket path, or unset --socket for the default",
            socket.display()
        );
    }
    Ok(Endpoint::new(socket.to_path_buf(), None, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_path_becomes_the_platforms_local_endpoint() {
        let path = Path::new("/run/user/1000/eix.sock");
        let endpoint = local_endpoint(path).expect("a path is valid everywhere");
        #[cfg(unix)]
        assert_eq!(endpoint, Endpoint::Unix(path.to_path_buf()));
        #[cfg(windows)]
        assert!(endpoint.is_pipe(), "{endpoint:?}");
    }

    #[test]
    fn only_pipe_shaped_values_are_recognised() {
        assert!(is_pipe_name(Path::new(r"\\.\pipe\eix-deadbeef")));
        assert!(is_pipe_name(Path::new(r"\\?\pipe\eix-deadbeef")));
        assert!(!is_pipe_name(Path::new("/run/user/1000/eix.sock")));
        assert!(!is_pipe_name(Path::new(r"C:\data\eix.pipe")));
    }

    /// A Unix daemon must say why it cannot honour a pipe, not create a file
    /// with a literal backslash name.
    #[cfg(not(windows))]
    #[test]
    fn a_pipe_endpoint_is_refused_on_unix_with_a_reason() {
        let error = local_endpoint(Path::new(r"\\.\pipe\eix-deadbeef"))
            .expect_err("a pipe cannot be bound on Unix")
            .to_string();
        assert!(error.contains("named pipe"), "{error}");
        assert!(error.contains("Unix socket path"), "{error}");
    }
}
