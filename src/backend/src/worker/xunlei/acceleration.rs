use super::{
    api::{Metadata, network},
    invalid,
};
use crate::{
    auth,
    worker::{FailureReason, ReceiveRate},
};
use reqwest::{
    Client, Response, StatusCode,
    header::{CONTENT_RANGE, RANGE},
};
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, io, time::Duration};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::watch;
use tokio::task::JoinSet;

#[derive(Clone, Copy, Default, Serialize)]
pub struct Membership {
    #[serde(skip)]
    pub(super) revision: u64,
    pub active: bool,
    pub mode: Option<&'static str>,
    pub expires_at: Option<i64>,
}

fn expiry(v: &Value) -> Option<i64> {
    let time = OffsetDateTime::parse(v.as_str()?, &Rfc3339).ok()?;
    Some(time.unix_timestamp())
}

impl Membership {
    pub(super) fn parse(me: &Value, revision: u64) -> Self {
        // An explicit inactive flag takes precedence over an old list of benefits.
        let info = me["vip_info"].as_array().filter(|rows| !rows.is_empty());
        let expires_at = if let Some(rows) = info {
            rows.iter()
                .filter(|row| {
                    let v = &row["is_vip"];
                    v == "1" || v == 1 || v == true
                })
                .filter_map(|row| expiry(&row["expire_time"]))
                .max()
        } else {
            me["vips"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| row["id"].as_str().is_some_and(|id| id.starts_with("vip")))
                .filter_map(|row| expiry(&row["expires_at"]))
                .max()
        };
        Self {
            revision,
            active: false,
            mode: None,
            expires_at,
        }
        .current()
    }

    pub(super) fn current(mut self) -> Self {
        self.active = self
            .expires_at
            .is_some_and(|end| auth::now().is_ok_and(|now| now < end));
        self
    }
}

fn url(value: &Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value["url"].as_str())
        .filter(|s| !s.is_empty())
}

// Only use original file representations. The first media is often a transcode.
pub(super) fn links(data: &Value) -> (Option<String>, Option<String>) {
    let ordinary = url(&data["web_content_link"]).or_else(|| url(&data["original_url"]));
    // Xunlei often repeats the ordinary URL in the binary slot. Keep looking
    // for a distinct original instead of treating that duplicate as a VIP link.
    let distinct = |link: &&str| Some(*link) != ordinary;
    let preferred = url(&data["links"]["application/octet-stream"])
        .filter(distinct)
        .or_else(|| {
            data["medias"]
                .as_array()?
                .iter()
                .filter(|media| media["is_origin"] == true)
                .filter_map(|media| url(&media["link"]))
                .find(distinct)
        })
        .or_else(|| url(&data["url"]).filter(distinct));
    (ordinary.map(str::to_owned), preferred.map(str::to_owned))
}

async fn open(
    client: &Client,
    url: &str,
    start: u64,
    end: u64,
    total: u64,
    range: bool,
) -> io::Result<Response> {
    let mut request = client.get(url);
    if range {
        request = request.header(RANGE, format!("bytes={start}-{}", end - 1));
    } else if start > 0 {
        request = request.header(RANGE, format!("bytes={start}-"));
    }
    let response = request.send().await.map_err(network)?;
    let code = response.status().as_u16();
    if matches!(code, 401 | 403 | 410 | 502..=504) {
        return Err(io::Error::other(FailureReason::ProviderError(code.into())));
    }
    let valid = match response.status() {
        StatusCode::OK => start == 0 && end == total && !range,
        StatusCode::PARTIAL_CONTENT => {
            let expected = format!("bytes {start}-{}/{total}", end - 1);
            response
                .headers()
                .get(CONTENT_RANGE)
                .is_some_and(|v| v == expected.as_str())
        }
        _ => false,
    };
    if !valid || response.content_length().is_some_and(|n| n != end - start) {
        return Err(invalid());
    }
    Ok(response)
}

pub(super) const BLOCK: u64 = 8 * 1024 * 1024;
pub(super) fn verified(hash: &str) -> bool {
    hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}
const IDLE: Duration = Duration::from_secs(30);
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(10)];

pub(super) fn renew_link(error: &io::Error) -> bool {
    matches!(
        FailureReason::from(error),
        FailureReason::ProviderError(401 | 403 | 410 | 502..=504)
    )
}

async fn fill_range(
    client: &Client,
    url: &str,
    range: std::ops::Range<u64>,
    total: u64,
    idle: Duration,
    bytes: &mut Vec<u8>,
    rate: Option<&ReceiveRate>,
) -> io::Result<()> {
    let (start, end) = (range.start, range.end);
    use tokio::time::{Instant, timeout_at};
    let length = (end - start) as usize;
    let mut response = open(client, url, start + bytes.len() as u64, end, total, true).await?;
    let mut deadline = Instant::now() + idle;
    while let Some(chunk) = timeout_at(deadline, response.chunk())
        .await
        .map_err(|_| io::Error::other(FailureReason::Timeout))?
        .map_err(network)?
    {
        if chunk.len() > length - bytes.len() {
            return Err(invalid());
        }
        if !chunk.is_empty() {
            if let Some(rate) = rate {
                rate.record(chunk.len());
            }
            bytes.extend_from_slice(&chunk);
            deadline = Instant::now() + idle;
        }
    }
    if bytes.len() != length {
        return Err(io::Error::other(FailureReason::Network));
    }
    Ok(())
}

pub(super) async fn sample(
    client: &Client,
    url: &str,
    start: u64,
    total: u64,
) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(BLOCK as usize);
    tokio::time::timeout(
        Duration::from_secs(20),
        fill_range(
            client,
            url,
            start..start + BLOCK,
            total,
            IDLE,
            &mut bytes,
            None,
        ),
    )
    .await
    .map_err(|_| io::Error::other(FailureReason::Timeout))??;
    Ok(bytes)
}

// Opening the connection has its own timeout. Only count inactivity after
// headers arrive, and reset the clock on every nonempty body fragment.
async fn read_range(
    client: &Client,
    url: &str,
    start: u64,
    end: u64,
    total: u64,
    idle: Duration,
    rate: &ReceiveRate,
) -> io::Result<(u64, Vec<u8>)> {
    use tokio::time::sleep;
    let length = (end - start) as usize;
    let mut bytes = Vec::with_capacity(length);
    let mut delays = RETRY_DELAYS.into_iter();
    loop {
        let read = fill_range(client, url, start..end, total, idle, &mut bytes, Some(rate)).await;
        let Err(err) = read else {
            return Ok((start, bytes));
        };
        let reason = FailureReason::from(&err);
        if bytes.len() == length
            || !matches!(
                reason,
                FailureReason::Timeout
                    | FailureReason::Network
                    | FailureReason::ProviderError(502..=504)
            )
        {
            return Err(err);
        }
        let Some(delay) = delays.next() else {
            return Err(err);
        };
        eprintln!("xunlei: range retry: {reason} delay={}s", delay.as_secs());
        sleep(delay).await;
    }
}

// Only the transfer writes to disk. Read ahead one block per worker and hand
// them back in order so the existing file length stays a valid resume offset.
struct Ranges {
    lanes: usize,
    client: Client,
    url: String,
    total: u64,
    scheduled: u64,
    jobs: JoinSet<io::Result<(u64, Vec<u8>)>>,
    ready: BTreeMap<u64, Vec<u8>>,
}

impl Ranges {
    fn new(client: &Client, url: &str, offset: u64, total: u64, workers: u8) -> Option<Self> {
        if total - offset <= BLOCK || workers < 2 {
            return None;
        }
        Some(Self {
            client: client.clone(),
            lanes: usize::from(workers),
            url: url.into(),
            total,
            scheduled: offset,
            jobs: JoinSet::new(),
            ready: BTreeMap::new(),
        })
    }

    async fn next(&mut self, offset: u64, rate: &ReceiveRate) -> io::Result<Vec<u8>> {
        while self.jobs.len() + self.ready.len() < self.lanes && self.scheduled < self.total {
            let start = self.scheduled;
            let total = self.total;
            let end = start.saturating_add(BLOCK).min(total);
            self.scheduled = end;
            let client = self.client.clone();
            let url = self.url.clone();
            let rate = rate.clone();
            self.jobs.spawn(async move {
                read_range(&client, &url, start, end, total, IDLE, &rate).await
            });
        }
        loop {
            if let Some(bytes) = self.ready.remove(&offset) {
                return Ok(bytes);
            }
            let (start, bytes) = self
                .jobs
                .join_next()
                .await
                .ok_or_else(invalid)?
                .map_err(|_| invalid())??;
            self.ready.insert(start, bytes);
        }
    }

    async fn stop(&mut self) {
        self.jobs.shutdown().await;
        self.ready.clear();
    }
}

pub(super) struct Source {
    rate: ReceiveRate,
    client: Client,
    membership: watch::Sender<Membership>,
    ordinary: Option<String>,
    preferred: Option<String>,
    ranges: Option<Ranges>,
    body: Option<Response>,
    using_preferred: bool,
    restored: bool,
}

impl Drop for Source {
    fn drop(&mut self) {
        self.set_mode(None);
    }
}

impl Source {
    pub(super) fn single(&self) -> bool {
        self.ranges.is_none()
    }

    pub(super) fn promote(
        &mut self,
        metadata: Metadata,
        offset: u64,
        total: u64,
        workers: u8,
    ) -> bool {
        let Some(url) = metadata.preferred.as_ref().or(metadata.link.as_ref()) else {
            return false;
        };
        let Some(ranges) = Ranges::new(&self.client, url, offset, total, workers) else {
            return false;
        };
        self.ranges = Some(ranges);
        self.restored = true;
        self.body = None;
        self.ordinary = metadata.link;
        self.preferred = metadata.preferred;
        self.using_preferred = false;
        self.set_mode(Some("parallel"));
        eprintln!("xunlei: parallel transfer restored workers={workers}");
        true
    }

    fn set_mode(&self, mode: Option<&'static str>) {
        self.membership.send_modify(|state| state.mode = mode);
    }

    pub(super) async fn stop(&mut self) {
        if let Some(ranges) = &mut self.ranges {
            ranges.stop().await;
        }
    }

    pub(super) fn start(
        client: &Client,
        metadata: &Metadata,
        membership: watch::Sender<Membership>,
        offset: u64,
        total: u64,
        workers: u8,
        rate: ReceiveRate,
    ) -> io::Result<Self> {
        let accelerate =
            membership.borrow().current().active && metadata.hash.as_deref().is_some_and(verified);
        let preferred = metadata
            .preferred
            .clone()
            .filter(|_| accelerate || metadata.link.is_none());
        let url = preferred
            .as_ref()
            .or(metadata.link.as_ref())
            .ok_or_else(invalid)?;
        let ranges = if accelerate {
            Ranges::new(client, url, offset, total, workers)
        } else {
            None
        };
        let source = Self {
            rate,
            client: client.clone(),
            membership,
            ordinary: metadata.link.clone(),
            preferred,
            ranges,
            body: None,
            using_preferred: false,
            restored: false,
        };
        if source.ranges.is_some() {
            source.set_mode(Some("parallel"));
            eprintln!("xunlei: parallel transfer started workers={workers}");
        }
        Ok(source)
    }

    async fn connect(&mut self, offset: u64, total: u64) -> io::Result<()> {
        let active = self.membership.borrow().current().active;
        if let Some(url) = &self.preferred
            && (active || self.ordinary.is_none())
        {
            match open(&self.client, url, offset, total, total, false).await {
                Ok(response) => {
                    self.using_preferred = true;
                    self.set_mode(Some("original"));
                    self.body = Some(response);
                    return Ok(());
                }
                Err(e) if renew_link(&e) || self.ordinary.is_none() => return Err(e),
                Err(_) => {}
            }
        }
        let url = self.ordinary.as_ref().ok_or_else(invalid)?;
        self.body = Some(open(&self.client, url, offset, total, total, false).await?);
        self.using_preferred = false;
        self.set_mode(Some("standard"));
        Ok(())
    }

    pub(super) async fn next(&mut self, offset: u64, total: u64) -> io::Result<Option<Vec<u8>>> {
        if let Some(ranges) = &mut self.ranges {
            if offset == total {
                return Ok(None);
            }
            let active = self.membership.borrow().current().active;
            if active {
                match ranges.next(offset, &self.rate).await {
                    Ok(bytes) => return Ok(Some(bytes)),
                    Err(err) if renew_link(&err) && (!self.restored || self.ordinary.is_none()) => {
                        return Err(err);
                    }
                    Err(err) => eprintln!("xunlei: range failed: {}", FailureReason::from(&err)),
                }
            }
            ranges.stop().await;
            self.ranges = None;
            if self.ordinary.is_some() {
                self.preferred = None;
            }
            eprintln!("xunlei: resuming with a single connection");
        }
        loop {
            if self.using_preferred
                && offset < total
                && self.ordinary.is_some()
                && !self.membership.borrow().current().active
            {
                self.preferred = None;
                self.body = None;
            }
            if self.body.is_none() {
                self.connect(offset, total).await?
            }
            let result = self.body.as_mut().ok_or_else(invalid)?.chunk().await;
            match result {
                Ok(Some(bytes)) => {
                    self.rate.record(bytes.len());
                    return Ok(Some(bytes.to_vec()));
                }
                Ok(None) if offset == total => return Ok(None),
                _ if self.using_preferred && self.ordinary.is_some() && offset < total => {
                    self.body = None;
                    self.preferred = None;
                }
                Ok(None) => return Err(io::Error::other(FailureReason::LocalSizeMismatch)),
                Err(error) => return Err(network(error)),
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../../../tests/backend/src/worker/xunlei/acceleration.rs"]
mod tests;
