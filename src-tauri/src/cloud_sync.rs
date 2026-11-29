use crate::storage::{MatchStorage, MatchSummary, PendingCloudReview};
use flate2::{write::GzEncoder, Compression};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs, io::Write, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use uuid::Uuid;

const MAX_REVIEWS_PER_SWEEP: usize = 16;

fn share_failure_message(status: StatusCode, body: &Value) -> String {
    match (status, body.get("error").and_then(Value::as_str)) {
        (StatusCode::FORBIDDEN, Some("share_limit_reached")) => {
            let next = body.get("nextShareAt").and_then(Value::as_str)
                .filter(|value| value.len() >= 20 && value.len() <= 32 && value.ends_with('Z')
                    && value.bytes().all(|c| c.is_ascii_digit() || b"-:TZ.".contains(&c)))
                .map(|value| format!(" Next free share: {} UTC.", value[..16].replace('T', " ")))
                .unwrap_or_default();
            format!("Your free replay share is used for this 7-day period.{next} Trace Pro includes unlimited sharing.")
        }
        (StatusCode::FORBIDDEN, Some("history_membership_required")) =>
            "Trace Pro is needed to create a new share link for a replay older than 30 days. Your match is still saved.".into(),
        (StatusCode::SERVICE_UNAVAILABLE, Some("membership_unavailable")) =>
            "Couldn’t verify paid sharing access. Try again shortly; your match is still saved.".into(),
        _ => format!("Could not create a share link ({status})."),
    }
}


#[derive(Clone)]
pub struct CloudSync {
    endpoint: Option<Url>,
    config_path: PathBuf,
    client: Client,
    config: Arc<Mutex<CloudSyncConfig>>,
    sweep_lock: Arc<Mutex<()>>,
    registration_lock: Arc<Mutex<()>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CloudSyncConfig {
    device_id: String,
    token: Option<String>,
}

#[derive(Deserialize)]
struct Registration {
    token: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareLink {
    pub share_id: String,
    pub url: String,
}

#[derive(Debug)]
struct SyncFailure {
    message: String,
    stop_sweep: bool,
}

impl SyncFailure {
    fn global(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            stop_sweep: true,
        }
    }

    fn item(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            stop_sweep: false,
        }
    }
}

impl CloudSync {
    pub fn new(config_path: PathBuf) -> Self {
        let endpoint = std::env::var("TRACE_SYNC_API_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| option_env!("TRACE_SYNC_API_URL").map(str::to_owned))
            .and_then(|value| Url::parse(value.trim_end_matches('/')).ok());
        // Older releases also stored an `enabled` field. Serde intentionally
        // ignores it: backup is part of capture now, not a user preference.
        let config = fs::read(&config_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<CloudSyncConfig>(&bytes).ok())
            .filter(|config| !config.device_id.trim().is_empty())
            .unwrap_or_else(|| CloudSyncConfig {
                device_id: Uuid::new_v4().to_string(),
                token: None,
            });
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("Trace/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| Client::new());
        let sync = Self {
            endpoint,
            config_path,
            client,
            config: Arc::new(Mutex::new(config)),
            sweep_lock: Arc::new(Mutex::new(())),
            registration_lock: Arc::new(Mutex::new(())),
        };
        // Cloud configuration must never prevent the local archive from
        // opening. A failed write simply means registration will retry later.
        let _ = sync.save_config_blocking();
        sync
    }

    /// Best-effort support heartbeat, independent of match uploads and membership.
    pub async fn report_diagnostics(&self, capture: crate::capture::CaptureStatus, storage: &MatchStorage) {
        let Some(mut url) = self.endpoint.clone() else { return; };
        let Ok(mut segments) = url.path_segments_mut() else { return; };
        segments.extend(["v1", "diagnostics"]);
        drop(segments);
        let storage = storage.clone();
        let counts = tauri::async_runtime::spawn_blocking(move || storage.cloud_sync_counts().ok())
            .await.ok().flatten();
        let payload = json!({
            "schema": 1,
            "appVersion": env!("CARGO_PKG_VERSION"),
            "platform": std::env::consts::OS,
            "architecture": std::env::consts::ARCH,
            "capture": {
                "permissionReady": capture.permission_ready,
                "enabled": capture.enabled,
                "observerRunning": capture.observer_running,
                "routeActive": capture.route_active,
                "clientAttached": capture.client_attached,
                "waitingForMatchEnd": capture.waiting_for_match_end,
                "matchInProgress": capture.match_in_progress,
                "frameCount": capture.frame_count,
                "operationCount": capture.operation_count,
                "hasError": capture.last_error.is_some(),
            },
            "pendingUploads": counts.map(|value| value.0),
            "uploadedMatches": counts.map(|value| value.1),
        });
        for attempt in 0..2 {
            let Ok((device, token)) = self.membership_credentials().await else { return; };
            let Ok(response) = self.client.post(url.clone())
                .header("x-trace-device", &device).bearer_auth(&token)
                .timeout(Duration::from_secs(10)).json(&payload).send().await else { return; };
            if response.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
                self.reject_membership_credentials(&device, &token).await;
                continue;
            }
            return;
        }
    }

    pub async fn sync_pending(&self, storage: MatchStorage) {
        if self.endpoint.is_none() {
            return;
        }
        let Ok(_guard) = self.sweep_lock.try_lock() else {
            return;
        };

        for _ in 0..MAX_REVIEWS_PER_SWEEP {
            let pending = match storage.pending_cloud_reviews(1) {
                Ok(mut values) => values.pop(),
                Err(_) => return,
            };
            let Some(pending) = pending else {
                return;
            };

            match self.put_review(&pending).await {
                Ok(()) => {
                    let _ = storage.mark_cloud_sync_success(
                        &pending.match_id,
                        pending.reducer_version,
                        pending.generation,
                    );
                }
                Err(failure) => {
                    let _ = storage.mark_cloud_sync_failure(
                        &pending.match_id,
                        pending.generation,
                        pending.attempt_count,
                        &failure.message,
                    );
                    if failure.stop_sweep {
                        return;
                    }
                }
            }
        }
    }

    async fn put_review(&self, pending: &PendingCloudReview) -> Result<(), SyncFailure> {
        self.put_review_value(
            &pending.match_id,
            &pending.review,
            pending.reducer_version,
            pending.summary.as_ref(),
        )
        .await
    }

    async fn put_review_value(
        &self,
        match_id: &str,
        review: &Value,
        reducer_version: i64,
        summary: Option<&MatchSummary>,
    ) -> Result<(), SyncFailure> {
        let review_id = review
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| SyncFailure::item("This replay is missing its match id."))?;
        if review_id != match_id {
            return Err(SyncFailure::item("This replay's match id is inconsistent."));
        }

        let mut retried_auth = false;
        loop {
            let (device_id, token) = self.ensure_registration().await?;
            let mut url = self.endpoint.clone().ok_or_else(|| {
                SyncFailure::global("Match sharing is unavailable in this build.")
            })?;
            url.path_segments_mut()
                .map_err(|_| SyncFailure::global("Match sharing is not configured correctly."))?
                .extend(["v1", "matches", match_id]);
            let request = serde_json::to_vec(&json!({
                "review": review,
                "reducerVersion": reducer_version,
                "summary": summary,
            }))
            .map_err(|error| SyncFailure::item(format!("Replay could not be encoded: {error}")))?;
            let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&request).map_err(|error| {
                SyncFailure::item(format!("Replay could not be compressed: {error}"))
            })?;
            let compressed = encoder.finish().map_err(|error| {
                SyncFailure::item(format!("Replay could not be compressed: {error}"))
            })?;

            let response = self
                .client
                .put(url)
                .header("x-trace-device", &device_id)
                .bearer_auth(&token)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::CONTENT_ENCODING, "gzip")
                .body(compressed)
                .send()
                .await
                .map_err(|error| {
                    SyncFailure::global(format!("Could not publish this replay: {error}"))
                })?;

            if response.status() == StatusCode::UNAUTHORIZED && !retried_auth {
                {
                    let mut config = self.config.lock().await;
                    if config.device_id == device_id
                        && config.token.as_deref() == Some(token.as_str())
                    {
                        config.token = None;
                    }
                }
                let _ = self.save_config_blocking();
                retried_auth = true;
                continue;
            }
            if !response.status().is_success() {
                let status = response.status();
                let message = format!("Match sharing returned {status}.");
                return Err(
                    if status == StatusCode::BAD_REQUEST || status == StatusCode::PAYLOAD_TOO_LARGE
                    {
                        SyncFailure::item(message)
                    } else {
                        SyncFailure::global(message)
                    },
                );
            }
            return Ok(());
        }
    }

    pub async fn share_review(
        &self,
        review: &Value,
        reducer_version: i64,
        summary: &MatchSummary,
    ) -> Result<ShareLink, String> {
        let match_id = review
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| "This replay is missing its match id.".to_string())?;

        // Most completed matches have already been uploaded by the automatic
        // sync sweep. Ask for their permanent link first so reopening Share is
        // a quick lookup instead of another full replay upload.
        if let Some(share) = self.request_share_link(match_id, Some(summary)).await? {
            return Ok(share);
        }

        let _guard = self.sweep_lock.lock().await;
        self.put_review_value(match_id, review, reducer_version, Some(summary))
            .await
            .map_err(|failure| failure.message)?;

        self.request_share_link(match_id, Some(summary))
            .await?
            .ok_or_else(|| {
                "Trace uploaded the match but could not create its share link.".to_string()
            })
    }

    async fn request_share_link(
        &self,
        match_id: &str,
        summary: Option<&MatchSummary>,
    ) -> Result<Option<ShareLink>, String> {
        let mut retried_auth = false;
        loop {
            let (device_id, token) = self
                .ensure_registration()
                .await
                .map_err(|failure| failure.message)?;
            let mut url = self
                .endpoint
                .clone()
                .ok_or_else(|| "Match sharing is unavailable in this build.".to_string())?;
            url.path_segments_mut()
                .map_err(|_| "Match sharing is not configured correctly.".to_string())?
                .extend(["v1", "matches", match_id, "share"]);
            let response = self
                .client
                .post(url)
                .header("x-trace-device", &device_id)
                .bearer_auth(&token)
                .json(&json!({ "summary": summary }))
                .send()
                .await
                .map_err(|error| format!("Could not create a share link: {error}"))?;
            if response.status() == StatusCode::UNAUTHORIZED && !retried_auth {
                {
                    let mut config = self.config.lock().await;
                    if config.device_id == device_id
                        && config.token.as_deref() == Some(token.as_str())
                    {
                        config.token = None;
                    }
                }
                let _ = self.save_config_blocking();
                retried_auth = true;
                continue;
            }
            if response.status() == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !response.status().is_success() {
                let status = response.status();
                let body = response.json::<Value>().await.unwrap_or(Value::Null);
                return Err(share_failure_message(status, &body));
            }
            let share = response
                .json::<ShareLink>()
                .await
                .map_err(|error| format!("The share link response was unreadable: {error}"))?;
            if share.share_id.is_empty() || share.url.is_empty() {
                return Err("The share link response was incomplete.".to_string());
            }
            return Ok(Some(share));
        }
    }

    /// A late 401 may refer to credentials replaced by another request. Only clear
    /// the exact attempted pair, serialized against new registration and persistence.
    pub(crate) async fn reject_membership_credentials(&self, device: &str, token: &str) {
        let _registration = self.registration_lock.lock().await;
        let cleared = {
            let mut config = self.config.lock().await;
            if config.device_id == device && config.token.as_deref() == Some(token) {
                config.token = None;
                true
            } else { false }
        };
        if cleared { let _ = self.save_config_blocking(); }
    }

    #[cfg(test)]
    pub(crate) fn with_test_endpoint(config_path: PathBuf, endpoint: Url) -> Self {
        let mut cloud = Self::new(config_path);
        cloud.endpoint = Some(endpoint);
        cloud
    }

    pub(crate) async fn membership_credentials(&self) -> Result<(String, String), String> {
        self.ensure_registration()
            .await
            .map_err(|_| "Could not authenticate this Trace installation.".to_owned())
    }

    async fn ensure_registration(&self) -> Result<(String, String), SyncFailure> {
        // Sync, sharing and membership polling can all register at startup.
        let _registration = self.registration_lock.lock().await;
        for attempt in 0..2 {
            let current = self.config.lock().await.clone();
            if let Some(token) = current.token {
                return Ok((current.device_id, token));
            }
            let mut url = self
                .endpoint
                .clone()
                .ok_or_else(|| SyncFailure::global("Cloud backup is not configured."))?;
            url.path_segments_mut()
                .map_err(|_| SyncFailure::global("Cloud backup URL cannot accept path segments."))?
                .extend(["v1", "register"]);
            let response = self
                .client
                .post(url)
                .json(&json!({ "deviceId": current.device_id }))
                .send()
                .await
                .map_err(|_| SyncFailure::global("Cloud backup registration could not connect."))?;
            if response.status() == StatusCode::CONFLICT && attempt == 0 {
                // A lost registration reply leaves an ID with no usable token.
                // Never overwrite server ownership or rotate a stored credential.
                {
                    let mut config = self.config.lock().await;
                    if config.token.is_none() && config.device_id == current.device_id {
                        config.device_id = Uuid::new_v4().to_string();
                    }
                }
                self.save_config_blocking().map_err(SyncFailure::global)?;
                continue;
            }
            if !response.status().is_success() {
                return Err(SyncFailure::global(format!(
                    "Cloud backup registration returned {}.",
                    response.status()
                )));
            }
            let registration = response
                .json::<Registration>()
                .await
                .map_err(|_| SyncFailure::global("Cloud backup registration was unreadable."))?;
            if registration.token.is_empty() {
                return Err(SyncFailure::global(
                    "Cloud backup registration returned an empty token.",
                ));
            }
            {
                let mut config = self.config.lock().await;
                config.token = Some(registration.token.clone());
            }
            let _ = self.save_config_blocking();
            return Ok((current.device_id, registration.token));
        }
        Err(SyncFailure::global(
            "This installation could not register. Please retry.",
        ))
    }

    fn save_config_blocking(&self) -> Result<(), String> {
        let config = self
            .config
            .try_lock()
            .map_err(|_| "Cloud backup settings are busy.".to_string())?
            .clone();
        if let Some(parent) = self.config_path.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let temporary = self.config_path.with_extension("json.tmp");
        fs::write(
            &temporary,
            serde_json::to_vec_pretty(&config).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))
                .map_err(|error| error.to_string())?;
        }
        fs::rename(temporary, &self.config_path).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sharing_limits_explain_recovery_without_echoing_untrusted_errors() {
        use super::*;
        assert!(share_failure_message(StatusCode::FORBIDDEN, &json!({"error":"share_limit_reached", "nextShareAt":"2026-10-05T15:30:00Z"})).contains("2026-10-05 15:30 UTC"));
        assert!(share_failure_message(StatusCode::FORBIDDEN, &json!({"error":"history_membership_required"})).contains("still saved"));
        assert!(share_failure_message(StatusCode::SERVICE_UNAVAILABLE, &json!({"error":"membership_unavailable"})).contains("Try again"));
        assert!(!share_failure_message(StatusCode::FORBIDDEN, &json!({"error":"secret trace", "nextShareAt":"secret"})).contains("secret"));
    }
    use super::*;

    #[test]
    fn legacy_disabled_config_is_migrated_without_an_opt_out() {
        let directory = std::env::temp_dir().join(format!(
            "trace-cloud-config-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        fs::create_dir_all(&directory).unwrap();
        let config_path = directory.join("cloud-sync.json");
        fs::write(
            &config_path,
            br#"{"deviceId":"existing-device","token":"existing-token","enabled":false}"#,
        )
        .unwrap();

        let sync = CloudSync::new(config_path.clone());
        let config = sync.config.try_lock().unwrap().clone();
        assert_eq!(config.device_id, "existing-device");
        assert_eq!(config.token.as_deref(), Some("existing-token"));
        let persisted = fs::read_to_string(config_path).unwrap();
        assert!(!persisted.contains("enabled"));

        fs::remove_dir_all(directory).unwrap();
    }
    #[tokio::test]
    async fn late_membership_401_cannot_clear_newer_device_or_token() {
        let directory = std::env::temp_dir().join(format!("trace-stale-token-{}", Uuid::new_v4()));
        let cloud = CloudSync::new(directory.join("cloud-sync.json"));
        {
            let mut config = cloud.config.lock().await;
            config.device_id = "new-device".into();
            config.token = Some("new-token".into());
        }
        cloud.reject_membership_credentials("old-device", "old-token").await;
        cloud.reject_membership_credentials("new-device", "old-token").await;
        assert_eq!(cloud.membership_credentials().await.unwrap(), ("new-device".into(), "new-token".into()));
        cloud.reject_membership_credentials("new-device", "new-token").await;
        assert!(cloud.config.lock().await.token.is_none());
        let saved: CloudSyncConfig = serde_json::from_slice(&fs::read(directory.join("cloud-sync.json")).unwrap()).unwrap();
        assert_eq!(saved.device_id, "new-device");
        assert!(saved.token.is_none());
        fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn registration_conflict_recovers_once_and_concurrent_callers_share_credentials() {
        use std::io::{Read, Write};
        let directory =
            std::env::temp_dir().join(format!("trace-register-offline-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut ids = Vec::new();
            for status in [409, 201] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut data = Vec::new();
                let mut chunk = [0u8; 2048];
                loop {
                    let count = stream.read(&mut chunk).unwrap();
                    assert!(count > 0);
                    data.extend_from_slice(&chunk[..count]);
                    if let Some(offset) = data.windows(4).position(|v| v == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&data[..offset]).to_lowercase();
                        let size = headers
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap();
                        if data.len() >= offset + 4 + size {
                            let body: Value =
                                serde_json::from_slice(&data[offset + 4..offset + 4 + size])
                                    .unwrap();
                            ids.push(body["deviceId"].as_str().unwrap().to_owned());
                            break;
                        }
                    }
                }
                let body = if status == 409 {
                    r#"{"error":"device_exists"}"#
                } else {
                    r#"{"token":"offline-test-token"}"#
                };
                write!(stream, "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
            ids
        });
        let mut sync = CloudSync::new(directory.join("cloud-sync.json"));
        sync.endpoint = Some(Url::parse(&endpoint).unwrap());
        let original = sync.config.lock().await.device_id.clone();
        let (first, second) = tokio::join!(sync.ensure_registration(), sync.ensure_registration());
        let first = first.unwrap();
        assert_eq!(first, second.unwrap());
        assert_ne!(first.0, original);
        let ids = server.join().unwrap();
        assert_eq!(ids, vec![original, first.0.clone()]);
        // No server exists now; a valid stored token must never be re-registered.
        assert_eq!(sync.ensure_registration().await.unwrap(), first);
        let restored = CloudSync::new(directory.join("cloud-sync.json"));
        assert_eq!(restored.ensure_registration().await.unwrap(), first);
        fs::remove_dir_all(directory).unwrap();
    }
    #[tokio::test]
    async fn diagnostics_send_without_pending_matches_and_omit_error_details() {
        use std::io::{Read, Write};
        let directory = std::env::temp_dir().join(format!("trace-heartbeat-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let storage = MatchStorage::new(directory.join("trace.sqlite3")).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut data = Vec::new();
            loop {
                let mut chunk = [0u8; 2048];
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0);
                data.extend_from_slice(&chunk[..n]);
                if let Some(offset) = data.windows(4).position(|v| v == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&data[..offset]).to_lowercase();
                    let size = headers.lines().find_map(|line| line.strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())).unwrap();
                    if data.len() >= offset + 4 + size {
                        assert!(headers.starts_with("post /v1/diagnostics "));
                        assert!(headers.contains("x-trace-device: test-device"));
                        assert!(headers.contains("authorization: bearer test-token"));
                        let body: Value = serde_json::from_slice(&data[offset + 4..offset + 4 + size]).unwrap();
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").unwrap();
                        return body;
                    }
                }
            }
        });
        let cloud = CloudSync::with_test_endpoint(directory.join("cloud-sync.json"), endpoint);
        {
            let mut config = cloud.config.lock().await;
            config.device_id = "test-device".into();
            config.token = Some("test-token".into());
        }
        cloud.report_diagnostics(crate::capture::CaptureStatus {
            permission_ready: false, enabled: true, observer_running: false,
            route_active: false, client_attached: false, waiting_for_match_end: false,
            match_in_progress: false, frame_count: 42, operation_count: 3,
            last_error: Some("private filesystem path and network details".into()), observer_port: 8899,
        }, &storage).await;
        let body = server.join().unwrap();
        assert_eq!(body["appVersion"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["pendingUploads"], 0);
        assert_eq!(body["capture"]["hasError"], true);
        assert_eq!(body["capture"]["frameCount"], 42);
        assert!(!body.to_string().contains("private"));
        fs::remove_dir_all(directory).unwrap();
    }

}
