//! The `/tmp/.X11-unix/X<n>` sockets Claude Desktop connects to.
//!
//! Raw key events travel through these, so only the user running quick-land may connect.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tokio::net::{UnixListener, UnixStream};
use tracing::warn;

const DIR: &str = "/tmp/.X11-unix";

pub struct DisplaySocket {
    pub display_num: u32,
    path: PathBuf,
    listener: UnixListener,
}

impl DisplaySocket {
    /// Binds `preferred`, or the first free display from :42 up. `upstream` is never touched.
    pub fn bind(preferred: Option<u32>, upstream: Option<&Path>) -> Result<Self> {
        Self::bind_in(Path::new(DIR), preferred, upstream)
    }

    fn bind_in(dir: &Path, preferred: Option<u32>, upstream: Option<&Path>) -> Result<Self> {
        std::fs::create_dir_all(dir).ok();
        let range = preferred.map_or(42..=199, |d| d..=d);
        for display_num in range {
            let path = dir.join(format!("X{display_num}"));
            if upstream == Some(path.as_path()) {
                continue;
            }
            if path.exists() {
                if std::os::unix::net::UnixStream::connect(&path).is_ok() {
                    continue;
                }
                // Nobody is listening, so it was left behind by a server that died
                let _ = std::fs::remove_file(&path);
            }
            if let Ok(listener) = UnixListener::bind(&path) {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                    .with_context(|| format!("could not restrict {}", path.display()))?;
                return Ok(Self {
                    display_num,
                    path,
                    listener,
                });
            }
        }
        bail!(
            "could not bind a free X11 display socket in {}",
            dir.display()
        )
    }

    /// Next connection from this user. Anyone else is turned away.
    pub async fn accept(&self) -> Result<UnixStream> {
        // SAFETY: geteuid has no preconditions and cannot fail
        let own_uid = unsafe { libc::geteuid() };
        loop {
            let (stream, _) = self.listener.accept().await.context("X11 accept failed")?;
            match stream.peer_cred() {
                Ok(cred) if cred.uid() == own_uid => return Ok(stream),
                Ok(cred) => warn!(uid = cred.uid(), "refused an X11 client from another user"),
                Err(e) => warn!(error = %e, "refused an X11 client with unknown credentials"),
            }
        }
    }
}

impl Drop for DisplaySocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn socket_is_private_and_cleaned_up() {
        let dir = std::env::temp_dir().join(format!("quick-land-test-{}", std::process::id()));
        let socket = DisplaySocket::bind_in(&dir, None, Some(&dir.join("X42"))).unwrap();
        assert_eq!(
            socket.display_num, 43,
            "the upstream display must be skipped"
        );

        let path = dir.join("X43");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let (client, server) = tokio::join!(UnixStream::connect(&path), socket.accept());
        client.unwrap();
        server.unwrap();

        drop(socket);
        assert!(!path.exists());
        std::fs::remove_dir(&dir).unwrap();
    }
}
