use crate::{
    privileged,
    capture_pipeline::{InspectionBudget, InspectionQueue, RecordingFault, RecordingHealth, FORWARD_BATCH_BYTES},
    wire::{decode_websocket_message, CapturedOperation},
};
use flate2::{Decompress, FlushDecompress, Status};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateRevocationListParams, CrlDistributionPoint,
    DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyIdMethod, KeyPair,
    KeyUsagePurpose, SerialNumber, PKCS_RSA_SHA256,
};
use serde::Serialize;
#[cfg(target_os = "windows")]
use sha1::{Digest, Sha1};
#[cfg(target_os = "macos")]
use socket2::{Domain, Protocol, Socket, Type};
#[cfg(target_os = "macos")]
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::{
    fs::{self, OpenOptions},
    io::{BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream as StdTcpStream},
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Emitter, Manager};
use time::{Duration, OffsetDateTime};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{lookup_host, TcpListener, TcpStream},
    sync::oneshot,
};
use tokio_rustls::{
    rustls::{
        self,
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName},
        ClientConfig, RootCertStore, ServerConfig,
    },
    TlsAcceptor, TlsConnector,
};

#[cfg(target_os = "macos")]
const OBSERVER_PORT: u16 = 8899;
#[cfg(target_os = "windows")]
const OBSERVER_PORT: u16 = 443;
#[cfg(target_os = "macos")]
const UPSTREAM_PORT_START: u16 = 49_000;
#[cfg(target_os = "macos")]
const UPSTREAM_PORT_END: u16 = 49_099;
const CA_COMMON_NAME: &str = privileged::CA_COMMON_NAME;
#[cfg(target_os = "macos")]
const CERTIFICATE_VERSION_MARKER: &str = "unity-rsa-crl-chain-v6";
#[cfg(target_os = "windows")]
const CERTIFICATE_VERSION_MARKER: &str = "unity-rsa-crl-chain-v7";
const ISSUER_COMMON_NAME: &str = "Turnlume Pokémon Capture Issuer";
#[cfg(target_os = "windows")]
// HTTP.sys/IIS commonly owns port 80, including on clean Windows CI images.
// Certificate validation must not require stopping another local web server.
const CRL_PORT: u16 = 8898;
#[cfg(target_os = "windows")]
const ROOT_CRL_PATH: &str = "/turnlume-root-v7.crl";
#[cfg(target_os = "windows")]
const ISSUER_CRL_PATH: &str = "/turnlume-issuer-v7.crl";
const MAX_WEBSOCKET_MESSAGE: usize = 64 * 1024 * 1024;

#[cfg(target_os = "windows")]
fn hidden_windows_command(program: &str) -> Command {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(program);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

#[derive(Default)]
pub struct CaptureState {
    pub enabled: AtomicBool,
    repair_requested: AtomicBool,
    pub recording_paused: AtomicBool,
    pub observer_running: AtomicBool,
    pub route_active: AtomicBool,
    pub manager_running: AtomicBool,
    pub terminate: AtomicBool,
    pub waiting_for_match_end: AtomicBool,
    pub match_in_progress: AtomicBool,
    pub client_connections: AtomicU64,
    permission_status: crate::capture_health::PermissionStatusCache,
    activity: Mutex<crate::capture_health::CaptureActivity>,
    recording_health: Mutex<Arc<RecordingHealth>>,
    inspection_budget: Arc<InspectionBudget>,
    pub routed_pid: AtomicU64,
    pub frame_count: AtomicU64,
    pub operation_count: AtomicU64,
    pub last_error: Mutex<Option<String>>,
    pub upstream_ips: Mutex<Vec<IpAddr>>,
    #[cfg(target_os = "macos")]
    route_interface: Mutex<Option<String>>,
    pub observer_shutdown: Mutex<Option<oneshot::Sender<()>>>,
    pub route_stream: Mutex<Option<privileged::RouteHandle>>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureStatus {
    pub permission_ready: bool,
    pub enabled: bool,
    pub observer_running: bool,
    pub route_active: bool,
    pub client_attached: bool,
    pub waiting_for_match_end: bool,
    pub match_in_progress: bool,
    pub frame_count: u64,
    pub operation_count: u64,
    pub last_error: Option<String>,
    pub observer_port: u16,
}

#[derive(Clone)]
struct Recorder {
    app: AppHandle,
    state: Arc<CaptureState>,
    capture_path: PathBuf,
}

trait StreamRecorder: Send + Sync + 'static {
    fn inspect(&self, data: &[u8], host: &str, received_ms: u64) -> Result<(), RecordingFault>;
}

impl StreamRecorder for Recorder {
    fn inspect(&self, data: &[u8], host: &str, received_ms: u64) -> Result<(), RecordingFault> {
        if !self.state.enabled.load(Ordering::Relaxed) || self.state.recording_paused.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.state.frame_count.fetch_add(1, Ordering::Relaxed);
        let received_at = format!("{}.{:03}Z", received_ms / 1000, received_ms % 1000);
        let operation = decode_websocket_message(data, host.to_owned(), received_at).map_err(|error| {
            self.record_error(&error);
            RecordingFault::Decode
        })?;
        if let Some(operation) = operation {
            if let Err(error) = self.record(operation) {
                self.record_error(&error);
                return Err(RecordingFault::Storage);
            }
        }
        Ok(())
    }
}

impl Recorder {
    fn record(&self, operation: CapturedOperation) -> Result<(), String> {
        let match_id = format!(
            "live-{}",
            operation.match_id.as_deref().unwrap_or(&operation.game_id)
        );
        // Recording is free and must not depend on account linkage or network leases.
        let stored = self
            .app
            .try_state::<crate::storage::MatchStorage>()
            .is_some_and(|storage| storage.record_operation(&operation).is_ok());
        // SQLite is the durable compressed archive. Keep JSONL only as a
        // recovery fallback if the indexed store is unavailable; existing
        // JSONL archives remain untouched and are imported on the next launch.
        if !stored {
            if let Some(parent) = self.capture_path.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("Could not prepare recording fallback: {e}"))?;
            }
            let mut file = OpenOptions::new().create(true).append(true).open(&self.capture_path)
                .map_err(|e| format!("Could not open recording fallback: {e}"))?;
            let line = serde_json::to_string(&operation).map_err(|e| e.to_string())?;
            writeln!(file, "{line}").map_err(|e| format!("Could not save recording fallback: {e}"))?;
        }
        self.state.operation_count.fetch_add(1, Ordering::Relaxed);
        // Full starting inventories stay in native storage. Never send opponent lists to JS.
        let access = self
            .app
            .try_state::<crate::storage::MatchStorage>()
            .and_then(|storage| storage.match_access(&match_id).ok())
            .unwrap_or_default();
        let projected = access.project_operation(operation);
        let _ = self.app.emit("match-operation", &projected);
        Ok(())
    }

    fn record_error(&self, error: &str) {
        let Some(parent) = self.capture_path.parent() else {
            return;
        };
        let _ = fs::create_dir_all(parent);
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(parent.join("capture-errors.log"))
        {
            let _ = writeln!(file, "{} {error}", unix_timestamp());
        }
    }
}

fn unix_timestamp() -> String {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}Z", duration.as_secs(), duration.subsec_millis())
}

fn capture_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|path| path.join("capture"))
        .map_err(|error| error.to_string())
}

#[derive(Clone)]
struct CaptureAuthorityPaths {
    root_cert: PathBuf,
    issuer_cert: PathBuf,
    issuer_key: PathBuf,
    #[cfg(target_os = "windows")]
    root_crl: PathBuf,
    #[cfg(target_os = "windows")]
    issuer_crl: PathBuf,
}

fn ca_paths(app: &AppHandle) -> Result<CaptureAuthorityPaths, String> {
    let directory = capture_dir(app)?;
    Ok(CaptureAuthorityPaths {
        root_cert: directory.join("match-lens-ca.pem"),
        issuer_cert: directory.join("match-lens-issuer.pem"),
        issuer_key: directory.join("match-lens-ca.key"),
        #[cfg(target_os = "windows")]
        root_crl: directory.join("match-lens-root.crl"),
        #[cfg(target_os = "windows")]
        issuer_crl: directory.join("match-lens-issuer.crl"),
    })
}

fn authority_is_current(paths: &CaptureAuthorityPaths) -> bool {
    paths.root_cert.exists()
        && paths.issuer_cert.exists()
        && paths.issuer_key.exists()
        && {
            #[cfg(target_os = "windows")]
            {
                paths.root_crl.exists()
            }
            #[cfg(not(target_os = "windows"))]
            {
                true
            }
        }
        && paths.root_cert.with_file_name(CERTIFICATE_VERSION_MARKER).exists()
}

fn ensure_ca(app: &AppHandle) -> Result<CaptureAuthorityPaths, String> {
    let paths = ca_paths(app)?;
    if authority_is_current(&paths) {
        return Ok(paths);
    }
    let directory = paths.root_cert.parent().ok_or("Invalid capture directory")?;
    fs::create_dir_all(directory).map_err(|error| error.to_string())?;

    // Earlier builds used a login-keychain trust entry. Unity's WebSocket stack
    // ignores user-domain trust, so rotate that CA before installing the
    // system-scoped, DNS-constrained root used by current builds.
    #[cfg(target_os = "macos")]
    {
        if let Some(keychain) = std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join("Library/Keychains/login.keychain-db"))
        {
            let _ = Command::new("/usr/bin/security")
                .args(["delete-certificate", "-c", CA_COMMON_NAME])
                .arg(keychain)
                .output();
        }
    }

    let now = OffsetDateTime::now_utc();
    // TCG Live's bundled Mono certificate validator cannot verify the ECDSA
    // capture authorities generated by earlier Windows builds. Keep the whole
    // local chain RSA, matching the production endpoint's interoperability.
    let root_key = KeyPair::generate_for(&PKCS_RSA_SHA256).map_err(|error| error.to_string())?;
    let mut root_params =
        CertificateParams::new(Vec::<String>::new()).map_err(|error| error.to_string())?;
    let mut root_name = DistinguishedName::new();
    root_name.push(DnType::CommonName, CA_COMMON_NAME);
    root_name.push(DnType::OrganizationName, "Turnlume");
    root_params.distinguished_name = root_name;
    root_params.not_before = now - Duration::days(1);
    root_params.not_after = now + Duration::days(3650);
    root_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
    root_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let root = root_params
        .self_signed(&root_key)
        .map_err(|error| error.to_string())?;
    let root_pem = root.pem();
    let root_issuer =
        Issuer::from_ca_cert_pem(&root_pem, root_key).map_err(|error| error.to_string())?;

    let issuer_key = KeyPair::generate_for(&PKCS_RSA_SHA256).map_err(|error| error.to_string())?;
    let mut issuer_params =
        CertificateParams::new(Vec::<String>::new()).map_err(|error| error.to_string())?;
    let mut issuer_name = DistinguishedName::new();
    issuer_name.push(DnType::CommonName, ISSUER_COMMON_NAME);
    issuer_name.push(DnType::OrganizationName, "Turnlume");
    issuer_params.distinguished_name = issuer_name;
    issuer_params.not_before = now - Duration::days(1);
    issuer_params.not_after = now + Duration::days(1825);
    issuer_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    // Keep the intermediate compatible with Unity's native verifier, which can
    // reject otherwise-valid locally trusted chains carrying name constraints.
    // The capture route and leaf SANs still limit use to Pokémon's service.
    issuer_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    #[cfg(target_os = "windows")]
    {
        issuer_params.crl_distribution_points = vec![CrlDistributionPoint {
            uris: vec![format!("http://{}:{CRL_PORT}{ROOT_CRL_PATH}", privileged::GAME_HOST)],
        }];
    }
    issuer_params.use_authority_key_identifier_extension = true;
    let issuer = issuer_params
        .signed_by(&issuer_key, &root_issuer)
        .map_err(|error| error.to_string())?;

    #[cfg(target_os = "windows")]
    {
        let root_crl = CertificateRevocationListParams {
            this_update: now - Duration::days(1),
            next_update: now + Duration::days(3650),
            crl_number: SerialNumber::from(1u64),
            issuing_distribution_point: None,
            revoked_certs: Vec::new(),
            key_identifier_method: KeyIdMethod::Sha256,
        }
        .signed_by(&root_issuer)
        .map_err(|error| error.to_string())?;
        fs::write(&paths.root_crl, root_crl.der().as_ref()).map_err(|error| error.to_string())?;
    }

    fs::write(&paths.root_cert, root_pem).map_err(|error| error.to_string())?;
    fs::write(&paths.issuer_cert, issuer.pem()).map_err(|error| error.to_string())?;
    fs::write(&paths.issuer_key, issuer_key.serialize_pem()).map_err(|error| error.to_string())?;
    #[cfg(target_os = "macos")]
    fs::set_permissions(&paths.issuer_key, fs::Permissions::from_mode(0o600))
        .map_err(|error| error.to_string())?;
    fs::write(
        directory.join(CERTIFICATE_VERSION_MARKER),
        "DNS-constrained Turnlume capture CA\n",
    )
    .map_err(|error| error.to_string())?;
    Ok(paths)
}

#[cfg(target_os = "macos")]
fn certificate_sha1(cert_path: &PathBuf) -> Option<String> {
    let output = Command::new("/usr/bin/openssl")
        .args(["x509", "-in"])
        .arg(cert_path)
        .args(["-noout", "-fingerprint", "-sha1"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .split_once('=')
        .map(|(_, fingerprint)| fingerprint.trim().replace(':', "").to_uppercase())
}

#[cfg(target_os = "macos")]
fn trust_domain_contains(app: &AppHandle, cert_path: &PathBuf, admin_domain: bool) -> bool {
    let Some(fingerprint) = certificate_sha1(cert_path) else {
        return false;
    };
    let export_name = if admin_domain {
        "admin-trust-settings.plist"
    } else {
        "user-trust-settings.plist"
    };
    let Ok(export_path) = capture_dir(app).map(|path| path.join(export_name)) else {
        return false;
    };
    // A user-initiated setup check can run while a background poll is reading
    // the same exported plist. Keep its entire export/read/remove cycle together.
    static TRUST_EXPORT: Mutex<()> = Mutex::new(());
    let _export_guard = TRUST_EXPORT.lock().unwrap_or_else(|error| error.into_inner());
    let _ = fs::remove_file(&export_path);
    let mut export = Command::new("/usr/bin/security");
    export.arg("trust-settings-export");
    if admin_domain {
        export.arg("-d");
    }
    let exported = export
        .arg(&export_path)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if !exported {
        return false;
    }
    let output = Command::new("/usr/bin/plutil")
        .arg("-p")
        .arg(&export_path)
        .output();
    let _ = fs::remove_file(export_path);
    output
        .map(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains(&fingerprint)
        })
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn certificate_has_trust(app: &AppHandle, cert_path: &PathBuf) -> bool {
    trust_domain_contains(app, cert_path, false) || trust_domain_contains(app, cert_path, true)
}

#[cfg(target_os = "windows")]
fn certificate_has_trust(_app: &AppHandle, cert_path: &PathBuf) -> bool {
    certificate_installed(cert_path)
}

#[cfg(target_os = "macos")]
fn mono_user_trust_path(cert_path: &PathBuf) -> Result<PathBuf, String> {
    // TCG Live ships Unity's Mono/BoringTLS stack. Unlike native macOS
    // networking, that stack reads its current-user roots from the XDG
    // application-data directory (`~/.config` by default).
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".config"))
        })
        .ok_or("Could not locate the current user's application-data directory.")?;
    let output = Command::new("/usr/bin/openssl")
        .args(["x509", "-in"])
        .arg(cert_path)
        .args(["-subject_hash", "-noout"])
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err("Could not compute the Unity certificate-store name.".to_owned());
    }
    let hash_output = String::from_utf8_lossy(&output.stdout);
    let hash = hash_output
        .lines()
        .next()
        .map(str::trim)
        .filter(|value| value.len() == 8 && value.chars().all(|ch| ch.is_ascii_hexdigit()))
        .ok_or("OpenSSL returned an invalid Unity certificate-store name.")?;
    Ok(config_home
        .join(".mono/new-certs/Trust")
        .join(format!("{hash}.0")))
}

#[cfg(target_os = "macos")]
fn ensure_mono_certificate_trust(cert_path: &PathBuf) -> Result<(), String> {
    let destination = mono_user_trust_path(cert_path)?;
    let expected = fs::read(cert_path).map_err(|error| error.to_string())?;
    if fs::read(&destination).ok().as_deref() == Some(expected.as_slice()) {
        return Ok(());
    }
    let parent = destination
        .parent()
        .ok_or("Invalid Unity certificate-store directory.")?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    fs::write(destination, expected).map_err(|error| error.to_string())
}

#[cfg(target_os = "windows")]
fn mono_certificate_der(cert_path: &PathBuf) -> Result<Vec<u8>, String> {
    let pem = fs::read(cert_path).map_err(|error| error.to_string())?;
    let mut reader = BufReader::new(pem.as_slice());
    let certificate = rustls_pemfile::certs(&mut reader)
        .next()
        .ok_or("The local capture root did not contain a certificate.".to_owned())?
        .map(|certificate| certificate.as_ref().to_vec())
        .map_err(|error| error.to_string())?;
    Ok(certificate)
}

#[cfg(target_os = "windows")]
fn der_length(length: usize) -> Vec<u8> {
    if length < 128 {
        return vec![length as u8];
    }
    let bytes = length.to_be_bytes();
    let first = bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(bytes.len() - 1);
    let significant = &bytes[first..];
    let mut encoded = Vec::with_capacity(significant.len() + 1);
    encoded.push(0x80 | significant.len() as u8);
    encoded.extend_from_slice(significant);
    encoded
}

#[cfg(target_os = "windows")]
fn der_value(tag: u8, contents: &[u8]) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(contents.len() + 5);
    encoded.push(tag);
    encoded.extend(der_length(contents.len()));
    encoded.extend_from_slice(contents);
    encoded
}

#[cfg(target_os = "windows")]
fn mono_subject_hash() -> String {
    // BoringTLS names trust-store files using OpenSSL's X509_NAME_hash: SHA-1
    // over the canonical DER RDN sets, interpreted as a little-endian u32.
    // These are the DER contents for commonName (2.5.4.3) and organization
    // (2.5.4.10), the two fixed attributes in the generated root.
    let attributes = [
        (&[0x55, 0x04, 0x03][..], CA_COMMON_NAME),
        (&[0x55, 0x04, 0x0a][..], "Turnlume"),
    ];
    let mut canonical_name = Vec::new();
    for (oid, value) in attributes {
        let oid = der_value(0x06, oid);
        let normalized = value
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let string = der_value(0x0c, normalized.as_bytes());
        let mut entry = oid;
        entry.extend(string);
        let entry = der_value(0x30, &entry);
        canonical_name.extend(der_value(0x31, &entry));
    }
    let digest = Sha1::digest(&canonical_name);
    format!(
        "{:08x}",
        u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]])
    )
}

#[cfg(target_os = "windows")]
fn mono_user_trust_paths() -> Result<(PathBuf, PathBuf), String> {
    let app_data = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .ok_or("Could not locate the current user's application-data directory.")?;
    Ok((
        app_data
            .join(".mono/certs/Trust")
            .join("turnlume-match-lens.cer"),
        app_data
            .join(".mono/new-certs/Trust")
            .join(format!("{}.0", mono_subject_hash())),
    ))
}

#[cfg(target_os = "windows")]
fn ensure_mono_certificate_trust(cert_path: &PathBuf) -> Result<(), String> {
    let pem = fs::read(cert_path).map_err(|error| error.to_string())?;
    let der = mono_certificate_der(cert_path)?;
    let (legacy_path, btls_path) = mono_user_trust_paths()?;
    for parent in [legacy_path.parent(), btls_path.parent()]
        .into_iter()
        .flatten()
    {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    if fs::read(&legacy_path).ok().as_deref() != Some(der.as_slice()) {
        fs::write(&legacy_path, &der).map_err(|error| error.to_string())?;
    }
    if fs::read(&btls_path).ok().as_deref() != Some(pem.as_slice()) {
        fs::write(&btls_path, &pem).map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn mono_certificate_ready(cert_path: &PathBuf) -> bool {
    let Ok(destination) = mono_user_trust_path(cert_path) else {
        return false;
    };
    fs::read(cert_path).ok() == fs::read(destination).ok()
}

#[cfg(target_os = "windows")]
fn mono_certificate_ready(cert_path: &PathBuf) -> bool {
    let Ok(pem) = fs::read(cert_path) else {
        return false;
    };
    let Ok(der) = mono_certificate_der(cert_path) else {
        return false;
    };
    let Ok((legacy_path, btls_path)) = mono_user_trust_paths() else {
        return false;
    };
    fs::read(legacy_path).ok().as_deref() == Some(der.as_slice())
        && fs::read(btls_path).ok().as_deref() == Some(pem.as_slice())
}

#[cfg(target_os = "macos")]
fn request_user_certificate_trust(cert_path: &PathBuf) -> Result<(), String> {
    let keychain = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join("Library/Keychains/login.keychain-db"))
        .ok_or("Could not locate the current user's login keychain.")?;
    let output = Command::new("/usr/bin/security")
        .args(["add-trusted-cert", "-r", "trustRoot", "-k"])
        .arg(keychain)
        .arg(cert_path)
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(if error.is_empty() {
            "The Keychain trust approval was cancelled.".to_owned()
        } else {
            error
        })
    }
}

#[cfg(target_os = "windows")]
fn request_user_certificate_trust(cert_path: &PathBuf) -> Result<(), String> {
    let output = hidden_windows_command("certutil.exe")
        .args(["-addstore", "-f", "Root"])
        .arg(cert_path)
        .output()
        .map_err(|error| format!("Could not open the Windows certificate store: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(if error.is_empty() {
            "Windows did not trust the local capture certificate.".to_owned()
        } else {
            error
        })
    }
}

#[cfg(target_os = "macos")]
fn certificate_installed(cert_path: &PathBuf) -> bool {
    let Ok(expected) = fs::read_to_string(&cert_path) else {
        return false;
    };
    [CA_COMMON_NAME, privileged::LEGACY_CA_COMMON_NAME]
        .iter()
        .any(|common_name| {
            let mut command = Command::new("/usr/bin/security");
            command
                .args(["find-certificate", "-a", "-c", common_name, "-p"])
                .arg("/Library/Keychains/System.keychain");
            command
                .output()
                .map(|output| {
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout).contains(expected.trim())
                })
                .unwrap_or(false)
        })
}

#[cfg(target_os = "windows")]
fn certificate_installed(cert_path: &PathBuf) -> bool {
    let Ok(der) = mono_certificate_der(cert_path) else {
        return false;
    };
    let fingerprint = Sha1::digest(der)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<String>();
    hidden_windows_command("certutil.exe")
        .args(["-store", "Root", &fingerprint])
        .output()
        .map(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .replace(' ', "")
                    .to_uppercase()
                    .contains(&fingerprint)
        })
        .unwrap_or(false)
}

fn certificate_ready(app: &AppHandle) -> bool {
    let Ok(paths) = ca_paths(app) else {
        return false;
    };
    authority_is_current(&paths)
        && certificate_installed(&paths.root_cert)
        && certificate_has_trust(app, &paths.root_cert)
        && mono_certificate_ready(&paths.root_cert)
}

pub fn permission_ready(app: &AppHandle) -> bool {
    read_permission(app, false)
}

fn read_permission(app: &AppHandle, allow_cached: bool) -> bool {
    app.state::<Arc<CaptureState>>().permission_status.read(allow_cached, || {
        certificate_ready(app) && privileged::helper_ready()
    })
}

fn stage_apple_tls_provider(app: &AppHandle) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let launch_agents = app
            .path()
            .home_dir()
            .map_err(|error| format!("Could not locate the user LaunchAgents folder: {error}"))?
            .join("Library/LaunchAgents");
        fs::create_dir_all(&launch_agents)
            .map_err(|error| format!("Could not prepare the user LaunchAgents folder: {error}"))?;
        let launch_agent = launch_agents.join("com.isaiahw.matchlens.tls-provider.plist");
        let contents = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.isaiahw.matchlens.tls-provider</string>
  <key>ProgramArguments</key>
  <array>
    <string>/bin/launchctl</string>
    <string>setenv</string>
    <string>MONO_TLS_PROVIDER</string>
    <string>apple</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
</dict>
</plist>
"#;
        let needs_write = fs::read_to_string(&launch_agent)
            .map(|existing| existing != contents)
            .unwrap_or(true);
        if needs_write {
            fs::write(&launch_agent, contents).map_err(|error| {
                format!("Could not persist the TCG Live TLS compatibility setting: {error}")
            })?;
        }
        let status = Command::new("/bin/launchctl")
            .args(["setenv", "MONO_TLS_PROVIDER", "apple"])
            .status()
            .map_err(|error| {
                format!("Could not configure TCG Live's system TLS provider: {error}")
            })?;
        if !status.success() {
            return Err("macOS did not accept the TCG Live TLS compatibility setting.".to_owned());
        }
    }
    Ok(())
}

pub fn request_permission(app: &AppHandle) -> Result<CaptureStatus, String> {
    stage_apple_tls_provider(app)?;
    let cert_path = ensure_ca(app)?.root_cert;
    ensure_mono_certificate_trust(&cert_path)?;
    if !privileged::helper_ready() || !certificate_installed(&cert_path) {
        privileged::install_helper(&cert_path)?;
    }
    if !certificate_ready(app) {
        request_user_certificate_trust(&cert_path)?;
    }
    if !certificate_ready(app) || !privileged::helper_ready() {
        return Err("The operating system did not finish approving local capture.".to_owned());
    }
    Ok(status(app))
}

pub fn status(app: &AppHandle) -> CaptureStatus {
    status_with_permission(app, crate::pokemon_client_pid(), permission_ready(app))
}

pub fn polled_status(app: &AppHandle, client_pid: Option<u32>) -> CaptureStatus {
    status_with_permission(app, client_pid, read_permission(app, true))
}

fn status_with_permission(app: &AppHandle, client_pid: Option<u32>, permission_ready: bool) -> CaptureStatus {
    let state = app.state::<Arc<CaptureState>>();
    let recording_error = state.recording_health.lock().ok()
        .and_then(|health| health.error()).map(str::to_owned);
    CaptureStatus {
        permission_ready,
        enabled: state.enabled.load(Ordering::Relaxed) && !state.recording_paused.load(Ordering::Relaxed),
        observer_running: state.observer_running.load(Ordering::Relaxed),
        route_active: state.route_active.load(Ordering::Relaxed),
        client_attached: recording_error.is_none() && state.enabled.load(Ordering::Relaxed)
            && state.observer_running.load(Ordering::Relaxed)
            && state.route_active.load(Ordering::Relaxed)
            && state
                .activity
                .lock()
                .is_ok_and(|activity| activity.is_live(client_pid, now_millis())),
        waiting_for_match_end: state.waiting_for_match_end.load(Ordering::Relaxed),
        match_in_progress: state.match_in_progress.load(Ordering::Relaxed),
        frame_count: state.frame_count.load(Ordering::Relaxed),
        operation_count: state.operation_count.load(Ordering::Relaxed),
        last_error: recording_error.or_else(|| state.last_error.lock().ok().and_then(|value| value.clone())),
        observer_port: OBSERVER_PORT,
    }
}

pub fn recent_operations(app: &AppHandle) -> Vec<CapturedOperation> {
    let Ok(path) = capture_dir(app).map(|directory| directory.join("operations.jsonl")) else {
        return Vec::new();
    };
    let Ok(contents) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut operations: Vec<_> = contents
        .lines()
        .rev()
        .take(5_000)
        .filter_map(|line| serde_json::from_str::<CapturedOperation>(line).ok())
        .collect();
    operations.reverse();
    operations
}

fn server_config(app: &AppHandle) -> Result<Arc<ServerConfig>, String> {
    let paths = ensure_ca(app)?;
    let issuer_pem = fs::read_to_string(paths.issuer_cert).map_err(|error| error.to_string())?;
    let issuer_key_pem = fs::read_to_string(paths.issuer_key).map_err(|error| error.to_string())?;
    let issuer_key = KeyPair::from_pem(&issuer_key_pem).map_err(|error| error.to_string())?;
    let issuer =
        Issuer::from_ca_cert_pem(&issuer_pem, issuer_key).map_err(|error| error.to_string())?;

    // Unity's bundled TLS stack is more interoperable with the RSA server
    // keys used by Pokémon's production endpoints than with an ECDSA leaf.
    let leaf_key = KeyPair::generate_for(&PKCS_RSA_SHA256).map_err(|error| error.to_string())?;
    let mut leaf_params = CertificateParams::new(vec![
        "*.studio-prod.pokemon.com".to_owned(),
        "*.us-east-1.studio-prod.pokemon.com".to_owned(),
    ])
    .map_err(|error| error.to_string())?;
    let mut distinguished_name = DistinguishedName::new();
    distinguished_name.push(DnType::CommonName, "*.studio-prod.pokemon.com");
    distinguished_name.push(DnType::OrganizationName, "Turnlume Local Capture");
    leaf_params.distinguished_name = distinguished_name;
    let now = OffsetDateTime::now_utc();
    leaf_params.not_before = now - Duration::days(1);
    leaf_params.not_after = now + Duration::days(90);
    leaf_params.is_ca = IsCa::ExplicitNoCa;
    // Mirror the production endpoint's RSA key-usage bits for UnityTLS.
    leaf_params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    #[cfg(target_os = "windows")]
    {
        leaf_params.crl_distribution_points = vec![CrlDistributionPoint {
            uris: vec![format!("http://{}:{CRL_PORT}{ISSUER_CRL_PATH}", privileged::GAME_HOST)],
        }];
    }
    leaf_params.use_authority_key_identifier_extension = true;
    let leaf = leaf_params
        .signed_by(&leaf_key, &issuer)
        .map_err(|error| error.to_string())?;

    #[cfg(target_os = "windows")]
    {
        let issuer_crl = CertificateRevocationListParams {
            this_update: now - Duration::hours(1),
            next_update: now + Duration::days(90),
            crl_number: SerialNumber::from(1u64),
            issuing_distribution_point: None,
            revoked_certs: Vec::new(),
            key_identifier_method: KeyIdMethod::Sha256,
        }
        .signed_by(&issuer)
        .map_err(|error| error.to_string())?;
        fs::write(&paths.issuer_crl, issuer_crl.der().as_ref())
            .map_err(|error| error.to_string())?;
    }

    let mut issuer_reader = BufReader::new(issuer_pem.as_bytes());
    let issuer_der = rustls_pemfile::certs(&mut issuer_reader)
        .collect::<Result<Vec<CertificateDer<'static>>, _>>()
        .map_err(|error| error.to_string())?;
    let mut chain = vec![CertificateDer::from(leaf.der().to_vec())];
    chain.extend(issuer_der);
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|error| error.to_string())?;
    Ok(Arc::new(config))
}

fn client_config() -> Result<Arc<ClientConfig>, String> {
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn is_pokemon_host(host: &str) -> bool {
    host == "studio-prod.pokemon.com" || host.ends_with(".studio-prod.pokemon.com")
}

#[cfg(target_os = "macos")]
#[path = "connect_deadline.rs"]
mod connect_deadline;

#[cfg(target_os = "macos")]
fn connect_upstream_blocking(addresses: Vec<SocketAddr>) -> Result<StdTcpStream, String> {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(10);
    connect_deadline::connect(
        &addresses,
        UPSTREAM_PORT_START..=UPSTREAM_PORT_END,
        deadline,
        Instant::now,
        |address, port, address_deadline| {
            let domain = if address.is_ipv4() { Domain::IPV4 } else { Domain::IPV6 };
            let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
            let _ = socket.set_reuse_address(true);
            let local_ip = if address.is_ipv4() {
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            } else {
                IpAddr::V6(Ipv6Addr::UNSPECIFIED)
            };
            socket.bind(&SocketAddr::new(local_ip, port).into())?;
            let remaining = address_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            socket.connect_timeout(&address.into(), remaining)?;
            socket.set_nonblocking(true)?;
            Ok(socket.into())
        },
    )
    .map_err(|error| format!("Could not connect to a Pokémon game server: {error}"))
}

#[cfg(target_os = "windows")]
fn connect_upstream_blocking(addresses: Vec<SocketAddr>) -> Result<StdTcpStream, String> {
    let mut last_error = None;
    for address in addresses {
        // Windows capture is routed with a hosts-file override, so the proxy's
        // upstream leg does not need the small reserved source-port range used
        // by the macOS packet-filter helper. Let Windows allocate ephemeral
        // ports here: TCG Live opens enough parallel and short-lived HTTPS
        // connections during startup to exhaust that 100-port range in
        // TIME_WAIT, which surfaces in the client as loading error 19011.
        match StdTcpStream::connect_timeout(&address, std::time::Duration::from_secs(10)) {
            Ok(stream) => {
                stream.set_nonblocking(true).map_err(|error| {
                    format!("Could not set the upstream socket nonblocking: {error}")
                })?;
                return Ok(stream);
            }
            Err(error) => {
                last_error = Some(format!("Could not connect to {address}: {error}"));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "Could not connect to a Pokémon game server.".to_owned()))
}

async fn connect_upstream(host: &str, state: &CaptureState) -> Result<TcpStream, String> {
    let pinned_ips = state
        .upstream_ips
        .lock()
        .map_err(|_| "Capture state lock failed")?
        .clone();
    let addresses = if pinned_ips.is_empty() {
        lookup_host((host, 443))
            .await
            .map_err(|error| format!("Could not resolve the Pokémon API host: {error}"))?
            .filter(|address| !address.ip().is_loopback())
            .collect::<Vec<_>>()
    } else {
        pinned_ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, 443))
            .collect::<Vec<_>>()
    };
    let stream = tauri::async_runtime::spawn_blocking(move || connect_upstream_blocking(addresses))
        .await
        .map_err(|error| format!("The upstream connector task failed: {error}"))??;
    TcpStream::from_std(stream)
        .map_err(|error| format!("Could not register the upstream socket: {error}"))
}

struct WebSocketInspector {
    response_headers: Vec<u8>,
    websocket_bytes: Vec<u8>,
    headers_complete: bool,
    failed: bool,
    websocket: bool,
    server_no_context_takeover: bool,
    server_inflater: Option<Decompress>,
    fragmented: Vec<u8>,
    fragmented_opcode: Option<u8>,
    fragmented_compressed: bool,
}

impl Default for WebSocketInspector {
    fn default() -> Self {
        Self {
            response_headers: Vec::new(),
            websocket_bytes: Vec::new(),
            headers_complete: false,
            failed: false,
            websocket: false,
            server_no_context_takeover: false,
            server_inflater: None,
            fragmented: Vec::new(),
            fragmented_opcode: None,
            fragmented_compressed: false,
        }
    }
}

impl WebSocketInspector {
    fn feed(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        if self.failed { return Vec::new(); }
        if !self.headers_complete {
            self.response_headers.extend_from_slice(data);
            let Some(end) = self
                .response_headers
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|index| index + 4)
            else {
                if self.response_headers.len() > 64 * 1024 { self.failed = true; }
                return Vec::new();
            };
            if end > 64 * 1024 { self.failed = true; return Vec::new(); }
            let headers = String::from_utf8_lossy(&self.response_headers[..end]);
            self.websocket = headers
                .lines()
                .next()
                .map(|line| line.contains(" 101 "))
                .unwrap_or(false);
            self.server_no_context_takeover = headers.lines().any(|line| {
                let lower = line.to_ascii_lowercase();
                lower.starts_with("sec-websocket-extensions:")
                    && lower.contains("server_no_context_takeover")
            });
            self.headers_complete = true;
            if self.websocket {
                self.websocket_bytes
                    .extend_from_slice(&self.response_headers[end..]);
            }
            self.response_headers.clear();
        } else if self.websocket {
            self.websocket_bytes.extend_from_slice(data);
        }
        self.take_messages()
    }

    fn take_messages(&mut self) -> Vec<Vec<u8>> {
        let mut messages = Vec::new();
        loop {
            if self.websocket_bytes.len() < 2 {
                break;
            }
            let first = self.websocket_bytes[0];
            let second = self.websocket_bytes[1];
            let fin = first & 0x80 != 0;
            let compressed = first & 0x40 != 0;
            let opcode = first & 0x0f;
            let masked = second & 0x80 != 0;
            let mut header_length = 2usize;
            let mut payload_length = usize::from(second & 0x7f);
            if payload_length == 126 {
                if self.websocket_bytes.len() < 4 {
                    break;
                }
                payload_length =
                    u16::from_be_bytes([self.websocket_bytes[2], self.websocket_bytes[3]]) as usize;
                header_length = 4;
            } else if payload_length == 127 {
                if self.websocket_bytes.len() < 10 {
                    break;
                }
                let length = u64::from_be_bytes(
                    self.websocket_bytes[2..10]
                        .try_into()
                        .expect("WebSocket length slice"),
                );
                let Ok(length) = usize::try_from(length) else {
                    self.failed = true;
                    self.websocket_bytes.clear();
                    break;
                };
                payload_length = length;
                header_length = 10;
            }
            if payload_length > MAX_WEBSOCKET_MESSAGE {
                self.failed = true;
                self.websocket_bytes.clear();
                break;
            }
            let mask_length = if masked { 4 } else { 0 };
            let Some(total_length) = header_length
                .checked_add(mask_length)
                .and_then(|value| value.checked_add(payload_length))
            else {
                self.failed = true;
                self.websocket_bytes.clear();
                break;
            };
            if self.websocket_bytes.len() < total_length {
                break;
            }
            let mask: Option<[u8; 4]> = masked.then(|| {
                self.websocket_bytes[header_length..header_length + 4]
                    .try_into()
                    .expect("WebSocket mask slice")
            });
            let payload_start = header_length + mask_length;
            let mut payload =
                self.websocket_bytes[payload_start..payload_start + payload_length].to_vec();
            if let Some(mask) = mask {
                for (index, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[index % 4];
                }
            }
            self.websocket_bytes.drain(..total_length);

            match opcode {
                0x1 | 0x2 if fin => {
                    if let Some(message) = self.decode_message(payload, compressed) {
                        messages.push(message);
                    } else { self.failed = true; break; }
                }
                0x1 | 0x2 => {
                    self.fragmented = payload;
                    self.fragmented_opcode = Some(opcode);
                    self.fragmented_compressed = compressed;
                }
                0x0 if self.fragmented_opcode.is_some() => {
                    if self.fragmented.len().saturating_add(payload.len()) > MAX_WEBSOCKET_MESSAGE {
                        self.fragmented.clear();
                        self.fragmented_opcode = None;
                        self.failed = true;
                        break;
                    }
                    self.fragmented.extend(payload);
                    if fin {
                        let payload = std::mem::take(&mut self.fragmented);
                        self.fragmented_opcode = None;
                        if let Some(message) =
                            self.decode_message(payload, self.fragmented_compressed)
                        {
                            messages.push(message);
                        } else { self.failed = true; break; }
                    }
                }
                _ => {}
            }
        }
        messages
    }

    fn decode_message(&mut self, mut payload: Vec<u8>, compressed: bool) -> Option<Vec<u8>> {
        if !compressed {
            return Some(payload);
        }

        // RFC 7692 removes the sync-flush trailer from every compressed WebSocket
        // message. The inflater must survive across messages unless the handshake
        // explicitly negotiated server_no_context_takeover.
        payload.extend_from_slice(&[0x00, 0x00, 0xff, 0xff]);
        let inflater = self
            .server_inflater
            .get_or_insert_with(|| Decompress::new(false));
        let mut output = Vec::new();
        let mut input_offset = 0usize;
        loop {
            let before_in = inflater.total_in();
            let before_out = inflater.total_out();
            let mut chunk = [0u8; 64 * 1024];
            let status = inflater
                .decompress(&payload[input_offset..], &mut chunk, FlushDecompress::Sync)
                .ok()?;
            let consumed = usize::try_from(inflater.total_in() - before_in).ok()?;
            let produced = usize::try_from(inflater.total_out() - before_out).ok()?;
            output.extend_from_slice(&chunk[..produced]);
            if output.len() > MAX_WEBSOCKET_MESSAGE {
                return None;
            }
            input_offset = input_offset.checked_add(consumed)?;

            if status == Status::StreamEnd
                || (input_offset == payload.len() && produced < chunk.len())
            {
                break;
            }
            if consumed == 0 && produced == 0 {
                return None;
            }
        }

        if self.server_no_context_takeover {
            self.server_inflater = Some(Decompress::new(false));
        }
        Some(output)
    }
}

async fn write_forwarded_batch<W>(writer: &mut W, data: &[u8]) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(data).await?;
    // tokio-rustls behaves like BufWriter: accepting all plaintext does not
    // guarantee that its encrypted records reached the TCP stream.
    writer.flush().await
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

struct ActiveCaptureConnection {
    state: Arc<CaptureState>,
    id: u64,
}

impl Drop for ActiveCaptureConnection {
    fn drop(&mut self) {
        if let Ok(mut activity) = self.state.activity.lock() {
            activity.closed(self.id);
        }
        self.state
            .client_connections
            .fetch_sub(1, Ordering::Relaxed);
    }
}

async fn forward_and_inspect<C, S, R>(
    client: C,
    server: S,
    recorder: R,
    host: String,
    connection: &ActiveCaptureConnection,
) -> Result<(), String>
where
    C: AsyncRead + AsyncWrite + Unpin,
    S: AsyncRead + AsyncWrite + Unpin,
    R: StreamRecorder,
{
    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut server_read, mut server_write) = tokio::io::split(server);
    let client_to_server = async {
        let mut buffer = vec![0u8; FORWARD_BATCH_BYTES];
        loop {
            let count = client_read.read(&mut buffer).await.map_err(|error| {
                format!("Forwarding TCG Live to the Pokémon server failed: {error}")
            })?;
            if count == 0 {
                break;
            }
            write_forwarded_batch(&mut server_write, &buffer[..count])
                .await
                .map_err(|error| {
                    format!("Forwarding TCG Live to the Pokémon server failed: {error}")
                })?;
        }
        server_write
            .shutdown()
            .await
            .map_err(|error| format!("Closing the upstream Pokémon socket failed: {error}"))
    };
    let inspection_state = connection.state.clone();
    let connection_id = connection.id;
    let health = inspection_state.recording_health.lock()
        .map(|health| health.clone()).unwrap_or_default();
    let mut inspector = WebSocketInspector::default();
    let mut inspection = InspectionQueue::start(health, inspection_state.inspection_budget.clone(), move |data, received_ms| {
        let messages = inspector.feed(data);
        if inspector.failed {
            return Err(RecordingFault::Decode);
        }
        for message in messages {
            recorder.inspect(&message, &host, received_ms)?;
        }
        if inspector.websocket {
            if let Ok(mut activity) = inspection_state.activity.lock() {
                activity.received(connection_id, received_ms);
            }
        }
        Ok(())
    });
    let server_to_client = async {
        let mut buffer = vec![0u8; FORWARD_BATCH_BYTES];
        loop {
            let count = server_read
                .read(&mut buffer)
                .await
                .map_err(|error| format!("Reading the Pokémon server stream failed: {error}"))?;
            if count == 0 {
                break;
            }
            let received_ms = now_millis();
            write_forwarded_batch(&mut client_write, &buffer[..count])
                .await
                .map_err(|error| {
                    format!("Forwarding the Pokémon server to TCG Live failed: {error}")
                })?;
            // Forward and flush first. No parsing, disk, UI or blocking queue
            // operations are allowed on either direction of the game transport.
            inspection.offer(&buffer[..count], received_ms);
        }
        client_write
            .shutdown()
            .await
            .map_err(|error| format!("Closing the TCG Live socket failed: {error}"))
    };
    tokio::try_join!(client_to_server, server_to_client)?;
    Ok(())
}

const CERTIFICATE_RECOVERY: &str = "TCG Live rejected Trace’s recording certificate. Between matches, choose Pause recording in Trace, quit Live, then quit Trace. Reopen only Live to play without recording.";

struct ConnectionFailure {
    diagnostic: String,
    recovery: Option<&'static str>,
}

impl From<String> for ConnectionFailure {
    fn from(diagnostic: String) -> Self {
        Self { diagnostic, recovery: None }
    }
}

fn client_handshake_failure(error: std::io::Error) -> ConnectionFailure {
    use rustls::AlertDescription::*;

    let tls_error = error.get_ref().and_then(|cause| cause.downcast_ref::<rustls::Error>());
    match tls_error {
        Some(rustls::Error::AlertReceived(
            BadCertificate | UnsupportedCertificate | CertificateRevoked | CertificateExpired
            | CertificateUnknown | UnknownCA | CertificateUnobtainable | BadCertificateStatusResponse
            | BadCertificateHashValue,
        )) => ConnectionFailure {
            diagnostic: format!("TCG Live rejected the local capture certificate: {error}"),
            recovery: Some(CERTIFICATE_RECOVERY),
        },
        _ => format!("TCG Live’s TLS handshake with Trace failed: {error}").into(),
    }
}

async fn observe_connection(
    stream: TcpStream,
    acceptor: TlsAcceptor,
    connector: TlsConnector,
    recorder: Recorder,
) -> Result<(), ConnectionFailure> {
    let client_pid = crate::pokemon_client_pid();
    let client = acceptor.accept(stream).await.map_err(client_handshake_failure)?;
    let host = client
        .get_ref()
        .1
        .server_name()
        .map(str::to_owned)
        .ok_or_else(|| "TCG Live did not provide a TLS server name.".to_owned())?;
    if !is_pokemon_host(&host) {
        return Err(format!("Refused to inspect non-Pokémon host {host}.").into());
    }
    let upstream = connect_upstream(&host, &recorder.state).await?;
    let server_name = ServerName::try_from(host.clone())
        .map_err(|error| format!("TCG Live provided an invalid Pokémon server name: {error}"))?;
    let server = connector
        .connect(server_name, upstream)
        .await
        .map_err(|error| {
            format!("Could not establish the upstream Pokémon TLS session: {error}")
        })?;
    let id = recorder
        .state
        .activity
        .lock()
        .map_err(|_| "Capture activity lock failed".to_owned())?
        .opened(client_pid);
    recorder
        .state
        .client_connections
        .fetch_add(1, Ordering::Relaxed);
    if let Ok(mut last_error) = recorder.state.last_error.lock() {
        *last_error = None;
    }
    let connection = ActiveCaptureConnection {
        state: recorder.state.clone(),
        id,
    };
    forward_and_inspect(client, server, recorder, host, &connection).await.map_err(Into::into)
}

fn connection_error_needs_attention(error: &str, healthy_connections: u64) -> bool {
    let benign_disconnect =
        error.contains("peer closed connection without sending TLS close_notify");
    !benign_disconnect && healthy_connections == 0
}

#[cfg(target_os = "windows")]
async fn serve_crl_connection(
    mut stream: TcpStream,
    paths: CaptureAuthorityPaths,
) -> Result<(), String> {
    let mut request = Vec::with_capacity(1024);
    let mut buffer = [0u8; 1024];
    while request.len() < 8 * 1024 {
        let count = stream
            .read(&mut buffer)
            .await
            .map_err(|error| error.to_string())?;
        if count == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..count]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let request_line = String::from_utf8_lossy(&request)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    let path = request_line.split_whitespace().nth(1).unwrap_or_default();
    let crl_path = match path {
        ROOT_CRL_PATH => Some(paths.root_crl),
        ISSUER_CRL_PATH => Some(paths.issuer_crl),
        _ => None,
    };
    let (status, content_type, body) = if let Some(crl_path) = crl_path {
        match fs::read(crl_path) {
            Ok(body) => ("200 OK", "application/pkix-crl", body),
            Err(_) => ("404 Not Found", "text/plain", b"CRL not ready\n".to_vec()),
        }
    } else {
        ("404 Not Found", "text/plain", b"Not found\n".to_vec())
    };
    let headers = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(headers.as_bytes())
        .await
        .map_err(|error| error.to_string())?;
    stream
        .write_all(&body)
        .await
        .map_err(|error| error.to_string())?;
    stream.shutdown().await.map_err(|error| error.to_string())
}

#[cfg(target_os = "windows")]
async fn run_crl_server(app: AppHandle, listener: TcpListener) {
    let Ok(paths) = ca_paths(&app) else {
        return;
    };
    while let Ok((stream, _)) = listener.accept().await {
        let paths = paths.clone();
        tauri::async_runtime::spawn(async move {
            let _ = serve_crl_connection(stream, paths).await;
        });
    }
}

async fn run_observer(
    app: AppHandle,
    state: Arc<CaptureState>,
    listener: TcpListener,
    #[cfg(target_os = "windows")] crl_listener: TcpListener,
    shutdown: oneshot::Receiver<()>,
) -> Result<(), String> {
    let acceptor = TlsAcceptor::from(server_config(&app)?);
    let connector = TlsConnector::from(client_config()?);
    #[cfg(target_os = "windows")]
    let crl_task = tauri::async_runtime::spawn(run_crl_server(app.clone(), crl_listener));
    let recorder = Recorder {
        app: app.clone(),
        state: state.clone(),
        capture_path: capture_dir(&app)?.join("operations.jsonl"),
    };
    state.observer_running.store(true, Ordering::Relaxed);
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                let (stream, _) = accepted.map_err(|error| error.to_string())?;
                let acceptor = acceptor.clone();
                let connector = connector.clone();
                let recorder = recorder.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(failure) = observe_connection(stream, acceptor, connector, recorder.clone()).await {
                        let ConnectionFailure { diagnostic: error, recovery } = failure;
                        let client_pid = crate::pokemon_client_pid();
                        let healthy_connections = u64::from(recorder.state.activity.lock()
                            .is_ok_and(|activity| activity.is_live(client_pid, now_millis())));
                        let needs_attention = connection_error_needs_attention(
                            &error,
                            healthy_connections,
                        );
                        if recorder.state.enabled.load(Ordering::Relaxed)
                            && !error.contains("peer closed connection without sending TLS close_notify")
                        {
                            recorder.record_error(&error);
                            // TCG Live opens several parallel connections through
                            // different Unity networking stacks. One auxiliary
                            // socket can reject the local certificate while the
                            // healthy match WebSocket continues recording. Preserve
                            // that diagnostic in the log without turning the whole
                            // app red unless every capture connection is down.
                            if needs_attention {
                                if let Ok(mut last_error) = recorder.state.last_error.lock() {
                                    *last_error = Some(recovery.map(str::to_owned).unwrap_or(error));
                                }
                            }
                        }
                    }
                });
            }
        }
    }
    #[cfg(target_os = "windows")]
    crl_task.abort();
    state.observer_running.store(false, Ordering::Relaxed);
    Ok(())
}

async fn ensure_observer(app: &AppHandle, state: &Arc<CaptureState>) -> Result<(), String> {
    if state.observer_running.load(Ordering::Relaxed) {
        return Ok(());
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, OBSERVER_PORT))
        .await
        .map_err(|error| format!("Could not start the local capture observer: {error}"))?;
    #[cfg(target_os = "windows")]
    let crl_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, CRL_PORT))
        .await
        .map_err(|error| format!("Could not start local certificate validation: {error}"))?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    *state
        .observer_shutdown
        .lock()
        .map_err(|_| "Capture state lock failed")? = Some(shutdown_tx);
    let app = app.clone();
    let observer_state = state.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(error) = run_observer(
            app,
            observer_state.clone(),
            listener,
            #[cfg(target_os = "windows")]
            crl_listener,
            shutdown_rx,
        )
        .await
        {
            if let Ok(mut last_error) = observer_state.last_error.lock() {
                *last_error = Some(error);
            }
            observer_state
                .observer_running
                .store(false, Ordering::Relaxed);
        }
    });
    for _ in 0..20 {
        if state.observer_running.load(Ordering::Relaxed) {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    Err("The local capture observer did not start.".to_owned())
}

fn release_route(state: &Arc<CaptureState>) {
    if let Ok(mut route) = state.route_stream.lock() {
        if let Some(mut stream) = route.take() {
            privileged::disable_route(&mut stream);
        }
    }
    state.route_active.store(false, Ordering::Relaxed);
    state.routed_pid.store(0, Ordering::Relaxed);
    #[cfg(target_os = "macos")]
    if let Ok(mut interface) = state.route_interface.lock() {
        *interface = None;
    }
    if let Ok(mut upstream_ips) = state.upstream_ips.lock() {
        upstream_ips.clear();
    }
}

// Socket counts are only a status hint. Neither platform may change routing
// for a running client: a reconnecting match can have no established sockets.
const ACTIVE_MATCH_CONNECTION_FLOOR: usize = 3;

fn activate_route(state: &Arc<CaptureState>, pokemon_pid: u32) -> Result<(), String> {
    if !CaptureManager::may_activate(state) {
        return Err("Capture was paused.".into());
    }
    // The helper's PF rules are bound to this interface. Retain it alongside
    // DNS so a dock/Wi-Fi change cannot leave an apparently current route.
    #[cfg(target_os = "macos")]
    let interface = privileged::default_interface()?;
    let (reply, mut stream) = privileged::enable_route(std::process::id(), pokemon_pid)?;
    let mut route = state
        .route_stream
        .lock()
        .map_err(|_| "Capture route lock failed")?;
    if !CaptureManager::may_activate(state) {
        privileged::disable_route(&mut stream);
        return Err("Capture was paused.".into());
    }
    if let Ok(mut upstream_ips) = state.upstream_ips.lock() {
        *upstream_ips = reply
            .server_ips
            .iter()
            .filter_map(|ip| ip.parse::<IpAddr>().ok())
            .collect();
    }
    #[cfg(target_os = "macos")]
    if let Ok(mut pinned) = state.route_interface.lock() {
        *pinned = Some(interface);
    }
    *route = Some(stream);
    if let Ok(mut health) = state.recording_health.lock() {
        *health = Arc::new(RecordingHealth::default());
    }
    state.route_active.store(true, Ordering::Relaxed);
    state
        .routed_pid
        .store(u64::from(pokemon_pid), Ordering::Relaxed);
    state.waiting_for_match_end.store(false, Ordering::Relaxed);
    state.match_in_progress.store(false, Ordering::Relaxed);
    if let Ok(mut last_error) = state.last_error.lock() {
        *last_error = None;
    }
    Ok(())
}

fn route_addresses_current(state: &CaptureState) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        let pinned = state
            .upstream_ips
            .lock()
            .map_err(|_| "Capture state lock failed")?
            .clone();
        let interface = privileged::default_interface()?;
        let same_interface = state.route_interface.lock()
            .map_err(|_| "Capture interface lock failed")?
            .as_deref() == Some(interface.as_str());
        privileged::route_addresses_current(&pinned).map(|addresses| addresses && same_interface)
    }
    #[cfg(target_os = "windows")]
    {
        // Windows uses a hostname route, not a snapshot of the DNS addresses.
        let _ = state;
        Ok(true)
    }
}

// The real manager and deterministic tests execute the same tick. Only OS
// observations and route side effects are injected; no test-specific decision
// logic, clock sleeps, game process, or privileged helper is needed in tests.
trait CaptureManagerIo {
    fn client_pid(&mut self) -> Option<u32>;
    fn connections(&mut self, state: &CaptureState, pid: u32) -> Result<usize, String>;
    fn route_current(&mut self, state: &CaptureState) -> Result<bool, String>;
    fn release(&mut self, state: &Arc<CaptureState>);
    fn activate(&mut self, state: &Arc<CaptureState>, pid: u32) -> Result<(), String>;
}

struct SystemCaptureManagerIo {
    event_path: PathBuf,
}

impl SystemCaptureManagerIo {
    fn record_event(&self, event: &str, client_pid: Option<u32>, error: Option<&str>) {
        // Keep a bounded local timeline without packet contents, player names,
        // credentials, or match data. Logging must never gate capture/cleanup.
        if let Some(parent) = self.event_path.parent() {
            if fs::create_dir_all(parent).is_err() {
                return;
            }
        }
        if fs::metadata(&self.event_path).is_ok_and(|meta| meta.len() >= 1_048_576) {
            let previous = self.event_path.with_extension("previous.jsonl");
            if previous.exists() && fs::remove_file(&previous).is_err() {
                return;
            }
            if fs::rename(&self.event_path, previous).is_err() {
                return;
            }
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        if let Ok(mut file) = options.open(&self.event_path) {
            let line = serde_json::json!({
                "at": unix_timestamp(), "event": event,
                "appPid": std::process::id(), "clientPid": client_pid,
                "error": error,
            });
            let _ = writeln!(file, "{line}");
        }
    }
}

impl CaptureManagerIo for SystemCaptureManagerIo {
    fn client_pid(&mut self) -> Option<u32> {
        crate::pokemon_client_pid()
    }
    fn connections(&mut self, state: &CaptureState, pid: u32) -> Result<usize, String> {
        let known = state
            .upstream_ips
            .lock()
            .map_err(|_| "Capture route lock failed")?
            .clone();
        privileged::game_server_connection_count(pid, &known)
    }
    fn route_current(&mut self, state: &CaptureState) -> Result<bool, String> {
        route_addresses_current(state)
    }
    fn release(&mut self, state: &Arc<CaptureState>) {
        let active = state.route_active.load(Ordering::Relaxed);
        if active {
            self.record_event("route_release_started", None, None);
        }
        release_route(state);
        if active {
            self.record_event("route_release_finished", None, None);
        }
    }
    fn activate(&mut self, state: &Arc<CaptureState>, pid: u32) -> Result<(), String> {
        self.record_event("route_activation_started", Some(pid), None);
        let result = activate_route(state, pid);
        self.record_event(
            if result.is_ok() { "route_activation_finished" } else { "route_activation_failed" },
            Some(pid), result.as_ref().err().map(String::as_str),
        );
        result
    }
}

#[derive(Default)]
struct CaptureManager {
    idle_watch: crate::capture_health::IdleRouteWatch,
    refresh_pending: bool,
    last_observed_pid: Option<u32>,
    last_tick_ms: Option<u64>,
    refresh_after_resume: bool,
}

impl CaptureManager {
    fn may_activate(state: &CaptureState) -> bool {
        state.enabled.load(Ordering::Relaxed) && !state.terminate.load(Ordering::Relaxed)
            && !state.recording_paused.load(Ordering::Relaxed)
    }

    fn tick(
        &mut self,
        state: &Arc<CaptureState>,
        io: &mut impl CaptureManagerIo,
        now_ms: u64,
    ) -> std::time::Duration {
        // SystemTime includes sleep. A long suspension can invalidate PF
        // state even when DNS and the interface name have not changed.
        if self.last_tick_ms.replace(now_ms).is_some_and(|last| {
            now_ms.checked_sub(last).is_none_or(|elapsed| elapsed > 60_000)
        }) {
            self.refresh_after_resume = true;
        }
        if !state.enabled.load(Ordering::Relaxed) || state.terminate.load(Ordering::Relaxed) {
            io.release(state);
            self.refresh_pending = false;
            self.refresh_after_resume = false;
            self.idle_watch = crate::capture_health::IdleRouteWatch::default();
            state.waiting_for_match_end.store(false, Ordering::Relaxed);
            state.match_in_progress.store(false, Ordering::Relaxed);
            return std::time::Duration::from_millis(500);
        }

        let pokemon_pid = io.client_pid();
        self.last_observed_pid = pokemon_pid;
        let check_idle = self.idle_watch.observe(pokemon_pid, now_ms);
        if state.recording_paused.load(Ordering::Relaxed) {
            // Pause retention immediately, but preserve forwarding until the
            // client closes. Pausing must never disconnect a running game.
            if pokemon_pid.is_none() && self.idle_watch.absence_confirmed() && io.client_pid().is_none() {
                io.release(state);
                self.refresh_pending = false;
            }
            state.waiting_for_match_end.store(false, Ordering::Relaxed);
            return std::time::Duration::from_millis(750);
        }
        self.refresh_pending |= state.repair_requested.load(Ordering::Relaxed);
        if state.route_active.load(Ordering::Relaxed) {
            let routed_pid = state.routed_pid.load(Ordering::Relaxed);
            let client_started = pokemon_pid.is_some() && routed_pid == 0;
            let client_replaced =
                pokemon_pid.is_some_and(|pid| routed_pid != 0 && routed_pid != u64::from(pid));
            let mut addresses_verified = false;
            if check_idle || client_started {
                match io.route_current(state) {
                    Ok(current) => {
                        addresses_verified = current;
                        self.refresh_pending |= !current;
                    }
                    Err(error) => {
                        // Failed DNS is not evidence that it is safe to
                        // remove a working route. Retry on the next check.
                        if let Ok(mut last_error) = state.last_error.lock() {
                            *last_error = Some(error);
                        }
                    }
                }
            }
            self.refresh_pending |= client_replaced;
            // A failed recording session can leave the helper lease alive even
            // though traffic no longer reaches the observer. Matching DNS alone
            // is not recovery. Re-arm after confirmed client exit, never while
            // playing or during a transient process/DNS lookup failure.
            self.refresh_pending |= check_idle && addresses_verified
                && (self.refresh_after_resume || state.last_error.lock().is_ok_and(|error| error.is_some())
                    || state.recording_health.lock().is_ok_and(|health| health.error().is_some()));
            if check_idle && !self.refresh_pending {
                state.routed_pid.store(0, Ordering::Relaxed);
            }
            if client_started && addresses_verified && !self.refresh_pending {
                // Bind a prearmed route to the actual client. Zero must not
                // act as a wildcard across every subsequent game launch.
                state
                    .routed_pid
                    .store(u64::from(pokemon_pid.unwrap()), Ordering::Relaxed);
            }
            if !self.refresh_pending {
                let connections = pokemon_pid
                    .map(|pid| {
                        io.connections(state, pid)
                            .unwrap_or(ACTIVE_MATCH_CONNECTION_FLOOR)
                    })
                    .unwrap_or_default();
                state.match_in_progress.store(
                    connections >= ACTIVE_MATCH_CONNECTION_FLOOR,
                    Ordering::Relaxed,
                );
                state.waiting_for_match_end.store(false, Ordering::Relaxed);
                return std::time::Duration::from_millis(750);
            }
            // Refresh while closed only after repeated absence checks and
            // a fresh process lookup immediately before changing routing.
            if pokemon_pid.is_none() {
                if !check_idle || io.client_pid().is_some() {
                    return std::time::Duration::from_millis(500);
                }
                if !Self::may_activate(state) {
                    return std::time::Duration::from_millis(500);
                }
                io.release(state);
                self.refresh_pending = false;
            }
            // Keep the existing route until the client closes on both platforms.
        }

        if pokemon_pid.is_none() {
            if !self.idle_watch.absence_confirmed() || io.client_pid().is_some() {
                return std::time::Duration::from_millis(500);
            }
            state.waiting_for_match_end.store(false, Ordering::Relaxed);
            state.match_in_progress.store(false, Ordering::Relaxed);
            if !Self::may_activate(state) {
                return std::time::Duration::from_millis(500);
            }
            if let Err(error) = io.activate(state, 0) {
                if !error.contains("no active game-server connection") {
                    if let Ok(mut last_error) = state.last_error.lock() {
                        *last_error = Some(error);
                    }
                }
            } else {
                self.refresh_after_resume = false;
                state.repair_requested.store(false, Ordering::Relaxed);
            }
            return std::time::Duration::from_millis(500);
        }

        // A background recorder may launch after the game during sign-in or
        // crash recovery. Wait for a clean launch on both platforms.
        state.match_in_progress.store(true, Ordering::Relaxed);
        state.waiting_for_match_end.store(true, Ordering::Relaxed);
        std::time::Duration::from_millis(750)
    }
}

fn ensure_manager(state: &Arc<CaptureState>, event_path: PathBuf) {
    if state.manager_running.swap(true, Ordering::Relaxed) {
        return;
    }
    let state = state.clone();
    // Process/DNS/helper inspection uses blocking OS calls. Keep it off the
    // async workers that forward the game's traffic.
    tauri::async_runtime::spawn_blocking(move || {
        let mut manager = CaptureManager::default();
        let mut io = SystemCaptureManagerIo { event_path };
        io.record_event("manager_started", None, None);
        let mut was_waiting = false;
        while !state.terminate.load(Ordering::Relaxed) {
            let delay = manager.tick(&state, &mut io, now_millis());
            let waiting = state.waiting_for_match_end.load(Ordering::Relaxed);
            if waiting != was_waiting {
                io.record_event(
                    if waiting { "waiting_for_client_close" } else { "wait_finished" },
                    manager.last_observed_pid, None,
                );
                was_waiting = waiting;
            }
            std::thread::sleep(delay);
        }
        io.release(&state);
        io.record_event("manager_stopped", None, None);
        state.waiting_for_match_end.store(false, Ordering::Relaxed);
        state.match_in_progress.store(false, Ordering::Relaxed);
        state.manager_running.store(false, Ordering::Relaxed);
    });
}

pub async fn start(app: AppHandle) -> Result<CaptureStatus, String> {
    if !permission_ready(&app) {
        return Err("Trace needs its one-time local capture permission first.".to_owned());
    }
    stage_apple_tls_provider(&app)?;
    let state = app.state::<Arc<CaptureState>>().inner().clone();
    ensure_observer(&app, &state).await?;
    state.terminate.store(false, Ordering::Relaxed);
    state.recording_paused.store(false, Ordering::Relaxed);
    state.enabled.store(true, Ordering::Relaxed);
    if let Ok(mut last_error) = state.last_error.lock() {
        *last_error = None;
    }
    ensure_manager(&state, capture_dir(&app)?.join("capture-route-events.jsonl"));
    Ok(status(&app))
}

pub fn request_repair(app: &AppHandle) {
    app.state::<Arc<CaptureState>>().repair_requested.store(true, Ordering::Relaxed);
}

pub fn repair_pending(app: &AppHandle) -> bool {
    app.state::<Arc<CaptureState>>().repair_requested.load(Ordering::Relaxed)
}

pub fn stop(app: &AppHandle) -> CaptureStatus {
    let state = app.state::<Arc<CaptureState>>().inner().clone();
    state.recording_paused.store(true, Ordering::Relaxed);
    state.waiting_for_match_end.store(false, Ordering::Relaxed);
    state.match_in_progress.store(false, Ordering::Relaxed);
    status(app)
}

pub fn shutdown(app: &AppHandle) {
    let state = app.state::<Arc<CaptureState>>().inner().clone();
    if !state.inspection_budget.wait_until_drained(std::time::Duration::from_secs(2)) {
        if let Ok(directory) = capture_dir(app) {
            Recorder { app: app.clone(), state: state.clone(), capture_path: directory.join("operations.jsonl") }
                .record_error("Trace quit before the stalled recording worker finished saving. Part of the last game may be missing.");
        }
    }
    state.enabled.store(false, Ordering::Relaxed);
    state.terminate.store(true, Ordering::Relaxed);
    state.waiting_for_match_end.store(false, Ordering::Relaxed);
    state.match_in_progress.store(false, Ordering::Relaxed);
    release_route(&state);
    if let Ok(mut sender) = state.observer_shutdown.lock() {
        if let Some(sender) = sender.take() {
            let _ = sender.send(());
        }
    };
}

#[cfg(test)]
mod tests {
    use super::WebSocketInspector;
    use flate2::{Compress, Compression, FlushCompress};
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::AsyncWrite;

    #[cfg(target_os = "windows")]
    use std::net::TcpListener;

    #[cfg(target_os = "windows")]
    #[test]
    fn mono_store_hash_matches_openssl_subject_hash() {
        assert_eq!(super::mono_subject_hash(), "bfb0f28f");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_connector_reaches_a_working_server_after_connection_refusal() {
        use std::net::{Ipv4Addr, SocketAddr};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // A bound, non-listening socket reserves a port that will refuse TCP connections.
        let refused = super::Socket::new(super::Domain::IPV4, super::Type::STREAM, None).unwrap();
        refused.bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into()).unwrap();
        let refused_address = refused.local_addr().unwrap().as_socket().unwrap();
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addresses = vec![refused_address, listener.local_addr().unwrap()];
        let client = tokio::task::spawn_blocking(move || super::connect_upstream_blocking(addresses))
            .await.unwrap().unwrap();
        let mut client = tokio::net::TcpStream::from_std(client).unwrap();
        let (mut peer, source) = listener.accept().await.unwrap();
        assert!((super::UPSTREAM_PORT_START..=super::UPSTREAM_PORT_END).contains(&source.port()));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            client.write_u8(42).await.unwrap();
            assert_eq!(peer.read_u8().await.unwrap(), 42);
            peer.write_u8(24).await.unwrap();
            assert_eq!(client.read_u8().await.unwrap(), 24);
        }).await.unwrap();
    }

    #[test]
    fn only_client_certificate_alerts_offer_direct_play() {
        use super::rustls::{AlertDescription, Error};

        for alert in [AlertDescription::CertificateUnknown, AlertDescription::UnknownCA] {
            let failure = super::client_handshake_failure(io::Error::new(
                io::ErrorKind::InvalidData, Error::AlertReceived(alert),
            ));
            assert_eq!(failure.recovery, Some(super::CERTIFICATE_RECOVERY));
            assert!(failure.diagnostic.contains(&format!("{alert:?}")));
        }
        for error in [
            io::Error::from(io::ErrorKind::ConnectionReset),
            io::Error::from(io::ErrorKind::UnexpectedEof),
            io::Error::new(io::ErrorKind::InvalidData, "received fatal alert: CertificateUnknown"),
            io::Error::new(io::ErrorKind::InvalidData, Error::AlertReceived(AlertDescription::HandshakeFailure)),
        ] {
            let failure = super::client_handshake_failure(error);
            assert!(failure.recovery.is_none());
            assert!(failure.diagnostic.contains("TLS handshake"));
        }
    }

    #[test]
    fn connection_errors_only_surface_when_no_capture_stream_is_healthy() {
        let certificate_rejection =
            "TCG Live rejected the local capture certificate: received fatal alert: CertificateUnknown";
        assert!(super::connection_error_needs_attention(
            certificate_rejection,
            0
        ));
        assert!(!super::connection_error_needs_attention(
            certificate_rejection,
            1
        ));
        assert!(!super::connection_error_needs_attention(
            "peer closed connection without sending TLS close_notify",
            0
        ));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_upstream_supports_more_than_reserved_port_pool() {
        const CONNECTIONS: usize = 150;
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind local upstream");
        let address = listener.local_addr().expect("local upstream address");
        let acceptor = std::thread::spawn(move || {
            (0..CONNECTIONS)
                .map(|_| listener.accept().expect("accept upstream connection").0)
                .collect::<Vec<_>>()
        });

        let clients = (0..CONNECTIONS)
            .map(|_| {
                super::connect_upstream_blocking(vec![address])
                    .expect("Windows should allocate an ephemeral source port")
            })
            .collect::<Vec<_>>();
        let servers = acceptor.join().expect("upstream accept thread");

        assert_eq!(clients.len(), CONNECTIONS);
        assert_eq!(servers.len(), CONNECTIONS);
    }

    #[derive(Default)]
    struct FlushGatedWriter {
        staged: Vec<u8>,
        committed: Vec<u8>,
        flushes: usize,
    }

    impl AsyncWrite for FlushGatedWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            buffer: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.staged.extend_from_slice(buffer);
            Poll::Ready(Ok(buffer.len()))
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            _context: &mut Context<'_>,
        ) -> Poll<io::Result<()>> {
            let staged = std::mem::take(&mut self.staged);
            self.committed.extend_from_slice(&staged);
            self.flushes += 1;
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.poll_flush(context)
        }
    }

    #[tokio::test]
    async fn forwarded_batches_are_flushed_before_waiting_for_more_data() {
        let mut writer = FlushGatedWriter::default();

        super::write_forwarded_batch(&mut writer, b"complete response")
            .await
            .expect("write forwarded batch");

        assert!(writer.staged.is_empty());
        assert_eq!(writer.committed, b"complete response");
        assert_eq!(writer.flushes, 1);
    }

    fn server_frame_with_flags(payload: &[u8], flags: u8) -> Vec<u8> {
        let mut frame = vec![flags];
        if payload.len() < 126 {
            frame.push(payload.len() as u8);
        } else {
            frame.push(126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        frame.extend_from_slice(payload);
        frame
    }

    pub(super) fn server_frame(payload: &[u8]) -> Vec<u8> {
        server_frame_with_flags(payload, 0x82)
    }

    fn compressed_server_frame(compressor: &mut Compress, payload: &[u8]) -> Vec<u8> {
        let mut compressed = Vec::with_capacity(payload.len().saturating_mul(2).max(256));
        compressor
            .compress_vec(payload, &mut compressed, FlushCompress::Sync)
            .expect("compress WebSocket test message");
        assert!(compressed.ends_with(&[0x00, 0x00, 0xff, 0xff]));
        compressed.truncate(compressed.len() - 4);
        server_frame_with_flags(&compressed, 0xc2)
    }

    #[test]
    fn extracts_server_websocket_messages_across_chunks() {
        let payload = b"MESSAGE\n\nexact-operation\0";
        let frame = server_frame(payload);
        let mut bytes = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n".to_vec();
        bytes.extend(frame);
        let mut inspector = WebSocketInspector::default();
        assert!(inspector.feed(&bytes[..17]).is_empty());
        assert_eq!(inspector.feed(&bytes[17..]), vec![payload.to_vec()]);
    }

    #[test]
    fn preserves_permessage_deflate_context_across_server_messages() {
        let first = b"operation-state-context-".repeat(256);
        let mut second = b"operation-state-context-".repeat(256);
        second.extend_from_slice(b"terminal-match-operation");

        let mut compressor = Compress::new(Compression::fast(), false);
        let first_frame = compressed_server_frame(&mut compressor, &first);
        let second_frame = compressed_server_frame(&mut compressor, &second);
        let mut bytes = b"HTTP/1.1 101 Switching Protocols\r\n\
Sec-WebSocket-Extensions: permessage-deflate\r\n\r\n"
            .to_vec();
        bytes.extend(first_frame);
        bytes.extend(second_frame);

        let mut inspector = WebSocketInspector::default();
        assert_eq!(inspector.feed(&bytes), vec![first, second]);
    }
}

#[cfg(test)]
#[path = "capture_manager_tests.rs"]
mod manager_tests;

#[cfg(test)]
#[path = "capture_transport_tests.rs"]
mod transport_tests;
