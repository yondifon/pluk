//! A relay between `ssh` and the key agent.
//!
//! 1Password holds a sign request from an app that is not in front, and a held
//! request stays held even after the app comes forward. The relay sees the
//! hold, brings Pluk forward and sends the same request again on a new
//! connection, while `ssh` keeps its session open and waits. An agent that
//! already approved Pluk signs at once, and Pluk stays in the background.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

/// `SSH_AGENTC_SIGN_REQUEST` in the agent protocol.
const SIGN_REQUEST: u8 = 13;
/// An agent that approved Pluk signs well within this.
const SIGN_GRACE: Duration = Duration::from_millis(1_500);
const FOREGROUND_SETTLE: Duration = Duration::from_millis(300);
/// Agent messages are small. A larger length means a broken stream.
const MAX_MESSAGE_LEN: usize = 256 * 1024;

/// Listens while one `ssh` start runs. Dropping it stops new connections.
pub(crate) struct AgentRelay {
    path: PathBuf,
    accept: tokio::task::JoinHandle<()>,
}

impl AgentRelay {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for AgentRelay {
    fn drop(&mut self) {
        self.accept.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(crate) fn start(agent_socket: String) -> std::io::Result<AgentRelay> {
    start_in(&crate::openssh::control_dir(), agent_socket)
}

fn start_in(dir: &Path, agent_socket: String) -> std::io::Result<AgentRelay> {
    use std::os::unix::fs::PermissionsExt;

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = dir.join(format!(
        "agent-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let accept = tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            tokio::spawn(relay(client, agent_socket.clone()));
        }
    });
    Ok(AgentRelay { path, accept })
}

async fn relay(mut client: UnixStream, agent_socket: String) {
    let Ok(mut agent) = UnixStream::connect(&agent_socket).await else {
        return;
    };
    while let Ok(Some(request)) = read_message(&mut client).await {
        let mut foreground = None;
        let reply = if request.get(4) == Some(&SIGN_REQUEST) {
            agent.write_all(&request).await.ok();
            match tokio::time::timeout(SIGN_GRACE, read_message(&mut agent)).await {
                Ok(reply) => reply,
                Err(_) => {
                    // Closing the held connection drops the request in 1Password.
                    let Ok(fresh) = UnixStream::connect(&agent_socket).await else {
                        return;
                    };
                    agent = fresh;
                    foreground = crate::pending::hold_foreground();
                    if foreground.is_some() {
                        tokio::time::sleep(FOREGROUND_SETTLE).await;
                    }
                    exchange(&mut agent, &request).await
                }
            }
        } else {
            exchange(&mut agent, &request).await
        };
        let Ok(Some(reply)) = reply else {
            return;
        };
        if client.write_all(&reply).await.is_err() {
            return;
        }
        drop(foreground);
    }
}

async fn exchange(agent: &mut UnixStream, request: &[u8]) -> std::io::Result<Option<Vec<u8>>> {
    agent.write_all(request).await?;
    read_message(agent).await
}

/// One length-prefixed agent message, prefix included. `None` at a clean end.
async fn read_message(stream: &mut UnixStream) -> std::io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match stream.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let body_len = u32::from_be_bytes(len) as usize;
    if body_len > MAX_MESSAGE_LEN {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "agent message too long",
        ));
    }
    let mut message = Vec::with_capacity(4 + body_len);
    message.extend_from_slice(&len);
    message.resize(4 + body_len, 0);
    stream.read_exact(&mut message[4..]).await?;
    Ok(Some(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    const IDENTITIES_REQUEST: u8 = 11;

    fn message(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut m = ((body.len() + 1) as u32).to_be_bytes().to_vec();
        m.push(kind);
        m.extend_from_slice(body);
        m
    }

    /// Answers every request with its own body reversed. Holds sign requests
    /// on the first connection when `hold_first` is set, as 1Password does
    /// for an app that is not in front.
    fn fake_agent(path: PathBuf, hold_first: bool) -> Arc<AtomicUsize> {
        let connections = Arc::new(AtomicUsize::new(0));
        let seen = connections.clone();
        let listener = UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            while let Ok((mut conn, _)) = listener.accept().await {
                let nth = seen.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    while let Ok(Some(req)) = read_message(&mut conn).await {
                        if hold_first && nth == 0 && req[4] == SIGN_REQUEST {
                            std::future::pending::<()>().await;
                        }
                        let mut body = req[5..].to_vec();
                        body.reverse();
                        conn.write_all(&message(req[4] + 1, &body)).await.unwrap();
                    }
                });
            }
        });
        connections
    }

    async fn ask(relay: &AgentRelay, kind: u8, body: &[u8]) -> Vec<u8> {
        let mut client = UnixStream::connect(relay.path()).await.unwrap();
        client.write_all(&message(kind, body)).await.unwrap();
        read_message(&mut client).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn held_sign_is_sent_again_with_pluk_in_front() {
        let dir = tempfile::tempdir().unwrap();
        let forwards = Arc::new(AtomicUsize::new(0));
        let counted = forwards.clone();
        crate::pending::set_sign_in_hook(Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::new(())
        }));

        let approved = dir.path().join("approved");
        fake_agent(approved.clone(), false);
        let relay = start_in(dir.path(), approved.display().to_string()).unwrap();
        assert_eq!(
            ask(&relay, IDENTITIES_REQUEST, b"ab").await,
            message(12, b"ba")
        );
        assert_eq!(ask(&relay, SIGN_REQUEST, b"xy").await, message(14, b"yx"));
        assert_eq!(
            forwards.load(Ordering::SeqCst),
            0,
            "an approved sign keeps Pluk in the background"
        );

        let holding = dir.path().join("holding");
        let connections = fake_agent(holding.clone(), true);
        let relay = start_in(dir.path(), holding.display().to_string()).unwrap();
        assert_eq!(ask(&relay, SIGN_REQUEST, b"xy").await, message(14, b"yx"));
        assert_eq!(forwards.load(Ordering::SeqCst), 1);
        assert_eq!(
            connections.load(Ordering::SeqCst),
            2,
            "the retry uses a new connection"
        );
    }
}
