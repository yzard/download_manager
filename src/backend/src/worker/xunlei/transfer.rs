use super::{
    Session,
    acceleration::{Source, renew_link},
    api::Metadata,
    changed, invalid,
    recovery::Recovery,
};
use crate::worker::{
    Download, DownloadState, DownloadTransfer, FailureReason, LocalProgress, LocalProgressKind,
    ReceiveRate, TransferEvent, TransferProgress,
};

use sha1::{Digest, Sha1};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

fn partial(path: &Path, id: &str) -> PathBuf {
    path.with_file_name(format!(".xunlei-part-{id}"))
}

fn regular(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && m.nlink() == 1 => Ok(Some(m)),
        Ok(_) => Err(changed()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) fn progress(path: &Path, id: &str, total: u64) -> Option<LocalProgress> {
    let parent = path.parent()?;
    if parent.canonicalize().ok()? != parent {
        return None;
    }
    let (bytes, kind) = match regular(path).ok()? {
        Some(m) => (m.len(), LocalProgressKind::LocalFile),
        None => (
            regular(&partial(path, id)).ok()??.len(),
            LocalProgressKind::Checkpoint,
        ),
    };
    (bytes <= total).then_some(LocalProgress { bytes, total, kind })
}

#[derive(PartialEq)]
pub(super) struct Stamp(u64, u64, u64, i64, i64);
fn stamp(path: &Path, size: u64) -> io::Result<Stamp> {
    if path.canonicalize()? != path {
        return Err(changed());
    }
    let m = regular(path)?.ok_or_else(changed)?;
    if m.len() != size {
        return Err(io::Error::other(FailureReason::LocalSizeMismatch));
    }
    Ok(Stamp(m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec()))
}

// GCID hashes the concatenated binary SHA-1 digests of size-dependent blocks.
fn verify(path: &Path, size: u64, expected: &str) -> io::Result<Stamp> {
    let before = stamp(path, size)?;
    let mut input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let mut block = 256 * 1024;
    while size > 512 * block && block < 2 * 1024 * 1024 {
        block *= 2
    }
    let mut buffer = vec![0; block as usize];
    let mut digest = Sha1::new();
    let mut remaining = size;
    while remaining > 0 {
        let count = remaining.min(block);
        let bytes = &mut buffer[..count as usize];
        input.read_exact(bytes)?;
        digest.update(Sha1::digest(bytes));
        remaining -= count;
    }
    if !format!("{:x}", digest.finalize()).eq_ignore_ascii_case(expected) {
        return Err(io::Error::other(FailureReason::ChecksumMismatch));
    }
    if stamp(path, size)? != before {
        return Err(changed());
    }
    Ok(before)
}

const LINK_DELAYS: [u64; 4] = [15, 20, 25, 30];

pub struct Transfer {
    session: Session,
    recovery: Recovery,
    renewals: usize,
    retry_at: Option<tokio::time::Instant>,
    pub(super) file: Download,
    pub(super) hash: Option<String>,
    path: PathBuf,
    part: PathBuf,
    output: Option<File>,
    source: Option<Source>,
    bytes: u64,
    rate: ReceiveRate,
    existing: bool,
    completed: Option<Stamp>,
    checking: Option<tokio::task::JoinHandle<io::Result<Stamp>>>,
}

impl Transfer {
    pub(super) fn start(
        session: &Session,
        file: &Download,
        path: PathBuf,
        metadata: Metadata,
    ) -> io::Result<Self> {
        let parent = path.parent().ok_or_else(changed)?;
        if parent.canonicalize()? != parent {
            return Err(changed());
        }
        let part = partial(&path, &file.id);
        let existing = regular(&path)?.is_some();
        let mut output = None;
        let mut source = None;
        let total = file.source_size;
        let mut offset = total;
        let rate = ReceiveRate::default();
        if existing {
            stamp(&path, total)?;
        } else {
            regular(&part)?;
            let handle = OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&part)?;
            offset = handle.metadata()?.len();
            if offset > total {
                return Err(changed());
            }
            if offset < total {
                source = Some(Source::start(
                    &session.content,
                    &metadata,
                    session.provider.membership.clone(),
                    offset,
                    total,
                    session
                        .provider
                        .latest(session.config.auth_version)?
                        .workers(),
                    rate.clone(),
                )?);
            }
            output = Some(handle);
        }
        Ok(Self {
            session: session.clone(),
            recovery: Recovery::default(),
            renewals: 0,
            retry_at: None,
            file: file.clone(),
            hash: metadata.hash,
            path,
            part,
            output,
            source,
            bytes: offset,
            rate,
            existing,
            completed: None,
            checking: None,
        })
    }

    pub(super) fn stamp(&self, path: &Path) -> io::Result<Stamp> {
        if self.existing || self.path != path || regular(&self.part)?.is_some() {
            return Err(changed());
        }
        let current = stamp(path, self.file.source_size)?;
        if self.completed.as_ref() != Some(&current) {
            return Err(changed());
        }
        Ok(current)
    }

    pub(super) async fn verify_local(&self, path: &Path) -> io::Result<Stamp> {
        self.stamp(path)?;
        let expected = self.hash.clone().ok_or_else(invalid)?;
        let size = self.file.source_size;
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || verify(&path, size, &expected))
            .await
            .map_err(io::Error::other)?
    }

    fn progress(&self, status: DownloadState) -> TransferProgress {
        let speed = if status == DownloadState::Active {
            self.rate.speed()
        } else {
            0
        };
        TransferProgress {
            status,
            downloaded: self.bytes,
            total: Some(self.file.source_size),
            speed,
        }
    }

    async fn reopen(&mut self, deadline: tokio::time::Instant) -> io::Result<()> {
        tokio::time::sleep_until(deadline).await;
        let session = &self.session;
        let mut metadata = session
            .fresh_metadata(&self.file, self.hash.as_deref())
            .await?;
        let mut workers = session
            .provider
            .latest(session.config.auth_version)?
            .workers();
        if self.renewals == LINK_DELAYS.len() {
            workers = 1;
            if metadata.link.is_some() {
                metadata.preferred = None;
            }
        }
        self.source = Some(Source::start(
            &session.content,
            &metadata,
            session.provider.membership.clone(),
            self.bytes,
            self.file.source_size,
            workers,
            self.rate.clone(),
        )?);
        self.retry_at = None;
        Ok(())
    }

    async fn advance(&mut self) -> io::Result<TransferEvent> {
        if self.existing {
            return Ok(TransferEvent::Finished(
                self.progress(DownloadState::Existing),
                None,
            ));
        }
        if let Some(deadline) = self.retry_at {
            self.reopen(deadline).await?;
        }
        let size = self.file.source_size;
        if let Some(source) = &mut self.source {
            if let Some(chunk) = self
                .recovery
                .read(
                    source,
                    &self.session,
                    &self.file,
                    self.hash.as_deref(),
                    self.bytes,
                )
                .await?
            {
                if chunk.len() as u64 > size - self.bytes {
                    return Err(invalid());
                }
                self.output
                    .as_mut()
                    .ok_or_else(changed)?
                    .write_all(&chunk)?;
                self.bytes += chunk.len() as u64;
                return Ok(TransferEvent::Progress(
                    self.progress(DownloadState::Active),
                ));
            }
            self.source = None;
        }
        if self.bytes != size {
            return Err(io::Error::other(FailureReason::LocalSizeMismatch));
        }
        if let Some(handle) = self.output.take() {
            handle.sync_all()?;
            if handle.metadata()?.ino() != stamp(&self.part, size)?.1 {
                return Err(changed());
            }
            if let Some(hash) = self.hash.clone() {
                let part = self.part.clone();
                self.checking = Some(tokio::task::spawn_blocking(move || {
                    verify(&part, size, &hash)
                }));
            }
        }
        if let Some(check) = &mut self.checking {
            let result = check.await.map_err(io::Error::other)?;
            self.checking = None;
            if let Err(err) = &result
                && FailureReason::from(err) == FailureReason::ChecksumMismatch
            {
                // A bad full checkpoint cannot be resumed. Retain it for inspection.
                let bad = self.part.with_extension("corrupt");
                fs::hard_link(&self.part, bad)?;
                fs::remove_file(&self.part)?;
            }
            if result? != stamp(&self.part, size)? {
                return Err(changed());
            }
        }
        // Publish without overwriting a file created during the transfer.
        fs::hard_link(&self.part, &self.path)?;
        fs::remove_file(&self.part)?;
        self.completed = Some(stamp(&self.path, size)?);
        Ok(TransferEvent::Finished(
            self.progress(DownloadState::Complete),
            None,
        ))
    }
}

impl DownloadTransfer for Transfer {
    fn receive_rate(&self) -> Option<ReceiveRate> {
        Some(self.rate.clone())
    }
    async fn next(&mut self) -> io::Result<TransferEvent> {
        Ok(match self.advance().await {
            Ok(event) => event,
            Err(error)
                if self.renewals < LINK_DELAYS.len()
                    && (renew_link(&error)
                        || ((self.source.is_some() || self.retry_at.is_some())
                            && matches!(
                                FailureReason::from(&error),
                                FailureReason::Timeout | FailureReason::Network
                            ))) =>
            {
                self.recovery.stop().await;
                let delay = LINK_DELAYS[self.renewals];
                self.renewals += 1;
                self.retry_at = Some(tokio::time::Instant::now() + Duration::from_secs(delay));
                eprintln!(
                    "xunlei: download link retry: {} delay={delay}s",
                    FailureReason::from(&error)
                );
                if let Some(mut source) = self.source.take() {
                    source.stop().await;
                }
                self.rate.reset();
                TransferEvent::Progress(self.progress(DownloadState::Retrying))
            }
            Err(error) => TransferEvent::Finished(
                self.progress(DownloadState::Failed),
                Some(FailureReason::from(&error)),
            ),
        })
    }
    async fn stop(&mut self) -> io::Result<()> {
        self.recovery.stop().await;
        if let Some(source) = &mut self.source {
            source.stop().await;
        }
        self.source = None;
        self.output = None;
        if let Some(check) = self.checking.take() {
            let _ = check.await;
        }
        Ok(())
    }
}
