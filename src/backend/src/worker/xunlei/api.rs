use super::{Session, changed, invalid};
use crate::{
    settings::XunleiSettings,
    worker::{Download, FailureReason, RemoteFile},
};
use reqwest::{Client, RequestBuilder, Response, header::HeaderMap};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    io,
    time::Duration,
};

pub(super) const FILES: &str = "https://api-pan.xunlei.com/drive/v1/files";

pub(super) fn network(error: reqwest::Error) -> io::Error {
    io::Error::other(if error.is_timeout() {
        FailureReason::Timeout
    } else {
        FailureReason::Network
    })
}

pub(super) fn client(config: &XunleiSettings) -> io::Result<Client> {
    let mut headers = HeaderMap::new();
    for (key, value) in [
        ("x-client-id", config.client_id.clone()),
        ("x-device-id", config.device_id.clone()),
    ] {
        let mut header = reqwest::header::HeaderValue::from_str(&value).map_err(|_| invalid())?;
        header.set_sensitive(true);
        headers.insert(key, header);
    }
    Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .https_only(true)
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(network)
}

pub(super) fn captcha(
    request: RequestBuilder,
    config: &XunleiSettings,
) -> io::Result<RequestBuilder> {
    if config.captcha_token.is_empty() {
        return Ok(request);
    }
    let mut value =
        reqwest::header::HeaderValue::from_str(&config.captcha_token).map_err(|_| invalid())?;
    value.set_sensitive(true);
    Ok(request.header("x-captcha-token", value))
}

async fn send(request: RequestBuilder) -> io::Result<Response> {
    let response = request.send().await.map_err(network)?;
    match response.status().as_u16() {
        200..=299 => Ok(response),
        401 | 403 => Err(io::Error::other(FailureReason::LoginRequired)),
        _ => Err(invalid()),
    }
}

pub(super) enum ReadError {
    Expired,
    Captcha,
    Other(io::Error),
}

impl ReadError {
    pub(super) fn into_io(self) -> io::Error {
        match self {
            Self::Expired | Self::Captcha => super::login::login_required(),
            Self::Other(e) => e,
        }
    }
}

pub(super) async fn read(request: RequestBuilder) -> Result<Value, ReadError> {
    // Some DNS answers accept TCP but stall during TLS. Retry only read-only
    // requests before a response, never a token exchange or trash operation.
    let mut retries = 2;
    let response = loop {
        let attempt = request
            .try_clone()
            .ok_or_else(|| ReadError::Other(invalid()))?;
        match attempt.send().await {
            Ok(response) => break response,
            Err(error) if retries > 0 && (error.is_connect() || error.is_timeout()) => {
                retries -= 1;
            }
            Err(error) => return Err(ReadError::Other(network(error))),
        }
    };
    let status = response.status();
    let is_account = response.url().path().ends_with("/user/me");
    let data = if is_account {
        auth_json("account", response).await
    } else {
        response.json::<Value>().await.unwrap_or(Value::Null)
    };
    let code = auth_code(&data);
    if code == Some(9) || data["error"] == "captcha_invalid" {
        if !is_account {
            eprintln!("{}", auth_diagnostic("drive", status.as_u16(), &data));
        }
        return Err(ReadError::Captcha);
    }
    if status == 401 || matches!(code, Some(4122 | 4121 | 10 | 16)) {
        if !is_account {
            eprintln!("{}", auth_diagnostic("drive", status.as_u16(), &data));
        }
        return Err(ReadError::Expired);
    }
    if status == 403 {
        if !is_account {
            eprintln!("{}", auth_diagnostic("drive", status.as_u16(), &data));
        }
        return Err(ReadError::Other(super::login::login_required()));
    }
    if !status.is_success() {
        return Err(ReadError::Other(invalid()));
    }
    validate(data).map_err(ReadError::Other)
}

pub(super) async fn decode(response: Response) -> io::Result<Value> {
    validate(response.json().await.map_err(|_| invalid())?)
}

// Never log arbitrary numeric fields. They may contain verification codes.
pub(super) fn auth_code(data: &Value) -> Option<u64> {
    ["error_code", "code", "error"].iter().find_map(|key| {
        let value = &data[*key];
        value.as_u64().or_else(|| value.as_str()?.parse().ok())
    })
}

pub(super) fn auth_diagnostic(stage: &'static str, http: u16, data: &Value) -> String {
    let code = match auth_code(data) {
        Some(n @ (9 | 10 | 16 | 4121 | 4122 | 4126)) => n.to_string(),
        _ => "none".to_owned(),
    };
    let error = match data["error"].as_str() {
        Some(
            name @ ("invalid_grant"
            | "invalid_token"
            | "invalid_client"
            | "invalid_request"
            | "invalid_refresh_token"
            | "refresh_token_invalid"
            | "refresh_token_expired"
            | "token_expired"
            | "invalid_scope"
            | "unauthenticated"
            | "unauthorized_client"
            | "unsupported_grant_type"
            | "invalid_device"
            | "device_mismatch"
            | "access_denied"
            | "captcha_invalid"
            | "captcha_required"
            | "verification_required"
            | "temporarily_unavailable"
            | "server_error"
            | "too_many_requests"),
        ) => name,
        _ if !data.is_object() => "invalid_response",
        _ if code == "9" => "captcha_required",
        _ if http == 429 => "rate_limited",
        _ if http >= 500 => "server_error",
        _ => "unknown",
    };
    let description = ["error_description", "message", "msg"]
        .iter()
        .find_map(|key| data[*key].as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let detail = data["error_details"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find_map(|item| item["detail"].as_str())
                .map(str::to_ascii_lowercase)
        })
        .unwrap_or_default();
    let reason = if detail.contains("no client info found") {
        "client_info_missing"
    } else if detail.contains("captcha_token is empty") {
        "captcha_empty"
    } else if description.contains("expired") || description.contains("过期") {
        "expired"
    } else if description.contains("revoked") || description.contains("撤销") {
        "revoked"
    } else if description.contains("already used") || description.contains("已使用") {
        "already_used"
    } else if description.contains("device") || description.contains("设备") {
        "device_related"
    } else if description.contains("client") || description.contains("客户端") {
        "client_related"
    } else if description.contains("验证码") || description.contains("captcha") {
        "verification_required"
    } else if description.contains("invalid") || description.contains("无效") {
        "invalid"
    } else {
        error
    };
    format!(
        "xunlei auth failed stage={stage} http={http} error_code={code} error={error} reason={reason}"
    )
}

pub(super) async fn auth_json(stage: &'static str, response: Response) -> Value {
    let status = response.status();
    let data = response.json::<Value>().await.unwrap_or(Value::Null);
    if !status.is_success() || failed(&data) {
        eprintln!("{}", auth_diagnostic(stage, status.as_u16(), &data));
    }
    data
}

pub(super) fn failed(data: &Value) -> bool {
    !data.is_object()
        || data.get("error").is_some_and(|v| v != "" && v != "success")
        || data.get("error_code").is_some_and(|v| v != 0)
}

fn validate(data: Value) -> io::Result<Value> {
    if failed(&data) {
        return Err(invalid());
    }
    Ok(data)
}

pub(super) fn account(me: &Value) -> io::Result<String> {
    let id = me
        .get("id")
        .or_else(|| me.get("user_id"))
        .ok_or_else(invalid)?;
    id.as_str()
        .map(str::to_owned)
        .or_else(|| id.as_u64().map(|n| n.to_string()))
        .filter(|id| !id.trim().is_empty() && id != "0")
        .ok_or_else(invalid)
}

fn field<'a>(v: &'a Value, key: &str) -> io::Result<&'a str> {
    v[key].as_str().ok_or_else(invalid)
}

pub(super) struct Entry {
    id: String,
    name: String,
    size: Option<u64>,
}

impl Entry {
    fn parse(v: &Value, parent: &str) -> io::Result<Self> {
        let id = field(v, "id")?;
        let name = field(v, "name")?;
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            || !XunleiSettings::valid_name(name)
            || field(v, "parent_id")? != parent
            || v["trashed"] != false
            || v["phase"] != "PHASE_TYPE_COMPLETE"
        {
            return Err(invalid());
        }
        let size = match field(v, "kind")? {
            "drive#folder" => None,
            "drive#file" => Some(
                v["size"]
                    .as_u64()
                    .or_else(|| v["size"].as_str()?.parse().ok())
                    .ok_or_else(invalid)?,
            ),
            _ => return Err(invalid()),
        };
        Ok(Self {
            id: id.into(),
            name: name.into(),
            size,
        })
    }
}

pub(super) struct Metadata {
    pub link: Option<String>,
    pub preferred: Option<String>,
    pub hash: Option<String>,
}

impl Session {
    async fn get(&self, request: RequestBuilder) -> io::Result<Value> {
        self.provider
            .get(&self.api, request, self.config.auth_version)
            .await
    }

    async fn children(&self, parent: &str) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        let mut names = HashSet::new();
        let mut ids = HashSet::new();
        let mut pages = HashSet::new();
        let mut token = String::new();
        loop {
            let page = self
                .get(self.api.get(&self.files).query(&[
                    ("space", ""),
                    ("__type", "drive"),
                    ("refresh", "true"),
                    ("__sync", "true"),
                    ("with_audit", "true"),
                    ("parent_id", parent),
                    ("page_token", &token),
                    ("limit", "100"),
                    (
                        "filters",
                        r#"{"phase":{"eq":"PHASE_TYPE_COMPLETE"},"trashed":{"eq":false}}"#,
                    ),
                ]))
                .await?;
            for item in page["files"].as_array().ok_or_else(invalid)? {
                let entry = Entry::parse(item, parent)?;
                if !names.insert(entry.name.clone()) || !ids.insert(entry.id.clone()) {
                    return Err(invalid());
                }
                entries.push(entry);
            }
            token = field(&page, "next_page_token")?.to_owned();
            if token.is_empty() {
                return Ok(entries);
            }
            if !pages.insert(token.clone()) {
                return Err(invalid());
            }
        }
    }

    async fn folder(
        &self,
        path: &str,
        cache: &mut HashMap<String, Vec<Entry>>,
    ) -> io::Result<Option<String>> {
        let mut parent = String::new();
        for part in path.split('/').filter(|s| !s.is_empty()) {
            if !cache.contains_key(&parent) {
                cache.insert(parent.clone(), self.children(&parent).await?);
            }
            let Some(e) = cache[&parent].iter().find(|e| e.name == part) else {
                return Ok(None);
            };
            if e.size.is_some() {
                return Err(changed());
            }
            parent = e.id.clone();
        }
        Ok(Some(parent))
    }

    pub(super) async fn scan(&self) -> io::Result<Vec<RemoteFile>> {
        let mut seen = HashSet::new();
        let mut stack = Vec::new();
        // Reuse shared ancestors for this scan only. Metadata lookups stay fresh.
        let mut cache = HashMap::new();
        for root in crate::settings::monitor_roots(&self.config.monitor_directory) {
            if let Some(id) = self.folder(root, &mut cache).await? {
                if !seen.insert(id.clone()) {
                    return Err(invalid());
                }
                stack.push((id, root.trim_end_matches('/').to_owned()));
            }
        }
        drop(cache);
        let mut files = Vec::new();
        while let Some((parent, prefix)) = stack.pop() {
            for entry in self.children(&parent).await? {
                let path = format!("{prefix}/{}", entry.name);
                if path.len() > 4096 || !seen.insert(entry.id.clone()) {
                    return Err(invalid());
                }
                match entry.size {
                    Some(size) => files.push(RemoteFile {
                        id: entry.id,
                        path,
                        size,
                        local_progress: None,
                    }),
                    None => stack.push((entry.id, path)),
                }
            }
        }
        Ok(files)
    }

    pub(super) async fn lookup(&self, file: &Download) -> io::Result<Option<Metadata>> {
        self.destination(&file.path)?;
        let (parent, name) = file.path.rsplit_once('/').ok_or_else(invalid)?;
        let Some(parent_id) = self.folder(parent, &mut HashMap::new()).await? else {
            return Ok(None);
        };
        let children = self.children(&parent_id).await?;
        let Some(entry) = children.iter().find(|e| e.name == name) else {
            return Ok(None);
        };
        if entry.id != file.remote_id || entry.size != Some(file.source_size) {
            return Err(changed());
        }
        let data = self
            .get(
                self.api
                    .get(format!("{}/{}", self.files, entry.id))
                    .query(&[("space", "")]),
            )
            .await?;
        let fresh = Entry::parse(&data, &parent_id)?;
        if fresh.id != entry.id || fresh.name != name || fresh.size != entry.size {
            return Err(changed());
        }
        let (link, preferred) = super::acceleration::links(&data);
        Ok(Some(Metadata {
            link,
            preferred,
            hash: data["hash"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        }))
    }

    pub(super) async fn trash(&self, file: &Download) -> io::Result<()> {
        let url = format!("{}/{}/trash", self.files, file.remote_id);
        let config = self.provider.latest(self.config.auth_version)?;
        let response = send(
            captcha(self.api.patch(url), &config)?
                .bearer_auth(config.access_token)
                .query(&[("space", "")])
                .json(&serde_json::json!({})),
        )
        .await?;
        if response.status() != 204 {
            decode(response).await?;
        }
        if self.lookup(file).await?.is_some() {
            return Err(changed());
        }
        Ok(())
    }
}
