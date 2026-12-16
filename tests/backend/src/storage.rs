use super::accounts::{change_password, issue_setup_code, load_account_access, save_account_setup};
use super::*;
use crate::auth::Account;

#[test]
fn updates_provider_and_account_without_overwriting_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.sqlite3");
    assert!(load_account_access(&path, false).unwrap().account.is_none());
    let mut settings = load_baidu(&path).unwrap();
    assert!(!settings.delete_after_download);
    settings.bduss = "token-one".to_owned();
    settings.stoken = "token-two".to_owned();
    settings.monitor_directory = "/NAS下载".to_owned();
    settings.check_interval_seconds = 123;

    let account = Account {
        username: "operator".to_owned(),
        password_hash: "original-hash".to_owned(),
    };
    assert!(issue_setup_code(&path, &[1; 32], false, 1).unwrap());
    assert!(save_account_setup(&path, &account, false, &[1; 32], 1).unwrap());
    assert!(!save_account_setup(&path, &account, false, &[1; 32], 1).unwrap());
    let general = GeneralSettings {
        download_directory: "/downloads/shared".to_owned(),
        language: Language::English,
        base_url: "/tools/download-manager".to_owned(),
    };
    save_general(&path, &general).unwrap();
    assert!(import_baidu(&path, &settings, &GeneralSettings::default()).unwrap());
    assert_eq!(load_baidu(&path).unwrap().bduss, "token-one");
    assert_eq!(
        load_general(&path).unwrap().download_directory,
        "/downloads/shared"
    );
    assert_eq!(load_baidu(&path).unwrap().check_interval_seconds, 123);

    settings.bduss = "new-token".to_owned();
    settings.delete_after_download = true;
    assert!(!import_baidu(&path, &settings, &GeneralSettings::default()).unwrap());
    assert_eq!(load_baidu(&path).unwrap().bduss, "token-one");
    change_password(&path, "original-hash", "new-hash").unwrap();
    assert!(change_password(&path, "original-hash", "stale-hash").is_err());
    save_baidu(&path, &settings).unwrap();
    assert_eq!(load_general(&path).unwrap().language.code(), "en");
    assert_eq!(
        load_general(&path).unwrap().base_url,
        "/tools/download-manager"
    );
    assert_eq!(
        load_account_access(&path, false)
            .unwrap()
            .account
            .unwrap()
            .password_hash,
        "new-hash"
    );
    assert_eq!(load_baidu(&path).unwrap().bduss, "new-token");
    assert!(load_baidu(&path).unwrap().delete_after_download);
    settings.delete_after_download = false;
    save_baidu(&path, &settings).unwrap();
    assert!(!load_baidu(&path).unwrap().delete_after_download);
}

#[test]
fn migrates_version_one_without_losing_account_or_baidu_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.sqlite3");
    let legacy = Connection::open(&path).unwrap();
    legacy
        .execute_batch(
            "
        CREATE TABLE allowed_account (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            username TEXT NOT NULL UNIQUE,
            password_hash TEXT NOT NULL
        );
        CREATE TABLE baidu_settings (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            bduss TEXT NOT NULL,
            stoken TEXT NOT NULL,
            monitor_directory TEXT NOT NULL,
            download_directory TEXT NOT NULL
        );
        INSERT INTO allowed_account VALUES (1, 'operator', 'existing-hash');
        INSERT INTO baidu_settings VALUES (1, 'one', 'two', '/NAS下载', '/downloads/archive');
        PRAGMA user_version = 1;
    ",
        )
        .unwrap();
    drop(legacy);
    let settings = load_baidu(&path).unwrap();
    assert!(!settings.delete_after_download);
    assert_eq!(settings.check_interval_seconds, 300);
    assert_eq!(settings.bduss, "one");
    assert_eq!(settings.stoken, "two");
    assert_eq!(settings.monitor_directory, "/NAS下载");
    let general = load_general(&path).unwrap();
    assert_eq!(general.download_directory, "/downloads/archive");
    assert_eq!(general.language.code(), "zh-CN");
    assert_eq!(general.base_url, "/");
    let access = load_account_access(&path, false).unwrap();
    assert!(access.setup_mode().is_none());
    assert_eq!(access.account.unwrap().password_hash, "existing-hash");
}

#[test]
fn xunlei_settings_survive_v9_migration_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.db");
    let conn = connect(&path).unwrap();
    conn.execute_batch("DROP TABLE xunlei_settings; ALTER TABLE download_records DROP COLUMN local_path; PRAGMA user_version=9;")
        .unwrap();
    drop(conn);
    let mut settings = load_xunlei(&path).unwrap();
    assert!(!settings.delete_after_download && !settings.delete_on_remove);
    settings.access_token = "secret".into();
    settings.monitor_directory = "/watch".into();
    settings.delete_on_remove = true;
    save_xunlei(&path, &settings).unwrap();
    assert!(load_xunlei(&path).unwrap() == settings);
    assert!(!load_baidu(&path).unwrap().delete_on_remove);
}

#[test]
fn nas_device_replaces_imported_id_once_and_survives_logout() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.sqlite3");
    let mut old = load_xunlei(&path).unwrap();
    old.device_id = "imported-browser-id".into();
    old.client_id = "configured-client".into();
    old.captcha_token = "old-device".into();
    old.access_token = "test".into();
    save_xunlei(&path, &old).unwrap();
    let mut first = initialize_xunlei(&path).unwrap();
    assert_eq!(first.device_id.len(), 32);
    assert!(first.device_id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(first.captcha_token.is_empty());
    assert!(first.local_device);
    assert_eq!(first.client_id, old.client_id);
    assert_eq!(first.access_token, old.access_token);
    assert!(initialize_xunlei(&path).unwrap() == first);
    first.logout();
    save_xunlei(&path, &first).unwrap();
    let second = initialize_xunlei(&path).unwrap();
    assert_eq!(first.device_id, second.device_id);
    assert!(!second.has_tokens());
    assert_ne!(
        second.device_id,
        initialize_xunlei(&dir.path().join("other.sqlite3"))
            .unwrap()
            .device_id
    );
}

#[test]
fn monitor_lists_round_trip_and_reject_overlaps_and_local_collisions() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("settings.sqlite3");
    let mut baidu = crate::settings::BaiduSettings {
        bduss: "a".into(),
        stoken: "b".into(),
        ..Default::default()
    };
    let mut xl = crate::settings::XunleiSettings {
        access_token: "a".into(),
        client_id: "b".into(),
        device_id: "c".into(),
        check_interval_seconds: 300,
        ..Default::default()
    };
    for invalid in [
        "",
        "/a\n/a",
        "/a/b\n/a",
        "/\n/b",
        "/one/a\n/two/a",
        "/one\nrelative",
        "/a\n/b/../c",
    ] {
        baidu.monitor_directory = invalid.into();
        xl.monitor_directory = invalid.into();
        assert!(baidu.validate().is_err());
        assert!(xl.validate().is_err());
    }
    let roots = crate::settings::normalize_monitors(" /下载 1\r\n\n /two/three ");
    assert_eq!(roots, "/下载 1\n/two/three");
    baidu.monitor_directory = roots.clone();
    xl.monitor_directory = roots.clone();
    baidu.validate().unwrap();
    xl.validate().unwrap();
    save_baidu(&db, &baidu).unwrap();
    save_xunlei(&db, &xl).unwrap();
    assert_eq!(load_baidu(&db).unwrap().monitor_directory, roots);
    assert_eq!(load_xunlei(&db).unwrap().monitor_directory, roots);
}
