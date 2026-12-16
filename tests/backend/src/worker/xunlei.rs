use super::*;
use crate::worker::{DownloadState, DownloadTransfer, TransferEvent, TransferProgress};
use axum::{
    Json, Router,
    extract::Request,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs,
    sync::{Arc, Mutex},
};

pub(super) fn entry() -> Value {
    json!({"id":"f","name":"a.bin","parent_id":"","kind":"drive#file","size":"3","phase":"PHASE_TYPE_COMPLETE","trashed":false})
}
pub(super) fn page(files: Vec<Value>) -> Value {
    json!({"files":files,"next_page_token":""})
}

pub(super) fn file() -> Download {
    Download {
        id: queue::task_id("xunlei", "account", "f", "/a.bin", 3),
        remote_id: "f".into(),
        path: "/a.bin".into(),
        source_size: 3,
        provider: "xunlei",
        progress: TransferProgress {
            status: DownloadState::Active,
            downloaded: 0,
            total: Some(3),
            speed: 0,
        },
        local_path: None,
        local_missing: None,
        completion: None,
        last_failure: None,
        local_progress: None,
    }
}

struct Mock {
    session: Session,
    _dir: tempfile::TempDir,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    async fn new(responses: Vec<Value>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let files = format!("http://{}/files", listener.local_addr().unwrap());
        let mut replies = VecDeque::from(responses);
        for reply in &mut replies {
            if reply.get("hash").is_some() {
                reply["web_content_link"] = json!(format!("{files}/content"))
            }
        }
        let replies = Arc::new(Mutex::new(replies));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let app = Router::new().fallback(move |request: Request| {
            let replies = replies.clone();
            let log = log.clone();
            async move {
                log.lock()
                    .unwrap()
                    .push(format!("{} {}", request.method(), request.uri()));
                if request.uri().path() == "/shield/captcha/init" {
                    assert_eq!(request.method(),"POST");
                    assert!(!request.headers().contains_key("authorization"));
                    let body:Value=serde_json::from_slice(&axum::body::to_bytes(request.into_body(),8192).await.unwrap()).unwrap();
                    assert_eq!(body["meta"]["user_id"],"account");
                    assert!(matches!(body["captcha_token"].as_str(),Some("captcha"|"")));
                    assert_eq!(body["client_id"],"client");
                    assert_eq!(body["device_id"],"device");
                    assert!(body["action"].as_str().unwrap().ends_with("/files"));
                } else if request.uri().query()==Some("space=test") {
                    let header = request.headers().get("x-captcha-token").map(|v|v.to_str().unwrap()).unwrap_or_default();
                    if header.is_empty() || header=="captcha" {return (axum::http::StatusCode::BAD_REQUEST,Json(json!({"error_code":9}))).into_response();}
                    assert_eq!(header,"rotated-captcha");
                    return Json(page(vec![])).into_response();
                } else if request.uri().path() == "/auth/token" {
                    assert_eq!(request.method(), "POST");
                    assert!(!request.headers().contains_key("authorization"));
                    let bytes=axum::body::to_bytes(request.into_body(),8192).await.unwrap();
                    let body:Value=serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(body,json!({"grant_type":"refresh_token","client_id":"client","refresh_token":"refresh"}));
                } else if request.uri().path()=="/user/me" {
                    assert!(matches!(request.headers().get("authorization").and_then(|v| v.to_str().ok()),Some("Bearer new"|"Bearer original")));
                } else if request.uri().path() == "/expired" {
                    return axum::http::StatusCode::FORBIDDEN.into_response();
                } else if request.uri().path() == "/files/content" {
                    return match request.headers().get("range") {
                        Some(v) if v == "bytes=1-" => Response::builder()
                            .status(206)
                            .header("content-range", "bytes 1-2/3")
                            .body("bc".into())
                            .unwrap(),
                        _ => "abc".into_response(),
                    };
                }
                let reply=replies.lock().unwrap().pop_front().unwrap_or(Value::Null);
                if reply["test_http_status"]==400 {
                    return (axum::http::StatusCode::BAD_REQUEST,Json(reply)).into_response();
                }
                Json(reply).into_response()
            }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (settings, _) = watch::channel(Settings {
            baidu: Default::default(),
            general: Default::default(),
            xunlei: Default::default(),
        });
        let session = Session {
            provider: Xunlei::new(settings, Arc::default(), &dir.path().join("mock.sqlite3")),
            root: dir.path().canonicalize().unwrap(),
            account: "account".into(),
            files,
            api: reqwest::Client::new(),
            content: reqwest::Client::new(),
            config: XunleiSettings {
                monitor_directory: "/".into(),
                check_interval_seconds: 30,
                delete_after_download: true,
                delete_on_remove: true,
                ..Default::default()
            },
        };
        Self {
            session,
            _dir: dir,
            requests,
        }
    }

    fn settings(&self) -> watch::Receiver<Settings> {
        let mut settings = Settings {
            baidu: Default::default(),
            general: Default::default(),
            xunlei: self.session.config.clone(),
        };
        settings.general.download_directory = self.session.root.to_str().unwrap().into();
        watch::channel(settings).1
    }

    fn patches(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.starts_with("PATCH /files/f/trash?"))
            .count()
    }
}

#[tokio::test]
async fn scans_nested_pages_with_exact_sizes_and_zero_bytes() {
    let mut folder = entry();
    folder["kind"] = json!("drive#folder");
    folder["name"] = json!("目录");
    folder["id"] = json!("dir");
    let mut zero = entry();
    zero["size"] = json!(0);
    let mut nested = entry();
    nested["parent_id"] = json!("dir");
    nested["size"] = json!("4294967297");
    nested["id"] = json!("nested");
    let mock = Mock::new(vec![
        json!({"files":[folder],"next_page_token":"next"}),
        page(vec![zero]),
        page(vec![nested]),
    ])
    .await;
    let files = mock.session.list().await.unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].size, 0);
    assert_eq!(files[1].size, 4294967297);
    assert_eq!(files[1].path, "/目录/a.bin");
    let requests = mock.requests.lock().unwrap();
    assert!(requests[1].contains("page_token=next"));
    assert!(requests[2].contains("parent_id=dir"));
}

#[tokio::test]
async fn rejects_incomplete_scans_and_unsafe_paths() {
    let looping = json!({"files":[],"next_page_token":"loop"});
    for replies in [
        vec![looping.clone(), looping],
        vec![json!({"files":[]})],
        vec![page(vec![entry(), entry()])],
        vec![json!({"error":"expired","files":[],"next_page_token":""})],
        vec![page(vec![json!({"size":"bad"})])],
    ] {
        assert!(Mock::new(replies).await.session.list().await.is_err());
    }
    let mut mock = Mock::new(vec![]).await;
    mock.session.config.monitor_directory = "/test".into();
    for path in [
        "/test",
        "/test2/a",
        "/test//a",
        "/test/../a",
        "/test/a\\b",
        "/test/.xunlei-part-other",
    ] {
        assert!(!mock.session.contains(path));
    }
    assert_eq!(
        mock.session.destination("/test/sub/[a]").unwrap(),
        mock.session.root.join("test/sub/[a]")
    );
}

fn metadata(hash: &str) -> Value {
    let mut data = entry();
    data["hash"] = json!(hash);
    data
}
const GCID: &str = "0d3ced9bec10a777aec23ccc353a8c08a633045e";

#[tokio::test]
async fn resumes_only_own_checkpoint_and_verifies_before_recycling() {
    let list = page(vec![entry()]);
    let mock = Mock::new(vec![
        list.clone(),
        list.clone(),
        metadata(GCID),
        list,
        metadata(GCID),
        json!({}),
        page(vec![]),
    ])
    .await;
    let mut session = mock.session;
    let task = file();
    let part = session.root.join(format!(".xunlei-part-{}", task.id));
    fs::write(&part, "a").unwrap();
    let files = session.list().await.unwrap();
    session.account = "other".into();
    let files = session.read_local_progress(files).await.unwrap();
    assert!(files[0].local_progress.is_none());
    session.account = "account".into();
    let files = session.read_local_progress(files).await.unwrap();
    assert_eq!(files[0].local_progress.unwrap().bytes, 1);
    let mock = Mock { session, ..mock };
    let mut t = mock.session.start(&task).await.unwrap();
    assert!(matches!(t.next().await.unwrap(),TransferEvent::Progress(p) if p.downloaded==3));
    assert!(
        matches!(t.next().await.unwrap(),TransferEvent::Finished(p,None) if p.status==DownloadState::Complete)
    );
    assert_eq!(fs::read(mock.session.root.join("a.bin")).unwrap(), b"abc");
    fs::write(&part, "a").unwrap();
    assert!(
        mock.session
            .after_complete(&t, &mock.settings())
            .await
            .is_err()
    );
    fs::remove_file(&part).unwrap();
    assert!(
        mock.session
            .after_complete(&t, &mock.settings())
            .await
            .unwrap()
    );
    assert_eq!(mock.patches(), 1);
}

#[tokio::test]
async fn rejects_wrong_range_checksum_and_incomplete_existing_file() {
    for (name, data) in [("a.bin", "a"), ("part", "ab"), ("part", "")] {
        let mock = Mock::new(vec![
            page(vec![entry()]),
            metadata("0000000000000000000000000000000000000000"),
        ])
        .await;
        let task = file();
        let path = if name == "part" {
            format!(".xunlei-part-{}", task.id)
        } else {
            name.into()
        };
        fs::write(mock.session.root.join(path), data).unwrap();
        let transfer = mock.session.start(&task).await;
        if data.is_empty() {
            let mut t = transfer.unwrap();
            assert!(matches!(
                t.next().await.unwrap(),
                TransferEvent::Progress(_)
            ));
            assert!(matches!(
                t.next().await.unwrap(),
                TransferEvent::Finished(_, Some(FailureReason::ChecksumMismatch))
            ));
            assert!(!mock.session.root.join("a.bin").exists());
        } else if name == "part" {
            assert!(matches!(
                transfer.unwrap().next().await.unwrap(),
                TransferEvent::Finished(_, Some(FailureReason::InvalidResponse))
            ));
        } else {
            assert!(transfer.is_err())
        }
        assert_eq!(mock.patches(), 0);
    }
}

#[tokio::test]
async fn refuses_stale_manual_removal_and_uncertain_trash() {
    let list = page(vec![entry()]);
    let mut replaced = entry();
    replaced["id"] = json!("other");
    let mock = Mock::new(vec![
        page(vec![replaced]),
        list.clone(),
        entry(),
        json!({}),
        list,
        entry(),
        page(vec![]),
    ])
    .await;
    let settings = mock.settings();
    let mut stale = settings.borrow().clone();
    stale.xunlei.access_token = "new".into();
    assert!(
        mock.session
            .recycle(&file(), &watch::channel(stale).1)
            .await
            .is_err()
    );
    assert!(mock.session.recycle(&file(), &settings).await.is_err());
    assert_eq!(mock.patches(), 0);
    assert!(mock.session.recycle(&file(), &settings).await.is_err());
    assert_eq!(mock.patches(), 1);
    mock.session.recycle(&file(), &settings).await.unwrap();
    assert_eq!(mock.patches(), 1);
}

#[tokio::test]
async fn stopped_transfer_reuses_checkpoint_and_existing_file_is_never_recycled() {
    let mock = Mock::new(vec![
        page(vec![entry()]),
        metadata(GCID),
        page(vec![entry()]),
        metadata(GCID),
        page(vec![entry()]),
        metadata(GCID),
    ])
    .await;
    let task = file();
    let mut first = mock.session.start(&task).await.unwrap();
    assert!(matches!(
        first.next().await.unwrap(),
        TransferEvent::Progress(_)
    ));
    first.stop().await.unwrap();
    drop(first);
    assert!(!mock.session.root.join("a.bin").exists());
    let mut second = mock.session.start(&task).await.unwrap();
    assert!(
        matches!(second.next().await.unwrap(),TransferEvent::Finished(p,None) if p.status==DownloadState::Complete)
    );
    let mut existing = mock.session.start(&task).await.unwrap();
    assert!(
        matches!(existing.next().await.unwrap(),TransferEvent::Finished(p,None) if p.status==DownloadState::Existing)
    );
    assert!(
        mock.session
            .after_complete(&existing, &mock.settings())
            .await
            .is_err()
    );
    fs::write(mock.session.root.join("a.bin"), "xyz").unwrap();
    assert!(
        mock.session
            .after_complete(&second, &mock.settings())
            .await
            .is_err()
    );
    assert_eq!(mock.patches(), 0);
}

#[tokio::test]
async fn zero_byte_file_without_checksum_stays_in_cloud() {
    let mut zero = entry();
    zero["size"] = json!("0");
    let mock = Mock::new(vec![page(vec![zero.clone()]), zero]).await;
    let mut task = file();
    task.source_size = 0;
    task.id = queue::task_id("xunlei", "account", "f", "/a.bin", 0);
    let mut t = mock.session.start(&task).await.unwrap();
    assert!(
        matches!(t.next().await.unwrap(),TransferEvent::Finished(p,None) if p.status==DownloadState::Complete)
    );
    assert_eq!(
        fs::metadata(mock.session.root.join("a.bin")).unwrap().len(),
        0
    );
    assert!(
        mock.session
            .after_complete(&t, &mock.settings())
            .await
            .is_err()
    );
    assert_eq!(mock.patches(), 0);
}

pub(super) fn credentials() -> XunleiSettings {
    XunleiSettings {
        access_token: "original".into(),
        refresh_token: "refresh".into(),
        device_id: "device".into(),
        client_id: "client".into(),
        captcha_token: "captcha".into(),
        account_id: Some("account".into()),
        monitor_directory: "/".into(),
        check_interval_seconds: 300,
        ..Default::default()
    }
}

fn login_provider(mock: &Mock, config: XunleiSettings) -> Xunlei {
    let mut settings = mock.settings().borrow().clone();
    settings.xunlei = config;
    let (sender, _) = watch::channel(settings);
    let mut provider = Xunlei::new(
        sender,
        Arc::default(),
        &mock._dir.path().join("login.sqlite3"),
    );
    provider.user_api = mock.session.files.trim_end_matches("/files").to_owned();
    provider
}

fn grant() -> Value {
    json!({"access_token":"new","refresh_token":"rotated","expires_in":3600})
}

#[tokio::test]
async fn expired_read_rotates_once_and_survives_restart() {
    for code in [json!(4122), json!("4122")] {
        let mock = Mock::new(vec![
            json!({"error_code":code}),
            grant(),
            json!({"id":"account"}),
            page(vec![entry()]),
        ])
        .await;
        let provider = login_provider(&mock, credentials());
        let client = &mock.session.api;
        let result = provider
            .get(client, client.get(&mock.session.files), 0)
            .await
            .unwrap();
        assert_eq!(result["files"][0]["id"], "f");
        let saved = crate::storage::load_xunlei(&mock._dir.path().join("login.sqlite3")).unwrap();
        assert_eq!(saved.access_token, "new");
        assert_eq!(saved.refresh_token, "rotated");
        assert!(saved.expires_at.unwrap() > crate::auth::now().unwrap() + 3500);
        assert!(provider.latest(0).unwrap() == saved);
        let requests = mock.requests.lock().unwrap();
        assert_eq!(
            requests.as_slice(),
            [
                "GET /files",
                "POST /auth/token",
                "GET /user/me",
                "GET /files"
            ]
        );
    }
}

#[tokio::test]
async fn concurrent_expiring_reads_share_one_refresh() {
    let mock = Mock::new(vec![
        grant(),
        json!({"id":"account"}),
        page(vec![]),
        page(vec![]),
    ])
    .await;
    let mut config = credentials();
    config.expires_at = Some(crate::auth::now().unwrap() + 5);
    let provider = login_provider(&mock, config);
    let client = &mock.session.api;
    let read = || provider.get(client, client.get(&mock.session.files), 0);
    let (first, second) = tokio::join!(read(), read());
    assert!(first.is_ok() && second.is_ok());
    assert_eq!(
        mock.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.starts_with("POST"))
            .count(),
        1
    );
}

#[tokio::test]
async fn refresh_stops_on_challenge_wrong_account_or_second_expiry() {
    for (responses, count) in [
        (
            vec![
                json!({"error_code":9,"error":"captcha_invalid"}),
                json!({"url":"https://example.org/verify","captcha_token":"pending"}),
            ],
            2,
        ),
        (
            vec![
                json!({"error_code":9}),
                json!({"captcha_token":"candidate"}),
                json!({"error":"captcha_invalid"}),
            ],
            3,
        ),
        (
            vec![
                json!({"error_code":4121}),
                grant(),
                json!({"id":"different"}),
            ],
            3,
        ),
        (
            vec![
                json!({"error_code":10}),
                grant(),
                json!({"id":"account"}),
                json!({"error_code":16}),
            ],
            4,
        ),
    ] {
        let mock = Mock::new(responses).await;
        let provider = login_provider(&mock, credentials());
        let client = &mock.session.api;
        let error = provider
            .get(client, client.get(&mock.session.files), 0)
            .await
            .unwrap_err();
        assert_eq!(FailureReason::from(&error), FailureReason::LoginRequired);
        assert_eq!(mock.requests.lock().unwrap().len(), count);
        if count < 4 {
            assert!(provider.latest(0).unwrap() == credentials())
        }
    }
}

#[tokio::test]
async fn no_refresh_when_disabled_or_revision_is_stale() {
    let mock = Mock::new(vec![json!({"error_code":4122})]).await;
    let mut config = credentials();
    config.refresh_token.clear();
    let provider = login_provider(&mock, config);
    let client = &mock.session.api;
    for revision in [1, 0] {
        assert!(
            provider
                .get(client, client.get(&mock.session.files), revision)
                .await
                .is_err()
        );
    }
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
}

#[test]
fn settings_preserve_or_clear_refresh_without_exposing_secrets() {
    let old = credentials();
    let mut payload = json!({"access_token":"","captcha_token":"ignored","client_id":"","monitor_directory":"/folder","check_interval_seconds":300,"delete_on_remove":false,"delete_after_download":false,"refresh_token":"","clear_refresh":false});
    assert!(serde_json::from_value::<crate::XunleiInput>(payload.clone()).is_err());
    payload.as_object_mut().unwrap().remove("captcha_token");
    let input: crate::XunleiInput = serde_json::from_value(payload).unwrap();
    let config = input.merge(&old);
    assert_eq!(config.captcha_token, old.captcha_token);
    assert_eq!(config.refresh_token, "refresh");
    assert_eq!(config.auth_version, 0);
    let view = serde_json::to_value(crate::xunlei_view(&config, Membership::default())).unwrap();
    assert_eq!(view["auto_refresh"], true);
    for field in [
        "access_token",
        "refresh_token",
        "captcha_token",
        "client_id",
        "device_id",
        "account_id",
    ] {
        assert!(view.get(field).is_none())
    }
    let mut edit = XunleiSettings::default();
    edit.merge(&old, true);
    assert!(edit.refresh_token.is_empty());
    assert_eq!(edit.auth_version, 1);
    let mut switched = XunleiSettings {
        access_token: "Bearer other".into(),
        ..Default::default()
    };
    switched.merge(&old, false);
    assert!(switched.captcha_token.is_empty());
    assert_eq!(switched.access_token, "other");
    assert!(switched.refresh_token.is_empty() && switched.account_id.is_none());
    assert_eq!(switched.auth_version, 1);
}

#[tokio::test]
async fn first_binding_requires_valid_access_then_pins_account() {
    let mock = Mock::new(vec![
        json!({"error_code":4122}),
        json!({"id":"account"}),
        json!({"error_code":4122}),
        grant(),
        json!({"id":"different"}),
    ])
    .await;
    let mut config = credentials();
    config.account_id = None;
    let provider = login_provider(&mock, config);
    let client = &mock.session.api;
    assert!(provider.account(client, 0).await.is_err());
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
    assert_eq!(provider.account(client, 0).await.unwrap(), "account");
    let persisted = crate::storage::load_xunlei(&mock._dir.path().join("login.sqlite3")).unwrap();
    assert_eq!(persisted.account_id.as_deref(), Some("account"));
    let restarted = login_provider(&mock, persisted);
    assert!(restarted.account(client, 0).await.is_err());
    assert_eq!(restarted.latest(0).unwrap().access_token, "original");
}

#[tokio::test]
async fn challenge_after_rotation_keeps_only_the_new_refresh_token() {
    let mock = Mock::new(vec![
        json!({"error_code":10}),
        grant(),
        json!({"error_code":9}),
    ])
    .await;
    let provider = login_provider(&mock, credentials());
    let client = &mock.session.api;
    assert!(
        provider
            .get(client, client.get(&mock.session.files), 0)
            .await
            .is_err()
    );
    let saved = crate::storage::load_xunlei(&mock._dir.path().join("login.sqlite3")).unwrap();
    assert_eq!(saved.access_token, "original");
    assert_eq!(saved.refresh_token, "rotated");
    assert_eq!(saved.account_id.as_deref(), Some("account"));
}

#[tokio::test]
async fn captcha_rotation_without_refresh_token_is_shared_and_persisted() {
    let mock = Mock::new(vec![
        json!({"id":"account"}),
        json!({"captcha_token":"rotated-captcha"}),
    ])
    .await;
    let mut config = credentials();
    config.account_id = None;
    config.refresh_token.clear();
    let provider = login_provider(&mock, config);
    let client = &mock.session.api;
    provider.account(client, 0).await.unwrap();
    let read = || {
        provider.get(
            client,
            client.get(&mock.session.files).query(&[("space", "test")]),
            0,
        )
    };
    let (a, b) = tokio::join!(read(), read());
    assert!(a.is_ok() && b.is_ok());
    let saved = crate::storage::load_xunlei(&mock._dir.path().join("login.sqlite3")).unwrap();
    assert_eq!(saved.captcha_token, "rotated-captcha");
    assert_eq!(saved.access_token, "original");
    assert_eq!(saved.auth_version, 0);
    assert!(saved.refresh_token.is_empty());
    let restarted = login_provider(&mock, saved);
    restarted
        .get(
            client,
            client.get(&mock.session.files).query(&[("space", "test")]),
            0,
        )
        .await
        .unwrap();
    assert_eq!(
        mock.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v.starts_with("POST"))
            .count(),
        1
    );
}

#[tokio::test]
async fn setup_without_captcha_and_worker_settings() {
    let mut raw = serde_json::to_value(credentials()).unwrap();
    for key in ["workers", "captcha_token", "refresh_token", "account_id"] {
        raw.as_object_mut().unwrap().remove(key);
    }
    let config: XunleiSettings = serde_json::from_value(raw).unwrap();
    assert!(config.validate().is_ok());
    assert_eq!(config.workers(), 8);
    for workers in [0, 1, 4, 8, 16, 17] {
        let mut edit = config.clone();
        edit.workers = Some(workers);
        assert_eq!(edit.validate().is_ok(), (1..=16).contains(&workers));
        let mut old_client = config.clone();
        old_client.merge(&edit, false);
        assert_eq!(old_client.workers(), workers);
    }
    let mock = Mock::new(vec![
        json!({"id":"account"}),
        json!({"captcha_token":"rotated-captcha"}),
    ])
    .await;
    let provider = login_provider(&mock, config);
    let client = &mock.session.api;
    provider.account(client, 0).await.unwrap();
    provider
        .get(
            client,
            client.get(&mock.session.files).query(&[("space", "test")]),
            0,
        )
        .await
        .unwrap();
    assert_eq!(provider.latest(0).unwrap().captcha_token, "rotated-captcha");
}

#[tokio::test]
async fn expired_link_resumes_only_matching_remote_at_saved_offset() {
    for hash in [GCID, "1111111111111111111111111111111111111111"] {
        let mut mock = Mock::new(vec![page(vec![entry()]), metadata(hash)]).await;
        let task = file();
        let path = mock.session.root.join("a.bin");
        let part = mock.session.root.join(format!(".xunlei-part-{}", task.id));
        fs::write(&part, b"a").unwrap();
        let settings = mock.settings().borrow().clone();
        mock.session.provider = Xunlei::new(
            watch::channel(settings).0,
            Arc::default(),
            &mock._dir.path().join("retry.sqlite3"),
        );
        let expired = api::Metadata {
            link: Some(format!(
                "{}/expired",
                mock.session.files.trim_end_matches("/files")
            )),
            preferred: None,
            hash: Some(GCID.to_owned()),
        };
        let mut t = Transfer::start(&mock.session, &task, path.clone(), expired).unwrap();
        assert!(
            matches!(t.next().await.unwrap(),TransferEvent::Progress(p) if p.status==DownloadState::Retrying && p.downloaded==1)
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), t.next())
                .await
                .is_err()
        );
        if hash == GCID {
            assert!(
                matches!(t.next().await.unwrap(),TransferEvent::Progress(p) if p.downloaded==3)
            );
            assert!(
                matches!(t.next().await.unwrap(),TransferEvent::Finished(p,None) if p.status==DownloadState::Complete)
            );
            assert_eq!(fs::read(path).unwrap(), b"abc");
        } else {
            assert!(matches!(
                t.next().await.unwrap(),
                TransferEvent::Finished(_, Some(FailureReason::FileChanged))
            ));
            assert_eq!(fs::read(part).unwrap(), b"a");
        }
    }
}

#[tokio::test]
async fn background_renewal_verifies_account_and_deduplicates_before_restart() {
    let mock = Mock::new(vec![grant(), json!({"id":"account"})]).await;
    let provider = login_provider(&mock, credentials());
    let tick = || provider.renew_if_due(|_| Ok(mock.session.api.clone()));
    let (a, b) = tokio::join!(tick(), tick());
    a.unwrap();
    b.unwrap();
    let saved = crate::storage::load_xunlei(&mock._dir.path().join("login.sqlite3")).unwrap();
    assert_eq!(saved.refresh_token, "rotated");
    assert_eq!(saved.access_token, "new");
    assert!(saved.expires_at.unwrap() > crate::auth::now().unwrap() + 3500);
    let restarted = login_provider(&mock, saved);
    restarted.renew_if_due(|_| panic!("not due")).await.unwrap();
    assert_eq!(mock.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn failed_proactive_grant_backs_off_and_keeps_working_access() {
    let mock = Mock::new(vec![json!({"error":"invalid_grant"}), page(vec![])]).await;
    let mut config = credentials();
    config.expires_at = Some(crate::auth::now().unwrap() + 45);
    let provider = login_provider(&mock, config.clone());
    let client = &mock.session.api;
    assert!(provider.renew_if_due(|_| Ok(client.clone())).await.is_err());
    assert_eq!(
        provider.renewal_failure(0),
        Some(FailureReason::LoginRequired)
    );
    assert_eq!(provider.renewal_failure(1), None);
    provider
        .renew_if_due(|_| panic!("in cooldown"))
        .await
        .unwrap();
    provider
        .get(client, client.get(&mock.session.files), 0)
        .await
        .unwrap();
    assert!(provider.latest(0).unwrap() == config);
    assert_eq!(mock.requests.lock().unwrap().len(), 2);
    config.logout();
    let logged_out = login_provider(&mock, config.clone());
    logged_out
        .renew_if_due(|_| panic!("signed out"))
        .await
        .unwrap();
    assert!(logged_out.latest(0).is_err());
    assert!(config.account_id.is_none() && config.expires_at.is_none());
    assert!(
        config.access_token.is_empty()
            && config.refresh_token.is_empty()
            && config.captcha_token.is_empty()
    );
    assert_eq!(config.monitor_directory, "/");
}

#[tokio::test]
async fn refresh_only_login_replaces_unbound_bearer_and_pins_verified_account() {
    let mock = Mock::new(vec![grant(), json!({"id":"account"})]).await;
    let mut old = credentials();
    old.account_id = None;
    old.refresh_token.clear();
    let mut payload = json!({"refresh_token":"refresh","monitor_directory":"/","check_interval_seconds":300,"delete_after_download":false,"delete_on_remove":false});
    let input: crate::XunleiInput = serde_json::from_value(payload.clone()).unwrap();
    payload["device_id"] = json!("external");
    assert!(serde_json::from_value::<crate::XunleiInput>(payload).is_err());
    let config = input.merge(&old);
    assert!(config.validate().is_ok());
    assert!(config.access_token.is_empty());
    assert_eq!(config.client_id, old.client_id);
    assert_eq!(config.device_id, old.device_id);
    let revision = config.auth_version;
    let provider = login_provider(&mock, config);
    assert_eq!(
        provider.account(&mock.session.api, revision).await.unwrap(),
        "account"
    );
    let saved = crate::storage::load_xunlei(&mock._dir.path().join("login.sqlite3")).unwrap();
    assert_eq!(saved.account_id.as_deref(), Some("account"));
    assert_eq!(saved.refresh_token, "rotated");
    assert_eq!(saved.access_token, "new");
    assert_eq!(
        mock.requests.lock().unwrap().as_slice(),
        ["POST /auth/token", "GET /user/me"]
    );
}

#[tokio::test]
async fn refresh_login_verifies_before_replacing_credentials() {
    let mock = Mock::new(vec![grant(), json!({"id":"account"})]).await;
    let mut old = credentials();
    old.refresh_token = "old".into();
    old.access_token.clear();
    old.account_id = None;
    let provider = login_provider(&mock, old.clone());
    let mut candidate = credentials();
    candidate.account_id = None;
    candidate.access_token.clear();
    provider
        .login_with_client(&old, &mut candidate, mock.session.api.clone(), false)
        .await
        .unwrap();
    assert_eq!(candidate.access_token, "new");
    assert_eq!(candidate.refresh_token, "rotated");
    assert_eq!(candidate.account_id.as_deref(), Some("account"));
    assert!(candidate.expires_at.unwrap() > crate::auth::now().unwrap() + 3500);
    assert_eq!(candidate.auth_version, old.auth_version + 1);
    assert!(provider.latest(old.auth_version).unwrap() == old);
    assert_eq!(
        mock.requests.lock().unwrap().as_slice(),
        ["POST /auth/token", "GET /user/me"]
    );
}

#[tokio::test]
async fn refresh_login_preserves_previous_session_and_reports_safe_errors() {
    for (responses, key) in [
        (
            vec![
                json!({"test_http_status":400,"error":"invalid_grant","error_description":"sensitive"}),
            ],
            "xunleiGrantRejected",
        ),
        (
            vec![json!({"error":"invalid_client"})],
            "xunleiClientRejected",
        ),
        (vec![json!({"error_code":9})], "xunleiVerification"),
        (vec![json!({"error_code":"9"})], "xunleiVerification"),
        (vec![json!({"error_code":4126})], "xunleiGrantRejected"),
        (
            vec![json!({"error_code":"4126","error":"invalid_grant"})],
            "xunleiGrantRejected",
        ),
        (
            vec![json!({"error":"device_mismatch"})],
            "xunleiDeviceRejected",
        ),
        (vec![grant(), json!({"id":"other"})], "xunleiWrongAccount"),
        (
            vec![grant(), json!({"error_code":16})],
            "xunleiLookupFailed",
        ),
        (
            vec![json!({"access_token":"","expires_in":0})],
            "xunleiInvalidResponse",
        ),
    ] {
        let mock = Mock::new(responses).await;
        let mut old = credentials();
        old.refresh_token = "previous".into();
        let db = mock._dir.path().join("login.sqlite3");
        crate::storage::save_xunlei(&db, &old).unwrap();
        let provider = login_provider(&mock, old.clone());
        let mut candidate = credentials();
        assert!(
            matches!(provider.login_with_client(&old,&mut candidate,mock.session.api.clone(), false).await,Err(reason) if reason==key)
        );
        assert!(candidate == credentials());
        assert!(provider.latest(0).unwrap() == old);
        assert!(crate::storage::load_xunlei(&db).unwrap() == old);
        assert_eq!(
            mock.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.starts_with("POST"))
                .count(),
            1
        );
    }
}

#[test]
fn auth_logs_preserve_provider_codes_and_classify_without_echoing_credentials() {
    let response = json!({
        "error_code":"4122",
        "error":"invalid_grant",
        "error_description":"Refresh token expired: private-value\nAuthorization: Bearer secret",
        "access_token":"private-access",
        "refresh_token":"private-refresh",
        "captcha_token":"private-captcha",
        "url":"https://example.invalid/?token=private"
    });
    assert_eq!(
        api::auth_diagnostic("refresh", 400, &response),
        "xunlei auth failed stage=refresh http=400 error_code=4122 error=invalid_grant reason=expired"
    );
    assert_eq!(
        api::auth_diagnostic(
            "account",
            401,
            &json!({"error_code":16,"error":"unauthenticated"})
        ),
        "xunlei auth failed stage=account http=401 error_code=16 error=unauthenticated reason=unauthenticated"
    );
    assert_eq!(
        api::auth_diagnostic(
            "captcha",
            200,
            &json!({"code":"9","msg":"需要验证码 private"})
        ),
        "xunlei auth failed stage=captcha http=200 error_code=9 error=captcha_required reason=verification_required"
    );
    assert_eq!(
        api::auth_diagnostic(
            "refresh",
            400,
            &json!({
                "error_code":"42\nsecret",
                "error":"private_secret",
                "message":"Bearer secret",
                "code":"12345678901234567890123"
            })
        ),
        "xunlei auth failed stage=refresh http=400 error_code=none error=unknown reason=unknown"
    );
}

#[test]
fn refresh_diagnostics_do_not_infer_device_mismatch_from_4126_or_echo_numeric_input() {
    let rejected = json!({"error_code":"4126","error":"invalid_grant"});
    assert_eq!(
        api::auth_diagnostic("refresh", 400, &rejected),
        "xunlei auth failed stage=refresh http=400 error_code=4126 error=invalid_grant reason=invalid_grant"
    );
    for field in ["code", "error", "error_code"] {
        let data = json!({(field): 987654});
        assert_eq!(
            api::auth_diagnostic("refresh", 400, &data),
            "xunlei auth failed stage=refresh http=400 error_code=none error=unknown reason=unknown"
        );
    }
}

#[tokio::test]
async fn web_login_verifies_access_and_refresh_persists_device_id_and_renews_after_restart() {
    let mock = Mock::new(vec![
        json!({"id":"web-account"}),
        json!({"access_token":"new","refresh_token":"refresh","expires_in":3600}),
        json!({"id":"web-account"}),
        json!({"access_token":"new","refresh_token":"rotated","expires_in":7200}),
        json!({"id":"web-account"}),
    ])
    .await;
    let db = mock._dir.path().join("web_login.sqlite3");
    let previous = crate::storage::initialize_xunlei(&db).unwrap();
    assert!(previous.monitor_directory.is_empty());
    let provider = login_provider(&mock, previous.clone());
    let captured = download_manager_browser::CapturedCredentials {
        access_token: "original".into(),
        refresh_token: "refresh".into(),
        client_id: "client".into(),
        device_id: "web-device-id-0123456789abcdef01".into(),
        captcha_token: Some("captcha".into()),
        expires_in: Some(1800),
    };
    let mut candidate = super::web_login::candidate_from_captured(
        &previous,
        &captured,
        crate::auth::now().unwrap(),
    );
    let success = provider
        .login_web_session_with_client(&previous, &mut candidate, mock.session.api.clone())
        .await
        .unwrap();
    assert!(success.access_token_verified);
    assert_eq!(candidate.access_token, "new");
    assert_eq!(candidate.refresh_token, "refresh");
    assert_eq!(candidate.client_id, "client");
    assert_eq!(candidate.device_id, "web-device-id-0123456789abcdef01");
    assert!(candidate.local_device);
    assert_eq!(candidate.account_id.as_deref(), Some("web-account"));
    assert!(candidate.expires_at.unwrap() > crate::auth::now().unwrap() + 3500);

    // Persist and simulate restart: initialize_xunlei must preserve the web-captured device_id.
    crate::storage::save_xunlei(&db, &candidate).unwrap();
    let mut reloaded = crate::storage::initialize_xunlei(&db).unwrap();
    assert!(reloaded == candidate);

    // Simulate expiry after restart and verify automatic background renewal.
    reloaded.expires_at = Some(crate::auth::now().unwrap());
    let mut settings = Settings {
        general: crate::settings::GeneralSettings::default(),
        baidu: crate::settings::BaiduSettings::default(),
        xunlei: reloaded,
    };
    settings.general.download_directory = mock._dir.path().to_string_lossy().into();
    let mut restarted = Xunlei::new(watch::channel(settings).0, Arc::default(), &db);
    restarted.user_api = provider.user_api.clone();
    restarted
        .renew_if_due(|_| Ok(mock.session.api.clone()))
        .await
        .unwrap();
    let after_restart = crate::storage::initialize_xunlei(&db).unwrap();
    assert_eq!(after_restart.access_token, "new");
    assert_eq!(after_restart.refresh_token, "rotated");
    assert_eq!(after_restart.device_id, "web-device-id-0123456789abcdef01");
    assert_eq!(after_restart.client_id, "client");
    assert!(after_restart.expires_at.unwrap() > crate::auth::now().unwrap() + 7000);
}

#[tokio::test]
async fn web_login_reports_4126_and_preserves_previous_session_when_refresh_fails() {
    let mock = Mock::new(vec![
        json!({"id":"account"}),
        json!({"test_http_status":400,"error_code":4126,"error":"invalid_grant","error_description":"sensitive-value"}),
    ])
    .await;
    let db = mock._dir.path().join("web_login_4126.sqlite3");
    let previous = credentials();
    crate::storage::save_xunlei(&db, &previous).unwrap();
    let provider = login_provider(&mock, previous.clone());
    let captured = download_manager_browser::CapturedCredentials {
        access_token: "original".into(),
        refresh_token: "refresh".into(),
        client_id: "client".into(),
        device_id: "web-device-id-0123456789abcdef01".into(),
        captcha_token: None,
        expires_in: Some(3600),
    };
    let mut candidate = super::web_login::candidate_from_captured(
        &previous,
        &captured,
        crate::auth::now().unwrap(),
    );
    let Err(err) = provider
        .login_web_session_with_client(&previous, &mut candidate, mock.session.api.clone())
        .await
    else {
        panic!("expected 4126 refresh failure");
    };
    assert!(err.access_token_verified);
    assert_eq!(err.error_key, "xunleiGrantRejected");
    assert!(provider.latest(previous.auth_version).unwrap() == previous);
    assert!(crate::storage::load_xunlei(&db).unwrap() == previous);
}

#[test]
fn web_login_cli_options_parse_and_reject_invalid_flags() {
    use super::web_login::{Mode, Options};
    let default_db = Path::new("/data/download_manager.sqlite3");
    let opts = Options::parse(&[], default_db).unwrap();
    assert_eq!(opts.mode, Mode::Ensure);
    assert_eq!(opts.database, default_db);
    assert!(!opts.verify_second_refresh);

    let args: Vec<String> = [
        "login",
        "--database",
        "/tmp/test.sqlite3",
        "--profile",
        "/tmp/profile",
        "--push-url",
        "https://nas.example.test/download-manager",
        "--verify-second-refresh",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let parsed = Options::parse(&args, default_db).unwrap();
    assert_eq!(parsed.mode, Mode::Login);
    assert_eq!(parsed.database, Path::new("/tmp/test.sqlite3"));
    assert_eq!(parsed.profile.as_deref(), Some(Path::new("/tmp/profile")));
    assert_eq!(
        parsed.push_url.as_deref(),
        Some("https://nas.example.test/download-manager")
    );
    assert!(parsed.verify_second_refresh);

    assert!(Options::parse(&["--unknown".into()], default_db).is_err());
    assert!(Options::parse(&["check".into(), "login".into()], default_db).is_err());
    assert!(Options::parse(&["--database".into()], default_db).is_err());
    assert!(
        Options::parse(
            &["--push-url".into(), "ftp://nas.example.test".into()],
            default_db
        )
        .is_err()
    );
    assert!(
        Options::parse(
            &[
                "--push-url".into(),
                "https://nas.example.test/download_manager?foo=1".into(),
            ],
            default_db,
        )
        .is_err()
    );
}

#[tokio::test]
async fn web_login_push_authenticates_with_subpath_origin_and_logs_out() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let server_recorded = recorded.clone();
    let reject_handoff = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let server_reject = reject_handoff.clone();

    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut expected_total = None;
            while let Ok(n) = stream.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if expected_total.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let head = String::from_utf8_lossy(&raw[..pos]);
                    let len = head
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    expected_total = Some(pos + 4 + len);
                }
                if expected_total.is_some_and(|total| raw.len() >= total) {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&raw).into_owned();
            server_recorded.lock().unwrap().push(text.clone());
            let first = text.lines().next().unwrap_or("");
            let response = if first.starts_with("POST /download_manager/api/v1/auth/login ") {
                "HTTP/1.1 204 No Content\r\nSet-Cookie: download_manager_access_test=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef; Path=/download_manager/; HttpOnly; SameSite=Strict\r\nSet-Cookie: download_manager_refresh_test=fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210; Path=/download_manager/api/v1/auth; HttpOnly; SameSite=Strict\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
            } else if first.starts_with("POST /download_manager/api/v1/xunlei/web-login ") {
                if server_reject.load(std::sync::atomic::Ordering::Relaxed) {
                    let body = r#"{"error":"xunleiGrantRejected"}"#;
                    format!(
                        "HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    let body = r#"{"auto_refresh":true,"expires_at":1900000000}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
            } else if first.starts_with("POST /download_manager/api/v1/auth/logout ") {
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            };
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    let captured = download_manager_browser::CapturedCredentials {
        access_token: "web-access-1".into(),
        refresh_token: "web-refresh-1".into(),
        client_id: "web-client-1".into(),
        device_id: "web-device-1".into(),
        captcha_token: Some("web-captcha-1".into()),
        expires_in: Some(7200),
    };
    let base = format!("http://{addr}/download_manager/");
    let outcome =
        super::web_login::push_with_credentials(&base, "admin", "password123456", &captured)
            .await
            .unwrap();
    assert!(outcome.auto_refresh);
    assert_eq!(outcome.expires_at, 1_900_000_000);

    {
        let log = recorded.lock().unwrap();
        assert_eq!(log.len(), 3);
        let expected_origin = format!("origin: http://{addr}");
        for req in log.iter() {
            assert!(req.to_ascii_lowercase().contains(&expected_origin));
        }
        assert!(log[1].contains("POST /download_manager/api/v1/xunlei/web-login "));
        assert!(
            log[1]
                .to_ascii_lowercase()
                .contains("cookie: download_manager_access_test=")
        );
        assert!(log[1].contains("\"device_id\":\"web-device-1\""));
        assert!(log[2].contains("POST /download_manager/api/v1/auth/logout "));
    }

    reject_handoff.store(true, std::sync::atomic::Ordering::Relaxed);
    let err = super::web_login::push_with_credentials(&base, "admin", "password123456", &captured)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("error_class=xunleiGrantRejected"));
    assert_eq!(recorded.lock().unwrap().len(), 6);
    assert!(recorded.lock().unwrap()[5].contains("POST /download_manager/api/v1/auth/logout "));
    server.abort();
}

#[tokio::test]
async fn sms_login_manager_validates_inputs_and_handles_missing_session() {
    use download_manager_browser::{LaunchOptions, SmsLoginError};

    let home = tempfile::tempdir().unwrap();
    let manager = super::web_login::XunleiSmsLoginManager::new(
        home.path().to_path_buf(),
        LaunchOptions::default(),
    );
    assert_eq!(
        manager.send_code("12345").await,
        Err(SmsLoginError::InvalidPhone)
    );
    assert_eq!(
        manager.submit_code("abc").await,
        Err(SmsLoginError::InvalidCode)
    );
    assert_eq!(
        manager.submit_code("123456").await,
        Err(SmsLoginError::SessionExpired)
    );
    manager.cancel().await;
}

#[tokio::test]
async fn sms_login_routes_enforce_auth_csrf_and_strict_payloads() {
    use download_manager_browser::{LaunchOptions, SmsLoginError};
    use std::collections::BTreeMap;

    assert!(
        serde_json::from_value::<crate::XunleiSmsSendInput>(
            json!({"phone":"13800138000","extra":1})
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<crate::XunleiSmsVerifyInput>(json!({"code":"123456","extra":1}))
            .is_err()
    );

    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("routes.sqlite3");
    let initial = Settings {
        general: crate::settings::GeneralSettings::default(),
        baidu: crate::settings::BaiduSettings::default(),
        xunlei: XunleiSettings::default(),
    };
    let (settings, _) = watch::channel(initial);
    let save_lock = Arc::new(tokio::sync::Mutex::new(()));
    let xunlei = Xunlei::new(settings.clone(), save_lock.clone(), &db);
    let sms_login = super::web_login::XunleiSmsLoginManager::new(
        home.path().to_path_buf(),
        LaunchOptions::default(),
    );
    let state = crate::AppState {
        xunlei,
        xunlei_sms_login: sms_login,
        settings,
        base_url_from_env: true,
        account_access: Arc::new(tokio::sync::RwLock::new(crate::auth::AccountAccess {
            account: None,
            reset_pending: false,
        })),
        save_lock,
        downloads: Arc::new(BTreeMap::new()),
    };
    let hosts = crate::web_access::AllowedHosts::default()
        .with_base_url("/download_manager")
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, crate::app(state, hosts))
            .await
            .unwrap();
    });

    let client = reqwest::Client::new();
    let origin = format!("http://{addr}");
    for (endpoint, body) in [
        (
            "/download_manager/api/v1/xunlei/sms-login/send",
            json!({"phone":"13800138000"}),
        ),
        (
            "/download_manager/api/v1/xunlei/sms-login/verify",
            json!({"code":"123456"}),
        ),
        (
            "/download_manager/api/v1/xunlei/sms-login/cancel",
            json!({}),
        ),
    ] {
        // Cross-origin POST is rejected with 403.
        let forbidden = client
            .post(format!("{origin}{endpoint}"))
            .header("origin", "http://evil.invalid")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(forbidden.status(), reqwest::StatusCode::FORBIDDEN);

        // Same-origin unauthenticated POST is rejected with 401.
        let unauth = client
            .post(format!("{origin}{endpoint}"))
            .header("origin", &origin)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);
        let payload: Value = unauth.json().await.unwrap();
        assert_eq!(payload["error"], "loginRequired");
    }

    // Verify sanitized status/key mappings for every SMS login error class.
    for (err, expected_status) in [
        (
            SmsLoginError::InvalidPhone,
            axum::http::StatusCode::BAD_REQUEST,
        ),
        (
            SmsLoginError::InvalidCode,
            axum::http::StatusCode::BAD_REQUEST,
        ),
        (
            SmsLoginError::SessionExpired,
            axum::http::StatusCode::CONFLICT,
        ),
        (SmsLoginError::ProfileBusy, axum::http::StatusCode::CONFLICT),
        (
            SmsLoginError::ProfileUnavailable,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            SmsLoginError::RateLimited,
            axum::http::StatusCode::TOO_MANY_REQUESTS,
        ),
        (
            SmsLoginError::BrowserUnavailable,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            SmsLoginError::BrowserLaunchFailed,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            SmsLoginError::VerificationRequired,
            axum::http::StatusCode::BAD_GATEWAY,
        ),
        (
            SmsLoginError::CodeRejected,
            axum::http::StatusCode::BAD_GATEWAY,
        ),
    ] {
        let mapped = crate::sms_error_response(err);
        assert_eq!(mapped.0, expected_status);
        assert_eq!(mapped.1, err.error_key());
    }

    server.abort();
}

#[test]
fn xunlei_sms_browser_home_resolution_and_profile_errors() {
    use crate::worker::xunlei::web_login::{open_sms_profile, resolve_browser_home_from};
    use download_manager_browser::SmsLoginError;
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    fs::create_dir(&config_dir).unwrap();
    let missing_config = temp.path().join("no-config");

    // Non-root HOME is preserved.
    assert_eq!(
        resolve_browser_home_from(Some(OsStr::new("/custom/home")), &config_dir),
        Some(PathBuf::from("/custom/home"))
    );
    // HOME=/ (as reset by Alpine su-exec for numeric UIDs) falls back to config_dir when present.
    assert_eq!(
        resolve_browser_home_from(Some(OsStr::new("/")), &config_dir),
        Some(config_dir.clone())
    );
    assert_eq!(
        resolve_browser_home_from(None, &config_dir),
        Some(config_dir.clone())
    );
    assert_eq!(
        resolve_browser_home_from(Some(OsStr::new("")), &config_dir),
        Some(config_dir.clone())
    );
    // Outside containers where /config does not exist, HOME=/ is not rewritten to a nonexistent path.
    assert_eq!(
        resolve_browser_home_from(Some(OsStr::new("/")), &missing_config),
        Some(PathBuf::from("/"))
    );
    assert_eq!(resolve_browser_home_from(None, &missing_config), None);

    // Only an active lock produces ProfileBusy; setup/permission errors produce ProfileUnavailable.
    let held = open_sms_profile(&config_dir).unwrap();
    assert_eq!(
        open_sms_profile(&config_dir).err(),
        Some(SmsLoginError::ProfileBusy)
    );
    drop(held);

    assert_eq!(
        open_sms_profile(&missing_config).err(),
        Some(SmsLoginError::ProfileUnavailable)
    );
    assert_eq!(
        open_sms_profile(Path::new("relative")).err(),
        Some(SmsLoginError::ProfileUnavailable)
    );

    let bad_perm_home = temp.path().join("bad-perm");
    fs::create_dir(&bad_perm_home).unwrap();
    let profile_dir = bad_perm_home.join(".download-manager-xunlei");
    fs::create_dir(&profile_dir).unwrap();
    fs::set_permissions(&profile_dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        open_sms_profile(&bad_perm_home).err(),
        Some(SmsLoginError::ProfileUnavailable)
    );
}

#[test]
fn docker_entrypoint_restores_home_after_su_exec() {
    use std::process::Command;

    let entrypoint = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docker/entrypoint.sh");
    let syntax = Command::new("/bin/sh")
        .arg("-n")
        .arg(&entrypoint)
        .output()
        .unwrap();
    assert!(
        syntax.status.success(),
        "entrypoint syntax check failed: {}",
        String::from_utf8_lossy(&syntax.stderr)
    );

    let script = fs::read_to_string(&entrypoint).unwrap();
    let patched = script.replace(
        "exec /usr/local/bin/download_manager",
        "printf 'HOME=%s|DM_HOME=%s\\n' \"${HOME:-}\" \"${DOWNLOAD_MANAGER_HOME:-}\"; exit 0; :",
    );
    let temp = tempfile::tempdir().unwrap();
    let test_script = temp.path().join("entrypoint.sh");
    fs::write(&test_script, patched).unwrap();

    // Simulates the post-su-exec re-exec where su-exec overwrote HOME=/ while preserving DOWNLOAD_MANAGER_HOME.
    let restored = Command::new("/bin/sh")
        .arg(&test_script)
        .arg("serve")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/")
        .env("DOWNLOAD_MANAGER_HOME", "/config")
        .output()
        .unwrap();
    assert!(restored.status.success());
    assert_eq!(
        String::from_utf8_lossy(&restored.stdout).trim(),
        "HOME=/config|DM_HOME="
    );

    // Custom configured HOME is also restored and DOWNLOAD_MANAGER_HOME is unset.
    let custom = Command::new("/bin/sh")
        .arg(&test_script)
        .arg("serve")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/")
        .env("DOWNLOAD_MANAGER_HOME", "/custom-config")
        .output()
        .unwrap();
    assert!(custom.status.success());
    assert_eq!(
        String::from_utf8_lossy(&custom.stdout).trim(),
        "HOME=/custom-config|DM_HOME="
    );

    // Direct non-root invocation with HOME=/ defaults to /config.
    let fallback = Command::new("/bin/sh")
        .arg(&test_script)
        .arg("serve")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/")
        .output()
        .unwrap();
    assert!(fallback.status.success());
    assert_eq!(
        String::from_utf8_lossy(&fallback.stdout).trim(),
        "HOME=/config|DM_HOME="
    );
}

#[test]
fn auth_diagnostic_classifies_drive_captcha_details_without_raw_text() {
    let missing_client = api::auth_diagnostic(
        "drive",
        400,
        &json!({
            "error": "captcha_invalid",
            "error_code": 9,
            "error_description": "验证码无效",
            "error_details": [
                {"detail": "no client info found"},
                {"message": "secret-raw-text-should-never-appear"}
            ]
        }),
    );
    assert_eq!(
        missing_client,
        "xunlei auth failed stage=drive http=400 error_code=9 error=captcha_invalid reason=client_info_missing"
    );

    let empty_captcha = api::auth_diagnostic(
        "drive",
        400,
        &json!({
            "error": "captcha_invalid",
            "error_code": 9,
            "error_details": [{"detail": "captcha_token is empty"}]
        }),
    );
    assert_eq!(
        empty_captcha,
        "xunlei auth failed stage=drive http=400 error_code=9 error=captcha_invalid reason=captcha_empty"
    );
}

#[tokio::test]
async fn captcha_falls_back_to_browser_refresher_when_direct_init_lacks_client_info() {
    use download_manager_browser::CaptchaRefreshError;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let files_url = format!("{base}/drive/v1/files");
    let app = Router::new().fallback(|request: Request| async move {
        if request.uri().path() == "/shield/captcha/init" {
            return Json(json!({
                "captcha_token": "direct-without-client-info",
                "expires_in": 300
            }))
            .into_response();
        }
        let token = request
            .headers()
            .get("x-captcha-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if token == "browser-drive-captcha" {
            return Json(page(vec![entry()])).into_response();
        }
        (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "captcha_invalid",
                "error_code": 9,
                "error_description": "验证码无效",
                "error_details": [{"detail": "no client info found"}]
            })),
        )
            .into_response()
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let db = dir.path().join("browser_captcha.sqlite3");
    let initial = Settings {
        baidu: Default::default(),
        general: Default::default(),
        xunlei: credentials(),
    };
    let (settings, _) = watch::channel(initial);
    let calls = Arc::new(AtomicUsize::new(0));
    let refresher_calls = calls.clone();
    let mut provider = Xunlei::new(settings.clone(), Arc::default(), &db).with_captcha_refresher(
        Arc::new(move |cfg| {
            assert_eq!(cfg.client_id, "client");
            assert_eq!(cfg.device_id, "device");
            assert_eq!(cfg.access_token, "original");
            refresher_calls.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Ok("browser-drive-captcha".to_owned()) })
        }),
    );
    provider.user_api = base.clone();

    let client = reqwest::Client::new();
    let data = provider
        .get(&client, client.get(&files_url), 0)
        .await
        .unwrap();
    assert_eq!(data["files"].as_array().unwrap().len(), 1);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        settings.borrow().xunlei.captcha_token,
        "browser-drive-captcha"
    );
    assert_eq!(
        crate::storage::load_xunlei(&db).unwrap().captcha_token,
        "browser-drive-captcha"
    );

    // Verify error mapping for transient vs auth errors from browser refresher.
    for (browser_err, expected_reason) in [
        (CaptchaRefreshError::ProfileBusy, FailureReason::Network),
        (CaptchaRefreshError::Timeout, FailureReason::Timeout),
        (
            CaptchaRefreshError::VerificationRequired,
            FailureReason::LoginRequired,
        ),
        (
            CaptchaRefreshError::LoginRequired,
            FailureReason::LoginRequired,
        ),
    ] {
        let (tx, _) = watch::channel(Settings {
            baidu: Default::default(),
            general: Default::default(),
            xunlei: credentials(),
        });
        let mut p = Xunlei::new(tx, Arc::default(), &dir.path().join("err.sqlite3"))
            .with_captcha_refresher(Arc::new(move |_| Box::pin(async move { Err(browser_err) })));
        p.user_api = base.clone();
        let err = p.get(&client, client.get(&files_url), 0).await.unwrap_err();
        assert_eq!(FailureReason::from(&err), expected_reason);
    }

    server.abort();
}

#[tokio::test]
async fn multi_root_scan_reuses_ancestors_and_fails_as_one_unit() {
    let folder = |name: &str| {
        let mut item = entry();
        item["kind"] = json!("drive#folder");
        item["name"] = json!(name);
        item["id"] = json!(name);
        item
    };
    let listing = page(vec![folder("one"), folder("two")]);
    let child = |name: &str| {
        let mut item = entry();
        item["parent_id"] = json!(name);
        item["id"] = json!(format!("file-{name}"));
        page(vec![item])
    };
    let mut mock = Mock::new(vec![listing.clone(), child("two"), child("one")]).await;
    mock.session.config.monitor_directory = "/one\n/missing\n/two".into();
    let files = mock.session.list().await.unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(mock.requests.lock().unwrap().len(), 3);
    for name in ["one", "two"] {
        let path = format!("/{name}/a.bin");
        assert!(files.iter().any(|f| f.path == path));
        assert_eq!(
            mock.session.destination(&path).unwrap(),
            mock.session.root.join(&path[1..])
        );
    }
    assert!(!mock.session.contains("/two2/a.bin"));
    let mut stale = mock.settings().borrow().clone();
    stale.xunlei.monitor_directory = "/one".into();
    assert!(!mock.session.current(&stale));

    let mut failed = Mock::new(vec![listing, child("two"), json!({"files":[]})]).await;
    failed.session.config.monitor_directory = "/one\n/two".into();
    assert!(failed.session.list().await.is_err());
}

#[tokio::test]
async fn temporary_login_checks_identity_before_replacing_previous_session() {
    for (response, accepted) in [
        (json!({"id":"account"}), true),
        (json!({"id":"other"}), false),
        (json!({"test_http_status":401}), false),
    ] {
        let mock = Mock::new(vec![response]).await;
        let old = credentials();
        let provider = login_provider(&mock, old.clone());
        let mut candidate = old.clone();
        candidate.access_token = "new".into();
        let result = provider
            .login_with_client(&old, &mut candidate, mock.session.api.clone(), true)
            .await;
        assert_eq!(result.is_ok(), accepted);
        assert_eq!(mock.requests.lock().unwrap().as_slice(), ["GET /user/me"]);
        assert!(provider.latest(old.auth_version).unwrap() == old);
        assert_eq!(candidate.refresh_token.is_empty(), accepted);
    }
}
