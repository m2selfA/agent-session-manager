use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use color_eyre::eyre::{Context, Result, bail, eyre};

use crate::models::{RemoteInfo, RemoteOs};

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
        let temp = tempfile::NamedTempFile::new().context("Failed to create temp file")?;
        self.download(remote_path, temp.path())?;
        std::fs::read_to_string(temp.path())
            .with_context(|| format!("Failed to read downloaded remote file {remote_path}"))
    }

    pub fn list_names(&self, remote_dir: &str) -> Result<Vec<String>> {
        let remote = self.normalize_for_sftp(remote_dir);
        let output = match self.run_sftp(&format!("ls -1 {}\n", sftp_quote(&format!("{remote}/"))))
        {
            Ok(output) => output,
            Err(err) if is_benign_sftp_missing_error(&err) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        Ok(output
            .lines()
            .filter_map(|line| {
                let name = line.trim();
                if name.is_empty() || name.starts_with("sftp>") {
                    None
                } else {
                    name.rsplit('/').next().map(str::to_string)
                }
            })
            .collect())
    }

    pub fn recursive_delete(&self, remote_path: &str) -> Result<()> {
        match self.info.os {
            RemoteOs::Unix => {
                let cmd = format!("rm -rf -- {}", sh_quote(remote_path));
                self.run_ssh(&cmd)?;
            }
            RemoteOs::Windows => {
                let cmd = format!(
                    "powershell -NoProfile -NonInteractive -Command {}",
                    powershell_command_quote(&format!(
                        "Remove-Item -LiteralPath {} -Recurse -Force -ErrorAction SilentlyContinue",
                        powershell_single_quote(remote_path)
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
                let cmd = format!(
                    "powershell -NoProfile -NonInteractive -Command {}",
                    powershell_command_quote(&format!(
                        "Move-Item -LiteralPath {} -Destination {} -Force",
                        powershell_single_quote(temp_remote_path),
                        powershell_single_quote(final_remote_path)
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
            RemoteOs::Windows => format!(
                "powershell -NoProfile -NonInteractive -Command {}",
                powershell_command_quote(&format!(
                    "if (Test-Path -LiteralPath {}) {{ $i = Get-Item -LiteralPath {}; Write-Output (\"$($i.Length):$([int64]($i.LastWriteTimeUtc - [datetime]'1970-01-01').TotalSeconds)\") }}",
                    powershell_single_quote(remote_path),
                    powershell_single_quote(remote_path)
                ))
            ),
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
        let output = Command::new("ssh")
            .args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "StrictHostKeyChecking=accept-new",
                "-o",
                "ForwardX11=no",
                &self.host,
                command,
            ])
            .output()
            .with_context(|| format!("Failed to run ssh for {}", self.host))?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if !output.status.success() {
            bail!("ssh error on {}: {}", self.host, stderr);
        }
        Ok(stdout)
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
    Ok(RemoteInfo { os, home })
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

    let output = child.wait_with_output().context("Failed to wait on sftp")?;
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

pub fn sftp_quote(path: &str) -> String {
    format!("\"{}\"", path.replace('"', "\\\""))
}

pub fn join_remote_path(remote_dir: &str, remote_os: RemoteOs, file_name: &str) -> String {
    match remote_os {
        RemoteOs::Unix => format!("{}/{}", remote_dir.trim_end_matches('/'), file_name),
        RemoteOs::Windows => format!(
            "{}\\{}",
            remote_dir.trim_end_matches(['\\', '/']),
            file_name
        ),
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
        RemoteOs::Windows => info.home.trim_start_matches('/').replace('/', "\\"),
    }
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

    #[test]
    fn detects_windows_sftp_pwd_shape() {
        let info = parse_probe_output("Remote working directory: /C:/Users/alice").unwrap();
        assert_eq!(info.os, RemoteOs::Windows);
        assert_eq!(remote_home_for_paths(&info), "C:\\Users\\alice");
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
            join_remote_path("C:\\Users\\alice", RemoteOs::Windows, ".codex"),
            "C:\\Users\\alice\\.codex"
        );
    }

    #[test]
    fn normalizes_windows_paths_for_sftp() {
        assert_eq!(
            normalize_for_sftp("C:\\Users\\alice\\.codex", RemoteOs::Windows),
            "/C:/Users/alice/.codex"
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
        Ok(RemoteInfo { os, home })
    }
}
