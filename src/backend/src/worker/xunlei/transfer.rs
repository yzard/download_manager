use super::{
    api::{Metadata, network},
    changed, invalid,
};
use crate::worker::{
    Download, DownloadState, DownloadTransfer, FailureReason, LocalProgress, LocalProgressKind,
    TransferEvent, TransferProgress,
};
use reqwest::{
    Client, Response, StatusCode,
    header::{CONTENT_RANGE, RANGE},
};
use sha1::{Digest, Sha1};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Instant,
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

fn validate_range(response: &Response, offset: u64, total: u64) -> io::Result<()> {
    let expected = format!("bytes {offset}-{}/{total}", total - 1);
    let valid = match response.status() {
        StatusCode::OK => offset == 0,
        StatusCode::PARTIAL_CONTENT => response
            .headers()
            .get(CONTENT_RANGE)
            .is_some_and(|v| v == expected.as_str()),
        _ => false,
    };
    if !valid
        || response
            .content_length()
            .is_some_and(|n| n != total - offset)
    {
        return Err(invalid());
    }
    Ok(())
}

pub struct Transfer {
    pub(super) file: Download,
    pub(super) hash: Option<String>,
    path: PathBuf,
    part: PathBuf,
    output: Option<File>,
    body: Option<Response>,
    bytes: u64,
    started: Instant,
    offset: u64,
    existing: bool,
    completed: Option<Stamp>,
    checking: Option<tokio::task::JoinHandle<io::Result<Stamp>>>,
}

impl Transfer {
    pub(super) async fn start(
        client: &Client,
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
        let mut body = None;
        let total = file.source_size;
        let mut offset = total;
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
                let mut request = client.get(metadata.link.ok_or_else(invalid)?);
                if offset > 0 {
                    request = request.header(RANGE, format!("bytes={offset}-"))
                }
                let response = request.send().await.map_err(network)?;
                validate_range(&response, offset, total)?;
                body = Some(response);
            }
            output = Some(handle);
        }
        Ok(Self {
            file: file.clone(),
            hash: metadata.hash,
            path,
            part,
            output,
            body,
            bytes: offset,
            started: Instant::now(),
            offset,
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
            ((self.bytes - self.offset) as f64 / self.started.elapsed().as_secs_f64().max(0.001))
                as u64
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

    async fn advance(&mut self) -> io::Result<TransferEvent> {
        if self.existing {
            return Ok(TransferEvent::Finished(
                self.progress(DownloadState::Existing),
                None,
            ));
        }
        let size = self.file.source_size;
        if let Some(body) = &mut self.body {
            if let Some(chunk) = body.chunk().await.map_err(network)? {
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
            self.body = None;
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
    async fn next(&mut self) -> io::Result<TransferEvent> {
        Ok(match self.advance().await {
            Ok(event) => event,
            Err(error) => TransferEvent::Finished(
                self.progress(DownloadState::Failed),
                Some(FailureReason::from(&error)),
            ),
        })
    }
    async fn stop(&mut self) -> io::Result<()> {
        self.body = None;
        self.output = None;
        if let Some(check) = self.checking.take() {
            let _ = check.await;
        }
        Ok(())
    }
}
