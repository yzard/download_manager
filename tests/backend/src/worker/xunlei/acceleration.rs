use super::*;
use axum::{Router, body::Body, extract::Request, response::Response as Reply};
use serde_json::json;
use std::sync::{Arc, Mutex};

fn member() -> Membership {
    Membership::parse(
        &json!({"vip_info":[{"is_vip":"0"},{"is_vip":"1","expire_time":"2099-05-01T08:00:00+08:00"}]}),
        5,
    )
}

#[test]
fn distinguishes_current_expired_and_inactive_membership() {
    let active = member();
    assert!(active.active);
    assert_eq!(active.expires_at, expiry(&json!("2099-05-01T00:00:00Z")));
    for data in [
        json!({"vip_info":[{"is_vip":"1","expire_time":"2000-01-01T00:00:00Z"}]}),
        json!({"vip_info":[{"is_vip":"0"}],"vips":[{"id":"vip2","expires_at":"2099-01-01T00:00:00Z"}]}),
        json!({"vip_info":[{"is_vip":true,"expire_time":"invalid"}]}),
        json!({}),
    ] {
        assert!(!Membership::parse(&data, 0).active);
    }
    assert!(
        Membership::parse(
            &json!({"vips":[{"id":"vip2","expires_at":"2099-01-01T00:00:00Z"}]}),
            0
        )
        .active
    );
}

#[test]
fn selects_binary_or_explicit_original_never_transcode() {
    let mut data = json!({"links":{"application/octet-stream":{"url":"binary"}},"medias":[{"link":{"url":"preview"}},{"is_origin":true,"link":{"url":"original"}}],"web_content_link":{"url":"ordinary"}});
    assert_eq!(
        links(&data),
        (Some("ordinary".into()), Some("binary".into()))
    );
    data["links"]["application/octet-stream"] = json!("ordinary");
    assert_eq!(links(&data).1.as_deref(), Some("original"));
    data["links"] = Value::Null;
    assert_eq!(links(&data).1.as_deref(), Some("original"));
    data["medias"][1]["is_origin"] = json!(false);
    assert_eq!(links(&data).1, None);
}

const TOTAL: u64 = BLOCK * 5 + 17;

struct Server {
    metadata: Metadata,
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl Server {
    async fn new(failure: Option<u16>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(vec![]));
        let log = calls.clone();
        let app = Router::new().fallback(move |req: Request| {
            let log = log.clone();
            async move {
                assert!(req.headers().get("authorization").is_none());
                let range = req
                    .headers()
                    .get("range")
                    .map(|v| v.to_str().unwrap())
                    .unwrap_or("bytes=0-");
                let vip = req.uri().path() == "/preferred";
                log.lock()
                    .unwrap()
                    .push((req.uri().path().into(), range.into()));
                let (a, b) = range
                    .strip_prefix("bytes=")
                    .unwrap()
                    .split_once('-')
                    .unwrap();
                let start = a.parse::<u64>().unwrap();
                let end = if b.is_empty() {
                    TOTAL - 1
                } else {
                    b.parse().unwrap()
                };
                if vip && let Some(code) = failure {
                    return Reply::builder()
                        .status(code)
                        .header("content-range", "bytes 0-0/1")
                        .body(Body::empty())
                        .unwrap();
                }
                if vip && start < BLOCK {
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                }
                let body = vec![(start / BLOCK) as u8; (end - start + 1) as usize];
                Reply::builder()
                    .status(206)
                    .header("content-range", format!("bytes {start}-{end}/{TOTAL}"))
                    .body(Body::from(body))
                    .unwrap()
            }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            metadata: Metadata {
                link: Some(format!("{base}/ordinary")),
                preferred: Some(format!("{base}/preferred")),
                hash: Some("a".repeat(40)),
            },
            calls,
        }
    }
    fn start(&self, state: &watch::Sender<Membership>, offset: u64) -> Source {
        Source::start(
            &Client::new(),
            &self.metadata,
            state.clone(),
            offset,
            TOTAL,
            8,
            ReceiveRate::default(),
        )
        .unwrap()
    }
}

#[tokio::test]
async fn ordered_bounded_ranges_survive_interrupted_poll_and_short_tail() {
    let server = Server::new(None).await;
    let state = watch::channel(member()).0;
    let mut src = server.start(&state, 0);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(5), src.next(0, TOTAL))
            .await
            .is_err()
    );
    let mut offset = 0;
    while let Some(data) = src.next(offset, TOTAL).await.unwrap() {
        assert!(data.iter().all(|b| *b == (offset / BLOCK) as u8));
        offset += data.len() as u64;
    }
    assert_eq!(offset, TOTAL);
    assert_eq!(state.borrow().mode, Some("parallel"));
    assert_eq!(server.calls.lock().unwrap().len(), 6);
    drop(src);
    assert_eq!(state.borrow().mode, None);
}

#[tokio::test]
async fn expiry_discards_read_ahead_and_resumes_at_exact_checkpoint() {
    let server = Server::new(None).await;
    let state = watch::channel(member()).0;
    let mut src = server.start(&state, 7);
    let first = src.next(7, TOTAL).await.unwrap().unwrap();
    assert_eq!(first.len() as u64, BLOCK);
    state.send_modify(|m| m.expires_at = Some(1));
    let mut offset = BLOCK + 7;
    while let Some(data) = src.next(offset, TOTAL).await.unwrap() {
        offset += data.len() as u64;
    }
    assert_eq!(offset, TOTAL);
    assert_eq!(state.borrow().mode, Some("standard"));
    assert_eq!(
        server.calls.lock().unwrap().last().unwrap(),
        &("/ordinary".into(), format!("bytes={}-", BLOCK + 7))
    );
}

#[tokio::test]
async fn denied_ignored_or_invalid_range_falls_back_without_restarting() {
    for code in [200, 206] {
        let server = Server::new(Some(code)).await;
        let state = watch::channel(member()).0;
        let mut src = server.start(&state, 11);
        assert!(src.next(11, TOTAL).await.unwrap().is_some());
        assert_eq!(state.borrow().mode, Some("standard"));
        assert!(
            server
                .calls
                .lock()
                .unwrap()
                .contains(&("/ordinary".into(), "bytes=11-".into()))
        );
    }
}

#[tokio::test]
async fn expired_membership_uses_only_standard_and_renewal_enables_preferred() {
    let server = Server::new(None).await;
    let state = watch::channel(Membership::default()).0;
    let offset = TOTAL - 4;
    let mut src = server.start(&state, offset);
    assert_eq!(src.next(offset, TOTAL).await.unwrap().unwrap().len(), 4);
    assert_eq!(src.rate.speed(), 4);
    assert_eq!(state.borrow().mode, Some("standard"));
    drop(src);
    state.send_replace(member());
    let mut src = server.start(&state, offset);
    assert_eq!(src.next(offset, TOTAL).await.unwrap().unwrap().len(), 4);
    assert_eq!(state.borrow().mode, Some("original"));
    assert_eq!(server.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn slow_range_retries_only_the_unreceived_suffix() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/file", listener.local_addr().unwrap());
    let peer = tokio::spawn(async move {
        let mut held = Vec::new();
        for (begin, body) in [(0, "abc"), (3, "def")] {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = vec![0; 2048];
            let mut n = 0;
            while !buf[..n].ends_with(b"\r\n\r\n") {
                let got = conn.read(&mut buf[n..]).await.unwrap();
                assert_ne!(got, 0);
                n += got;
            }
            assert!(
                String::from_utf8_lossy(&buf[..n])
                    .to_lowercase()
                    .contains(&format!("range: bytes={begin}-5"))
            );
            conn.write_all(format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {begin}-5/6\r\nContent-Length: {}\r\n\r\n{body}",6-begin).as_bytes()).await.unwrap();
            held.push(conn);
        }
    });
    let (_, bytes) = read_range(
        &Client::new(),
        &url,
        0,
        6,
        6,
        std::time::Duration::from_millis(250),
        &ReceiveRate::default(),
    )
    .await
    .unwrap();
    peer.await.unwrap();
    assert_eq!(bytes, b"abcdef");
}

#[tokio::test]
async fn configured_limit_bounds_inflight_and_ready_blocks() {
    let server = Server::new(None).await;
    let client = Client::new();
    let url = server.metadata.preferred.unwrap();
    assert!(Ranges::new(&client, &url, 0, TOTAL, 1).is_none());
    for workers in [2, 4, 8] {
        let mut ranges = Ranges::new(&client, &url, 0, TOTAL, workers).unwrap();
        ranges.next(0, &ReceiveRate::default()).await.unwrap();
        assert_eq!(ranges.scheduled, TOTAL.min(BLOCK * u64::from(workers)));
        ranges.stop().await;
    }
}

#[tokio::test]
async fn expired_ranges_request_link_renewal_without_retrying_stale_url() {
    for code in [401, 403, 410] {
        let server = Server::new(Some(code)).await;
        let state = watch::channel(member()).0;
        let mut source = server.start(&state, 0);
        let error = source.next(0, TOTAL).await.unwrap_err();
        assert!(renew_link(&error));
        source.stop().await;
        assert!(
            server
                .calls
                .lock()
                .unwrap()
                .iter()
                .all(|(path, _)| path == "/preferred")
        );
    }
}

#[tokio::test]
async fn gateway_errors_back_off_twice_before_renewal() {
    let server = Server::new(Some(503)).await;
    let start = tokio::time::Instant::now();
    let result = read_range(
        &Client::new(),
        server.metadata.preferred.as_deref().unwrap(),
        0,
        10,
        TOTAL,
        IDLE,
        &ReceiveRate::default(),
    )
    .await;
    assert!(renew_link(&result.unwrap_err()));
    assert_eq!(server.calls.lock().unwrap().len(), 3);
    assert!(start.elapsed() >= Duration::from_secs(15));
}

#[tokio::test]
async fn small_continuous_chunks_are_not_stalled() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/file", listener.local_addr().unwrap());
    let peer = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut buf = [0; 2048];
        assert!(conn.read(&mut buf).await.unwrap() > 0);
        conn.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-5/6\r\nContent-Length: 6\r\n\r\n").await.unwrap();
        for b in b"abcdef" {
            tokio::time::sleep(Duration::from_millis(75)).await;
            conn.write_all(&[*b]).await.unwrap();
        }
    });
    let rate = ReceiveRate::default();
    let client = Client::new();
    let read = read_range(&client, &url, 0, 6, 6, Duration::from_millis(300), &rate);
    tokio::pin!(read);
    assert!(
        tokio::time::timeout(Duration::from_millis(250), &mut read)
            .await
            .is_err()
    );
    assert!((1..6).contains(&rate.speed()));
    let (_, data) = read.await.unwrap();
    peer.await.unwrap();
    assert_eq!(data, b"abcdef");
}
