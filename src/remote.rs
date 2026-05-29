use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use color_eyre::eyre::{Context, Result, bail, eyre};
use flate2::read::GzDecoder;

use crate::models::{RemoteInfo, RemoteOs, RemoteTextTransport};

const SSH_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const SFTP_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub struct RemoteClient {
    host: String,
    info: RemoteInfo,
}

impl RemoteClient {
    pub fn connect(host: impl Into<String>) -> Result<Self> {
        let host = host.into();
        let info = probe_remote_os_and_home(&host)?;
        Ok(Self { host, info })
    }

    #[cfg(test)]
    pub(crate) fn from_parts_for_test(host: impl Into<String>, info: RemoteInfo) -> Self {
        Self {
            host: host.into(),
            info,
        }
    }

    pub fn info(&self) -> &RemoteInfo {
        &self.info
    }

    pub fn normalize_for_sftp(&self, path: &str) -> String {
        normalize_for_sftp(path, self.info.os)
    }

    pub fn run_sftp(&self, stdin: &str) -> Result<String> {
        run_remote_sftp_commands(&self.host, stdin)
    }

    pub fn download(&self, remote_path: &str, local_path: &Path) -> Result<()> {
        let remote = self.normalize_for_sftp(remote_path);
        let batch = format!(
            "get {} {}\n",
            sftp_quote(&remote),
            sftp_quote(&local_path.display().to_string())
        );
        self.run_sftp(&batch)?;
        Ok(())
    }

    pub fn upload(&self, local_path: &Path, remote_path: &str) -> Result<()> {
        let remote = self.normalize_for_sftp(remote_path);
        let batch = format!(
            "put {} {}\n",
            sftp_quote(&local_path.display().to_string()),
            sftp_quote(&remote)
        );
        self.run_sftp(&batch)?;
        Ok(())
    }

    pub fn remove_file(&self, remote_path: &str) -> Result<()> {
        let remote = self.normalize_for_sftp(remote_path);
        match self.run_sftp(&format!("rm {}\n", sftp_quote(&remote))) {
            Ok(_) => Ok(()),
            Err(err) if is_benign_sftp_missing_error(&err) => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub fn read_to_string(&self, remote_path: &str) -> Result<String> {
        let command = read_text_command(remote_path, &self.info);
        let bytes = self.run_ssh_raw(&command)?;
        match self.info.text_transport {
            RemoteTextTransport::Plain => String::from_utf8(bytes)
                .with_context(|| format!("Remote file is not valid UTF-8: {remote_path}")),
            RemoteTextTransport::GzipRaw => decode_gzip_text(&bytes)
                .with_context(|| format!("Failed to decode gzip remote file {remote_path}")),
            RemoteTextTransport::WindowsGzipBase64 => decode_windows_compressed_text(&bytes)
                .with_context(|| format!("Failed to decode remote file {remote_path}")),
        }
    }

    pub fn list_names(&self, remote_dir: &str) -> Result<Vec<String>> {
        let remote = self.normalize_for_sftp(remote_dir);
        let output = match self.run_sftp(&format!("ls -1 {}\n", sftp_quote(&format!("{remote}/"))))
        {
            Ok(output) => output,
            Err(err) if is_benign_sftp_missing_error(&err) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        Ok(parse_sftp_list_names(&output))
    }

    pub fn find_files_with_extension(&self, root: &str, ext: &str) -> Result<Option<Vec<String>>> {
        if self.info.os != RemoteOs::Unix || !self.info.find_available {
            return Ok(None);
        }
        let output = self.run_ssh(&unix_find_files_command(root, ext))?;
        Ok(Some(parse_remote_find_output(&output)))
    }

    pub fn recursive_delete(&self, remote_path: &str) -> Result<()> {
        match self.info.os {
            RemoteOs::Unix => {
                let cmd = format!("rm -rf -- {}", sh_quote(remote_path));
                self.run_ssh(&cmd)?;
            }
            RemoteOs::Windows => {
                let path = windows_native_path(remote_path);
                let cmd = format!(
                    "powershell -NoProfile -NonInteractive -Command {}",
                    powershell_command_quote(&format!(
                        "Remove-Item -LiteralPath {} -Recurse -Force -ErrorAction SilentlyContinue",
                        powershell_single_quote(&path)
                    ))
                );
                self.run_ssh(&cmd)?;
            }
        }
        Ok(())
    }

    pub fn replace_file(&self, temp_remote_path: &str, final_remote_path: &str) -> Result<()> {
        match self.info.os {
            RemoteOs::Unix => {
                let cmd = format!(
                    "mv -f -- {} {}",
                    sh_quote(temp_remote_path),
                    sh_quote(final_remote_path)
                );
                self.run_ssh(&cmd)?;
            }
            RemoteOs::Windows => {
                let temp = windows_native_path(temp_remote_path);
                let final_path = windows_native_path(final_remote_path);
                let cmd = format!(
                    "powershell -NoProfile -NonInteractive -Command {}",
                    powershell_command_quote(&format!(
                        "Move-Item -LiteralPath {} -Destination {} -Force",
                        powershell_single_quote(&temp),
                        powershell_single_quote(&final_path)
                    ))
                );
                self.run_ssh(&cmd)?;
            }
        }
        Ok(())
    }

    pub fn fingerprint(&self, remote_path: &str) -> Result<Option<String>> {
        let command = match self.info.os {
            RemoteOs::Unix => format!(
                "if [ -e {p} ]; then stat -c '%s:%Y' -- {p}; fi",
                p = sh_quote(remote_path)
            ),
            RemoteOs::Windows => {
                let path = windows_native_path(remote_path);
                format!(
                    "powershell -NoProfile -NonInteractive -Command {}",
                    powershell_command_quote(&format!(
                        "if (Test-Path -LiteralPath {}) {{ $i = Get-Item -LiteralPath {}; Write-Output (\"$($i.Length):$([int64]($i.LastWriteTimeUtc - [datetime]'1970-01-01').TotalSeconds)\") }}",
                        powershell_single_quote(&path),
                        powershell_single_quote(&path)
                    ))
                )
            }
        };
        let output = self.run_ssh(&command)?;
        let trimmed = output.trim();
        if trimmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(trimmed.to_string()))
        }
    }

    pub fn run_ssh(&self, command: &str) -> Result<String> {
        let stdout = self.run_ssh_raw(command)?;
        Ok(String::from_utf8_lossy(&stdout).trim().to_string())
    }

    pub fn run_ssh_raw(&self, command: &str) -> Result<Vec<u8>> {
        run_remote_ssh_raw(&self.host, command)
    }
}

pub fn probe_remote_os_and_home(host: &str) -> Result<RemoteInfo> {
    let output = run_remote_sftp_commands(host, "pwd\n")?;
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
        bail!(
            "Could not determine remote OS for '{}' from sftp pwd output: {}",
            host,
            home
        );
    };
    let unix_capabilities = if os == RemoteOs::Unix {
        probe_unix_capabilities(host)
    } else {
        RemoteUnixCapabilities::default()
    };
    let text_transport = match os {
        RemoteOs::Unix => unix_capabilities.text_transport,
        RemoteOs::Windows => RemoteTextTransport::WindowsGzipBase64,
    };
    Ok(RemoteInfo {
        os,
        home,
        text_transport,
        tar_available: unix_capabilities.tar_available,
        find_available: unix_capabilities.find_available,
    })
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RemoteUnixCapabilities {
    text_transport: RemoteTextTransport,
    tar_available: bool,
    find_available: bool,
}

fn probe_unix_capabilities(host: &str) -> RemoteUnixCapabilities {
    let command = concat!(
        "if command -v gzip >/dev/null 2>&1; then printf 'gzip=1'; else printf 'gzip=0'; fi; printf '\\n'; ",
        "if command -v tar >/dev/null 2>&1; then printf 'tar=1'; else printf 'tar=0'; fi; printf '\\n'; ",
        "if command -v find >/dev/null 2>&1; then printf 'find=1'; else printf 'find=0'; fi"
    );
    run_remote_ssh(host, command)
        .map(|output| parse_unix_capability_probe(&output))
        .unwrap_or_default()
}

fn parse_unix_capability_probe(output: &str) -> RemoteUnixCapabilities {
    let gzip_available = output.lines().any(|line| line.trim() == "gzip=1");
    let tar_available = output.lines().any(|line| line.trim() == "tar=1");
    let find_available = output.lines().any(|line| line.trim() == "find=1");
    RemoteUnixCapabilities {
        text_transport: if gzip_available {
            RemoteTextTransport::GzipRaw
        } else {
            RemoteTextTransport::Plain
        },
        tar_available,
        find_available,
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

fn run_remote_ssh(host: &str, command: &str) -> Result<String> {
    let stdout = run_remote_ssh_raw(host, command)?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}

fn run_remote_ssh_raw(host: &str, command: &str) -> Result<Vec<u8>> {
    let child = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "StrictHostKeyChecking=accept-new",
            "-o",
            "ForwardX11=no",
            host,
            command,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Failed to run ssh for {host}"))?;
    let output = wait_with_output_timeout(
        child,
        SSH_COMMAND_TIMEOUT,
        &format!("ssh command on {host}"),
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        bail!("ssh error on {host}: {stderr}");
    }
    Ok(output.stdout)
}

pub fn run_remote_sftp_commands(host: &str, stdin: &str) -> Result<String> {
    let mut child = Command::new("sftp")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "StrictHostKeyChecking=accept-new",
            "-o",
            "ForwardX11=no",
            "-b",
            "-",
            host,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn sftp")?;

    if let Some(mut stdin_handle) = child.stdin.take() {
        stdin_handle
            .write_all(stdin.as_bytes())
            .context("Failed to write sftp batch")?;
    }

    let output = wait_with_output_timeout(child, SFTP_COMMAND_TIMEOUT, "sftp command")?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if !output.status.success() {
        if !stderr.is_empty() {
            bail!("sftp error: {}", stderr);
        }
        if stdout.is_empty() {
            bail!("sftp failed silently");
        }
        let lower = stdout.to_lowercase();
        if lower.contains("no such file")
            || lower.contains("not found")
            || lower.contains("permission denied")
            || lower.contains("failure")
            || lower.contains("couldn't")
            || lower.contains("cannot")
        {
            bail!("sftp error (stdout): {}", stdout);
        }
    }
    Ok(stdout)
}

fn wait_with_output_timeout(
    mut child: Child,
    timeout: Duration,
    operation: &str,
) -> Result<Output> {
    let stdout_reader = child.stdout.take().map(spawn_pipe_reader);
    let stderr_reader = child.stderr.take().map(spawn_pipe_reader);
    let started = Instant::now();
    loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("Failed to poll {operation}"))?
        {
            return Ok(Output {
                status,
                stdout: join_pipe_reader(stdout_reader, operation, "stdout")?,
                stderr: join_pipe_reader(stderr_reader, operation, "stderr")?,
            });
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{operation} timed out after {}s", timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn spawn_pipe_reader<R>(mut pipe: R) -> thread::JoinHandle<std::io::Result<Vec<u8>>>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut buffer = Vec::new();
        pipe.read_to_end(&mut buffer)?;
        Ok(buffer)
    })
}

fn join_pipe_reader(
    reader: Option<thread::JoinHandle<std::io::Result<Vec<u8>>>>,
    operation: &str,
    stream: &str,
) -> Result<Vec<u8>> {
    let Some(reader) = reader else {
        return Ok(Vec::new());
    };
    reader
        .join()
        .map_err(|_| eyre!("{operation} {stream} reader panicked"))?
        .with_context(|| format!("Failed to read {stream} for {operation}"))
}

pub fn sftp_quote(path: &str) -> String {
    format!("\"{}\"", path.replace('"', "\\\""))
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

pub fn windows_native_path(path: &str) -> String {
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    trimmed.replace('/', "\\")
}

fn read_text_command(remote_path: &str, info: &RemoteInfo) -> String {
    match info.text_transport {
        RemoteTextTransport::Plain => format!("cat -- {}", sh_quote(remote_path)),
        RemoteTextTransport::GzipRaw => format!("gzip -c -- {}", sh_quote(remote_path)),
        RemoteTextTransport::WindowsGzipBase64 => {
            windows_compressed_read_command(&windows_native_path(remote_path))
        }
    }
}

fn windows_compressed_read_command(path: &str) -> String {
    let script = format!(
        "$p={path};\
$bytes=[System.IO.File]::ReadAllBytes($p);\
$ms=[System.IO.MemoryStream]::new();\
$gz=[System.IO.Compression.GzipStream]::new($ms,[System.IO.Compression.CompressionMode]::Compress,$true);\
$gz.Write($bytes,0,$bytes.Length);\
$gz.Dispose();\
[Console]::Out.Write([Convert]::ToBase64String($ms.ToArray()))",
        path = powershell_single_quote(path)
    );
    let encoded = utf16le_base64(&script);
    format!(
        "powershell -NoProfile -NonInteractive -EncodedCommand {}",
        encoded
    )
}

fn utf16le_base64(value: &str) -> String {
    let bytes = value
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    BASE64_STANDARD.encode(bytes)
}

fn decode_windows_compressed_text(stdout: &[u8]) -> Result<String> {
    let encoded = std::str::from_utf8(stdout)
        .context("Remote PowerShell output is not valid UTF-8")?
        .trim();
    let compressed = BASE64_STANDARD
        .decode(encoded)
        .context("Remote PowerShell output is not valid base64")?;
    decode_gzip_text(&compressed)
}

fn decode_gzip_text(compressed: &[u8]) -> Result<String> {
    let mut decoder = GzDecoder::new(compressed);
    let mut decoded = String::new();
    decoder
        .read_to_string(&mut decoded)
        .context("Remote file is not valid UTF-8 after decompression")?;
    Ok(decoded)
}

fn parse_sftp_list_names(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            let name = line.trim();
            if name.is_empty() || name.starts_with("sftp>") {
                None
            } else {
                name.rsplit(['/', '\\']).next().map(str::to_string)
            }
        })
        .collect()
}

fn is_benign_sftp_missing_error(error: &color_eyre::Report) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("no such file")
        || message.contains("not found")
        || message.contains("couldn't stat remote file")
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn powershell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn powershell_command_quote(command: &str) -> String {
    powershell_single_quote(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    #[test]
    fn detects_windows_sftp_pwd_shape() {
        let info = parse_probe_output("Remote working directory: /C:/Users/alice").unwrap();
        assert_eq!(info.os, RemoteOs::Windows);
        assert_eq!(remote_home_for_paths(&info), "/C:/Users/alice");
    }

    #[test]
    fn detects_unix_sftp_pwd_shape() {
        let info = parse_probe_output("Remote working directory: /home/alice").unwrap();
        assert_eq!(info.os, RemoteOs::Unix);
        assert_eq!(remote_home_for_paths(&info), "/home/alice");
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
    fn converts_sftp_windows_paths_for_ssh_commands() {
        assert_eq!(
            windows_native_path("/C:/Users/alice/.codex/state_5.sqlite"),
            "C:\\Users\\alice\\.codex\\state_5.sqlite"
        );
        assert_eq!(
            windows_native_path("C:\\Users\\alice\\.codex"),
            "C:\\Users\\alice\\.codex"
        );
    }

    #[test]
    fn builds_unix_text_read_command_without_temp_file() {
        let info = test_info(RemoteOs::Unix, "/home/alice", RemoteTextTransport::Plain);

        assert_eq!(
            read_text_command("/home/alice/has 'quote'.jsonl", &info),
            "cat -- '/home/alice/has '\"'\"'quote'\"'\"'.jsonl'"
        );
    }

    #[test]
    fn builds_unix_gzip_text_read_command_when_available() {
        let info = test_info(RemoteOs::Unix, "/home/alice", RemoteTextTransport::GzipRaw);

        assert_eq!(
            read_text_command("/home/alice/has 'quote'.jsonl", &info),
            "gzip -c -- '/home/alice/has '\"'\"'quote'\"'\"'.jsonl'"
        );
    }

    #[test]
    fn builds_windows_compressed_text_read_command() {
        let info = test_info(
            RemoteOs::Windows,
            "/C:/Users/alice",
            RemoteTextTransport::WindowsGzipBase64,
        );
        let command = read_text_command("/C:/Users/alice/has 'quote'.jsonl", &info);

        assert!(command.starts_with("powershell -NoProfile -NonInteractive -EncodedCommand "));
        assert!(!command.contains("has 'quote'"));

        let encoded = command
            .split_whitespace()
            .last()
            .expect("encoded command argument");
        let bytes = BASE64_STANDARD
            .decode(encoded)
            .expect("encoded command is base64");
        let script = String::from_utf16(
            &bytes
                .chunks_exact(2)
                .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
                .collect::<Vec<_>>(),
        )
        .expect("encoded command is utf16");

        assert!(script.contains("$p='C:\\Users\\alice\\has ''quote''.jsonl';"));
        assert!(script.contains("[System.IO.File]::ReadAllBytes($p);"));
        assert!(script.contains("[System.IO.Compression.GzipStream]::new("));
        assert!(script.contains("[Convert]::ToBase64String($ms.ToArray())"));
    }

    #[test]
    fn decodes_gzip_text() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all("hello\nworld\n".as_bytes())
            .expect("write compressed text");
        let compressed = encoder.finish().expect("finish gzip");

        assert_eq!(decode_gzip_text(&compressed).unwrap(), "hello\nworld\n");
    }

    #[test]
    fn decodes_windows_compressed_text() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all("hello\nworld\n".as_bytes())
            .expect("write compressed text");
        let compressed = encoder.finish().expect("finish gzip");
        let encoded = BASE64_STANDARD.encode(compressed);

        assert_eq!(
            decode_windows_compressed_text(encoded.as_bytes()).unwrap(),
            "hello\nworld\n"
        );
    }

    #[test]
    fn wait_with_timeout_drains_large_stdout_before_exit() {
        let child = if cfg!(windows) {
            Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "$bytes = [byte[]]::new(262144); [Console]::OpenStandardOutput().Write($bytes, 0, $bytes.Length)",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn powershell")
        } else {
            Command::new("sh")
                .args(["-c", "head -c 262144 /dev/zero"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn sh")
        };

        let output = wait_with_output_timeout(child, Duration::from_secs(5), "large output")
            .expect("large output should not block on a full pipe");

        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 262144);
    }

    #[test]
    fn parses_unix_capability_probe() {
        assert_eq!(
            parse_unix_capability_probe("gzip=1\ntar=1\nfind=1\n"),
            RemoteUnixCapabilities {
                text_transport: RemoteTextTransport::GzipRaw,
                tar_available: true,
                find_available: true
            }
        );
        assert_eq!(
            parse_unix_capability_probe("gzip=0\ntar=1\n"),
            RemoteUnixCapabilities {
                text_transport: RemoteTextTransport::Plain,
                tar_available: true,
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
    fn parses_windows_sftp_ls_full_paths_as_names() {
        let output = r#"
sftp> ls -1 "/C:/Users/inter/.claude/projects/"
/C:/Users/inter/.claude/projects/project-a
/C:/Users/inter/.claude/projects/session.jsonl
C:\Users\inter\.claude\projects\legacy.jsonl
"#;

        assert_eq!(
            parse_sftp_list_names(output),
            vec!["project-a", "session.jsonl", "legacy.jsonl"]
        );
    }

    fn parse_probe_output(output: &str) -> Result<RemoteInfo> {
        let home = output
            .lines()
            .find(|line| line.contains("Remote working directory:"))
            .and_then(|line| line.split(": ").nth(1))
            .map(str::trim)
            .map(str::to_string)
            .ok_or_else(|| eyre!("sftp pwd did not produce a usable directory"))?;
        let bytes = home.as_bytes();
        let is_windows = bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':';
        let os = if is_windows {
            RemoteOs::Windows
        } else if home.starts_with('/') {
            RemoteOs::Unix
        } else {
            bail!("Could not determine remote OS");
        };
        let text_transport = match os {
            RemoteOs::Unix => RemoteTextTransport::Plain,
            RemoteOs::Windows => RemoteTextTransport::WindowsGzipBase64,
        };
        Ok(RemoteInfo {
            os,
            home,
            text_transport,
            tar_available: false,
            find_available: false,
        })
    }

    fn test_info(os: RemoteOs, home: &str, text_transport: RemoteTextTransport) -> RemoteInfo {
        RemoteInfo {
            os,
            home: home.to_string(),
            text_transport,
            tar_available: false,
            find_available: false,
        }
    }
}
