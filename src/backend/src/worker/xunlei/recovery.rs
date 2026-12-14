use super::{
    Download, FailureReason, Session,
    acceleration::{BLOCK, Source, sample, verified},
    api::Metadata,
    changed, invalid,
};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    task::JoinSet,
    time::{Instant, sleep_until},
};

// Absolute times since falling back, then repeat the last interval.
const MINUTES: [u64; 4] = [1, 3, 5, 10];
const RECHECK: Duration = Duration::from_secs(600);

struct Window {
    start: Instant,
    next: Instant,
    baseline: (Instant, u64),
}

impl Window {
    fn new(now: Instant, offset: u64, active: bool) -> Self {
        Self {
            start: now,
            next: now
                + if active {
                    Duration::from_secs(60)
                } else {
                    RECHECK
                },
            baseline: (now, offset),
        }
    }

    fn reschedule(&mut self, now: Instant, offset: u64, active: bool) {
        self.baseline = (now, offset);
        self.next = if active {
            MINUTES
                .iter()
                .map(|m| self.start + Duration::from_secs(60 * m))
                .find(|t| *t > now)
                .unwrap_or(now + RECHECK)
        } else {
            now + RECHECK
        };
    }

    fn faster(&self, now: Instant, offset: u64, elapsed: Duration) -> bool {
        let (start, bytes) = self.baseline;
        BLOCK as f64 * (now - start).as_secs_f64()
            >= 1.5 * (offset - bytes) as f64 * elapsed.as_secs_f64()
    }
}

struct Sample {
    metadata: Metadata,
    start: u64,
    bytes: Vec<u8>,
    elapsed: Duration,
}

fn active(session: &Session) -> bool {
    session
        .provider
        .membership(session.config.auth_version)
        .active
}

fn workers(session: &Session) -> u8 {
    session.provider.workers(session.config.auth_version)
}

async fn probe(
    session: Session,
    file: Download,
    hash: String,
    position: Arc<AtomicU64>,
) -> io::Result<Option<Sample>> {
    let provider = &session.provider;
    if !provider.is_current(&session) {
        return Err(changed());
    }
    if !active(&session) {
        // Check for renewal without requesting a CDN link for an expired member.
        let account = provider
            .account(&session.api, session.config.auth_version)
            .await?;
        if account != session.account {
            return Err(changed());
        }
        if !active(&session) {
            return Ok(None);
        }
    }
    let metadata = session.fresh_metadata(&file, Some(&hash)).await?;
    let url = metadata
        .preferred
        .as_ref()
        .or(metadata.link.as_ref())
        .ok_or_else(invalid)?;
    let start = position.load(Ordering::Relaxed);
    if file.source_size - start <= 2 * BLOCK || !active(&session) || workers(&session) < 2 {
        return Ok(None);
    }
    let begin = Instant::now();
    let bytes = sample(&session.content, url, start, file.source_size).await?;
    Ok(Some(Sample {
        metadata,
        start,
        bytes,
        elapsed: begin.elapsed(),
    }))
}

#[derive(Default)]
pub(super) struct Recovery {
    window: Option<Window>,
    position: Arc<AtomicU64>,
    // At most one probe. Dropping the transfer also aborts its probe.
    job: JoinSet<io::Result<Option<Sample>>>,
}

impl Recovery {
    pub(super) async fn stop(&mut self) {
        self.window = None;
        self.job.shutdown().await;
    }

    pub(super) async fn read(
        &mut self,
        source: &mut Source,
        session: &Session,
        file: &Download,
        hash: Option<&str>,
        offset: u64,
    ) -> io::Result<Option<Vec<u8>>> {
        let total = file.source_size;
        let eligible = source.single() && total - offset > 2 * BLOCK && workers(session) > 1;
        let Some(hash) = hash.filter(|s| eligible && verified(s)) else {
            if self.window.is_some() {
                self.stop().await;
            }
            return source.next(offset, total).await;
        };
        self.position.store(offset, Ordering::Relaxed);
        let window = self
            .window
            .get_or_insert_with(|| Window::new(Instant::now(), offset, active(session)));
        loop {
            let waiting = self.job.is_empty();
            tokio::select! {
                chunk = source.next(offset, total) => return chunk,
                _ = sleep_until(window.next), if waiting => {
                    self.job.spawn(probe(session.clone(), file.clone(), hash.into(), self.position.clone()));
                }
                result = self.job.join_next(), if !waiting => {
                    let now = Instant::now();
                    if let Some(Ok(Err(error))) = &result {
                        eprintln!("xunlei: recovery probe failed: {}", FailureReason::from(error));
                    }
                    if let Some(Ok(Ok(Some(mut candidate)))) = result
                        && active(session) && session.provider.is_current(session)
                        && window.faster(now, offset, candidate.elapsed)
                        && (candidate.start..candidate.start + BLOCK).contains(&offset)
                        && source.promote(candidate.metadata, candidate.start + BLOCK, total, workers(session))
                    {
                        // The ordinary response kept writing during the measurement.
                        // Commit only the suffix beyond its latest contiguous checkpoint.
                        self.window = None;
                        return Ok(Some(candidate.bytes.split_off((offset - candidate.start) as usize)));
                    }
                    eprintln!("xunlei: keeping single connection after recovery check");
                    window.reschedule(now, offset, active(session));
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../../../tests/backend/src/worker/xunlei/recovery.rs"]
mod tests;
