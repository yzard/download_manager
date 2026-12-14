use super::super::{
    Membership, Xunlei,
    tests::{credentials, entry, file, page},
};
use super::*;
use crate::settings::Settings;
use axum::{
    Json, Router,
    extract::Request,
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::sync::atomic::AtomicUsize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::{Notify, watch},
};

#[test]
fn schedule_and_minimum_gain() {
    let start = Instant::now();
    let mut w = Window::new(start, 100, true);
    assert!(w.faster(
        start + Duration::from_secs(60),
        100 + BLOCK * 4,
        Duration::from_secs(10)
    ));
    assert!(!w.faster(
        start + Duration::from_secs(60),
        100 + BLOCK * 4,
        Duration::from_secs(11)
    ));
    for minutes in [1, 3, 5, 10, 20, 30] {
        assert_eq!(w.next - start, Duration::from_secs(minutes * 60));
        w.reschedule(w.next, 100, true);
    }
    assert_eq!(Window::new(start, 0, false).next - start, RECHECK);
}

const SIZE: u64 = 3 * BLOCK;
const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Fixture {
    session: Session,
    file: Download,
    source: Source,
    slow: tokio::task::JoinHandle<()>,
    calls: Arc<AtomicUsize>,
    release: Arc<Notify>,
    ready: Arc<Notify>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.slow.abort();
    }
}

impl Fixture {
    async fn new(fail: bool) -> Self {
        let mut file = file();
        file.source_size = SIZE;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ordinary = format!("http://{}/slow", listener.local_addr().unwrap());
        let ready = Arc::new(Notify::new());
        let gate = ready.clone();
        let slow = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = [0; 2048];
            conn.read_exact(&mut buf[..4]).await.unwrap();
            conn.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\n\r\n").as_bytes())
                .await
                .unwrap();
            gate.notified().await;
            conn.write_all(b"abc").await.unwrap();
            gate.notified().await;
            conn.write_all(b"def").await.unwrap();
            std::future::pending::<()>().await;
        });
        let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", api.local_addr().unwrap());
        let mut row = entry();
        row["size"] = json!(SIZE.to_string());
        row["hash"] = json!(HASH);
        row["web_content_link"] = json!(ordinary);
        row["links"] = json!({"application/octet-stream":format!("{base}/fast")});
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let release = Arc::new(Notify::new());
        let barrier = release.clone();
        let gate = ready.clone();
        let router = Router::new().fallback(move |req: Request| {
            let row = row.clone();
            let gate = gate.clone();
            let barrier = barrier.clone();
            let counter = counter.clone();
            async move {
                match req.uri().path() {
                    "/user/me" => Json(json!({"id":"account","vip_info":[]})).into_response(),
                    "/files" => Json(page(vec![row])).into_response(),
                    "/files/f" => Json(row).into_response(),
                    "/fast" => {
                        assert!(!req.headers().contains_key("authorization"));
                        counter.fetch_add(1, Ordering::Relaxed);
                        let range = req.headers()["range"].to_str().unwrap();
                        let (a, b) = range
                            .strip_prefix("bytes=")
                            .unwrap()
                            .split_once('-')
                            .unwrap();
                        let start = a.parse::<u64>().unwrap();
                        let end = b.parse::<u64>().unwrap();
                        if start == 0 {
                            gate.notify_one();
                            barrier.notified().await;
                            if fail {
                                return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                            }
                        }
                        let mut bytes = vec![1 + (start / BLOCK) as u8; (end - start + 1) as usize];
                        if start == 0 {
                            bytes[..3].copy_from_slice(b"abc");
                        }
                        Response::builder()
                            .status(206)
                            .header("content-range", format!("bytes {start}-{end}/{SIZE}"))
                            .body(bytes.into())
                            .unwrap()
                    }
                    _ => panic!(),
                }
            }
        });
        tokio::spawn(async move { axum::serve(api, router).await.unwrap() });
        let config = credentials();
        let mut settings = Settings {
            general: Default::default(),
            baidu: Default::default(),
            xunlei: config.clone(),
        };
        settings.general.download_directory = "/tmp".into();
        let mut provider = Xunlei::new(
            watch::channel(settings).0,
            Arc::default(),
            std::path::Path::new("/unused"),
        );
        provider.user_api = base.clone();
        provider.membership.send_replace(Membership {
            expires_at: Some(4102444800),
            ..Default::default()
        });
        let session = Session {
            provider,
            api: reqwest::Client::new(),
            content: reqwest::Client::new(),
            files: format!("{base}/files"),
            account: "account".into(),
            config,
            root: "/tmp".into(),
        };
        let source = Source::start(
            &session.content,
            &Metadata {
                link: Some(ordinary),
                preferred: None,
                hash: Some(HASH.into()),
            },
            session.provider.membership.clone(),
            0,
            SIZE,
            1,
            Default::default(),
        )
        .unwrap();
        Self {
            session,
            file,
            source,
            slow,
            calls,
            release,
            ready,
        }
    }
    async fn read(&mut self, r: &mut Recovery, offset: u64) -> Vec<u8> {
        tokio::time::timeout(
            Duration::from_secs(4),
            r.read(
                &mut self.source,
                &self.session,
                &self.file,
                Some(HASH),
                offset,
            ),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    }
}

fn due() -> Recovery {
    Recovery {
        window: Some(Window::new(
            Instant::now() - Duration::from_secs(61),
            0,
            true,
        )),
        ..Default::default()
    }
}

#[tokio::test]
async fn live_body_advances_during_probe_and_only_missing_suffix_is_committed() {
    let mut f = Fixture::new(false).await;
    let mut r = due();
    assert_eq!(f.read(&mut r, 0).await, b"abc");
    assert_eq!(f.calls.load(Ordering::Relaxed), 1);
    f.release.notify_one();
    let suffix = f.read(&mut r, 3).await;
    assert_eq!(suffix.len() as u64, BLOCK - 3);
    assert!(suffix.iter().all(|v| *v == 1));
    assert_eq!(f.session.provider.membership(0).mode, Some("parallel"));
    let next = f.read(&mut r, BLOCK).await;
    assert!(next.iter().all(|v| *v == 2));
    f.source.stop().await;
}

#[tokio::test]
async fn probe_failure_leaves_original_connection_open() {
    let mut f = Fixture::new(true).await;
    let mut r = due();
    assert_eq!(f.read(&mut r, 0).await, b"abc");
    f.release.notify_one();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(150),
            r.read(&mut f.source, &f.session, &f.file, Some(HASH), 3)
        )
        .await
        .is_err()
    );
    f.ready.notify_one();
    assert_eq!(f.read(&mut r, 3).await, b"def");
    assert!(f.source.single());
    assert!(r.job.is_empty());
}

#[tokio::test]
async fn expired_membership_does_not_request_ranges_and_stop_aborts_probe() {
    let mut f = Fixture::new(false).await;
    f.session
        .provider
        .membership
        .send_modify(|m| m.expires_at = Some(1));
    assert!(
        probe(
            f.session.clone(),
            f.file.clone(),
            HASH.into(),
            Arc::default()
        )
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(f.calls.load(Ordering::Relaxed), 0);
    f.session
        .provider
        .membership
        .send_modify(|m| m.expires_at = Some(4102444800));
    let mut r = due();
    assert_eq!(f.read(&mut r, 0).await, b"abc");
    assert_eq!(r.job.len(), 1);
    r.stop().await;
    assert!(r.job.is_empty());
}

#[tokio::test]
async fn changed_remote_is_rejected_before_sampling() {
    let f = Fixture::new(false).await;
    let err = probe(
        f.session.clone(),
        f.file.clone(),
        "1".repeat(40),
        Arc::default(),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(FailureReason::from(&err), FailureReason::FileChanged);
    assert_eq!(f.calls.load(Ordering::Relaxed), 0);
}
