use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use color_eyre::eyre::{Context, Result, bail};
use uuid::Uuid;

use crate::models::RemoteInfo;
use crate::remote::{RemoteClient, join_remote_path, remote_home_for_paths};

const TRANSCRIPT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone)]
pub enum Store {
    Local(LocalStore),
    Remote(RemoteStore),
}

#[derive(Debug, Clone)]
pub struct LocalStore {
    home: PathBuf,
}

#[derive(Debug, Clone)]
pub struct RemoteStore {
    client: RemoteClient,
    home: String,
}

impl Store {
    pub fn local() -> Self {
        Self::Local(LocalStore::new(crate::config::home_dir()))
    }

    pub fn remote(client: RemoteClient) -> Self {
        Self::Remote(RemoteStore::new(client))
    }

    pub fn root_for(&self, parts: &[&str]) -> String {
        match self {
            Store::Local(store) => store.root_for(parts),
            Store::Remote(store) => store.root_for(parts),
        }
    }

    pub fn join_path(&self, base: &str, name: &str) -> String {
        match self {
            Store::Local(_) => PathBuf::from(base).join(name).display().to_string(),
            Store::Remote(store) => join_remote_path(base, store.info().os, name),
        }
    }

    pub fn exists(&self, path: &str) -> bool {
        match self {
            Store::Local(store) => store.exists(path),
            Store::Remote(store) => store.exists(path).unwrap_or(false),
        }
    }

    pub fn list_dir(&self, path: &str) -> Result<Vec<String>> {
        match self {
            Store::Local(store) => store.list_dir(path),
            Store::Remote(store) => store.list_dir(path),
        }
    }

    pub fn find_files_with_extension(&self, root: &str, ext: &str) -> Result<Option<Vec<String>>> {
        match self {
            Store::Local(_) => Ok(None),
            Store::Remote(store) => store.find_files_with_extension(root, ext),
        }
    }

    pub fn read_to_string(&self, path: &str) -> Result<String> {
        match self {
            Store::Local(store) => store.read_to_string(path),
            Store::Remote(store) => store.read_to_string(path),
        }
    }

    pub fn download_to_temp(&self, path: &str) -> Result<tempfile::NamedTempFile> {
        match self {
            Store::Local(store) => store.download_to_temp(path),
            Store::Remote(store) => store.download_to_temp(path),
        }
    }

    pub fn with_transcript_path<T>(
        &self,
        path: &str,
        read: impl FnOnce(&Path) -> Result<T>,
    ) -> Result<T> {
        match self {
            Store::Local(_) => read(Path::new(path)),
            Store::Remote(store) => {
                let temp = store.download_transcript_to_temp(path)?;
                read(temp.path())
            }
        }
    }

    pub fn remove_file(&self, path: &str) -> Result<()> {
        match self {
            Store::Local(store) => store.remove_file(path),
            Store::Remote(store) => store.remove_file(path),
        }
    }

    pub fn remove_dir_all(&self, path: &str) -> Result<()> {
        match self {
            Store::Local(store) => store.remove_dir_all(path),
            Store::Remote(store) => store.remove_dir_all(path),
        }
    }

    pub fn write_json_pretty(&self, path: &str, value: &serde_json::Value) -> Result<()> {
        match self {
            Store::Local(store) => store.write_json_pretty(path, value),
            Store::Remote(store) => store.write_json_pretty(path, value),
        }
    }

    pub fn mutate_sqlite<F>(&self, db_path: &str, mutate: F) -> Result<bool>
    where
        F: FnOnce(&Path) -> Result<bool>,
    {
        match self {
            Store::Local(store) => mutate(Path::new(&store.to_local_path(db_path))),
            Store::Remote(store) => store.mutate_sqlite(db_path, mutate),
        }
    }

    pub fn validate_under_roots(&self, path: &str, roots: &[String]) -> Result<()> {
        match self {
            Store::Local(_) => {
                let source = fs::canonicalize(path)
                    .with_context(|| format!("Failed to resolve session source {path}"))?;
                let mut saw_root = false;
                for root in roots {
                    let root_path = Path::new(root);
                    if !root_path.exists() {
                        continue;
                    }
                    saw_root = true;
                    let canonical_root = fs::canonicalize(root_path)
                        .with_context(|| format!("Failed to resolve provider root {root}"))?;
                    if source.starts_with(&canonical_root) {
                        return Ok(());
                    }
                }
                if !saw_root {
                    bail!("No existing provider roots found");
                }
                bail!("Session source path is outside provider roots: {path}");
            }
            Store::Remote(_) => {
                let normalized_source = normalize_remote_compare_path(path);
                if roots
                    .iter()
                    .any(|root| normalized_source.starts_with(&normalize_remote_compare_path(root)))
                {
                    Ok(())
                } else {
                    bail!("Session source path is outside provider roots: {path}");
                }
            }
        }
    }
}

impl LocalStore {
    pub fn new(home: PathBuf) -> Self {
        Self { home }
    }

    fn root_for(&self, parts: &[&str]) -> String {
        let mut path = self.home.clone();
        for part in parts {
            path.push(part);
        }
        path.display().to_string()
    }

    fn to_local_path(&self, path: &str) -> PathBuf {
        PathBuf::from(path)
    }

    fn exists(&self, path: &str) -> bool {
        Path::new(path).exists()
    }

    fn list_dir(&self, path: &str) -> Result<Vec<String>> {
        let dir = Path::new(path);
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        for entry in fs::read_dir(dir).with_context(|| format!("Failed to read dir {path}"))? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_string());
            }
        }
        Ok(names)
    }

    fn read_to_string(&self, path: &str) -> Result<String> {
        fs::read_to_string(path).with_context(|| format!("Failed to read {path}"))
    }

    fn download_to_temp(&self, path: &str) -> Result<tempfile::NamedTempFile> {
        let temp = tempfile::NamedTempFile::new().context("Failed to create temp file")?;
        fs::copy(path, temp.path()).with_context(|| format!("Failed to copy {path}"))?;
        Ok(temp)
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).with_context(|| format!("Failed to remove file {path}")),
        }
    }

    fn remove_dir_all(&self, path: &str) -> Result<()> {
        match fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).with_context(|| format!("Failed to remove dir {path}")),
        }
    }

    fn write_json_pretty(&self, path: &str, value: &serde_json::Value) -> Result<()> {
        crate::utils::write_json_pretty(Path::new(path), value)
            .with_context(|| format!("Failed to write JSON {path}"))
    }
}

impl RemoteStore {
    pub fn new(client: RemoteClient) -> Self {
        let home = remote_home_for_paths(client.info());
        Self { client, home }
    }

    pub fn info(&self) -> &RemoteInfo {
        self.client.info()
    }

    fn root_for(&self, parts: &[&str]) -> String {
        let mut current = self.home.clone();
        for part in parts {
            current = join_remote_path(&current, self.info().os, part);
        }
        current
    }

    fn exists(&self, path: &str) -> Result<bool> {
        Ok(self.client.fingerprint(path)?.is_some())
    }

    fn list_dir(&self, path: &str) -> Result<Vec<String>> {
        self.client.list_names(path)
    }

    fn find_files_with_extension(&self, root: &str, ext: &str) -> Result<Option<Vec<String>>> {
        self.client.find_files_with_extension(root, ext)
    }

    fn read_to_string(&self, path: &str) -> Result<String> {
        self.client.read_to_string(path)
    }

    fn download_to_temp(&self, path: &str) -> Result<tempfile::NamedTempFile> {
        self.download_to_closed_temp(path, "Failed to create temp file")
    }

    fn download_transcript_to_temp(&self, path: &str) -> Result<tempfile::NamedTempFile> {
        self.download_to_closed_temp_with_timeout(
            path,
            "Failed to create transcript temp file",
            TRANSCRIPT_DOWNLOAD_TIMEOUT,
        )
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        self.client.remove_file(path)
    }

    fn remove_dir_all(&self, path: &str) -> Result<()> {
        self.client.recursive_delete(path)
    }

    fn write_json_pretty(&self, path: &str, value: &serde_json::Value) -> Result<()> {
        let temp = tempfile::NamedTempFile::new().context("Failed to create temp file")?;
        crate::utils::write_json_pretty(temp.path(), value)?;
        let remote_tmp = format!("{path}.agent-session-manager-{}.tmp", Uuid::new_v4());
        self.client.upload(temp.path(), &remote_tmp)?;
        self.client.replace_file(&remote_tmp, path)?;
        Ok(())
    }

    fn mutate_sqlite<F>(&self, db_path: &str, mutate: F) -> Result<bool>
    where
        F: FnOnce(&Path) -> Result<bool>,
    {
        let before = self.client.fingerprint(db_path)?;
        let temp = self.download_to_closed_temp(db_path, "Failed to create temp sqlite file")?;
        let changed = mutate(temp.path())?;
        if !changed {
            return Ok(false);
        }
        let after = self.client.fingerprint(db_path)?;
        if before != after {
            bail!("Remote SQLite database changed during deletion; aborting");
        }
        let remote_tmp = format!("{db_path}.agent-session-manager-{}.tmp", Uuid::new_v4());
        self.client.upload(temp.path(), &remote_tmp)?;
        self.client.replace_file(&remote_tmp, db_path)?;
        Ok(true)
    }

    fn download_to_closed_temp(
        &self,
        path: &str,
        create_error: &'static str,
    ) -> Result<tempfile::NamedTempFile> {
        self.download_to_closed_temp_with_optional_timeout(path, create_error, None)
    }

    fn download_to_closed_temp_with_timeout(
        &self,
        path: &str,
        create_error: &'static str,
        timeout: Duration,
    ) -> Result<tempfile::NamedTempFile> {
        self.download_to_closed_temp_with_optional_timeout(path, create_error, Some(timeout))
    }

    fn download_to_closed_temp_with_optional_timeout(
        &self,
        path: &str,
        create_error: &'static str,
        timeout: Option<Duration>,
    ) -> Result<tempfile::NamedTempFile> {
        let temp_path = tempfile::NamedTempFile::new()
            .context(create_error)?
            .into_temp_path();
        let local_path = temp_path.to_path_buf();
        let _ = fs::remove_file(&local_path);
        if let Some(timeout) = timeout {
            self.client
                .download_with_timeout(path, &local_path, timeout)?;
        } else {
            self.client.download(path, &local_path)?;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&local_path)
            .with_context(|| format!("Failed to open downloaded remote file {path}"))?;
        Ok(tempfile::NamedTempFile::from_parts(file, temp_path))
    }
}

fn normalize_remote_compare_path(path: &str) -> String {
    path.replace('\\', "/").to_ascii_lowercase()
}

#[cfg(test)]
pub(crate) fn remote_store_for_test(info: RemoteInfo) -> Store {
    Store::Remote(RemoteStore {
        client: RemoteClient::from_parts_for_test("test", info.clone()),
        home: remote_home_for_paths(&info),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::RemoteOs;

    #[test]
    fn windows_remote_store_uses_sftp_native_paths_for_scanning() {
        let store = remote_store_for_test(RemoteInfo {
            os: RemoteOs::Windows,
            home: "/C:/Users/alice".to_string(),
            find_available: false,
        });

        assert_eq!(
            store.root_for(&[".claude", "projects"]),
            "/C:/Users/alice/.claude/projects"
        );
        assert_eq!(
            store.join_path("/C:/Users/alice/.claude/projects", "project"),
            "/C:/Users/alice/.claude/projects/project"
        );
    }
}
