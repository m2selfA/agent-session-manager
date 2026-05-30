use std::collections::hash_map::DefaultHasher;
use std::fmt;
use std::fs;
use std::hash::Hasher;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use color_eyre::eyre::{Context, Result, bail, eyre};
use russh_config::{self, Config as SshConfig};
use ssh2::{CheckResult, FileType, KnownHostFileKind, Session, Sftp};

use crate::models::{RemoteInfo, RemoteOs};

const SSH_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const SFTP_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
const SSH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_IDENTITY_FILE_NAMES: [&str; 6] = [
    "id_rsa",
    "id_ecdsa",
    "id_ecdsa_sk",
    "id_ed25519",
    "id_ed25519_sk",
    "id_xmss",
];

#[derive(Clone)]
pub struct RemoteClient {
    target: String,
    endpoint: RemoteEndpoint,
    info: RemoteInfo,
    state: Arc<Mutex<ConnectionState>>,
}

#[derive(Debug, Clone)]
struct RemoteEndpoint {
    host: String,
    port: u16,
    user: String,
    identity_files: Vec<PathBuf>,
    known_hosts_path: PathBuf,
}

#[derive(Default)]
struct ConnectionState {
    session: Option<Session>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RemoteUnixCapabilities {
    find_available: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct AgentAuthAttemptOutcome {
    authenticated: bool,
    had_identities: bool,
    errors: Vec<String>,
}

impl fmt::Debug for RemoteClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteClient")
            .field("target", &self.target)
            .field("endpoint", &self.endpoint)
            .field("info", &self.info)
            .finish()
    }
}

impl RemoteClient {
    pub fn connect(host: impl Into<String>) -> Result<Self> {
        let target = host.into();
        let endpoint = resolve_target(&target)?;
        let session = establish_session(&endpoint, SSH_COMMAND_TIMEOUT)?;
        let info = probe_remote_info(&session, &target)?;
        Ok(Self {
            target,
            endpoint,
            info,
            state: Arc::new(Mutex::new(ConnectionState {
                session: Some(session),
            })),
        })
    }

    #[cfg(test)]
    pub(crate) fn from_parts_for_test(host: impl Into<String>, info: RemoteInfo) -> Self {
        let target = host.into();
        Self {
            target: target.clone(),
            endpoint: RemoteEndpoint::for_test(target),
            info,
            state: Arc::new(Mutex::new(ConnectionState::default())),
        }
    }

    pub fn info(&self) -> &RemoteInfo {
        &self.info
    }

    pub fn normalize_for_sftp(&self, path: &str) -> String {
        normalize_for_sftp(path, self.info.os)
    }

    pub fn download(&self, remote_path: &str, local_path: &Path) -> Result<()> {
        self.download_with_timeout(remote_path, local_path, SFTP_COMMAND_TIMEOUT)
    }

    pub fn download_with_timeout(
        &self,
        remote_path: &str,
        local_path: &Path,
        timeout: Duration,
    ) -> Result<()> {
        let remote = self.normalize_for_sftp(remote_path);
        self.with_sftp(timeout, true, |sftp| {
            let mut remote_file = sftp
                .open(Path::new(&remote))
                .with_context(|| format!("Failed to open remote file {remote}"))?;
            let mut local_file = fs::File::create(local_path)
                .with_context(|| format!("Failed to create local file {}", local_path.display()))?;
            std::io::copy(&mut remote_file, &mut local_file)
                .with_context(|| format!("Failed to download remote file {remote}"))?;
            Ok(())
        })
    }

    pub fn upload(&self, local_path: &Path, remote_path: &str) -> Result<()> {
        let remote = self.normalize_for_sftp(remote_path);
        self.with_sftp(SFTP_COMMAND_TIMEOUT, false, |sftp| {
            let mut local_file = fs::File::open(local_path)
                .with_context(|| format!("Failed to open local file {}", local_path.display()))?;
            let mut remote_file = sftp
                .create(Path::new(&remote))
                .with_context(|| format!("Failed to create remote file {remote}"))?;
            std::io::copy(&mut local_file, &mut remote_file)
                .with_context(|| format!("Failed to upload remote file {remote}"))?;
            remote_file
                .flush()
                .with_context(|| format!("Failed to flush remote file {remote}"))?;
            Ok(())
        })
    }

    pub fn remove_file(&self, remote_path: &str) -> Result<()> {
        let remote = self.normalize_for_sftp(remote_path);
        self.with_sftp(SFTP_COMMAND_TIMEOUT, false, |sftp| {
            match sftp.unlink(Path::new(&remote)) {
                Ok(()) => Ok(()),
                Err(err) if is_benign_sftp_missing_error(&err) => Ok(()),
                Err(err) => {
                    Err(err).with_context(|| format!("Failed to remove remote file {remote}"))
                }
            }
        })
    }

    pub fn read_to_string(&self, remote_path: &str) -> Result<String> {
        let remote = self.normalize_for_sftp(remote_path);
        self.with_sftp(SFTP_COMMAND_TIMEOUT, true, |sftp| {
            let mut remote_file = sftp
                .open(Path::new(&remote))
                .with_context(|| format!("Failed to open remote file {remote}"))?;
            let mut bytes = Vec::new();
            remote_file
                .read_to_end(&mut bytes)
                .with_context(|| format!("Failed to read remote file {remote}"))?;
            String::from_utf8(bytes)
                .with_context(|| format!("Remote file is not valid UTF-8: {remote_path}"))
        })
    }

    pub fn list_names(&self, remote_dir: &str) -> Result<Vec<String>> {
        let remote = self.normalize_for_sftp(remote_dir);
        self.with_sftp(SFTP_COMMAND_TIMEOUT, true, |sftp| {
            let entries = match sftp.readdir(Path::new(&remote)) {
                Ok(entries) => entries,
                Err(err) if is_benign_sftp_missing_error(&err) => return Ok(Vec::new()),
                Err(err) => {
                    return Err(err).with_context(|| format!("Failed to list remote dir {remote}"));
                }
            };
            Ok(entries
                .into_iter()
                .filter_map(|(path, _)| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .collect())
        })
    }

    pub fn find_files_with_extension(&self, root: &str, ext: &str) -> Result<Option<Vec<String>>> {
        if self.info.os != RemoteOs::Unix || !self.info.find_available {
            return Ok(None);
        }
        let output = self.run_ssh(&unix_find_files_command(root, ext))?;
        Ok(Some(parse_remote_find_output(&output)))
    }

    pub fn recursive_delete(&self, remote_path: &str) -> Result<()> {
        let remote = self.normalize_for_sftp(remote_path);
        self.with_sftp(SFTP_COMMAND_TIMEOUT, false, |sftp| {
            recursive_delete_sftp(sftp, Path::new(&remote))
        })
    }

    pub fn replace_file(&self, temp_remote_path: &str, final_remote_path: &str) -> Result<()> {
        let temp_remote = self.normalize_for_sftp(temp_remote_path);
        let final_remote = self.normalize_for_sftp(final_remote_path);
        self.with_sftp(SFTP_COMMAND_TIMEOUT, false, |sftp| {
            sftp.rename(Path::new(&temp_remote), Path::new(&final_remote), None)
                .with_context(|| {
                    format!("Failed to replace remote file {final_remote} with {temp_remote}")
                })
        })
    }

    pub fn fingerprint(&self, remote_path: &str) -> Result<Option<String>> {
        let remote = self.normalize_for_sftp(remote_path);
        self.with_sftp(SFTP_COMMAND_TIMEOUT, true, |sftp| {
            fingerprint_via_sftp(sftp, &remote)
        })
    }

    pub fn run_ssh(&self, command: &str) -> Result<String> {
        let stdout = self.run_ssh_raw(command)?;
        Ok(String::from_utf8_lossy(&stdout).trim().to_string())
    }

    pub fn run_ssh_raw(&self, command: &str) -> Result<Vec<u8>> {
        self.with_session(SSH_COMMAND_TIMEOUT, true, |session| {
            run_ssh_command_with_session(session, &self.target, command)
        })
    }

    fn with_session<T, F>(&self, timeout: Duration, retry_once: bool, op: F) -> Result<T>
    where
        F: Fn(&Session) -> Result<T>,
    {
        let mut state = self
            .state
            .lock()
            .map_err(|_| eyre!("Remote connection state for '{}' is poisoned", self.target))?;

        for attempt in 0..=usize::from(retry_once) {
            if state.session.is_none() {
                state.session = Some(establish_session(&self.endpoint, timeout)?);
            }
            let session = state
                .session
                .as_ref()
                .expect("session should be initialized");
            session.set_timeout(timeout_to_millis(timeout));

            match op(session) {
                Ok(value) => return Ok(value),
                Err(err) if attempt == 0 && is_retryable_transport_error(&err) => {
                    state.session = None;
                }
                Err(err) => return Err(err),
            }
        }

        unreachable!("retry loop should always return")
    }

    fn with_sftp<T, F>(&self, timeout: Duration, retry_once: bool, op: F) -> Result<T>
    where
        F: Fn(&Sftp) -> Result<T>,
    {
        self.with_session(timeout, retry_once, |session| {
            let sftp = session
                .sftp()
                .with_context(|| format!("Failed to open SFTP subsystem for '{}'", self.target))?;
            op(&sftp)
        })
    }
}

impl RemoteEndpoint {
    #[cfg(test)]
    fn for_test(target: String) -> Self {
        Self {
            host: target.clone(),
            port: 22,
            user: "test".to_string(),
            identity_files: Vec::new(),
            known_hosts_path: PathBuf::from(".ssh").join("known_hosts"),
        }
    }
}

fn resolve_target(target: &str) -> Result<RemoteEndpoint> {
    let (inline_user, lookup_host) = split_ssh_target(target);
    let ssh_config = load_ssh_config(lookup_host.as_str())?;

    if ssh_config
        .as_ref()
        .and_then(|config| config.host_config.proxy_command.as_ref())
        .is_some()
    {
        bail!(
            "SSH config for '{}' uses ProxyCommand, which this build does not support",
            lookup_host
        );
    }
    if ssh_config
        .as_ref()
        .and_then(|config| config.host_config.proxy_jump.as_ref())
        .is_some()
    {
        bail!(
            "SSH config for '{}' uses ProxyJump, which this build does not support",
            lookup_host
        );
    }

    let host = ssh_config
        .as_ref()
        .map(|config| config.host().to_string())
        .unwrap_or_else(|| lookup_host.clone());
    let port = ssh_config.as_ref().map(SshConfig::port).unwrap_or(22);
    let user = inline_user
        .or_else(|| ssh_config.as_ref().map(SshConfig::user))
        .unwrap_or_else(local_username);
    let identity_files = resolve_identity_files(ssh_config.as_ref());
    let known_hosts_path = ssh_config
        .as_ref()
        .and_then(|config| config.host_config.user_known_hosts_file.clone())
        .unwrap_or_else(default_known_hosts_path);

    Ok(RemoteEndpoint {
        host,
        port,
        user,
        identity_files,
        known_hosts_path,
    })
}

fn load_ssh_config(host: &str) -> Result<Option<SshConfig>> {
    match russh_config::parse_home(host) {
        Ok(config) => Ok(Some(config)),
        Err(russh_config::Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(russh_config::Error::NoHome) => Ok(None),
        Err(err) => Err(err).with_context(|| format!("Failed to parse SSH config for '{host}'")),
    }
}

fn split_ssh_target(target: &str) -> (Option<String>, String) {
    match target.rsplit_once('@') {
        Some((user, host)) if !user.is_empty() && !host.is_empty() => {
            (Some(user.to_string()), host.to_string())
        }
        _ => (None, target.to_string()),
    }
}

fn local_username() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "unknown".to_string())
}

fn default_known_hosts_path() -> PathBuf {
    crate::config::home_dir().join(".ssh").join("known_hosts")
}

fn resolve_identity_files(ssh_config: Option<&SshConfig>) -> Vec<PathBuf> {
    let explicit_identity_files = ssh_config
        .and_then(|config| config.host_config.identity_file.as_deref())
        .unwrap_or(&[]);
    collect_identity_files(
        explicit_identity_files,
        &crate::config::home_dir().join(".ssh"),
    )
}

fn collect_identity_files(explicit_identity_files: &[PathBuf], ssh_dir: &Path) -> Vec<PathBuf> {
    let mut identity_files = Vec::new();

    for path in explicit_identity_files {
        push_identity_file_candidate(&mut identity_files, path.clone());
    }
    for file_name in DEFAULT_IDENTITY_FILE_NAMES {
        push_identity_file_candidate(&mut identity_files, ssh_dir.join(file_name));
    }

    identity_files
}

fn push_identity_file_candidate(identity_files: &mut Vec<PathBuf>, path: PathBuf) {
    if path.is_file() && !identity_files.iter().any(|existing| existing == &path) {
        identity_files.push(path);
    }
}

fn establish_session(endpoint: &RemoteEndpoint, timeout: Duration) -> Result<Session> {
    let tcp = connect_tcp_stream(endpoint, timeout)?;
    let mut session = Session::new().context("Failed to create SSH session")?;
    session.set_timeout(timeout_to_millis(timeout));
    session.set_tcp_stream(tcp);
    session.handshake().with_context(|| {
        format!(
            "Failed to complete SSH handshake with {}@{}:{}",
            endpoint.user, endpoint.host, endpoint.port
        )
    })?;
    verify_known_host(&session, endpoint)?;
    authenticate_session(&session, endpoint)?;
    Ok(session)
}

fn connect_tcp_stream(endpoint: &RemoteEndpoint, timeout: Duration) -> Result<TcpStream> {
    let addrs = (endpoint.host.as_str(), endpoint.port)
        .to_socket_addrs()
        .with_context(|| format!("Failed to resolve {}:{}", endpoint.host, endpoint.port))?;
    let mut last_error = None;

    for addr in addrs {
        match TcpStream::connect_timeout(&addr, SSH_CONNECT_TIMEOUT) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(timeout))
                    .with_context(|| format!("Failed to set read timeout for {addr}"))?;
                stream
                    .set_write_timeout(Some(timeout))
                    .with_context(|| format!("Failed to set write timeout for {addr}"))?;
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(err) => last_error = Some((addr, err)),
        }
    }

    let Some((addr, err)) = last_error else {
        bail!("No socket addresses were resolved for {}", endpoint.host);
    };
    Err(err).with_context(|| format!("Failed to connect to {addr}"))
}

fn verify_known_host(session: &Session, endpoint: &RemoteEndpoint) -> Result<()> {
    let (host_key, host_key_type) = session
        .host_key()
        .ok_or_else(|| eyre!("Remote host {} did not present a host key", endpoint.host))?;
    let mut known_hosts = session
        .known_hosts()
        .context("Failed to initialize known_hosts store")?;
    if endpoint.known_hosts_path.exists() {
        known_hosts
            .read_file(&endpoint.known_hosts_path, KnownHostFileKind::OpenSSH)
            .with_context(|| {
                format!(
                    "Failed to read known_hosts file {}",
                    endpoint.known_hosts_path.display()
                )
            })?;
    }

    match known_hosts.check_port(&endpoint.host, endpoint.port, host_key) {
        CheckResult::Match => Ok(()),
        CheckResult::NotFound => {
            if let Some(parent) = endpoint.known_hosts_path.parent() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create known_hosts dir {}", parent.display())
                })?;
            }
            let host_name = known_hosts_entry_name(&endpoint.host, endpoint.port);
            known_hosts
                .add(&host_name, host_key, &host_name, host_key_type.into())
                .with_context(|| format!("Failed to add host key for {}", endpoint.host))?;
            known_hosts
                .write_file(&endpoint.known_hosts_path, KnownHostFileKind::OpenSSH)
                .with_context(|| {
                    format!(
                        "Failed to write known_hosts file {}",
                        endpoint.known_hosts_path.display()
                    )
                })
        }
        CheckResult::Mismatch => bail!(
            "Host key mismatch for {}:{}; refusing to connect",
            endpoint.host,
            endpoint.port
        ),
        CheckResult::Failure => bail!(
            "Failed to verify host key for {}:{}",
            endpoint.host,
            endpoint.port
        ),
    }
}

fn authenticate_session(session: &Session, endpoint: &RemoteEndpoint) -> Result<()> {
    let mut identity_errors = Vec::new();
    for identity in &endpoint.identity_files {
        match session.userauth_pubkey_file(&endpoint.user, None, identity, None) {
            Ok(()) if session.authenticated() => return Ok(()),
            Ok(()) => {}
            Err(err) => identity_errors.push(format!("{}: {err}", identity.display())),
        }
    }

    let agent_attempt = try_agent_auth(session, endpoint);
    if agent_attempt.authenticated {
        return Ok(());
    }

    if session.authenticated() {
        return Ok(());
    }

    let attempted_key_files = if endpoint.identity_files.is_empty() {
        "none".to_string()
    } else {
        endpoint
            .identity_files
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut failure_details = Vec::new();
    if !identity_errors.is_empty() {
        failure_details.push(format!("key file errors: {}", identity_errors.join("; ")));
    }
    if agent_attempt.had_identities {
        failure_details.push(format!(
            "agent identity errors: {}",
            agent_attempt.errors.join("; ")
        ));
    } else {
        failure_details.push("SSH agent had no identities".to_string());
    }
    let failure_suffix = failure_details.join("; ");

    bail!(
        "Failed to authenticate {}@{}:{}; tried key files [{}]; {}",
        endpoint.user,
        endpoint.host,
        endpoint.port,
        attempted_key_files,
        failure_suffix
    )
}

fn try_agent_auth(session: &Session, endpoint: &RemoteEndpoint) -> AgentAuthAttemptOutcome {
    let mut agent = match session.agent() {
        Ok(agent) => agent,
        Err(err) => {
            return AgentAuthAttemptOutcome {
                authenticated: false,
                had_identities: true,
                errors: vec![format!("Failed to initialize SSH agent: {err}")],
            };
        }
    };
    if let Err(err) = agent.connect() {
        return AgentAuthAttemptOutcome {
            authenticated: false,
            had_identities: true,
            errors: vec![format!("Failed to connect to SSH agent: {err}")],
        };
    }
    if let Err(err) = agent.list_identities() {
        return AgentAuthAttemptOutcome {
            authenticated: false,
            had_identities: true,
            errors: vec![format!("Failed to enumerate SSH agent identities: {err}")],
        };
    }
    agent
        .identities()
        .map(|identities| {
            attempt_agent_identities(&identities, |index, identity| {
                agent
                    .userauth(&endpoint.user, identity)
                    .map_err(|err| format!("agent identity {}: {err}", index + 1))?;
                if session.authenticated() {
                    Ok(true)
                } else {
                    Ok(false)
                }
            })
        })
        .unwrap_or_else(|err| AgentAuthAttemptOutcome {
            authenticated: false,
            had_identities: true,
            errors: vec![format!("Failed to read SSH agent identities: {err}")],
        })
}

fn attempt_agent_identities<T, F>(identities: &[T], mut attempt: F) -> AgentAuthAttemptOutcome
where
    F: FnMut(usize, &T) -> std::result::Result<bool, String>,
{
    if identities.is_empty() {
        return AgentAuthAttemptOutcome {
            authenticated: false,
            had_identities: false,
            errors: Vec::new(),
        };
    }

    let mut errors = Vec::new();
    for (index, identity) in identities.iter().enumerate() {
        match attempt(index, identity) {
            Ok(true) => {
                return AgentAuthAttemptOutcome {
                    authenticated: true,
                    had_identities: true,
                    errors,
                };
            }
            Ok(false) => errors.push(format!(
                "agent identity {}: authentication did not succeed",
                index + 1
            )),
            Err(err) => errors.push(err),
        }
    }

    AgentAuthAttemptOutcome {
        authenticated: false,
        had_identities: true,
        errors,
    }
}

fn probe_remote_info(session: &Session, target: &str) -> Result<RemoteInfo> {
    let sftp = session
        .sftp()
        .with_context(|| format!("Failed to open SFTP subsystem for {target}"))?;
    let home = sftp
        .realpath(Path::new("."))
        .with_context(|| format!("Failed to detect remote home directory for {target}"))?;
    let home = home.to_string_lossy().to_string();
    let (os, home) = parse_probe_output(&format!("Remote working directory: {home}"))?;
    let unix_capabilities = if os == RemoteOs::Unix {
        probe_unix_capabilities(session, target)
    } else {
        RemoteUnixCapabilities::default()
    };
    Ok(RemoteInfo {
        os,
        home,
        find_available: unix_capabilities.find_available,
    })
}

fn probe_unix_capabilities(session: &Session, target: &str) -> RemoteUnixCapabilities {
    let command =
        "if command -v find >/dev/null 2>&1; then printf 'find=1'; else printf 'find=0'; fi";
    run_ssh_command_with_session(session, target, command)
        .map(|output| parse_unix_capability_probe(&String::from_utf8_lossy(&output)))
        .unwrap_or_default()
}

fn parse_unix_capability_probe(output: &str) -> RemoteUnixCapabilities {
    RemoteUnixCapabilities {
        find_available: output.lines().any(|line| line.trim() == "find=1"),
    }
}

fn unix_find_files_command(root: &str, ext: &str) -> String {
    let pattern = format!("*.{}", ext.trim_start_matches('.'));
    format!(
        "if [ -d {root} ]; then find {root} -type f -name {pattern} -print 2>/dev/null; fi",
        root = sh_quote(root),
        pattern = sh_quote(&pattern)
    )
}

fn parse_remote_find_output(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn run_ssh_command_with_session(session: &Session, target: &str, command: &str) -> Result<Vec<u8>> {
    let mut channel = session
        .channel_session()
        .with_context(|| format!("Failed to open SSH channel for {target}"))?;
    channel
        .exec(command)
        .with_context(|| format!("Failed to execute SSH command on {target}"))?;

    let mut stdout = Vec::new();
    channel
        .read_to_end(&mut stdout)
        .with_context(|| format!("Failed to read SSH stdout from {target}"))?;
    let mut stderr = Vec::new();
    channel
        .stderr()
        .read_to_end(&mut stderr)
        .with_context(|| format!("Failed to read SSH stderr from {target}"))?;
    channel
        .wait_close()
        .with_context(|| format!("Failed to close SSH channel for {target}"))?;

    let status = channel
        .exit_status()
        .with_context(|| format!("Failed to read SSH exit status for {target}"))?;
    if status != 0 {
        let stderr = String::from_utf8_lossy(&stderr).trim().to_string();
        if stderr.is_empty() {
            bail!("ssh error on {target}: command exited with status {status}");
        }
        bail!("ssh error on {target}: {stderr}");
    }

    Ok(stdout)
}

fn recursive_delete_sftp(sftp: &Sftp, path: &Path) -> Result<()> {
    let stat = match sftp.lstat(path) {
        Ok(stat) => stat,
        Err(err) if is_benign_sftp_missing_error(&err) => return Ok(()),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("Failed to stat remote path {}", path.display()));
        }
    };

    if stat.file_type() == FileType::Directory {
        let entries = sftp
            .readdir(path)
            .with_context(|| format!("Failed to read remote dir {}", path.display()))?;
        for (child, _) in entries {
            recursive_delete_sftp(sftp, &child)?;
        }
        match sftp.rmdir(path) {
            Ok(()) => Ok(()),
            Err(err) if is_benign_sftp_missing_error(&err) => Ok(()),
            Err(err) => {
                Err(err).with_context(|| format!("Failed to remove remote dir {}", path.display()))
            }
        }
    } else {
        match sftp.unlink(path) {
            Ok(()) => Ok(()),
            Err(err) if is_benign_sftp_missing_error(&err) => Ok(()),
            Err(err) => {
                Err(err).with_context(|| format!("Failed to remove remote file {}", path.display()))
            }
        }
    }
}

fn fingerprint_via_sftp(sftp: &Sftp, remote_path: &str) -> Result<Option<String>> {
    let path = Path::new(remote_path);
    let stat = match sftp.stat(path) {
        Ok(stat) => stat,
        Err(err) if is_benign_sftp_missing_error(&err) => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("Failed to stat remote file {remote_path}"));
        }
    };

    if let (Some(size), Some(mtime)) = (stat.size, stat.mtime) {
        return Ok(Some(format!("{size}:{mtime}")));
    }

    let mut file = sftp
        .open(path)
        .with_context(|| format!("Failed to open remote file {remote_path}"))?;
    let mut hasher = DefaultHasher::new();
    let mut buffer = [0u8; 8192];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("Failed to read remote file {remote_path}"))?;
        if read == 0 {
            break;
        }
        hasher.write(&buffer[..read]);
    }

    let size = stat.size.unwrap_or(0);
    Ok(Some(format!("{size}:hash:{:016x}", hasher.finish())))
}

pub fn join_remote_path(remote_dir: &str, remote_os: RemoteOs, file_name: &str) -> String {
    match remote_os {
        RemoteOs::Unix => format!("{}/{}", remote_dir.trim_end_matches('/'), file_name),
        RemoteOs::Windows => format!("{}/{}", remote_dir.trim_end_matches(['\\', '/']), file_name),
    }
}

pub fn normalize_for_sftp(path: &str, remote_os: RemoteOs) -> String {
    match remote_os {
        RemoteOs::Unix => path.to_string(),
        RemoteOs::Windows => {
            let normalized = path.replace('\\', "/");
            let bytes = normalized.as_bytes();
            if bytes.len() >= 2 && bytes[1] == b':' {
                format!("/{normalized}")
            } else {
                normalized
            }
        }
    }
}

pub fn remote_home_for_paths(info: &RemoteInfo) -> String {
    match info.os {
        RemoteOs::Unix => info.home.clone(),
        RemoteOs::Windows => normalize_for_sftp(&info.home, RemoteOs::Windows),
    }
}

fn known_hosts_entry_name(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    }
}

fn parse_probe_output(output: &str) -> Result<(RemoteOs, String)> {
    let home = output
        .lines()
        .find(|line| line.contains("Remote working directory:"))
        .and_then(|line| line.split(": ").nth(1))
        .map(str::trim)
        .map(str::to_string)
        .ok_or_else(|| eyre!("sftp pwd did not produce a usable directory"))?;

    let bytes = home.as_bytes();
    let is_windows =
        bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':';
    let os = if is_windows {
        RemoteOs::Windows
    } else if home.starts_with('/') {
        RemoteOs::Unix
    } else {
        bail!("Could not determine remote OS from path: {home}");
    };
    Ok((os, home))
}

fn is_retryable_transport_error(error: &color_eyre::Report) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("connection reset")
        || message.contains("connection lost")
        || message.contains("broken pipe")
        || message.contains("socket")
        || message.contains("session disconnected")
        || message.contains("transport")
}

fn is_benign_sftp_missing_error(error: &ssh2::Error) -> bool {
    let message = error.message().to_ascii_lowercase();
    message.contains("no such file")
        || message.contains("no such path")
        || message.contains("not found")
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn timeout_to_millis(timeout: Duration) -> u32 {
    timeout
        .as_millis()
        .min(u128::from(u32::MAX))
        .try_into()
        .unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn detects_windows_sftp_pwd_shape() {
        let (os, home) = parse_probe_output("Remote working directory: /C:/Users/alice").unwrap();
        assert_eq!(os, RemoteOs::Windows);
        assert_eq!(home, "/C:/Users/alice");
        assert_eq!(
            remote_home_for_paths(&RemoteInfo {
                os,
                home,
                find_available: false,
            }),
            "/C:/Users/alice"
        );
    }

    #[test]
    fn detects_unix_sftp_pwd_shape() {
        let (os, home) = parse_probe_output("Remote working directory: /home/alice").unwrap();
        assert_eq!(os, RemoteOs::Unix);
        assert_eq!(home, "/home/alice");
    }

    #[test]
    fn joins_remote_paths_by_os() {
        assert_eq!(
            join_remote_path("/home/alice", RemoteOs::Unix, ".codex"),
            "/home/alice/.codex"
        );
        assert_eq!(
            join_remote_path("/C:/Users/alice", RemoteOs::Windows, ".codex"),
            "/C:/Users/alice/.codex"
        );
    }

    #[test]
    fn normalizes_windows_paths_for_sftp() {
        assert_eq!(
            normalize_for_sftp("C:\\Users\\alice\\.codex", RemoteOs::Windows),
            "/C:/Users/alice/.codex"
        );
        assert_eq!(
            normalize_for_sftp("/C:/Users/alice/.codex", RemoteOs::Windows),
            "/C:/Users/alice/.codex"
        );
    }

    #[test]
    fn splits_inline_user_from_ssh_target() {
        assert_eq!(
            split_ssh_target("alice@example.com"),
            (Some("alice".to_string()), "example.com".to_string())
        );
        assert_eq!(
            split_ssh_target("workstation"),
            (None, "workstation".to_string())
        );
    }

    #[test]
    fn parses_unix_capability_probe() {
        assert_eq!(
            parse_unix_capability_probe("find=1\n"),
            RemoteUnixCapabilities {
                find_available: true
            }
        );
        assert_eq!(
            parse_unix_capability_probe("find=0\n"),
            RemoteUnixCapabilities {
                find_available: false
            }
        );
    }

    #[test]
    fn builds_unix_find_files_command() {
        let command = unix_find_files_command("/home/alice/has 'quote'", ".jsonl");
        assert!(command.contains("find '/home/alice/has '\"'\"'quote'\"'\"'' -type f"));
        assert!(command.contains("-name '*.jsonl'"));
    }

    #[test]
    fn parses_remote_find_output() {
        assert_eq!(
            parse_remote_find_output("\n/home/a.jsonl\n  /home/b.jsonl  \n"),
            vec!["/home/a.jsonl", "/home/b.jsonl"]
        );
    }

    #[test]
    fn known_hosts_entry_uses_port_only_when_non_default() {
        assert_eq!(known_hosts_entry_name("example.com", 22), "example.com");
        assert_eq!(
            known_hosts_entry_name("example.com", 2222),
            "[example.com]:2222"
        );
    }

    #[test]
    fn collect_identity_files_includes_default_keys_when_present() {
        let temp = tempdir().unwrap();
        let ssh_dir = temp.path();
        let default_key = ssh_dir.join("id_rsa");
        fs::write(&default_key, "test").unwrap();

        assert_eq!(collect_identity_files(&[], ssh_dir), vec![default_key]);
    }

    #[test]
    fn collect_identity_files_preserves_explicit_order_and_deduplicates() {
        let temp = tempdir().unwrap();
        let ssh_dir = temp.path();
        let explicit_key = ssh_dir.join("custom_key");
        let rsa_key = ssh_dir.join("id_rsa");
        let ed25519_key = ssh_dir.join("id_ed25519");
        fs::write(&explicit_key, "test").unwrap();
        fs::write(&rsa_key, "test").unwrap();
        fs::write(&ed25519_key, "test").unwrap();

        let identity_files = collect_identity_files(
            &[explicit_key.clone(), rsa_key.clone(), explicit_key.clone()],
            ssh_dir,
        );

        assert_eq!(identity_files, vec![explicit_key, rsa_key, ed25519_key]);
    }

    #[test]
    fn collect_identity_files_skips_missing_candidates() {
        let temp = tempdir().unwrap();
        let ssh_dir = temp.path();
        let missing_explicit = ssh_dir.join("missing_key");
        let present_default = ssh_dir.join("id_rsa");
        fs::write(&present_default, "test").unwrap();

        let identity_files = collect_identity_files(&[missing_explicit], ssh_dir);

        assert_eq!(identity_files, vec![present_default]);
    }

    #[test]
    fn attempt_agent_identities_keeps_trying_until_success() {
        let mut attempts = Vec::new();
        let outcome = attempt_agent_identities(&[1, 2, 3], |index, identity| {
            attempts.push(*identity);
            match index {
                0 => Err("agent identity 1: rejected".to_string()),
                1 => Ok(false),
                2 => Ok(true),
                _ => unreachable!(),
            }
        });

        assert_eq!(attempts, vec![1, 2, 3]);
        assert!(outcome.authenticated);
        assert!(outcome.had_identities);
        assert_eq!(
            outcome.errors,
            vec![
                "agent identity 1: rejected".to_string(),
                "agent identity 2: authentication did not succeed".to_string(),
            ]
        );
    }
}
