use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::Duration;
use tempfile::tempdir;

#[test]
fn profile_is_private_and_exclusive() {
    let home = tempdir().unwrap();
    let profile = Profile::open(home.path()).unwrap();
    assert_eq!(
        profile.path().metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(Profile::open(home.path()).is_err());
    drop(profile);
    assert!(Profile::open(home.path()).is_ok());
}

#[test]
fn reject_shared_or_redirected_directory() {
    assert!(Profile::open(Path::new(".")).is_err());
    let home = tempdir().unwrap();
    let path = home.path().join(".download-manager-xunlei");
    std::fs::create_dir(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(Profile::open(home.path()).is_err());
    std::fs::remove_dir(&path).unwrap();
    symlink(home.path(), &path).unwrap();
    assert!(Profile::open(home.path()).is_err());
}

#[tokio::test]
#[ignore = "requires local Chrome with sandbox"]
async fn browser_reuses_only_its_own_profile() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                if let Ok(1..) = stream.read(&mut [0; 4096]) {
                    let body = r#"<!doctype html><body>
                    <div class="login-page"><div class="login-wrap">login</div></div>
                    <div class="aside"><div class="user-info">account</div></div>
                    <div class="files-wrapper">drive</div>
                    <script>
                    if (localStorage.theme === 'dark') document.querySelector('.login-page').hidden = true;
                    localStorage.theme = 'dark';
                    </script>"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                }
            });
        }
    });
    let exe = chrome().unwrap();
    let home = tempdir().unwrap();
    let other = tempdir().unwrap();
    for (dir, expected) in [
        (&home, State::LoginRequired),
        (&home, State::DriveVisible),
        (&other, State::LoginRequired),
    ] {
        let profile = Profile::open(dir.path()).unwrap();
        assert_eq!(check(&exe, &profile, &url).await.unwrap(), expected);
    }
}

#[test]
fn captured_credentials_debug_redacts_secrets() {
    let creds = download_manager_browser::CapturedCredentials {
        access_token: "secret-access-token-123".into(),
        refresh_token: "secret-refresh-token-456".into(),
        client_id: "secret-client-id-789".into(),
        device_id: "secret-device-id-abc".into(),
        captcha_token: Some("secret-captcha-xyz".into()),
        expires_in: Some(7200),
    };
    let rendered = format!("{creds:?}");
    for secret in [
        "secret-access-token-123",
        "secret-refresh-token-456",
        "secret-client-id-789",
        "secret-device-id-abc",
        "secret-captcha-xyz",
    ] {
        assert!(!rendered.contains(secret));
    }
    assert!(rendered.contains("has_access_token: true"));
    assert!(rendered.contains("has_refresh_token: true"));
    assert!(creds.validate().is_ok());
}

#[test]
fn normalize_device_id_handles_prefixed_and_plain_values() {
    assert_eq!(
        download_manager_browser::normalize_device_id(
            "wdi10.0123456789abcdef0123456789abcdefextra.suffix"
        )
        .as_deref(),
        Some("0123456789abcdef0123456789abcdef")
    );
    assert_eq!(
        download_manager_browser::normalize_device_id("abcdef0123456789abcdef0123456789")
            .as_deref(),
        Some("abcdef0123456789abcdef0123456789")
    );
    assert!(download_manager_browser::normalize_device_id("   ").is_none());
    assert!(download_manager_browser::normalize_device_id("bad\nvalue").is_none());
}

#[tokio::test]
#[ignore = "requires local Chrome with sandbox"]
async fn cdp_captures_network_and_storage_credentials() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf) else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (content_type, body) = if first_line.contains("/v1/auth/signin/token") {
                    (
                        "application/json",
                        r#"{"access_token":"net-access-1","refresh_token":"net-refresh-1","expires_in":7200}"#,
                    )
                } else if first_line.contains("/drive/v1/files") {
                    ("application/json", r#"{"files":[],"next_page_token":""}"#)
                } else {
                    (
                        "text/html",
                        r#"<!doctype html><body>
                        <div class="aside"><div class="user-info">account</div></div>
                        <div class="files-wrapper">drive</div>
                        <script>
                        localStorage.setItem('deviceid', 'wdi10.storageonlydeviceid0000000000000.tail');
                        localStorage.setItem('credentials_web-client-1', JSON.stringify({
                          access_token: 'storage-access-old',
                          refresh_token: 'storage-refresh-old',
                          expires_in: 3600
                        }));
                        fetch('/v1/auth/signin/token', {
                          method: 'POST',
                          headers: {
                            'Content-Type': 'application/json',
                            'x-client-id': 'web-client-1',
                            'x-device-id': 'wire-device-id-0123456789abcdef01'
                          },
                          body: JSON.stringify({ client_id: 'web-client-1' })
                        }).then(() => fetch('/drive/v1/files', {
                          headers: {
                            'Authorization': 'Bearer net-access-1',
                            'x-client-id': 'web-client-1',
                            'x-device-id': 'wire-device-id-0123456789abcdef01',
                            'x-captcha-token': 'wire-captcha-1'
                          }
                        }));
                        </script></body>"#,
                    )
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    let exe = chrome().unwrap();
    let home = tempdir().unwrap();
    let profile = Profile::open(home.path()).unwrap();
    let outcome = download_manager_browser::capture_headless(&exe, &profile, &url)
        .await
        .unwrap();
    assert_eq!(outcome.state, State::DriveVisible);
    let creds = outcome.credentials.expect("expected captured credentials");
    assert_eq!(creds.access_token, "net-access-1");
    assert_eq!(creds.refresh_token, "net-refresh-1");
    assert_eq!(creds.client_id, "web-client-1");
    assert_eq!(creds.device_id, "wire-device-id-0123456789abcdef01");
    assert_eq!(creds.captcha_token.as_deref(), Some("wire-captcha-1"));
    assert_eq!(creds.expires_in, Some(7200));
}

#[tokio::test]
#[ignore = "requires local Chrome and access to the public Xunlei site"]
async fn official_site_signed_out() {
    let home = tempdir().unwrap();
    let profile = Profile::open(home.path()).unwrap();
    assert_eq!(
        check(&chrome().unwrap(), &profile, SITE).await.unwrap(),
        State::LoginRequired
    );
}
