mod acceleration;
mod api;
pub use acceleration::Membership;
mod login;
mod recovery;
mod transfer;
pub mod web_login;

use crate::settings::{Settings, XunleiSettings};
use crate::worker::{
    Download, DownloadProvider, DownloadSession, FailureReason, RemoteFile, task_id,
};
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::watch;
use transfer::Transfer;

pub use login::Xunlei;
#[derive(Clone)]
pub struct Session {
    provider: Xunlei,
    api: reqwest::Client,
    content: reqwest::Client,
    files: String,
    account: String,
    config: XunleiSettings,
    root: PathBuf,
}

fn invalid() -> io::Error {
    io::Error::other(FailureReason::InvalidResponse)
}
fn changed() -> io::Error {
    io::Error::other(FailureReason::FileChanged)
}

impl DownloadProvider for Xunlei {
    const ID: &'static str = "xunlei";
    type Session = Session;
    fn ready(&self, s: &Settings) -> bool {
        s.xunlei.validate().is_ok()
    }
    fn scan_interval(&self, s: &Settings) -> Duration {
        Duration::from_secs(s.xunlei.check_interval_seconds.into())
    }
    fn recycle_on_remove(s: &Settings) -> bool {
        s.xunlei.delete_on_remove
    }
    async fn connect(&self, s: &Settings) -> io::Result<Session> {
        s.xunlei.validate().map_err(io::Error::other)?;
        s.general.validate().map_err(io::Error::other)?;
        let api = api::client(&s.xunlei)?;
        let account = self.account(&api, s.xunlei.auth_version).await?;
        s.general.prepare_destination()?;
        Ok(Session {
            provider: self.clone(),
            // Signed download URLs never receive the API client's credentials.
            content: reqwest::Client::builder()
                .https_only(true)
                .connect_timeout(Duration::from_secs(30))
                .read_timeout(Duration::from_secs(120))
                .build()
                .map_err(api::network)?,
            api,
            account,
            files: api::FILES.into(),
            config: s.xunlei.clone(),
            root: s.general.download_directory.clone().into(),
        })
    }
}

impl Session {
    async fn fresh_metadata(
        &self,
        file: &Download,
        hash: Option<&str>,
    ) -> io::Result<api::Metadata> {
        if !self.provider.is_current(self) {
            return Err(changed());
        }
        let metadata = self.lookup(file).await?.ok_or_else(changed)?;
        if !self.provider.is_current(self) || metadata.hash.as_deref() != hash {
            return Err(changed());
        }
        Ok(metadata)
    }

    fn destination(&self, path: &str) -> io::Result<PathBuf> {
        let scope = crate::settings::monitor_roots(&self.config.monitor_directory)
            .map(|root| root.trim_end_matches('/'))
            .find(|root| {
                path.strip_prefix(root)
                    .is_some_and(|suffix| suffix.starts_with('/'))
            })
            .ok_or_else(changed)?;
        let relative = path
            .strip_prefix(scope)
            .and_then(|p| p.strip_prefix('/'))
            .ok_or_else(changed)?;
        if !relative.split('/').all(XunleiSettings::valid_name) {
            return Err(changed());
        }
        let mut output = self.root.clone();
        if let Some(name) = Path::new(scope).file_name() {
            output.push(name);
        }
        Ok(output.join(relative))
    }

    fn allowed(&self, s: &Settings, file: &Download, automatic: bool) -> bool {
        self.current(s)
            && self.contains(&file.path)
            && if automatic {
                s.xunlei.delete_after_download
            } else {
                s.xunlei.delete_on_remove
            }
    }
}

impl DownloadSession for Session {
    type Transfer = Transfer;
    fn local_path(&self, path: &str) -> Option<PathBuf> {
        self.destination(path).ok()
    }
    fn account(&self) -> &str {
        &self.account
    }
    fn current(&self, s: &Settings) -> bool {
        let latest = &s.xunlei;
        self.config.auth_version == latest.auth_version
            && (self.config.access_token == latest.access_token
                || latest.account_id.as_deref() == Some(self.account()))
            && (self.config.captcha_token == latest.captcha_token
                || latest.account_id.as_deref() == Some(self.account()))
            && self.config.device_id == latest.device_id
            && self.config.client_id == latest.client_id
            && self.config.monitor_directory == latest.monitor_directory
            && self.root == Path::new(&s.general.download_directory)
    }
    fn contains(&self, path: &str) -> bool {
        self.destination(path).is_ok()
    }
    fn listed_size(&self, bytes: u64) -> u64 {
        bytes
    }
    async fn list(&self) -> io::Result<Vec<RemoteFile>> {
        self.scan().await
    }
    async fn read_local_progress(&self, mut files: Vec<RemoteFile>) -> io::Result<Vec<RemoteFile>> {
        for file in &mut files {
            let id = task_id(Xunlei::ID, &self.account, &file.id, &file.path, file.size);
            file.local_progress =
                transfer::progress(&self.destination(&file.path)?, &id, file.size);
        }
        Ok(files)
    }
    async fn start(&self, file: &Download) -> io::Result<Transfer> {
        let metadata = self.lookup(file).await?.ok_or_else(changed)?;
        let path = self.destination(&file.path)?;
        crate::settings::prepare_under(&self.root, path.parent().ok_or_else(changed)?)?;
        Transfer::start(self, file, path, metadata)
    }
    async fn recycle(
        &self,
        file: &Download,
        settings: &watch::Receiver<Settings>,
    ) -> io::Result<()> {
        if !self.allowed(&settings.borrow(), file, false) {
            return Err(changed());
        }
        if self.lookup(file).await?.is_none() {
            return Ok(());
        }
        if !self.allowed(&settings.borrow(), file, false) {
            return Err(changed());
        }
        self.trash(file).await
    }
    async fn after_complete(
        &self,
        t: &Transfer,
        settings: &watch::Receiver<Settings>,
    ) -> io::Result<bool> {
        let file = &t.file;
        if !self.allowed(&settings.borrow(), file, true) {
            return Ok(false);
        }
        let path = self.destination(&file.path)?;
        let stamp = t.verify_local(&path).await?;
        let fresh = self.lookup(file).await?.ok_or_else(changed)?;
        if !self.allowed(&settings.borrow(), file, true)
            || fresh.hash != t.hash
            || t.stamp(&path)? != stamp
        {
            return Err(changed());
        }
        self.trash(file).await?;
        Ok(true)
    }
}

#[cfg(test)]
#[path = "../../../../tests/backend/plugins/xunlei/mod.rs"]
mod tests;
