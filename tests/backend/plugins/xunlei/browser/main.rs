use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::Duration;
use tempfile::tempdir;

#[test]
fn profile_is_private_and_exclusive() {
    use download_manager_browser::{ProfileError, SmsLoginError};
    let home = tempdir().unwrap();
    let profile = Profile::open(home.path()).unwrap();
    assert_eq!(
        profile.path().metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    let busy = Profile::open(home.path()).err().unwrap();
    assert_eq!(busy, ProfileError::Busy);
    assert_eq!(SmsLoginError::from(busy), SmsLoginError::ProfileBusy);
    drop(profile);
    assert!(Profile::open(home.path()).is_ok());
}

#[test]
fn reject_shared_or_redirected_directory() {
    use download_manager_browser::{ProfileError, SmsLoginError};
    let invalid = Profile::open(Path::new(".")).err().unwrap();
    assert_eq!(invalid, ProfileError::InvalidPath);
    assert_eq!(
        SmsLoginError::from(invalid),
        SmsLoginError::ProfileUnavailable
    );

    let home = tempdir().unwrap();
    let missing_parent = home.path().join("missing");
    let create_err = Profile::open(&missing_parent).err().unwrap();
    assert_eq!(create_err, ProfileError::CreateFailed);
    assert_eq!(
        SmsLoginError::from(create_err),
        SmsLoginError::ProfileUnavailable
    );

    let path = home.path().join(".download-manager-xunlei");
    std::fs::create_dir(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let perm_err = Profile::open(home.path()).err().unwrap();
    assert_eq!(perm_err, ProfileError::InvalidPermissions);
    assert_eq!(
        SmsLoginError::from(perm_err),
        SmsLoginError::ProfileUnavailable
    );

    std::fs::remove_dir(&path).unwrap();
    symlink(home.path(), &path).unwrap();
    let symlink_err = Profile::open(home.path()).err().unwrap();
    assert_eq!(symlink_err, ProfileError::OpenFailed);
    assert_eq!(
        SmsLoginError::from(symlink_err),
        SmsLoginError::ProfileUnavailable
    );
}

#[test]
fn profile_error_mapping_only_marks_busy_as_profile_busy() {
    use download_manager_browser::{ProfileError, SmsLoginError};
    assert_eq!(
        SmsLoginError::from(ProfileError::Busy),
        SmsLoginError::ProfileBusy
    );
    for err in [
        ProfileError::InvalidPath,
        ProfileError::CreateFailed,
        ProfileError::OpenFailed,
        ProfileError::InspectFailed,
        ProfileError::InvalidPermissions,
        ProfileError::LockFailed,
    ] {
        let mapped = SmsLoginError::from(err);
        assert_eq!(mapped, SmsLoginError::ProfileUnavailable);
        assert_eq!(mapped.error_key(), "xunleiSmsProfileUnavailable");
        assert!(!mapped.keeps_session());
    }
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
                } else if first_line.contains("/v1/shield/captcha/init") {
                    (
                        "application/json",
                        r#"{"captcha_token":"iframe-login-captcha-should-not-win","expires_in":300}"#,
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

#[test]
fn phone_and_sms_code_validation_handles_formats_and_rejects_invalid() {
    use download_manager_browser::{SmsLoginError, normalize_phone, normalize_sms_code};
    for valid in [
        "13800138000",
        " 138 0013 8000 ",
        "+86 138-0013-8000",
        "008613800138000",
        "8613800138000",
    ] {
        assert_eq!(normalize_phone(valid), Ok("13800138000".to_owned()));
    }
    for invalid in [
        "",
        "12345",
        "23800138000",
        "12800138000",
        "1380013800a",
        "138001380001",
    ] {
        assert_eq!(normalize_phone(invalid), Err(SmsLoginError::InvalidPhone));
    }
    for valid in ["1234", "654321", " 00112233 "] {
        assert!(normalize_sms_code(valid).is_ok());
    }
    for invalid in ["", "123", "123456789", "12ab56", "12 34"] {
        assert_eq!(normalize_sms_code(invalid), Err(SmsLoginError::InvalidCode));
    }
}

#[tokio::test]
#[ignore = "requires local Chrome with sandbox"]
async fn sms_login_end_to_end_via_iframe_and_wrong_code_retry() {
    use download_manager_browser::{LaunchOptions, SmsLoginError, SmsLoginSession};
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
                let (content_type, body) = if first_line.contains("/auth-frame") {
                    (
                        "text/html; charset=utf-8",
                        r#"<!doctype html><html><body>
                        <div class="xluweb-login-panel">
                          <div class="xluweb-login-tabs__title">
                            <span class="xluweb-login-tabs__item is-active">手机验证登录</span>
                            <span class="xluweb-login-tabs__item">账号密码登录</span>
                          </div>
                          <input type="text" class="xlubase-login-input" placeholder="请输入手机号" value="">
                          <input type="text" class="xlubase-login-input" placeholder="请输入验证码" maxlength="6" value="">
                          <span class="xlubase-login-content__code" aria-disabled="false">获取验证码</span>
                          <p class="xlucommon-login-note"></p>
                          <div class="xluweb-login-button-wrapper"><button type="button" class="xlucommon-login-button">登录</button></div>
                          <div class="xlucommon-login-agreement"><input type="checkbox" class="xlucommon-login-checkbox"></div>
                          <div id="shield-app"></div>
                        </div>
                        <script>
                          const phoneInput = document.querySelector('input[placeholder="请输入手机号"]');
                          const codeInput = document.querySelector('input[placeholder="请输入验证码"]');
                          const sendBtn = document.querySelector('.xlubase-login-content__code');
                          const submitBtn = document.querySelector('.xlucommon-login-button');
                          const note = document.querySelector('.xlucommon-login-note');
                          const agree = document.querySelector('.xlucommon-login-checkbox');
                          let sent = false;
                          sendBtn.addEventListener('click', () => {
                            if (!agree.checked) {
                              note.textContent = '请先同意协议';
                              note.classList.add('is-show');
                              return;
                            }
                            if (phoneInput.value !== '13800138000') {
                              note.textContent = '请输入正确的手机号';
                              note.classList.add('is-show');
                              return;
                            }
                            note.textContent = '';
                            note.classList.remove('is-show');
                            sent = true;
                            fetch('/v1/shield/captcha/init', { method: 'POST', body: '{}' }).catch(() => {});
                            sendBtn.textContent = '59秒后重新获取';
                            sendBtn.classList.add('is-disabled');
                            sendBtn.setAttribute('aria-disabled', 'true');
                          });
                          submitBtn.addEventListener('click', () => {
                            if (!sent || codeInput.value !== '654321') {
                              note.textContent = '验证码错误，请重新输入';
                              note.classList.add('is-show');
                              return;
                            }
                            window.top.location.assign('/drive');
                          });
                        </script></body></html>"#,
                    )
                } else if first_line.contains("/v1/shield/captcha/init") {
                    (
                        "application/json",
                        r#"{"captcha_token":"iframe-login-captcha-should-not-win","expires_in":300}"#,
                    )
                } else if first_line.contains("/drive/v1/files") {
                    ("application/json", r#"{"files":[],"next_page_token":""}"#)
                } else if first_line.contains("/v1/auth/signin/token") {
                    (
                        "application/json",
                        r#"{"access_token":"sms-access-1","refresh_token":"sms-refresh-1","expires_in":7200}"#,
                    )
                } else if first_line.contains("GET /drive ") {
                    (
                        "text/html; charset=utf-8",
                        r#"<!doctype html><html><body>
                        <div class="aside"><div class="user-info">account</div></div>
                        <div class="files-wrapper">drive</div>
                        <script>
                        localStorage.setItem('deviceid', 'wdi10.storageonlydeviceid0000000000000.tail');
                        localStorage.setItem('credentials_sms-client-1', JSON.stringify({
                          access_token: 'sms-access-1',
                          refresh_token: 'sms-refresh-1',
                          expires_in: 7200
                        }));
                        localStorage.setItem('captcha_sms-client-1', JSON.stringify({
                          token: 'sms-storage-captcha-1',
                          expires_at: '2099-01-01T00:00:00.000Z'
                        }));
                        fetch('/v1/auth/signin/token', {
                          method: 'POST',
                          headers: {
                            'Content-Type': 'application/json',
                            'x-client-id': 'sms-client-1',
                            'x-device-id': 'sms-wire-device-0123456789abcdef'
                          },
                          body: JSON.stringify({ client_id: 'sms-client-1' })
                        }).then(() => fetch('/drive/v1/files', {
                          headers: {
                            'Authorization': 'Bearer sms-access-1',
                            'x-client-id': 'sms-client-1',
                            'x-device-id': 'sms-wire-device-0123456789abcdef',
                            'x-captcha-token': 'sms-captcha-1'
                          }
                        }));
                        </script></body></html>"#,
                    )
                } else {
                    (
                        "text/html; charset=utf-8",
                        r#"<!doctype html><html><body>
                        <div class="login-page"><div class="login-web"><iframe src="/auth-frame" width="400" height="500"></iframe></div></div>
                        </body></html>"#,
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
    let (mut session, send) = SmsLoginSession::start(
        &exe,
        profile,
        &url,
        "+86 138-0013-8000",
        LaunchOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(send.cooldown_seconds, 59);

    // Wrong code keeps the session alive for a retry.
    assert_eq!(
        session.submit_code("000000").await,
        Err(SmsLoginError::CodeRejected)
    );

    let creds = session.submit_code("654321").await.unwrap();
    session.close().await;
    assert_eq!(creds.access_token, "sms-access-1");
    assert_eq!(creds.refresh_token, "sms-refresh-1");
    assert_eq!(creds.client_id, "sms-client-1");
    assert_eq!(creds.device_id, "sms-wire-device-0123456789abcdef");
    assert_eq!(creds.captcha_token.as_deref(), Some("sms-captcha-1"));
    assert_eq!(creds.expires_in, Some(7200));

    // Profile lock is released after session closes.
    assert!(Profile::open(home.path()).is_ok());
}

#[tokio::test]
#[ignore = "requires local Chrome with sandbox"]
async fn sms_login_detects_captcha_verification_required() {
    use download_manager_browser::{LaunchOptions, SmsLoginError, SmsLoginSession};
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
                if let Ok(1..) = stream.read(&mut buf) {
                    let body = r#"<!doctype html><html><body>
                    <div class="xluweb-login-panel">
                      <input type="text" class="xlubase-login-input" placeholder="请输入手机号" value="">
                      <input type="text" class="xlubase-login-input" placeholder="请输入验证码" value="">
                      <span class="xlubase-login-content__code">获取验证码</span>
                      <input type="checkbox" class="xlucommon-login-checkbox">
                      <div id="shield-app"></div>
                    </div>
                    <script>
                      document.querySelector('.xlubase-login-content__code').addEventListener('click', () => {
                        const shield = document.getElementById('shield-app');
                        shield.innerHTML = '<div style="width:200px;height:120px">请完成安全验证</div>';
                      });
                    </script></body></html>"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
        }
    });

    let exe = chrome().unwrap();
    let home = tempdir().unwrap();
    let profile = Profile::open(home.path()).unwrap();
    let result =
        SmsLoginSession::start(&exe, profile, &url, "13800138000", LaunchOptions::default()).await;
    assert!(matches!(result, Err(SmsLoginError::VerificationRequired)));
    // Profile lock is released on error.
    assert!(Profile::open(home.path()).is_ok());
}

#[test]
fn captcha_refresh_error_mapping_and_reasons() {
    use download_manager_browser::{CaptchaRefreshError, ProfileError};
    assert_eq!(
        CaptchaRefreshError::from(ProfileError::Busy),
        CaptchaRefreshError::ProfileBusy
    );
    assert_eq!(CaptchaRefreshError::ProfileBusy.reason(), "profile_busy");
    assert_eq!(
        CaptchaRefreshError::VerificationRequired.reason(),
        "verification_required"
    );
    assert_eq!(
        CaptchaRefreshError::LoginRequired.reason(),
        "login_required"
    );
    for err in [
        ProfileError::InvalidPath,
        ProfileError::CreateFailed,
        ProfileError::OpenFailed,
        ProfileError::InspectFailed,
        ProfileError::InvalidPermissions,
        ProfileError::LockFailed,
    ] {
        assert_eq!(
            CaptchaRefreshError::from(err),
            CaptchaRefreshError::ProfileUnavailable
        );
    }
}

#[tokio::test]
#[ignore = "requires local Chrome with sandbox"]
async fn browser_captcha_refresh_syncs_access_token_without_refresh_token() {
    use download_manager_browser::{
        BrowserCaptchaRequest, CaptchaRefreshError, LaunchOptions,
        refresh_drive_captcha_with_options,
    };
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
    };

    let observed_storage = Arc::new(Mutex::new(None::<String>));
    let mode = Arc::new(Mutex::new("ok"));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server_storage = observed_storage.clone();
    let server_mode = mode.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let server_storage = server_storage.clone();
            let server_mode = server_mode.clone();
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
                let current_mode = *server_mode.lock().unwrap();
                let (content_type, body) = if first_line.contains("/report") {
                    if let Some((_, body_part)) = req.split_once("\r\n\r\n") {
                        *server_storage.lock().unwrap() = Some(body_part.to_owned());
                    }
                    ("application/json", r#"{"ok":true}"#)
                } else if first_line.contains("/v1/shield/captcha/init") {
                    if current_mode == "challenge" {
                        (
                            "application/json",
                            r#"{"url":"https://verify.example/challenge"}"#,
                        )
                    } else {
                        (
                            "application/json",
                            r#"{"captcha_token":"fresh-browser-drive-captcha","expires_in":300}"#,
                        )
                    }
                } else if first_line.contains("/drive/v1/files") {
                    ("application/json", r#"{"files":[],"next_page_token":""}"#)
                } else if current_mode == "login_required" {
                    (
                        "text/html; charset=utf-8",
                        r#"<!doctype html><html><body>
                        <div class="login-page"><div class="login-wrap">login</div></div>
                        </body></html>"#,
                    )
                } else {
                    (
                        "text/html; charset=utf-8",
                        r#"<!doctype html><html><body>
                        <div class="aside"><div class="user-info">account</div></div>
                        <div class="files-wrapper">drive</div>
                        <script>
                        const cred = localStorage.getItem('credentials_web-cid-1');
                        const staleCaptcha = localStorage.getItem('captcha_web-cid-1');
                        fetch('/report', {
                          method: 'POST',
                          body: JSON.stringify({ cred: cred ? JSON.parse(cred) : null, staleCaptcha })
                        });
                        fetch('/v1/shield/captcha/init', { method: 'POST', body: '{}' })
                          .then(r => r.json())
                          .then(d => {
                            if (!d.captcha_token) return;
                            return fetch('/drive/v1/files', {
                              headers: {
                                'Authorization': 'Bearer synced-access-2',
                                'x-client-id': 'web-cid-1',
                                'x-device-id': 'web-dev-1',
                                'x-captcha-token': d.captcha_token
                              }
                            });
                          });
                        </script></body></html>"#,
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

    // Happy path: syncs access_token with empty refresh_token, removes stale captcha, captures fresh token.
    let profile = Profile::open(home.path()).unwrap();
    let req = BrowserCaptchaRequest {
        url: &url,
        client_id: "web-cid-1",
        device_id: "web-dev-1",
        access_token: "synced-access-2",
        expires_in: Some(3600),
    };
    let token = refresh_drive_captcha_with_options(&exe, &profile, &req, LaunchOptions::default())
        .await
        .unwrap();
    assert_eq!(token, "fresh-browser-drive-captcha");
    drop(profile);

    let report: serde_json::Value =
        serde_json::from_str(observed_storage.lock().unwrap().as_deref().unwrap()).unwrap();
    assert_eq!(report["cred"]["access_token"], "synced-access-2");
    assert_eq!(report["cred"]["refresh_token"], "");
    assert_eq!(report["cred"]["expires_in"], 3600);
    assert!(report["staleCaptcha"].is_null());

    // Verification challenge is detected without bypassing it.
    *mode.lock().unwrap() = "challenge";
    let profile = Profile::open(home.path()).unwrap();
    let err = refresh_drive_captcha_with_options(&exe, &profile, &req, LaunchOptions::default())
        .await
        .unwrap_err();
    assert_eq!(err, CaptchaRefreshError::VerificationRequired);
    drop(profile);

    // Login page is reported as LoginRequired.
    *mode.lock().unwrap() = "login_required";
    let profile = Profile::open(home.path()).unwrap();
    let err = refresh_drive_captcha_with_options(&exe, &profile, &req, LaunchOptions::default())
        .await
        .unwrap_err();
    assert_eq!(err, CaptchaRefreshError::LoginRequired);
    drop(profile);

    assert!(Profile::open(home.path()).is_ok());
}
