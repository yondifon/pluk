//! OpenSSH ControlMaster transport.
//!
//! Mirrors `pluk/src/db/ssh.ts` OpenSSH path: agent and passphrase-less key
//! tunnels go through the system `ssh` binary with `ControlMaster=auto` and
//! `ControlPersist` set to [`CONTROL_PERSIST`], forwards added/removed with
//! `ssh -O forward/cancel`, master polled every 30s.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::process::Command;

use crate::config::{SshConfigEntry, expand_home, parse_ssh_config};
use crate::pending::{
    APPROVAL_NOTICE_AFTER_MS, announce_approval_wait, is_ssh_agent_retryable_error,
    is_ssh_fatal_error, is_ssh_retryable_error,
};

pub const HANDSHAKE_TIMEOUT_MS: u64 = 180_000;
/// How long a master stays up after its last use.
/// A new master means a new key approval, so one should cover a working session.
pub const CONTROL_PERSIST: &str = "4h";
pub const CONTROL_CMD_TIMEOUT_MS: u64 = 10_000;
pub const MASTER_POLL_MS: u64 = 30_000;
pub const READINESS_TIMEOUT_MS: u64 = 15_000;
pub const CONNECT_RETRY_DELAYS_MS: &[u64] = &[2_000, 4_000, 8_000];
/// 1Password drops a sign request nobody answers after 60 seconds. An agent
/// failure after this long means a person saw the prompt and did not approve,
/// so another attempt would only take focus from them again.
const PROMPT_UNANSWERED: Duration = Duration::from_secs(50);

/// Template uses `%C` hash token so the full path stays under the 104-byte
/// `sun_path` limit (see `pluk_core::platform::ssh_control_dir`).
pub fn control_path() -> String {
    // Use platform ssh_control_dir + "/cm-%C" — the %C is expanded by ssh itself.
    let dir = pluk_core::platform::ssh_control_dir();
    format!("{}/cm-%C", dir.display())
}

pub fn control_dir() -> PathBuf {
    pluk_core::platform::ssh_control_dir()
}

#[derive(Debug, Clone)]
pub struct SshTunnelConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth_type: String, // "agent" | "key" | "password"
    pub key_path: Option<String>,
    pub passphrase: Option<String>,
    pub remote_host: String,
    pub remote_port: u16,
    /// Local port to listen on. `None` picks a free one.
    pub local_port: Option<u16>,
    /// Integration name shown when the connect needs the user to approve a key.
    /// `None` connects without telling anyone.
    pub label: Option<String>,
}

/// Tells the user once per connect, however many attempts it takes.
struct ApprovalNotice<'a> {
    label: Option<&'a str>,
    announced: AtomicBool,
}

impl ApprovalNotice<'_> {
    async fn after_wait(&self, agent: Option<&str>) {
        tokio::time::sleep(Duration::from_millis(APPROVAL_NOTICE_AFTER_MS)).await;
        if let Some(label) = self.label
            && !self.announced.swap(true, Ordering::SeqCst)
        {
            announce_approval_wait(label, agent);
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("{0}")]
    Tunnel(String),
    #[error("agent unreachable: {0}")]
    AgentUnreachable(String),
    #[error("timeout: {0}")]
    Timeout(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl SshError {
    pub fn is_auth(&self) -> bool {
        match self {
            Self::Tunnel(msg) => is_ssh_fatal_error(msg),
            _ => false,
        }
    }

    /// A failure no retry can fix. ssh always ends an agent signing failure
    /// with "Permission denied (publickey)", so an agent error that clears on
    /// its own (1Password locked, or its approval not shown yet) must not be
    /// read as a wrong key.
    fn is_final(&self) -> bool {
        self.is_auth() && !self.is_agent_retryable()
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            Self::AgentUnreachable(_) | Self::Timeout(_) => true,
            Self::Tunnel(msg) => is_ssh_retryable_error(msg),
            Self::Io(_) => true,
        }
    }

    fn is_agent_retryable(&self) -> bool {
        matches!(self, Self::AgentUnreachable(_))
            || matches!(self, Self::Tunnel(msg) if is_ssh_agent_retryable_error(msg))
    }
}

fn exhausted_error(attempts: u32, elapsed: Duration, last: &SshError) -> SshError {
    let seconds = elapsed.as_secs();
    let reason = if last.is_agent_retryable() {
        format!("1Password is locked / not running, or its approval timed out: {last}")
    } else {
        format!("last error: {last}")
    };
    SshError::Tunnel(format!(
        "SSH connection failed after {attempts} attempts over {seconds}s; gave up after the bounded retry window ({reason})."
    ))
}

fn unanswered_error(agent: Option<&str>) -> SshError {
    let agent = agent.unwrap_or("your key agent");
    SshError::Tunnel(format!(
        "Nobody approved the SSH sign-in in {agent} before it timed out. Retry when someone can approve it."
    ))
}

/// The args that identify one master: they feed `%C`, so every command that has
/// to find the same socket must pass them.
fn master_target(
    config: &SshTunnelConfig,
    ssh_config: &SshConfigEntry,
    username: &str,
) -> Vec<String> {
    let mut args = vec!["-o".to_string(), format!("ControlPath={}", control_path())];
    if !username.is_empty() {
        args.push("-l".to_string());
        args.push(username.to_string());
    }
    let port = ssh_config.port.unwrap_or(config.port);
    args.push("-p".to_string());
    args.push(port.to_string());
    args
}

type MasterLock = std::sync::Arc<tokio::sync::Mutex<()>>;

static MASTER_STARTS: OnceLock<std::sync::Mutex<HashMap<String, MasterLock>>> = OnceLock::new();

/// One lock per master, so only one `ssh` at a time asks the agent to sign for
/// it. A second request while 1Password is showing its prompt fails outright.
fn master_start_lock(key: &str) -> MasterLock {
    let mut map = MASTER_STARTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.entry(key.to_string()).or_default().clone()
}

async fn run_ssh_command(args: &[String], timeout_ms: u64) -> (i32, String) {
    let mut cmd = Command::new("ssh");
    cmd.kill_on_drop(true).args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .envs(pluk_core::proxy::system_proxy_env());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (1, e.to_string()),
    };

    let stderr_handle = child.stderr.take();
    let wait_fut = child.wait();

    let result = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
        let stderr_bytes = if let Some(mut stderr) = stderr_handle {
            use tokio::io::AsyncReadExt;
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf).await;
            buf
        } else {
            Vec::new()
        };
        let status = wait_fut.await;
        (status, stderr_bytes)
    })
    .await;

    match result {
        Ok((status_res, stderr_bytes)) => {
            let code = match status_res {
                Ok(s) => s.code().unwrap_or(1),
                Err(e) => return (1, e.to_string()),
            };
            let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
            let filtered = stderr
                .lines()
                .filter(|l| !l.is_empty() && !l.to_ascii_lowercase().contains("closed by unknown"))
                .collect::<Vec<_>>()
                .join("\n");
            (code, filtered)
        }
        Err(_) => {
            let _ = child.kill().await;
            (1, "ssh command timed out".into())
        }
    }
}

/// How a master starts: in the background, shared, and kept after its last use.
/// Keepalive values in the host's own ssh config win over Pluk's, so a
/// longer setting there keeps the master through sleep and short network drops.
fn master_options(host_sets_keepalive: bool) -> Vec<String> {
    let mut options = [
        "-N",
        "-f",
        "-o",
        "ControlMaster=auto",
        "-o",
        &format!("ControlPersist={CONTROL_PERSIST}"),
    ]
    .map(str::to_string)
    .to_vec();
    if !host_sets_keepalive {
        options.extend(
            ["-o", "ServerAliveInterval=10", "-o", "ServerAliveCountMax=2"].map(str::to_string),
        );
    }
    options
}

async fn ensure_master(
    config: &SshTunnelConfig,
    target: &[String],
    timeout_ms: u64,
    notice: &ApprovalNotice<'_>,
) -> Result<(), SshError> {
    let key = format!("{} {}", target.join(" "), config.host);

    // Callers queued behind a start find its master already up at the check below.
    let start_lock = master_start_lock(&key);
    let _start = tokio::time::timeout(Duration::from_millis(timeout_ms), start_lock.lock())
        .await
        .map_err(|_| {
            SshError::Timeout("another SSH connection to this host is still starting".into())
        })?;

    // Ensure control dir exists
    let _ = tokio::fs::create_dir_all(control_dir()).await;

    // Check if already up
    let check_args: Vec<String> = {
        let mut a = vec!["-O".to_string(), "check".to_string()];
        a.extend_from_slice(target);
        a.push(config.host.clone());
        a
    };
    let control_timeout = CONTROL_CMD_TIMEOUT_MS.min(timeout_ms);
    let (code, _) = run_ssh_command(&check_args, control_timeout).await;
    if code == 0 {
        return Ok(());
    }

    let host_config = parse_ssh_config(&config.host);
    let mut args = master_options(host_config.sets_keepalive);
    args.extend_from_slice(target);

    if config.auth_type == "key"
        && let Some(ref kp) = config.key_path
    {
        args.push("-i".to_string());
        args.push(expand_home(kp));
        args.push("-o".to_string());
        args.push("IdentitiesOnly=yes".to_string());
        args.push("-o".to_string());
        args.push("IdentityAgent=none".to_string());
    }

    let mut agent_name = None;
    // Kept until `ssh` exits, so the agent stays reachable through the start.
    let mut _relay = None;
    if config.auth_type == "agent" {
        let agent = crate::agent::resolve_live_agent(&config.host).await;
        match agent {
            Some(a) => {
                agent_name = crate::agent::agent_name(&a.socket);
                eprintln!(
                    "[pluk] SSH agent socket: {} ({})",
                    a.socket,
                    a.probe.state_str()
                );
                // Fall back to the agent itself if the relay cannot listen.
                _relay = crate::agent_relay::start(a.socket.clone())
                    .inspect_err(|e| eprintln!("[pluk] SSH agent relay unavailable: {e}"))
                    .ok();
                let socket = _relay
                    .as_ref()
                    .map_or(a.socket.clone(), |r| r.path().display().to_string());
                // Quote socket path for ssh's tokenizer
                args.push("-o".to_string());
                args.push(format!("IdentityAgent=\"{socket}\""));
            }
            None => {
                let e = crate::agent::agent_unreachable_error();
                return Err(SshError::AgentUnreachable(e.message));
            }
        }
    }

    args.push(config.host.clone());

    eprintln!("[pluk] OpenSSH master: ssh {}", args.join(" "));

    crate::pending::note_connect_agent(&config.host, agent_name);
    // A key agent or a ProxyCommand sign-in can hold the connect for a person.
    let waits_on_person = config.auth_type == "agent" || host_config.proxy_command.is_some();
    let (code, stderr) =
        with_notice(run_ssh_command(&args, timeout_ms), waits_on_person, notice, agent_name).await;
    if code != 0 {
        let msg = if stderr.is_empty() {
            format!("ssh master failed (exit {code})")
        } else {
            stderr
        };
        return Err(SshError::Tunnel(msg));
    }
    Ok(())
}

/// Tell the user the connect is waiting once it runs long, then keep waiting.
async fn with_notice<T>(
    start: impl std::future::Future<Output = T>,
    waits_on_person: bool,
    notice: &ApprovalNotice<'_>,
    agent_name: Option<&str>,
) -> T {
    tokio::pin!(start);
    if !waits_on_person {
        return start.await;
    }
    tokio::select! {
        result = &mut start => result,
        _ = notice.after_wait(agent_name) => start.await,
    }
}

async fn reserve_local_port() -> std::io::Result<u16> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

async fn wait_for_port(port: u16, timeout_ms: u64) -> Result<(), SshError> {
    let start = std::time::Instant::now();
    let timeout = Duration::from_millis(timeout_ms);
    loop {
        match tokio::net::TcpStream::connect(format!("127.0.0.1:{port}")).await {
            Ok(_) => return Ok(()),
            Err(e) => {
                if start.elapsed() > timeout {
                    return Err(SshError::Timeout(format!(
                        "SSH tunnel did not become ready within {}s: {}",
                        timeout_ms / 1000,
                        e
                    )));
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

pub struct Tunnel {
    pub local_port: u16,
    close_fn: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    _poll_handle: Option<tokio::task::JoinHandle<()>>,
}

unsafe impl Send for Tunnel {}
unsafe impl Sync for Tunnel {}

impl Tunnel {
    pub fn close(&self) {
        if let Some(f) = &self.close_fn {
            f();
        }
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.close();
        if let Some(h) = self._poll_handle.take() {
            h.abort();
        }
    }
}

/// Open a tunnel via OpenSSH ControlMaster. Mirrors `openOpenSSHTunnel` in ssh.ts.
async fn open_openssh_tunnel(
    config: &SshTunnelConfig,
    ssh_config: &SshConfigEntry,
    username: &str,
    readiness_timeout_ms: u64,
    on_fatal: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    notice: &ApprovalNotice<'_>,
) -> Result<Tunnel, SshError> {
    let target = master_target(config, ssh_config, username);
    let started = std::time::Instant::now();

    ensure_master(config, &target, readiness_timeout_ms, notice).await?;

    let elapsed_ms = started.elapsed().as_millis() as u64;
    if elapsed_ms >= readiness_timeout_ms {
        return Err(SshError::Timeout(
            "SSH tunnel setup exceeded its connection deadline".into(),
        ));
    }

    let local_port = match config.local_port {
        Some(port) => port,
        None => reserve_local_port().await.map_err(SshError::Io)?,
    };
    let spec = format!(
        "127.0.0.1:{local_port}:{}:{}",
        config.remote_host, config.remote_port
    );

    let fwd_args: Vec<String> = {
        let mut a = vec![
            "-O".to_string(),
            "forward".to_string(),
            "-L".to_string(),
            spec.clone(),
        ];
        a.extend_from_slice(&target);
        a.push(config.host.clone());
        a
    };
    let remaining = readiness_timeout_ms - elapsed_ms;
    let (code, stderr) = run_ssh_command(&fwd_args, CONTROL_CMD_TIMEOUT_MS.min(remaining)).await;
    if code != 0 {
        let msg = if stderr.is_empty() {
            format!("ssh -O forward failed (exit {code})")
        } else {
            stderr
        };
        return Err(SshError::Tunnel(msg));
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let remaining = readiness_timeout_ms.saturating_sub(elapsed_ms);
    if remaining == 0 {
        return Err(SshError::Timeout(
            "SSH tunnel setup exceeded its connection deadline".into(),
        ));
    }

    if let Err(e) = wait_for_port(local_port, remaining).await {
        let cancel_args: Vec<String> = {
            let mut a = vec![
                "-O".to_string(),
                "cancel".to_string(),
                "-L".to_string(),
                spec.clone(),
            ];
            a.extend_from_slice(&target);
            a.push(config.host.clone());
            a
        };
        let _ = run_ssh_command(&cancel_args, CONTROL_CMD_TIMEOUT_MS).await;
        return Err(e);
    }

    eprintln!("[pluk] tunnel ready on localhost:{local_port}");

    // Master poll — self-heal if master dies
    let poll_target = target.clone();
    let poll_host = config.host.clone();
    let poll_spec = spec.clone();
    let poll_handle = on_fatal.clone().map(|cb| {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(MASTER_POLL_MS));
            loop {
                interval.tick().await;
                let check_args: Vec<String> = {
                    let mut a = vec!["-O".to_string(), "check".to_string()];
                    a.extend_from_slice(&poll_target);
                    a.push(poll_host.clone());
                    a
                };
                let (code, _) = run_ssh_command(&check_args, CONTROL_CMD_TIMEOUT_MS).await;
                if code != 0 {
                    cb();
                    break;
                }
            }
            let _ = poll_spec;
        })
    });

    let close_target = target.clone();
    let close_host = config.host.clone();
    let close_spec = spec.clone();
    let close_fn: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
        let t = close_target.clone();
        let h = close_host.clone();
        let s = close_spec.clone();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            let args: Vec<String> = {
                let mut a = vec!["-O".to_string(), "cancel".to_string(), "-L".to_string(), s];
                a.extend_from_slice(&t);
                a.push(h);
                a
            };
            let _ = run_ssh_command(&args, CONTROL_CMD_TIMEOUT_MS).await;
        });
    });

    Ok(Tunnel {
        local_port,
        close_fn: Some(close_fn),
        _poll_handle: poll_handle,
    })
}

fn resolve_username(config: &SshTunnelConfig, ssh_config: &SshConfigEntry) -> String {
    if !config.user.is_empty() {
        config.user.clone()
    } else if let Some(u) = ssh_config.user.clone() {
        u
    } else {
        // Fallback to current user
        std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "root".into())
    }
}

/// Force-close the OpenSSH ControlMaster this config would reuse, so the next
/// call starts a fresh one. `ssh -O check` only confirms the local master
/// process responds, not that its connection to the remote host survived a
/// network change, so a dead master otherwise gets reused (and hangs) until
/// its own `ServerAliveInterval`/`ServerAliveCountMax` keepalive reaps it. A
/// no-op for password/encrypted-key auth, which never sets up a master.
pub async fn kill_master(config: &SshTunnelConfig) -> Result<(), SshError> {
    let use_openssh =
        config.auth_type == "agent" || (config.auth_type == "key" && config.passphrase.is_none());
    if !use_openssh {
        return Ok(());
    }
    let ssh_config = parse_ssh_config(&config.host);
    let username = resolve_username(config, &ssh_config);
    let target = master_target(config, &ssh_config, &username);
    let mut args = vec!["-O".to_string(), "exit".to_string()];
    args.extend_from_slice(&target);
    args.push(config.host.clone());
    run_ssh_command(&args, CONTROL_CMD_TIMEOUT_MS).await;
    Ok(())
}

/// Start the shared connection to the host in `config` unless one is already
/// up, so commands sent after it reuse it without asking the key agent again.
/// Only the host, port, user and label in `config` are used.
pub async fn connect_master(config: &SshTunnelConfig, timeout_ms: u64) -> Result<(), SshError> {
    let ssh_config = parse_ssh_config(&config.host);
    let username = resolve_username(config, &ssh_config);
    let target = master_target(config, &ssh_config, &username);
    let notice = ApprovalNotice {
        label: config.label.as_deref(),
        announced: AtomicBool::new(false),
    };
    ensure_master(config, &target, timeout_ms, &notice).await
}

/// High-level entry mirroring `openSSHTunnel` routing: agent/key via OpenSSH,
/// password/encrypted-key via in-process client (delegated to russh module).
pub async fn open_ssh_tunnel_via_openssh(
    config: SshTunnelConfig,
    on_fatal: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
) -> Result<Tunnel, SshError> {
    let ssh_config = parse_ssh_config(&config.host);
    let username = resolve_username(&config, &ssh_config);

    let use_openssh =
        config.auth_type == "agent" || (config.auth_type == "key" && config.passphrase.is_none());

    if use_openssh {
        let attempts = CONNECT_RETRY_DELAYS_MS.len() as u32 + 1;
        let overall_started = std::time::Instant::now();
        let deadline = std::time::Instant::now() + Duration::from_millis(HANDSHAKE_TIMEOUT_MS);
        let mut attempts_run = 0;
        let mut last_err: Option<SshError> = None;
        let notice = ApprovalNotice {
            label: config.label.as_deref(),
            announced: AtomicBool::new(false),
        };

        for attempt in 1..=attempts {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            if remaining == 0 {
                break;
            }
            attempts_run = attempt;
            let attempt_started = std::time::Instant::now();
            match open_openssh_tunnel(
                &config,
                &ssh_config,
                &username,
                remaining,
                on_fatal.clone(),
                &notice,
            )
            .await
            {
                Ok(t) => return Ok(t),
                Err(e) => {
                    if e.is_final() {
                        return Err(e);
                    }
                    if e.is_agent_retryable() && attempt_started.elapsed() >= PROMPT_UNANSWERED {
                        return Err(unanswered_error(crate::pending::connect_agent(&config.host)));
                    }
                    if attempt < attempts && e.is_retryable() {
                        let delay_ms = CONNECT_RETRY_DELAYS_MS[(attempt - 1) as usize];
                        let remaining_ms = deadline
                            .checked_duration_since(std::time::Instant::now())
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        if remaining_ms <= delay_ms {
                            return Err(exhausted_error(attempt, overall_started.elapsed(), &e));
                        }
                        eprintln!(
                            "[pluk] OpenSSH tunnel attempt {attempt} failed: {e}. Retrying in {delay_ms}ms…"
                        );
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        last_err = Some(e);
                    } else {
                        return Err(if e.is_retryable() {
                            exhausted_error(attempt, overall_started.elapsed(), &e)
                        } else {
                            e
                        });
                    }
                }
            }
        }
        Err(last_err.map_or_else(
            || SshError::Tunnel("SSH tunnel did not become ready before connect deadline".into()),
            |e| exhausted_error(attempts_run, overall_started.elapsed(), &e),
        ))
    } else {
        Err(SshError::Tunnel(
            "password/encrypted-key tunnel requires russh feature".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_path_under_104_bytes() {
        let cp = control_path();
        // Template with %C is short; real expanded path must also be checked at runtime
        assert!(
            cp.len() < 104,
            "control path template too long: {cp} ({} bytes)",
            cp.len()
        );
        let dir = control_dir();
        // ssh_control_dir must be short enough that dir + "/cm-" + 40-char hash < 104
        let expanded_len = format!("{}/cm-{}", dir.display(), "a".repeat(40)).len();
        assert!(
            expanded_len < 104,
            "expanded control path would be {expanded_len} bytes: {}/cm-<40 hash>",
            dir.display()
        );
    }

    #[test]
    fn master_target_includes_control_path_and_port() {
        let cfg = SshTunnelConfig {
            host: "bastion".into(),
            port: 2222,
            user: "alice".into(),
            auth_type: "agent".into(),
            key_path: None,
            passphrase: None,
            remote_host: "db.internal".into(),
            remote_port: 5432,
            local_port: None,
            label: None,
        };
        let ssh_cfg = SshConfigEntry {
            port: Some(2200),
            ..Default::default()
        };
        let t = master_target(&cfg, &ssh_cfg, "alice");
        assert!(t.contains(&"-o".to_string()));
        assert!(t.contains(&"alice".to_string()));
        assert!(t.contains(&"2200".to_string()));
    }

    /// `ssh_config` time format: a number with an optional s, m or h unit.
    fn persist_seconds(value: &str) -> u64 {
        let (number, unit) = value.split_at(value.trim_end_matches(char::is_alphabetic).len());
        let number: u64 = number.parse().expect("persist number");
        number
            * match unit {
                "" | "s" => 1,
                "m" => 60,
                "h" => 3600,
                other => panic!("unexpected unit {other}"),
            }
    }

    #[test]
    fn a_master_outlives_an_hour_of_no_queries() {
        let options = master_options(false);
        let persist = options
            .iter()
            .find_map(|option| option.strip_prefix("ControlPersist="))
            .expect("ControlPersist option");
        // A pooled connection closes after 5 idle minutes. The master must
        // still be up after a long pause, or the next call asks for a new approval.
        assert!(persist_seconds(persist) >= 3600, "ControlPersist={persist}");
    }

    #[test]
    fn host_keepalive_in_ssh_config_is_not_overridden() {
        let config = "Host *\n  IdentityAgent ~/agent.sock\n\nHost db-bastion\n  ServerAliveCountMax 2147000\n";
        // Options passed with -o beat the config file, so Pluk's short
        // keepalive would close the master after a short sleep.
        let own = master_options(crate::config::parse_ssh_config_str(config, "db-bastion").sets_keepalive);
        assert!(!own.iter().any(|option| option.starts_with("ServerAlive")), "{own:?}");
        let other = master_options(crate::config::parse_ssh_config_str(config, "other-host").sets_keepalive);
        assert!(other.contains(&"ServerAliveCountMax=2".to_string()), "{other:?}");
    }

    #[test]
    fn agent_exhaustion_explains_the_fix() {
        let error = exhausted_error(
            4,
            Duration::from_secs(14),
            &SshError::AgentUnreachable("no agent socket answered".into()),
        );
        let message = error.to_string();
        assert!(message.contains("4 attempts"));
        assert!(message.contains("1Password is locked / not running"));
        assert!(message.contains("bounded retry window"));
    }

    #[test]
    fn agent_signing_failure_is_retried_not_final() {
        let error = SshError::Tunnel(
            "sign_and_send_pubkey: signing failed for ED25519 \"\" from agent: communication with agent failed\nmalico@bastion: Permission denied (publickey).".into(),
        );
        assert!(!error.is_final());
        assert!(error.is_retryable());
        assert!(SshError::Tunnel("malico@bastion: Permission denied (publickey).".into()).is_final());
    }

    #[test]
    fn fatal_ssh_errors_keep_their_original_classification() {
        assert!(SshError::Tunnel("Host key verification failed.".into()).is_auth());
        assert!(!SshError::Tunnel("Connection timed out".into()).is_auth());
        assert!(SshError::Tunnel("Connection timed out".into()).is_retryable());
    }
}
