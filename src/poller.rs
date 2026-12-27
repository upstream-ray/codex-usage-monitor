use std::collections::hash_map::DefaultHasher;
use std::ffi::c_void;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use std::os::windows::process::CommandExt;

use crate::diagnose;
use crate::localization::Strings;
use crate::models::{QuotaDisplayMode, UsageData, UsageSection};

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const ANTIGRAVITY_CREDENTIAL_TARGET: &str = "gemini:antigravity";
const ANTIGRAVITY_UNIFIED_CREDENTIAL_TARGET: &str = "gemini:antigravity-unified";
const ANTIGRAVITY_CREDENTIAL_TARGETS: &[&str] = &[
    ANTIGRAVITY_CREDENTIAL_TARGET,
    ANTIGRAVITY_UNIFIED_CREDENTIAL_TARGET,
];
const ANTIGRAVITY_CLI_PRINT_TIMEOUT: &str = "30s";
const ANTIGRAVITY_CLI_WAIT_TIMEOUT: Duration = Duration::from_secs(35);
const ANTIGRAVITY_ENDPOINTS: &[&str] = &[
    "https://daily-cloudcode-pa.googleapis.com",
    "https://daily-cloudcode-pa.sandbox.googleapis.com",
    "https://cloudcode-pa.googleapis.com",
];
const CREATE_NO_WINDOW: u32 = 0x08000000;

const MODEL_FALLBACK_CHAIN: &[&str] = &["claude-3-haiku-20240307", "claude-haiku-4-5-20251001"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollError {
    AuthRequired,
    NoCredentials,
    TokenExpired,
    NetworkUnavailable,
    RateLimited(Option<u32>),
    ServerError,
    RequestFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageWindowKind {
    Session,
    Weekly,
}

impl PollError {
    pub fn category(self) -> &'static str {
        match self {
            Self::AuthRequired => "auth_required",
            Self::NoCredentials => "no_credentials",
            Self::TokenExpired => "token_expired",
            Self::NetworkUnavailable => "network_unavailable",
            Self::RateLimited(_) => "rate_limited",
            Self::ServerError => "server_error",
            Self::RequestFailed => "invalid_response",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialWatchMode {
    ActiveSource,
    AllSources,
    Antigravity,
    Codex,
}

pub type CredentialWatchSnapshot = Vec<String>;

#[derive(Deserialize)]
struct UsageResponse {
    five_hour: Option<UsageBucket>,
    seven_day: Option<UsageBucket>,
}

#[derive(Deserialize)]
struct UsageBucket {
    utilization: f64,
    resets_at: Option<String>,
}

#[derive(Deserialize)]
struct CodexAuthFile {
    tokens: Option<CodexTokenData>,
}

#[derive(Clone, Deserialize)]
struct CodexTokenData {
    access_token: String,
    account_id: Option<String>,
}

#[derive(Deserialize)]
struct CodexUsageResponse {
    rate_limit: Option<Option<Box<CodexRateLimitDetails>>>,
    credits: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct CodexRateLimitDetails {
    primary_window: Option<Option<Box<CodexRateLimitWindow>>>,
    secondary_window: Option<Option<Box<CodexRateLimitWindow>>>,
}

#[derive(Deserialize)]
struct CodexRateLimitWindow {
    used_percent: f64,
    reset_at: i64,
    limit_window_seconds: Option<u64>,
}

const CODEX_SESSION_WINDOW_MAX_SECONDS: u64 = 24 * 60 * 60;

#[derive(Deserialize)]
struct AntigravityAuthFile {
    token: AntigravityTokenData,
}

#[derive(Clone, Deserialize)]
struct AntigravityTokenData {
    access_token: String,
    expiry: Option<String>,
}

enum AntigravityCliOutcome {
    Usage(UsageData),
    AuthRequired,
    Failed(PollError),
}

#[derive(Deserialize)]
struct AntigravityLoadResponse {
    #[serde(rename = "cloudaicompanionProject")]
    project: Option<String>,
}

#[derive(Deserialize)]
struct AntigravityCliUsage {
    status: String,
    command: AntigravityCliCommand,
}

#[derive(Deserialize)]
struct AntigravityCliCommand {
    name: String,
    data: AntigravityQuotaSummaryResponse,
}

#[derive(Deserialize)]
struct AntigravityQuotaSummaryResponse {
    groups: Vec<AntigravityQuotaSummaryGroup>,
}

#[derive(Deserialize)]
struct AntigravityQuotaSummaryGroup {
    #[serde(rename = "displayName", alias = "name")]
    display_name: Option<String>,
    buckets: Option<Vec<AntigravityQuotaSummaryBucket>>,
}

#[derive(Deserialize)]
struct AntigravityQuotaSummaryBucket {
    #[serde(rename = "bucketId", alias = "id")]
    bucket_id: Option<String>,
    window: Option<String>,
    #[serde(rename = "remainingFraction", alias = "remaining_fraction")]
    remaining_fraction: Option<f64>,
    #[serde(rename = "resetTime", alias = "reset_time")]
    reset_time: Option<String>,
}

#[repr(C)]
struct CredentialW {
    flags: u32,
    type_: u32,
    target_name: *mut u16,
    comment: *mut u16,
    last_written: u64,
    credential_blob_size: u32,
    credential_blob: *mut u8,
    persist: u32,
    attribute_count: u32,
    attributes: *mut c_void,
    target_alias: *mut u16,
    user_name: *mut u16,
}

#[link(name = "Advapi32")]
extern "system" {
    fn CredReadW(
        target_name: *const u16,
        type_: u32,
        reserved_flags: u32,
        credential: *mut *mut CredentialW,
    ) -> i32;
    fn CredFree(buffer: *mut c_void);
}

pub fn poll_provider(id: usize, antigravity_group: Option<&str>) -> Result<UsageData, PollError> {
    match id {
        0 => poll_claude_code(),
        1 => poll_codex(),
        2 => poll_antigravity(antigravity_group),
        _ => Err(PollError::RequestFailed),
    }
}

fn poll_claude_code() -> Result<UsageData, PollError> {
    let creds = match read_first_credentials() {
        Some(c) => c,
        None => {
            diagnose::log("poll failed: no Claude credentials found");
            return Err(PollError::NoCredentials);
        }
    };

    let creds = refresh_or_fallback(creds)?;

    fetch_usage_with_fallback(&creds.access_token)
}

fn poll_codex() -> Result<UsageData, PollError> {
    poll_codex_with(
        read_codex_credentials,
        fetch_codex_usage,
        crate::privacy::passive_monitoring,
        cli_refresh_codex_token,
    )
}

fn poll_codex_with(
    mut read_credentials: impl FnMut() -> Option<CodexTokenData>,
    mut fetch_usage: impl FnMut(&str, Option<&str>) -> Result<UsageData, PollError>,
    passive: impl Fn() -> bool,
    refresh: impl FnOnce(),
) -> Result<UsageData, PollError> {
    let creds = match read_credentials() {
        Some(creds) => creds,
        None => {
            diagnose::log("Codex usage poll failed: no Codex credentials found");
            return Err(PollError::NoCredentials);
        }
    };

    match fetch_usage(&creds.access_token, creds.account_id.as_deref()) {
        Ok(data) => Ok(data),
        Err(PollError::AuthRequired) if !passive() => {
            refresh();
            let refreshed = read_credentials().ok_or(PollError::TokenExpired)?;
            fetch_usage(&refreshed.access_token, refreshed.account_id.as_deref())
        }
        Err(error) => Err(error),
    }
}

fn poll_antigravity(group: Option<&str>) -> Result<UsageData, PollError> {
    poll_antigravity_with(
        antigravity_cli_path(),
        |path| fetch_antigravity_cli_usage(path, group),
        read_antigravity_legacy_credentials,
        has_any_antigravity_credentials,
        |token| fetch_antigravity_usage(token, group),
        SystemTime::now(),
    )
}

fn poll_antigravity_with(
    cli_path: Option<PathBuf>,
    fetch_cli: impl FnOnce(PathBuf) -> AntigravityCliOutcome,
    read_legacy_creds: impl FnOnce() -> Option<AntigravityTokenData>,
    has_any_creds: impl FnOnce() -> bool,
    fetch_http: impl FnOnce(&str) -> Result<UsageData, PollError>,
    now: SystemTime,
) -> Result<UsageData, PollError> {
    if let Some(path) = cli_path {
        let cli_error = match fetch_cli(path) {
            AntigravityCliOutcome::Usage(usage) => return Ok(usage),
            AntigravityCliOutcome::AuthRequired => {
                diagnose::log("Antigravity CLI quota lookup reported authentication required");
                return Err(PollError::AuthRequired);
            }
            AntigravityCliOutcome::Failed(error) => error,
        };

        // Do not turn a transient CLI failure into a false "re-login required" alert
        // by sending a stale legacy token when desktop Antigravity uses the unified slot.
        match read_legacy_creds() {
            Some(creds) if !is_rfc3339_token_expired(creds.expiry.as_deref(), now) => {
                diagnose::log(
                    "Antigravity CLI quota lookup failed; trying non-expired legacy account quota summary",
                );
                match fetch_http(&creds.access_token) {
                    Ok(usage) => return Ok(usage),
                    Err(error) => {
                        diagnose::log(format!(
                            "Antigravity legacy fallback failed ({}); preserving CLI error ({})",
                            error.category(),
                            cli_error.category()
                        ));
                        return Err(cli_error);
                    }
                }
            }
            Some(_) => {
                diagnose::log(
                    "Antigravity CLI quota lookup failed; skipping expired legacy credential fallback",
                );
                return Err(cli_error);
            }
            None => {
                if has_any_creds() {
                    diagnose::log(
                        "Antigravity CLI quota lookup failed; keeping retryable error because unified credentials exist",
                    );
                    return Err(cli_error);
                }
                diagnose::log(
                    "Antigravity CLI quota lookup failed and no Antigravity credentials found",
                );
                return Err(PollError::NoCredentials);
            }
        }
    }

    let creds = match read_legacy_creds() {
        Some(creds) => creds,
        None => {
            diagnose::log("Antigravity usage poll failed: no Antigravity credentials found");
            return Err(PollError::NoCredentials);
        }
    };

    if is_rfc3339_token_expired(creds.expiry.as_deref(), now) {
        diagnose::log("Antigravity legacy credentials are expired");
        return Err(PollError::TokenExpired);
    }

    fetch_http(&creds.access_token)
}

fn refresh_or_fallback(creds: Credentials) -> Result<Credentials, PollError> {
    refresh_or_fallback_with(
        creds,
        crate::privacy::passive_monitoring,
        cli_refresh_token,
        read_credentials_from_source,
        read_next_credentials_after,
    )
}

fn refresh_or_fallback_with(
    mut creds: Credentials,
    passive: impl Fn() -> bool,
    refresh: impl Fn(&CredentialSource),
    read_credentials: impl Fn(&CredentialSource) -> Option<Credentials>,
    next_credentials: impl Fn(&CredentialSource) -> Option<Credentials>,
) -> Result<Credentials, PollError> {
    loop {
        if !is_token_expired(creds.expires_at) {
            return Ok(creds);
        }

        // A monitoring request must not start a model task to refresh a login.
        // Return an auth error so the scheduler waits for updated credentials.
        if passive() {
            return Err(PollError::TokenExpired);
        }

        let source = creds.source.clone();
        refresh(&source);

        match read_credentials(&source) {
            Some(refreshed) if !is_token_expired(refreshed.expires_at) => return Ok(refreshed),
            Some(_) => diagnose::log(format!(
                "credentials from {source:?} still expired after refresh attempt"
            )),
            None => diagnose::log(format!(
                "credentials from {source:?} unavailable after refresh attempt"
            )),
        }

        match next_credentials(&source) {
            Some(next) => creds = next,
            None => return Err(PollError::TokenExpired),
        }
    }
}

/// Invoke the Claude CLI with a minimal prompt to force its internal
/// OAuth token refresh.
fn cli_refresh_token(source: &CredentialSource) {
    if crate::privacy::passive_monitoring() {
        return;
    }
    match source {
        CredentialSource::Windows(_) => cli_refresh_windows_token(),
        CredentialSource::Wsl { distro } => cli_refresh_wsl_token(distro),
    }
}

fn cli_refresh_windows_token() {
    if crate::privacy::passive_monitoring() {
        return;
    }
    let claude_path = resolve_windows_claude_path();
    let is_cmd = claude_path.to_lowercase().ends_with(".cmd");
    diagnose::log(format!(
        "attempting Windows Claude token refresh via {claude_path}"
    ));

    let args: &[&str] = &["-p", "."];

    let mut cmd = if is_cmd {
        let mut c = Command::new("cmd.exe");
        c.arg("/c").arg(&claude_path).args(args);
        c
    } else {
        let mut c = Command::new(&claude_path);
        c.args(args);
        c
    };
    cmd.env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    if crate::privacy::passive_monitoring() {
        return;
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(error) => {
            diagnose::log_error("unable to spawn Windows Claude token refresh", error);
            return;
        }
    };

    // Wait up to 30 seconds — don't block the poll thread forever
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if start.elapsed() > Duration::from_secs(30) {
                    let _ = child.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(_) => break,
        }
    }
}

fn cli_refresh_wsl_token(distro: &str) {
    if crate::privacy::passive_monitoring() {
        return;
    }
    diagnose::log(format!(
        "attempting WSL Claude token refresh in distro {distro}"
    ));
    let mut cmd = Command::new("wsl.exe");
    cmd.arg("-d")
        .arg(distro)
        .arg("--")
        .arg("bash")
        .arg("-lic")
        .arg("if command -v claude >/dev/null 2>&1; then claude -p .; elif [ -x \"$HOME/.local/bin/claude\" ]; then \"$HOME/.local/bin/claude\" -p .; else exit 127; fi")
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    if crate::privacy::passive_monitoring() {
        return;
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(error) => {
            diagnose::log_error("unable to spawn WSL Claude token refresh", error);
            return;
        }
    };

    wait_for_refresh(&mut child);
}

fn cli_refresh_codex_token() {
    if crate::privacy::passive_monitoring() {
        return;
    }
    let codex_path = resolve_windows_codex_path();
    let is_cmd = codex_path.to_lowercase().ends_with(".cmd");
    let is_ps1 = codex_path.to_lowercase().ends_with(".ps1");
    diagnose::log(format!(
        "attempting Windows Codex token refresh via {codex_path}"
    ));

    let args: &[&str] = &["exec", "."];

    let mut cmd = if is_cmd {
        let mut c = Command::new("cmd.exe");
        c.arg("/c").arg(&codex_path).args(args);
        c
    } else if is_ps1 {
        let mut c = Command::new("powershell.exe");
        c.arg("-NoProfile")
            .arg("-ExecutionPolicy")
            .arg("Bypass")
            .arg("-File")
            .arg(&codex_path)
            .args(args);
        c
    } else {
        let mut c = Command::new(&codex_path);
        c.args(args);
        c
    };
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    if crate::privacy::passive_monitoring() {
        return;
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(error) => {
            diagnose::log_error("unable to spawn Windows Codex token refresh", error);
            return;
        }
    };

    wait_for_refresh(&mut child);
}

/// Spawn a command and wait up to `timeout` for it to finish.
/// Returns None if the process fails to start or exceeds the deadline.
fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Option<std::process::Output> {
    let mut child = cmd.spawn().ok()?;
    let start = std::time::Instant::now();
    // Drain stdout and stderr while the child is running so full pipes cannot prevent exit.
    let spawn_reader = |pipe: Option<Box<dyn Read + Send>>| {
        pipe.map(|mut reader| {
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                let result = reader.read_to_end(&mut bytes).map(|_| bytes);
                let _ = sender.send(result);
            });
            receiver
        })
    };
    let stdout_reader = spawn_reader(
        child
            .stdout
            .take()
            .map(|stdout| Box::new(stdout) as Box<dyn Read + Send>),
    );
    let stderr_reader = spawn_reader(
        child
            .stderr
            .take()
            .map(|stderr| Box::new(stderr) as Box<dyn Read + Send>),
    );

    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let mut output = child.wait_with_output().ok()?;
                if let Some(reader) = stdout_reader {
                    output.stdout = reader
                        .recv_timeout(timeout.saturating_sub(start.elapsed()))
                        .ok()?
                        .ok()?;
                }
                if let Some(reader) = stderr_reader {
                    output.stderr = reader
                        .recv_timeout(timeout.saturating_sub(start.elapsed()))
                        .ok()?
                        .ok()?;
                }
                return Some(output);
            }
            Ok(None) if start.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(100));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn wait_for_refresh(child: &mut std::process::Child) {
    // Wait up to 30 seconds; don't block the poll thread forever.
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if start.elapsed() > Duration::from_secs(30) {
                    let _ = child.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(_) => break,
        }
    }
}

/// Resolve the full path to the `claude` CLI executable.
fn resolve_windows_claude_path() -> String {
    for name in &["claude.cmd", "claude"] {
        if Command::new(name)
            .arg("--version")
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
        {
            return name.to_string();
        }
    }

    for name in &["claude.cmd", "claude"] {
        if let Ok(output) = Command::new("where.exe")
            .arg(name)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if let Some(first_line) = stdout.lines().next() {
                    let path = first_line.trim().to_string();
                    if !path.is_empty() {
                        return path;
                    }
                }
            }
        }
    }

    "claude.cmd".to_string()
}

fn resolve_windows_codex_path() -> String {
    for name in &["codex.cmd", "codex.ps1", "codex.exe", "codex"] {
        if Command::new(name)
            .arg("--version")
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
        {
            return name.to_string();
        }
    }

    for name in &["codex.cmd", "codex.ps1", "codex.exe", "codex"] {
        if let Ok(output) = Command::new("where.exe")
            .arg(name)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if let Some(first_line) = stdout.lines().next() {
                    let path = first_line.trim().to_string();
                    if !path.is_empty() {
                        return path;
                    }
                }
            }
        }
    }

    "codex.cmd".to_string()
}

fn build_agent() -> Result<ureq::Agent, PollError> {
    let tls = native_tls::TlsConnector::new().map_err(|_| PollError::RequestFailed)?;
    Ok(ureq::AgentBuilder::new()
        .https_only(true)
        .redirects(0)
        .timeout(Duration::from_secs(30))
        .tls_connector(std::sync::Arc::new(tls))
        .build())
}

fn classify_http_status(status: u16) -> PollError {
    match status {
        401 | 403 => PollError::AuthRequired,
        429 => PollError::RateLimited(None),
        500..=599 => PollError::ServerError,
        _ => PollError::RequestFailed,
    }
}

fn classify_ureq_error(error: &ureq::Error) -> PollError {
    match error {
        ureq::Error::Status(429, response) => PollError::RateLimited(
            response
                .header("Retry-After")
                .and_then(|value| crate::retry_after::delay_ms(value, SystemTime::now())),
        ),
        ureq::Error::Status(status, _) => classify_http_status(*status),
        ureq::Error::Transport(_) => PollError::NetworkUnavailable,
    }
}

pub fn credential_watch_snapshot(mode: CredentialWatchMode) -> CredentialWatchSnapshot {
    if mode == CredentialWatchMode::Codex {
        return codex_auth_path()
            .map(|p| vec![windows_credential_watch_signature(&p)])
            .unwrap_or_default();
    }
    if mode == CredentialWatchMode::Antigravity {
        return vec![antigravity_credential_watch_signature()];
    }

    let sources = match mode {
        CredentialWatchMode::ActiveSource => read_first_credentials()
            .map(|creds| vec![creds.source])
            .unwrap_or_else(all_known_credential_sources),
        CredentialWatchMode::AllSources => all_known_credential_sources(),
        CredentialWatchMode::Antigravity | CredentialWatchMode::Codex => unreachable!(),
    };

    let mut snapshot: CredentialWatchSnapshot = sources
        .into_iter()
        .filter_map(|source| credential_watch_signature(&source))
        .collect();
    snapshot.sort();
    snapshot.dedup();
    snapshot
}

fn all_known_credential_sources() -> Vec<CredentialSource> {
    let mut sources = Vec::new();
    if let Some(source) = windows_credential_source() {
        sources.push(source);
    }
    for distro in list_wsl_distros() {
        sources.push(CredentialSource::Wsl { distro });
    }
    sources
}

fn windows_credential_source() -> Option<CredentialSource> {
    Some(CredentialSource::Windows(windows_credentials_path_from(
        std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from),
        dirs::home_dir(),
    )?))
}

fn windows_credentials_path_from(
    config_dir: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    let config_dir = config_dir.filter(|path| !path.as_os_str().is_empty());
    let directory = config_dir.or_else(|| home.map(|path| path.join(".claude")))?;
    Some(directory.join(".credentials.json"))
}

fn credential_watch_signature(source: &CredentialSource) -> Option<String> {
    match source {
        CredentialSource::Windows(path) => Some(windows_credential_watch_signature(path)),
        CredentialSource::Wsl { distro } => wsl_credential_watch_signature(distro),
    }
}

fn windows_credential_watch_signature(path: &PathBuf) -> String {
    let key = format!("win:{}", path.display());
    match std::fs::metadata(path) {
        Ok(metadata) => {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
                .map(|value| value.as_nanos())
                .unwrap_or(0);
            format!("{key}|present|{}|{modified}", metadata.len())
        }
        Err(_) => format!("{key}|missing"),
    }
}

fn wsl_credential_watch_signature(distro: &str) -> Option<String> {
    let output = run_with_timeout(
        Command::new("wsl.exe")
            .arg("-d")
            .arg(distro)
            .arg("--")
            .arg("sh")
            .arg("-lc")
            .arg(
                "if [ -f ~/.claude/.credentials.json ]; then \
                 stat -c 'present|%s|%Y' ~/.claude/.credentials.json; \
                 else echo missing; fi",
            )
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null()),
        Duration::from_secs(5),
    )?;

    let state = if output.status.success() {
        decode_wsl_text(&output.stdout).trim().to_string()
    } else {
        format!("status-{}", output.status)
    };

    Some(format!("wsl:{distro}|{state}"))
}

fn fetch_usage_with_fallback(token: &str) -> Result<UsageData, PollError> {
    fetch_claude_usage_with(
        crate::privacy::passive_monitoring,
        || try_usage_endpoint(token),
        || fetch_usage_via_messages(token),
    )
}

fn fetch_claude_usage_with(
    passive: impl Fn() -> bool,
    usage_endpoint: impl FnOnce() -> Result<Option<UsageData>, PollError>,
    messages_fallback: impl FnOnce() -> Result<UsageData, PollError>,
) -> Result<UsageData, PollError> {
    // Try the dedicated usage endpoint first
    match usage_endpoint()? {
        Some(data) => {
            // Keep partial quota data as reported. Generating a message merely
            // to fill a reset timestamp is not passive monitoring.
            if passive() {
                return Ok(data);
            }
            // If reset timers are missing, fill them in from the Messages API
            if data.session.resets_at.is_none() || data.weekly.resets_at.is_none() {
                if let Ok(fallback) = messages_fallback() {
                    let mut merged = data;
                    if merged.session.resets_at.is_none() {
                        merged.session.resets_at = fallback.session.resets_at;
                    }
                    if merged.weekly.resets_at.is_none() {
                        merged.weekly.resets_at = fallback.weekly.resets_at;
                    }
                    return Ok(merged);
                }
            }
            return Ok(data);
        }
        None => {}
    }

    if passive() {
        return Err(PollError::RequestFailed);
    }

    // Fall back to Messages API with rate limit headers
    let result = messages_fallback();
    if result.is_err() {
        diagnose::log("usage endpoint and Messages API fallback both failed");
    }
    result
}

fn try_usage_endpoint(token: &str) -> Result<Option<UsageData>, PollError> {
    let agent = build_agent()?;

    let resp = match agent
        .get(USAGE_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .set("anthropic-beta", "oauth-2025-04-20")
        .call()
    {
        Ok(resp) => resp,
        Err(ureq::Error::Status(code, _)) if code == 401 || code == 403 => {
            diagnose::log(format!(
                "usage endpoint returned auth error status {code}; re-login required"
            ));
            return Err(PollError::AuthRequired);
        }
        Err(error @ ureq::Error::Status(429, _)) => return Err(classify_ureq_error(&error)),
        Err(error) if crate::privacy::passive_monitoring() => {
            return Err(classify_ureq_error(&error))
        }
        Err(_) => return Ok(None),
    };

    let response: UsageResponse = match resp.into_json() {
        Ok(response) => response,
        Err(_) => return Ok(None),
    };
    Ok(Some(claude_usage_from_response(response)))
}

fn claude_usage_from_response(response: UsageResponse) -> UsageData {
    let section = |bucket: Option<UsageBucket>| {
        bucket.map_or_else(UsageSection::default, |bucket| {
            UsageSection::reported(
                bucket.utilization,
                parse_iso8601(bucket.resets_at.as_deref()),
            )
        })
    };
    UsageData {
        session: section(response.five_hour),
        weekly: section(response.seven_day),
        ..Default::default()
    }
}

fn fetch_usage_via_messages(token: &str) -> Result<UsageData, PollError> {
    let agent = build_agent()?;
    let mut last_error = PollError::RequestFailed;

    for model in MODEL_FALLBACK_CHAIN {
        if crate::privacy::passive_monitoring() {
            return Err(PollError::RequestFailed);
        }
        let body = serde_json::json!({
            "model": model,
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "."}]
        });

        let response = match agent
            .post(MESSAGES_URL)
            .set("Authorization", &format!("Bearer {token}"))
            .set("anthropic-version", "2023-06-01")
            .set("anthropic-beta", "oauth-2025-04-20")
            .send_json(&body)
        {
            Ok(resp) => resp,
            Err(ureq::Error::Status(code, _)) if code == 401 || code == 403 => {
                diagnose::log(format!(
                    "messages endpoint returned auth error status {code}; re-login required"
                ));
                return Err(PollError::AuthRequired);
            }
            Err(ureq::Error::Status(code, resp)) => {
                last_error =
                    if code == 429 {
                        PollError::RateLimited(resp.header("Retry-After").and_then(|value| {
                            crate::retry_after::delay_ms(value, SystemTime::now())
                        }))
                    } else {
                        classify_http_status(code)
                    };
                if matches!(last_error, PollError::RateLimited(_)) {
                    return Err(last_error);
                }
                resp
            }
            Err(error) => {
                last_error = classify_ureq_error(&error);
                continue;
            }
        };

        let h5 = response.header("anthropic-ratelimit-unified-5h-utilization");
        let h7 = response.header("anthropic-ratelimit-unified-7d-utilization");
        let hs = response.header("anthropic-ratelimit-unified-status");

        if h5.is_some() || h7.is_some() || hs.is_some() {
            return Ok(parse_rate_limit_headers(&response));
        }
    }

    Err(last_error)
}

fn parse_rate_limit_headers(response: &ureq::Response) -> UsageData {
    let utilization = |name| {
        response
            .header(name)
            .and_then(|value| value.parse::<f64>().ok())
            .map(|value| value * 100.0)
            .filter(|value| value.is_finite())
    };
    let mut session = utilization("anthropic-ratelimit-unified-5h-utilization");
    let mut weekly = utilization("anthropic-ratelimit-unified-7d-utilization");
    let mut session_reset = get_header_i64(response, "anthropic-ratelimit-unified-5h-reset");
    let mut weekly_reset = get_header_i64(response, "anthropic-ratelimit-unified-7d-reset");

    if session.unwrap_or_default() == 0.0 && weekly.unwrap_or_default() == 0.0 {
        let overall_reset = get_header_i64(response, "anthropic-ratelimit-unified-reset");
        let status = response.header("anthropic-ratelimit-unified-status");
        let claim = response.header("anthropic-ratelimit-unified-representative-claim");
        match (status, claim) {
            (Some("rejected"), Some("five_hour")) => {
                session = Some(100.0);
                session_reset = session_reset.or(overall_reset);
            }
            (Some("rejected"), Some("seven_day")) => {
                weekly = Some(100.0);
                weekly_reset = weekly_reset.or(overall_reset);
            }
            _ => session_reset = session_reset.or(overall_reset),
        }
    }

    // A reset can supplement another source's reading. A percentage must
    // still come from an actual utilization or rejection claim.
    let section = |used, reset| {
        let resets_at = unix_to_system_time(reset);
        match used {
            Some(used) => UsageSection::reported(used, resets_at),
            None => {
                let mut section = UsageSection::default();
                section.resets_at = resets_at;
                section
            }
        }
    };
    UsageData {
        session: section(session, session_reset),
        weekly: section(weekly, weekly_reset),
        ..Default::default()
    }
}

fn fetch_codex_usage(token: &str, account_id: Option<&str>) -> Result<UsageData, PollError> {
    let agent = build_agent()?;
    let mut request = agent
        .get(CODEX_USAGE_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .set("User-Agent", "codex-cli");

    if let Some(account_id) = account_id.filter(|value| !value.is_empty()) {
        request = request.set("ChatGPT-Account-Id", account_id);
    }

    let resp = match request.call() {
        Ok(resp) => resp,
        Err(error) => {
            let classified = classify_ureq_error(&error);
            diagnose::log_error("Codex usage endpoint request failed", error);
            return Err(classified);
        }
    };

    let response: CodexUsageResponse = match resp.into_json() {
        Ok(response) => response,
        Err(error) => {
            diagnose::log_error("unable to parse Codex usage response", error);
            return Err(PollError::RequestFailed);
        }
    };

    codex_usage_from_response(response).ok_or(PollError::RequestFailed)
}

fn codex_usage_from_response(response: CodexUsageResponse) -> Option<UsageData> {
    let credit_balance = response.credits.and_then(|credits| {
        if !credits.get("has_credits")?.as_bool()? {
            return None;
        }
        if let Some(unlimited) = credits.get("unlimited") {
            if unlimited.as_bool()? {
                return None;
            }
        }
        let balance = credits.get("balance")?;
        let value = match balance.as_str() {
            Some(text) => text.parse::<f64>().ok()?,
            None => balance.as_f64()?,
        };
        (value.is_finite() && value >= 0.0).then_some(value)
    });
    let mut data = UsageData::default();
    data.credit_balance = credit_balance;
    let Some(details) = response.rate_limit.flatten() else {
        return data.credit_balance.map(|_| data);
    };
    let details = *details;
    let mut has_session = false;
    let mut has_weekly = false;

    let primary = details.primary_window.flatten();
    let secondary = details.secondary_window.flatten();

    for window in [primary.as_deref(), secondary.as_deref()]
        .into_iter()
        .flatten()
    {
        match codex_window_kind(window) {
            Some(UsageWindowKind::Session) if !has_session => {
                data.session = codex_section_from_window(window);
                has_session = true;
            }
            Some(UsageWindowKind::Weekly) if !has_weekly => {
                data.weekly = codex_section_from_window(window);
                has_weekly = true;
            }
            _ => {}
        }
    }

    // Older responses did not include a window duration. Preserve their
    // positional meaning while avoiding overwriting a duration-classified
    // window from the newer response shape.
    if let Some(window) = primary
        .as_deref()
        .filter(|window| window.limit_window_seconds.is_none() && !has_session)
    {
        data.session = codex_section_from_window(window);
    }
    if let Some(window) = secondary
        .as_deref()
        .filter(|window| window.limit_window_seconds.is_none() && !has_weekly)
    {
        data.weekly = codex_section_from_window(window);
    }

    Some(data)
}

fn codex_window_kind(window: &CodexRateLimitWindow) -> Option<UsageWindowKind> {
    window.limit_window_seconds.map(|seconds| {
        if seconds <= CODEX_SESSION_WINDOW_MAX_SECONDS {
            UsageWindowKind::Session
        } else {
            UsageWindowKind::Weekly
        }
    })
}

fn codex_section_from_window(window: &CodexRateLimitWindow) -> UsageSection {
    UsageSection::reported(
        window.used_percent,
        unix_to_system_time(Some(window.reset_at)),
    )
}

fn antigravity_cli_path() -> Option<PathBuf> {
    if let Some(path) = dirs::data_local_dir()
        .map(|dir| dir.join("agy/bin/agy.exe"))
        .filter(|path| path.is_file())
    {
        return Some(path);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("agy.exe"))
        .find(|path| path.is_file())
}

fn fetch_antigravity_cli_usage(path: PathBuf, group: Option<&str>) -> AntigravityCliOutcome {
    let Some(parent) = path.parent() else {
        diagnose::log("Antigravity CLI path has no parent directory");
        return AntigravityCliOutcome::Failed(PollError::RequestFailed);
    };
    let mut command = Command::new(&path);
    command
        .current_dir(parent)
        .args([
            "--print",
            "/usage",
            "--output-format",
            "json",
            "--print-timeout",
            ANTIGRAVITY_CLI_PRINT_TIMEOUT,
        ])
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Some(output) = run_with_timeout(&mut command, ANTIGRAVITY_CLI_WAIT_TIMEOUT) else {
        diagnose::log("Antigravity CLI quota lookup timed out or failed to start");
        return AntigravityCliOutcome::Failed(PollError::NetworkUnavailable);
    };
    if !output.status.success() {
        let auth_error = is_antigravity_cli_auth_error(&output.stdout, &output.stderr);
        diagnose::log(format!(
            "Antigravity CLI quota lookup exited with status {} (auth_error={auth_error})",
            output.status
        ));
        return if auth_error {
            AntigravityCliOutcome::AuthRequired
        } else {
            AntigravityCliOutcome::Failed(PollError::RequestFailed)
        };
    }
    match parse_antigravity_cli_usage(&output.stdout, group) {
        Some(usage) => AntigravityCliOutcome::Usage(usage),
        None => {
            let auth_error = is_antigravity_cli_auth_error(&output.stdout, &output.stderr);
            diagnose::log(format!(
                "unable to parse Antigravity CLI quota output (auth_error={auth_error})"
            ));
            if auth_error {
                AntigravityCliOutcome::AuthRequired
            } else {
                AntigravityCliOutcome::Failed(PollError::RequestFailed)
            }
        }
    }
}

fn is_antigravity_cli_auth_error(stdout: &[u8], stderr: &[u8]) -> bool {
    const MARKERS: &[&str] = &[
        "not logged in",
        "not signed in",
        "login required",
        "please log in",
        "please sign in",
        "sign in again",
        "log in again",
        "unauthenticated",
        "unauthorized",
        "invalid_grant",
        "authentication required",
    ];
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    )
    .to_ascii_lowercase();
    MARKERS.iter().any(|marker| combined.contains(marker))
}

fn parse_antigravity_cli_usage(stdout: &[u8], group: Option<&str>) -> Option<UsageData> {
    let result: AntigravityCliUsage = serde_json::from_slice(stdout).ok()?;
    if result.status != "SUCCESS" || result.command.name != "usage" {
        return None;
    }
    Some(select_antigravity_group(result.command.data, group))
}

fn antigravity_credential_watch_signature() -> String {
    let cli_path = antigravity_cli_path();
    let entries: Vec<(&str, Option<String>)> = ANTIGRAVITY_CREDENTIAL_TARGETS
        .iter()
        .map(|target| (*target, read_windows_generic_credential(target)))
        .collect();
    format_antigravity_credential_watch_signature(cli_path.as_deref(), &entries)
}

fn format_antigravity_credential_watch_signature(
    cli_path: Option<&std::path::Path>,
    entries: &[(&str, Option<String>)],
) -> String {
    let mut parts = Vec::with_capacity(entries.len() + 1);
    for (target, content) in entries {
        match content {
            Some(content) => {
                let mut hasher = DefaultHasher::new();
                content.hash(&mut hasher);
                parts.push(format!(
                    "{target}|present|{}|{}",
                    content.len(),
                    hasher.finish()
                ));
            }
            None => parts.push(format!("{target}|missing")),
        }
    }
    parts.push(format!("cli:{cli_path:?}"));
    parts.join(";")
}

fn fetch_antigravity_usage(token: &str, group: Option<&str>) -> Result<UsageData, PollError> {
    let mut missing = None::<UsageData>;
    let mut auth_error = false;
    let mut last_error = PollError::RequestFailed;

    for base_url in ANTIGRAVITY_ENDPOINTS {
        let summary = fetch_antigravity_project(base_url, token).and_then(|project| {
            fetch_antigravity_quota_summary(base_url, token, project.as_deref(), group)
        });
        match summary {
            Ok(data) if data.session.has_reading() || data.weekly.has_reading() => return Ok(data),
            Ok(data) => {
                let saved = missing.get_or_insert_with(UsageData::default);
                saved.antigravity_groups.extend(data.antigravity_groups);
                saved.antigravity_groups.sort_unstable();
                saved.antigravity_groups.dedup();
            }
            Err(PollError::AuthRequired) => auth_error = true,
            Err(error) => last_error = error,
        }
    }

    missing.ok_or(if auth_error {
        PollError::AuthRequired
    } else {
        last_error
    })
}

fn fetch_antigravity_project(base_url: &str, token: &str) -> Result<Option<String>, PollError> {
    let agent = build_agent()?;
    let body = serde_json::json!({
        "metadata": {
            "ideType": "ANTIGRAVITY"
        }
    });

    let resp = match agent
        .post(&format!("{base_url}/v1internal:loadCodeAssist"))
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .set("User-Agent", "antigravity")
        .send_json(&body)
    {
        Ok(resp) => resp,
        Err(error) => {
            let classified = classify_ureq_error(&error);
            diagnose::log_error("Antigravity loadCodeAssist request failed", error);
            return Err(classified);
        }
    };

    let response: AntigravityLoadResponse = match resp.into_json() {
        Ok(response) => response,
        Err(error) => {
            diagnose::log_error("unable to parse Antigravity loadCodeAssist response", error);
            return Err(PollError::RequestFailed);
        }
    };

    Ok(response.project.filter(|project| !project.is_empty()))
}

fn fetch_antigravity_quota_summary(
    base_url: &str,
    token: &str,
    project: Option<&str>,
    group: Option<&str>,
) -> Result<UsageData, PollError> {
    let agent = build_agent()?;
    let body = match project {
        Some(project) => serde_json::json!({ "project": project }),
        None => serde_json::json!({}),
    };
    let resp = match agent
        .post(&format!("{base_url}/v1internal:retrieveUserQuotaSummary"))
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .set("User-Agent", "antigravity")
        .send_json(&body)
    {
        Ok(resp) => resp,
        Err(error) => {
            let classified = classify_ureq_error(&error);
            diagnose::log_error("Antigravity retrieveUserQuotaSummary request failed", error);
            return Err(classified);
        }
    };

    let response: AntigravityQuotaSummaryResponse = match resp.into_json() {
        Ok(response) => response,
        Err(error) => {
            diagnose::log_error(
                "unable to parse Antigravity retrieveUserQuotaSummary response",
                error,
            );
            return Err(PollError::RequestFailed);
        }
    };

    Ok(select_antigravity_group(response, group))
}

pub const GEMINI_QUOTA_GROUP: &str = "Gemini Models";

pub fn quota_group_name(name: &str) -> Option<String> {
    let name: String = name
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(80)
        .collect();
    (!name.is_empty()).then_some(name)
}

fn select_antigravity_group(
    response: AntigravityQuotaSummaryResponse,
    selected: Option<&str>,
) -> UsageData {
    let mut data = UsageData::default();
    for name in response
        .groups
        .iter()
        .filter_map(|group| group.display_name.as_deref().and_then(quota_group_name))
    {
        if !data
            .antigravity_groups
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&name))
        {
            data.antigravity_groups.push(name);
        }
    }
    let group = response.groups.into_iter().find(|group| {
        let matches_label = group
            .display_name
            .as_deref()
            .and_then(quota_group_name)
            .is_some_and(|name| name.eq_ignore_ascii_case(selected.unwrap_or(GEMINI_QUOTA_GROUP)));
        matches_label
            || (selected.is_none()
                && group.buckets.iter().flatten().any(|bucket| {
                    matches!(
                        bucket.bucket_id.as_deref(),
                        Some("gemini-5h" | "gemini-weekly")
                    )
                }))
    });
    let Some(group) = group else {
        return data;
    };
    for bucket in group.buckets.into_iter().flatten() {
        let Some(remaining) = bucket
            .remaining_fraction
            .filter(|remaining| (0.0..=1.0).contains(remaining))
        else {
            continue;
        };
        let section = UsageSection::reported(
            (1.0 - remaining) * 100.0,
            parse_iso8601(bucket.reset_time.as_deref()),
        );
        match bucket.window.as_deref() {
            Some(window) if window.eq_ignore_ascii_case("5h") => data.session = section,
            Some(window) if window.eq_ignore_ascii_case("weekly") => data.weekly = section,
            _ => {}
        }
    }
    data
}

#[cfg(test)]
fn antigravity_usage_from_summary(response: AntigravityQuotaSummaryResponse) -> Option<UsageData> {
    let data = select_antigravity_group(response, None);
    (data.session.has_reading() || data.weekly.has_reading()).then_some(data)
}

fn get_header_i64(response: &ureq::Response, name: &str) -> Option<i64> {
    response.header(name).and_then(|s| s.parse::<i64>().ok())
}

fn unix_to_system_time(unix_secs: Option<i64>) -> Option<SystemTime> {
    let secs = unix_secs?;
    if secs < 0 {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::from_secs(secs as u64))
}

struct Credentials {
    access_token: String,
    expires_at: Option<i64>,
    source: CredentialSource,
}

#[derive(Clone, Debug)]
enum CredentialSource {
    Windows(PathBuf),
    Wsl { distro: String },
}

fn read_first_credentials() -> Option<Credentials> {
    if let Some(creds) = read_windows_credentials() {
        return Some(creds);
    }

    for distro in list_wsl_distros() {
        if let Some(creds) = read_wsl_credentials(&distro) {
            return Some(creds);
        }
    }

    None
}

fn read_windows_credentials() -> Option<Credentials> {
    let CredentialSource::Windows(cred_path) = windows_credential_source()? else {
        return None;
    };
    let content = match std::fs::read_to_string(&cred_path) {
        Ok(content) => content,
        Err(error) => {
            if diagnose::is_enabled() {
                diagnose::log_error(
                    &format!(
                        "unable to read Windows credentials at {}",
                        cred_path.display()
                    ),
                    error,
                );
            }
            return None;
        }
    };
    parse_credentials(&content, CredentialSource::Windows(cred_path))
}

fn read_credentials_from_source(source: &CredentialSource) -> Option<Credentials> {
    match source {
        CredentialSource::Windows(path) => {
            let content = std::fs::read_to_string(path).ok()?;
            parse_credentials(&content, source.clone())
        }
        CredentialSource::Wsl { distro } => read_wsl_credentials(distro),
    }
}

fn codex_auth_path() -> Option<PathBuf> {
    if let Some(codex_home) = std::env::var_os("CODEX_HOME").map(PathBuf::from) {
        return Some(codex_home.join("auth.json"));
    }

    Some(dirs::home_dir()?.join(".codex").join("auth.json"))
}

fn read_codex_credentials() -> Option<CodexTokenData> {
    let auth_path = codex_auth_path()?;
    let content = match std::fs::read_to_string(&auth_path) {
        Ok(content) => content,
        Err(error) => {
            diagnose::log_error(
                &format!(
                    "unable to read Codex credentials at {}",
                    auth_path.display()
                ),
                error,
            );
            return None;
        }
    };

    let auth: CodexAuthFile = serde_json::from_str(&content).ok()?;
    auth.tokens.filter(|tokens| !tokens.access_token.is_empty())
}

fn read_antigravity_legacy_credentials() -> Option<AntigravityTokenData> {
    let content = read_windows_generic_credential(ANTIGRAVITY_CREDENTIAL_TARGET)?;
    let auth: AntigravityAuthFile = serde_json::from_str(&content).ok()?;
    if auth.token.access_token.is_empty() {
        None
    } else {
        Some(auth.token)
    }
}

fn has_any_antigravity_credentials() -> bool {
    ANTIGRAVITY_CREDENTIAL_TARGETS
        .iter()
        .any(|target| read_windows_generic_credential(target).is_some())
}

fn is_rfc3339_token_expired(expiry: Option<&str>, now: SystemTime) -> bool {
    let Some(expires_at) = parse_iso8601(expiry) else {
        return false;
    };
    expires_at <= now
}

fn read_windows_generic_credential(target: &str) -> Option<String> {
    const CRED_TYPE_GENERIC: u32 = 1;

    let mut target_wide: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
    let mut credential: *mut CredentialW = std::ptr::null_mut();

    let ok = unsafe {
        CredReadW(
            target_wide.as_mut_ptr(),
            CRED_TYPE_GENERIC,
            0,
            &mut credential,
        )
    };

    if ok == 0 || credential.is_null() {
        diagnose::log(format!(
            "unable to read Windows generic credential target {target}"
        ));
        return None;
    }

    let result = unsafe {
        let cred = &*credential;
        if cred.credential_blob_size == 0 || cred.credential_blob.is_null() {
            CredFree(credential as *mut c_void);
            return None;
        }
        let bytes =
            std::slice::from_raw_parts(cred.credential_blob, cred.credential_blob_size as usize);
        let text = String::from_utf8(bytes.to_vec()).ok();
        CredFree(credential as *mut c_void);
        text
    };

    result
}

fn read_wsl_credentials(distro: &str) -> Option<Credentials> {
    let output = run_with_timeout(
        Command::new("wsl.exe")
            .arg("-d")
            .arg(distro)
            .arg("--")
            .arg("sh")
            .arg("-lc")
            .arg("cat ~/.claude/.credentials.json")
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null()),
        Duration::from_secs(5),
    )?;

    if !output.status.success() {
        diagnose::log(format!(
            "WSL credentials probe failed for distro {distro} with status {}",
            output.status
        ));
        return None;
    }

    let content = String::from_utf8(output.stdout).ok()?;
    parse_credentials(
        &content,
        CredentialSource::Wsl {
            distro: distro.to_string(),
        },
    )
}

fn parse_credentials(content: &str, source: CredentialSource) -> Option<Credentials> {
    let json: serde_json::Value = serde_json::from_str(content).ok()?;

    let oauth = json.get("claudeAiOauth")?;
    let access_token = oauth
        .get("accessToken")
        .and_then(|v| v.as_str())?
        .to_string();
    let expires_at = oauth.get("expiresAt").and_then(|v| v.as_i64());

    Some(Credentials {
        access_token,
        expires_at,
        source,
    })
}

fn read_next_credentials_after(source: &CredentialSource) -> Option<Credentials> {
    match source {
        CredentialSource::Windows(_) => {
            for distro in list_wsl_distros() {
                if let Some(creds) = read_wsl_credentials(&distro) {
                    return Some(creds);
                }
            }
        }
        CredentialSource::Wsl { distro } => {
            let mut past_current = false;
            for candidate_distro in list_wsl_distros() {
                if !past_current {
                    past_current = candidate_distro == *distro;
                    continue;
                }
                if let Some(creds) = read_wsl_credentials(&candidate_distro) {
                    return Some(creds);
                }
            }
        }
    }

    None
}

fn list_wsl_distros() -> Vec<String> {
    let output = match run_with_timeout(
        Command::new("wsl.exe")
            .args(["-l", "-q"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null()),
        Duration::from_secs(5),
    ) {
        Some(output) if output.status.success() => output,
        _ => {
            diagnose::log("unable to enumerate WSL distros");
            return Vec::new();
        }
    };

    let stdout = decode_wsl_text(&output.stdout);
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn decode_wsl_text(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }

    if let Some(decoded) = decode_utf16le(bytes) {
        return decoded;
    }

    String::from_utf8_lossy(bytes).into_owned()
}

fn decode_utf16le(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 2 || bytes.len() % 2 != 0 {
        return None;
    }

    let body = if bytes.starts_with(&[0xFF, 0xFE]) {
        &bytes[2..]
    } else if looks_like_utf16le(bytes) {
        bytes
    } else {
        return None;
    };

    let units: Vec<u16> = body
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect();

    Some(String::from_utf16_lossy(&units))
}

fn looks_like_utf16le(bytes: &[u8]) -> bool {
    let sample_len = bytes.len().min(128);
    let units = sample_len / 2;
    if units == 0 {
        return false;
    }

    let nul_high_bytes = bytes[..sample_len]
        .chunks_exact(2)
        .filter(|chunk| chunk[1] == 0)
        .count();

    nul_high_bytes * 2 >= units
}

fn is_token_expired(expires_at: Option<i64>) -> bool {
    let Some(exp) = expires_at else { return false };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    now >= exp
}

/// Parse a reset timestamp and apply its UTC offset.
fn parse_iso8601(s: Option<&str>) -> Option<SystemTime> {
    let s = s?.trim();
    let (date, time) = s.split_once(['T', 't'])?;

    // The offset starts at the first `Z`, `+` or `-` of the time part.
    let (clock, offset_secs) = match time.find(['Z', 'z', '+', '-']) {
        None => (time, 0),
        Some(index) => {
            let (clock, zone) = time.split_at(index);
            (clock, parse_utc_offset(zone)?)
        }
    };

    let mut date_parts = date.split('-');
    let year = parse_fixed_digits(date_parts.next()?, 4)?;
    let month = parse_fixed_digits(date_parts.next()?, 2)?;
    let day = parse_fixed_digits(date_parts.next()?, 2)?;
    if date_parts.next().is_some()
        || year < 1970
        || !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
    {
        return None;
    }

    // Fractional seconds are accepted and dropped (whole-second precision).
    let (clock, fraction) = clock.split_once('.').unwrap_or((clock, "0"));
    if fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut clock_parts = clock.split(':');
    let hour = parse_fixed_digits(clock_parts.next()?, 2)?;
    let minute = parse_fixed_digits(clock_parts.next()?, 2)?;
    let second = parse_fixed_digits(clock_parts.next()?, 2)?;
    // 60 allows a leap second, read as the next second's start.
    if clock_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    let days = days_since_unix_epoch(year, month, day);
    let local = days * 86_400 + hour * 3_600 + minute * 60 + second;
    let utc = local.checked_sub(offset_secs)?;
    u64::try_from(utc)
        .ok()
        .map(|secs| UNIX_EPOCH + Duration::from_secs(secs))
}

/// `Z`, `±HH:MM` or `±HHMM` as seconds east of UTC.
fn parse_utc_offset(zone: &str) -> Option<i64> {
    if zone.eq_ignore_ascii_case("z") {
        return Some(0);
    }
    let sign = match zone.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let digits = &zone[1..];
    let (hours, minutes) = match digits.split_once(':') {
        Some(parts) => parts,
        None if digits.len() == 4 => digits.split_at(2),
        None => return None,
    };
    let hours = parse_fixed_digits(hours, 2)?;
    let minutes = parse_fixed_digits(minutes, 2)?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3_600 + minutes * 60))
}

/// A field of exactly `len` ASCII digits.
fn parse_fixed_digits(text: &str, len: usize) -> Option<i64> {
    (text.len() == len && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1970-01-01 to a valid date in 1970..=9999.
fn days_since_unix_epoch(year: i64, month: i64, day: i64) -> i64 {
    let years = (1970..year)
        .map(|y| if is_leap(y) { 366 } else { 365 })
        .sum::<i64>();
    let months = (1..month).map(|m| days_in_month(year, m)).sum::<i64>();
    years + months + day - 1
}

pub fn format_quota_line(
    section: &UsageSection,
    strings: Strings,
    mode: QuotaDisplayMode,
    now: SystemTime,
) -> String {
    if !section.has_reading() {
        return "--".to_string();
    }
    let pct = format_percent(mode.percentage(section.percentage));
    let Some(reset) = section.resets_at else {
        return pct;
    };
    let countdown = match reset.duration_since(now) {
        Ok(remaining) => format_countdown_from_secs(remaining.as_secs(), strings),
        Err(_) => strings.now.to_string(),
    };
    format!("{pct} \u{00b7} {countdown}")
}

pub fn format_percent(value: f64) -> String {
    let value = if value.is_finite() {
        value.clamp(0.0, 100.0)
    } else {
        0.0
    };
    if value > 0.0 && value < 1.0 {
        "<1%".to_string()
    } else if value > 99.0 && value < 100.0 {
        "99%".to_string()
    } else {
        format!("{:.0}%", value.round_ties_even())
    }
}

pub fn remaining_percentage(used_percentage: f64) -> f64 {
    (100.0 - used_percentage).clamp(0.0, 100.0)
}

/// Calculate how long until the display text would change
pub fn time_until_display_change(resets_at: Option<SystemTime>) -> Option<Duration> {
    let reset = resets_at?;
    let remaining = reset.duration_since(SystemTime::now()).ok()?;
    Some(time_until_display_change_from_secs(remaining.as_secs()))
}

fn format_countdown_from_secs(total_secs: u64, strings: Strings) -> String {
    let total_mins = total_secs / 60;
    let total_hours = total_secs / 3600;
    let total_days = total_secs / 86400;

    if total_days >= 1 {
        format!("{total_days}{}", strings.day_suffix)
    } else if total_hours >= 1 {
        format!("{total_hours}{}", strings.hour_suffix)
    } else if total_mins >= 1 {
        format!("{total_mins}{}", strings.minute_suffix)
    } else {
        format!("{total_secs}{}", strings.second_suffix)
    }
}

fn time_until_display_change_from_secs(total_secs: u64) -> Duration {
    let total_mins = total_secs / 60;
    let total_hours = total_secs / 3600;
    let total_days = total_secs / 86400;

    let current_bucket_start = if total_days >= 1 {
        total_days * 86400
    } else if total_hours >= 1 {
        total_hours * 3600
    } else if total_mins >= 1 {
        total_mins * 60
    } else {
        total_secs
    };

    Duration::from_secs(total_secs.saturating_sub(current_bucket_start) + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_signature_detects_same_length_rewrites_within_one_second() {
        let path = std::env::temp_dir().join(format!(
            "quota-credential-signature-{}.json",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).unwrap();
        use std::io::Write;
        file.write_all(b"fixture").unwrap();
        let time = UNIX_EPOCH + Duration::from_secs(1700000000);
        file.set_modified(time + Duration::from_millis(100))
            .unwrap();
        let before = windows_credential_watch_signature(&path);
        file.set_modified(time + Duration::from_millis(200))
            .unwrap();
        let after = windows_credential_watch_signature(&path);
        assert_ne!(before, after);
        drop(file);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn claude_credentials_path_honors_custom_config_directory() {
        assert_eq!(
            windows_credentials_path_from(
                Some(PathBuf::from(r"D:\claude-config")),
                Some(PathBuf::from(r"C:\Users\Ray")),
            ),
            Some(PathBuf::from(r"D:\claude-config\.credentials.json"))
        );
        assert_eq!(
            windows_credentials_path_from(None, Some(PathBuf::from(r"C:\Users\Ray"))),
            Some(PathBuf::from(r"C:\Users\Ray\.claude\.credentials.json"))
        );
    }

    #[test]
    fn remaining_percentage_is_clamped() {
        assert_eq!(remaining_percentage(30.0), 70.0);
        assert_eq!(remaining_percentage(-5.0), 100.0);
        assert_eq!(remaining_percentage(120.0), 0.0);
    }

    #[test]
    fn codex_weekly_only_window_is_not_misreported_as_session_usage() {
        let response: CodexUsageResponse = serde_json::from_str(
            r#"{
                "rate_limit": {
                    "primary_window": {
                        "used_percent": 21,
                        "limit_window_seconds": 604800,
                        "reset_at": 1784500338
                    },
                    "secondary_window": null
                }
            }"#,
        )
        .expect("weekly-only response should deserialize");

        let usage = codex_usage_from_response(response).expect("rate limit should be available");

        assert_eq!(usage.session.percentage, 0.0);
        assert!(usage.session.resets_at.is_none());
        assert_eq!(usage.weekly.percentage, 21.0);
        assert!(usage.weekly.resets_at.is_some());
        for language in [
            crate::localization::LanguageId::SimplifiedChinese,
            crate::localization::LanguageId::English,
        ] {
            assert_eq!(
                format_quota_line(
                    &usage.session,
                    language.strings(),
                    QuotaDisplayMode::Remaining,
                    UNIX_EPOCH
                ),
                "--"
            );
        }
    }

    #[test]
    fn codex_legacy_windows_keep_positional_mapping_without_durations() {
        let response: CodexUsageResponse = serde_json::from_str(
            r#"{
                "rate_limit": {
                    "primary_window": {
                        "used_percent": 18,
                        "reset_at": 1784500338
                    },
                    "secondary_window": {
                        "used_percent": 33,
                        "reset_at": 1785000000
                    }
                }
            }"#,
        )
        .expect("legacy response should deserialize");

        let usage = codex_usage_from_response(response).expect("rate limit should be available");

        assert_eq!(usage.session.percentage, 18.0);
        assert_eq!(usage.weekly.percentage, 33.0);
    }

    #[test]
    fn codex_credit_balance_requires_valid_available_credits() {
        let parse = |credits: &str| {
            let json = format!(
                r#"{{"rate_limit":{{"primary_window":{{"used_percent":2,"reset_at":1784500338}}}},"credits":{credits}}}"#
            );
            let response = serde_json::from_str(&json).unwrap();
            codex_usage_from_response(response).unwrap().credit_balance
        };
        assert_eq!(
            parse(r#"{"has_credits":true,"unlimited":false,"balance":"939.7148505000"}"#),
            Some(939.7148505)
        );
        assert_eq!(parse(r#"{"has_credits":true,"balance":42.5}"#), Some(42.5));
        for credits in [
            r#"{"has_credits":true,"balance":{}}"#,
            r#"{"has_credits":true,"unlimited":null,"balance":99}"#,
            r#"{"has_credits":"bad","balance":9}"#,
            "false",
            r#"{"has_credits":false,"unlimited":false,"balance":"12.0"}"#,
            r#"{"has_credits":true,"unlimited":true,"balance":"12.0"}"#,
            r#"{"has_credits":true,"unlimited":false,"balance":null}"#,
            r#"{"has_credits":true,"unlimited":false,"balance":"NaN"}"#,
            r#"{"has_credits":true,"unlimited":false,"balance":"-1"}"#,
            "null",
        ] {
            assert_eq!(parse(credits), None, "{credits}");
        }
        let credits_only: CodexUsageResponse = serde_json::from_str(
            r#"{"rate_limit":null,"credits":{"has_credits":true,"unlimited":false,"balance":"42.5"}}"#,
        )
        .unwrap();
        let usage = codex_usage_from_response(credits_only).unwrap();
        assert_eq!(usage.credit_balance, Some(42.5));
        assert!(!usage.session.has_reading());
        assert!(!usage.weekly.has_reading());
    }

    #[test]
    fn codex_session_only_zero_usage_keeps_real_quota_visible() {
        let response: CodexUsageResponse = serde_json::from_str(
            r#"{
                "rate_limit": {
                    "primary_window": {
                        "used_percent": 0,
                        "limit_window_seconds": 18000,
                        "reset_at": 1784500338
                    },
                    "secondary_window": null
                }
            }"#,
        )
        .unwrap();
        let usage = codex_usage_from_response(response).unwrap();
        let strings = crate::localization::LanguageId::SimplifiedChinese.strings();
        assert!(format_quota_line(
            &usage.session,
            strings,
            QuotaDisplayMode::Remaining,
            UNIX_EPOCH
        )
        .starts_with("100%"));
        assert_eq!(
            format_quota_line(
                &usage.weekly,
                strings,
                QuotaDisplayMode::Remaining,
                UNIX_EPOCH
            ),
            "--"
        );
    }

    #[test]
    fn rate_limit_response_preserves_valid_retry_hints() {
        for (header, expected) in [("120", Some(120_000)), ("invalid", None)] {
            let response: ureq::Response =
                format!("HTTP/1.1 429 Too Many Requests\r\nRetry-After: {header}\r\n\r\n")
                    .parse()
                    .unwrap();
            assert_eq!(
                classify_ureq_error(&ureq::Error::Status(429, response)),
                PollError::RateLimited(expected)
            );
        }
    }

    #[test]
    fn classifies_http_failures_for_user_visible_recovery() {
        assert_eq!(classify_http_status(401), PollError::AuthRequired);
        assert_eq!(classify_http_status(403), PollError::AuthRequired);
        assert_eq!(classify_http_status(429), PollError::RateLimited(None));
        assert_eq!(classify_http_status(500), PollError::ServerError);
        assert_eq!(classify_http_status(503), PollError::ServerError);
        assert_eq!(classify_http_status(404), PollError::RequestFailed);
        assert_eq!(
            PollError::NetworkUnavailable.category(),
            "network_unavailable"
        );
    }

    #[test]
    fn reset_timestamps_apply_offsets_and_validate_the_calendar() {
        let utc = parse_iso8601(Some("2026-11-21T12:00:00Z")).unwrap();
        for value in [
            "2026-11-21T17:30:00+05:30",
            "2026-11-21T06:00:00.123-0600",
            "2026-11-21T12:00:00",
        ] {
            assert_eq!(parse_iso8601(Some(value)), Some(utc), "{value}");
        }
        assert_eq!(
            parse_iso8601(Some("2026-11-21T23:30:00-12:30")),
            parse_iso8601(Some("2026-11-22T12:00:00Z")),
        );
        for value in [
            "2026-13-01T12:00:00Z",
            "2026-00-01T12:00:00Z",
            "2026-11-00T12:00:00Z",
            "2026-02-29T12:00:00Z",
            "2026-04-31T12:00:00Z",
            "2026-11-21T24:00:00Z",
            "2026-11-21T12:00:00+00:99",
            "2026-11-21T12:00:00.Z",
        ] {
            assert_eq!(parse_iso8601(Some(value)), None, "{value}");
        }
        assert!(parse_iso8601(Some("2024-02-29T12:00:00Z")).is_some());
        assert!(unix_to_system_time(Some(i64::MAX)).is_none());
    }

    #[test]
    fn quota_percentages_keep_exact_endpoints_distinct() {
        for (value, expected) in [
            (0.0, "0%"),
            (0.4, "<1%"),
            (0.99, "<1%"),
            (1.0, "1%"),
            (49.5, "50%"),
            (50.5, "50%"),
            (99.6, "99%"),
            (100.0, "100%"),
        ] {
            assert_eq!(format_percent(value), expected);
        }
    }

    #[test]
    fn a_reported_zero_and_an_absent_claude_window_have_distinct_labels() {
        let response = serde_json::from_str(r#"{"five_hour":{"utilization":0}}"#).unwrap();
        let usage = claude_usage_from_response(response);
        let strings = crate::localization::LanguageId::English.strings();
        assert_eq!(
            format_quota_line(&usage.session, strings, QuotaDisplayMode::Used, UNIX_EPOCH),
            "0%"
        );
        assert_eq!(
            format_quota_line(&usage.weekly, strings, QuotaDisplayMode::Used, UNIX_EPOCH),
            "--"
        );
        let strings = crate::localization::LanguageId::SimplifiedChinese.strings();
        assert_eq!(
            format_quota_line(
                &usage.session,
                strings,
                QuotaDisplayMode::Remaining,
                UNIX_EPOCH
            ),
            "100%"
        );
        assert_eq!(
            format_quota_line(
                &usage.weekly,
                strings,
                QuotaDisplayMode::Remaining,
                UNIX_EPOCH
            ),
            "--"
        );
    }

    #[test]
    fn claude_header_fallback_requires_a_reading_or_explicit_rejection() {
        let response: ureq::Response = concat!(
            "HTTP/1.1 200 OK\r\n",
            "anthropic-ratelimit-unified-5h-utilization: 0\r\n",
            "anthropic-ratelimit-unified-7d-utilization: unknown\r\n",
            "anthropic-ratelimit-unified-7d-reset: 2000000000\r\n",
            "\r\n",
        )
        .parse()
        .unwrap();
        let data = parse_rate_limit_headers(&response);
        assert!(data.session.has_reading());
        assert!(!data.weekly.has_reading());
        assert!(data.weekly.resets_at.is_some());

        let response: ureq::Response = concat!(
            "HTTP/1.1 429 Too Many Requests\r\n",
            "anthropic-ratelimit-unified-status: rejected\r\n",
            "anthropic-ratelimit-unified-representative-claim: seven_day\r\n",
            "anthropic-ratelimit-unified-reset: 2000000000\r\n",
            "\r\n",
        )
        .parse()
        .unwrap();
        let data = parse_rate_limit_headers(&response);
        assert!(!data.session.has_reading());
        assert!(data.weekly.has_reading());
        assert_eq!(data.weekly.percentage, 100.0);
        assert_eq!(
            data.weekly.resets_at,
            unix_to_system_time(Some(2_000_000_000))
        );
    }

    #[test]
    fn chinese_quota_lines_use_compact_countdowns() {
        use crate::localization::LanguageId;

        let now = UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        for language in [
            LanguageId::SimplifiedChinese,
            LanguageId::TraditionalChinese,
        ] {
            let strings = language.strings();
            assert_eq!(strings.session_window, "5h");
            assert_eq!(strings.weekly_window, "7d");
            for (seconds, expected) in [(17_999, "4h"), (604_799, "6d"), (45, "45s"), (90, "1m")] {
                let section =
                    UsageSection::reported(30.0, Some(now + Duration::from_secs(seconds)));
                let text = format_quota_line(&section, strings, QuotaDisplayMode::Remaining, now);
                assert_eq!(crate::quota_text::parts(&text), ("70%", expected));
            }
        }
    }

    #[test]
    fn antigravity_summary_prefers_gemini_group() {
        let response: AntigravityQuotaSummaryResponse = serde_json::from_str(
            r#"{
                "groups": [
                    {
                        "displayName": "Claude and GPT models",
                        "buckets": [
                            {
                                "bucketId": "3p-weekly",
                                "window": "weekly",
                                "resetTime": "2026-06-20T18:32:02Z",
                                "remainingFraction": 1
                            },
                            {
                                "bucketId": "3p-5h",
                                "window": "5h",
                                "resetTime": "2026-06-13T23:32:02Z",
                                "remainingFraction": 1
                            }
                        ]
                    },
                    {
                        "displayName": "Gemini Models",
                        "description": "Models within this group: Gemini Flash, Gemini Pro",
                        "buckets": [
                            {
                                "bucketId": "gemini-weekly",
                                "displayName": "Weekly Limit",
                                "window": "weekly",
                                "resetTime": "2026-06-20T17:08:54Z",
                                "remainingFraction": 0.99304295
                            },
                            {
                                "bucketId": "gemini-5h",
                                "displayName": "Five Hour Limit",
                                "window": "5h",
                                "resetTime": "2026-06-13T22:08:54Z",
                                "remainingFraction": 0.9582575
                            }
                        ]
                    }
                ]
            }"#,
        )
        .expect("summary response should deserialize");

        let usage =
            antigravity_usage_from_summary(response).expect("Gemini quota should be selected");

        assert!((usage.weekly.percentage - 0.695705).abs() < 0.000001);
        assert!((usage.session.percentage - 4.17425).abs() < 0.000001);
        assert!(usage.weekly.resets_at.is_some());
        assert!(usage.session.resets_at.is_some());
    }

    #[test]
    fn antigravity_cli_reads_only_the_shared_gemini_group() {
        let usage = parse_antigravity_cli_usage(
            br#"{
            "status": "SUCCESS",
            "command": {"name": "usage", "data": {"groups": [
                {"name": "Gemini 4 Argon", "buckets": [
                    {"id": "gemini-argon-wtu-weekly", "window": "weekly", "remaining_fraction": 1}
                ]},
                {"name": "Claude and GPT models", "buckets": [
                    {"id": "3p-5h", "window": "5h", "remaining_fraction": 1},
                    {"id": "3p-weekly", "window": "weekly", "remaining_fraction": 1}
                ]},
                {"name": "Gemini Models", "buckets": [
                    {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.9700914,
                     "reset_time": "2026-11-28T08:48:16Z"},
                    {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.8953199,
                     "reset_time": "2026-11-21T13:48:16Z"}
                ]}
            ]}}
        }"#,
            None,
        )
        .expect("valid usage result");

        let strings = crate::localization::LanguageId::English.strings();
        assert!(format_quota_line(
            &usage.session,
            strings,
            QuotaDisplayMode::Remaining,
            UNIX_EPOCH
        )
        .starts_with("90%"));
        assert!(format_quota_line(
            &usage.weekly,
            strings,
            QuotaDisplayMode::Remaining,
            UNIX_EPOCH
        )
        .starts_with("97%"));
        assert_eq!(
            usage.session.resets_at,
            parse_iso8601(Some("2026-11-21T13:48:16Z"))
        );
        assert_eq!(
            usage.weekly.resets_at,
            parse_iso8601(Some("2026-11-28T08:48:16Z"))
        );
    }

    #[test]
    fn antigravity_ignores_third_party_and_argon_only_summary() {
        let summary = serde_json::from_str(r#"{
            "groups": [
                {"displayName": "Claude and GPT models", "buckets": [
                    {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 1},
                    {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 1}
                ]},
                {"displayName": "Gemini 4 Argon", "buckets": [
                    {"bucketId": "gemini-argon-wtu-weekly", "window": "weekly", "remainingFraction": 1}
                ]}
            ]
        }"#).unwrap();
        assert!(antigravity_usage_from_summary(summary).is_none());
    }

    #[test]
    fn antigravity_distinguishes_a_missing_window_from_full_quota_without_reset() {
        let summary = serde_json::from_str(
            r#"{
            "groups": [{"displayName": "Gemini Models", "buckets": [
                {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 1}
            ]}]
        }"#,
        )
        .unwrap();
        let usage = antigravity_usage_from_summary(summary).unwrap();
        let strings = crate::localization::LanguageId::SimplifiedChinese.strings();
        assert_eq!(
            format_quota_line(
                &usage.session,
                strings,
                QuotaDisplayMode::Remaining,
                UNIX_EPOCH
            ),
            "--"
        );
        assert_eq!(
            format_quota_line(
                &usage.weekly,
                strings,
                QuotaDisplayMode::Remaining,
                UNIX_EPOCH
            ),
            "100%"
        );
    }
    #[test]
    fn passive_codex_auth_failures_do_not_launch_refresh_or_retry() {
        for status in [401, 403] {
            let mut credential_reads = 0;
            let mut quota_requests = 0;
            let result = poll_codex_with(
                || {
                    credential_reads += 1;
                    Some(CodexTokenData {
                        access_token: "fixture-token".into(),
                        account_id: Some("fixture-account".into()),
                    })
                },
                |token, account| {
                    quota_requests += 1;
                    assert_eq!(token, "fixture-token");
                    assert_eq!(account, Some("fixture-account"));
                    let response: ureq::Response =
                        format!("HTTP/1.1 {status} Unauthorized\r\n\r\n")
                            .parse()
                            .unwrap();
                    Err(classify_ureq_error(&ureq::Error::Status(status, response)))
                },
                || true,
                || panic!("a passive poll must not launch the Codex CLI"),
            );
            assert_eq!(result.unwrap_err(), PollError::AuthRequired);
            assert_eq!(credential_reads, 1);
            assert_eq!(quota_requests, 1);
        }
    }

    #[test]
    fn passive_claude_preserves_quota_without_generating_reset_timestamps() {
        let reset = UNIX_EPOCH + Duration::from_secs(1_900_000_000);
        let usage = fetch_claude_usage_with(
            || true,
            || {
                Ok(Some(UsageData {
                    session: UsageSection::reported(12.0, None),
                    weekly: UsageSection::reported(34.0, Some(reset)),
                    ..Default::default()
                }))
            },
            || panic!("missing reset timestamps must not trigger model requests"),
        )
        .unwrap();
        assert_eq!(usage.session.percentage, 12.0);
        assert_eq!(usage.session.resets_at, None);
        assert_eq!(usage.weekly.percentage, 34.0);
        assert_eq!(usage.weekly.resets_at, Some(reset));
    }

    #[test]
    fn passive_claude_unavailable_or_unauthorized_usage_never_calls_messages_api() {
        for (response, expected) in [
            (Ok(None), PollError::RequestFailed),
            (Err(classify_http_status(401)), PollError::AuthRequired),
            (Err(classify_http_status(403)), PollError::AuthRequired),
        ] {
            let result = fetch_claude_usage_with(
                || true,
                || response,
                || panic!("a failed passive quota request must not generate a message"),
            );
            assert_eq!(result.unwrap_err(), expected);
        }
    }
    #[test]
    fn saved_display_direction_is_independent_of_language() {
        use crate::localization::LanguageId;
        let section = UsageSection::reported(85.0, None);
        for language in [
            LanguageId::English,
            LanguageId::Italian,
            LanguageId::SimplifiedChinese,
        ] {
            assert_eq!(
                format_quota_line(
                    &section,
                    language.strings(),
                    QuotaDisplayMode::Remaining,
                    UNIX_EPOCH
                ),
                "15%"
            );
            assert_eq!(
                format_quota_line(
                    &section,
                    language.strings(),
                    QuotaDisplayMode::Used,
                    UNIX_EPOCH
                ),
                "85%"
            );
        }
    }

    #[test]
    fn selected_antigravity_group_has_its_own_windows_and_never_substitutes_another_group() {
        let json = r#"{"groups":[
            {"name":"Gemini Models","buckets":[{"window":"5h","remaining_fraction":0.5}]},
            {"name":"Gemini 4 Argon","buckets":[{"window":"weekly","remaining_fraction":0.84}]}
        ]}"#;
        let summary = || serde_json::from_str(json).unwrap();
        let argon = select_antigravity_group(summary(), Some("Gemini 4 Argon"));
        assert!(!argon.session.has_reading());
        assert!((argon.weekly.percentage - 16.0).abs() < 0.0001);
        let absent = select_antigravity_group(summary(), Some("Claude and GPT models"));
        assert!(!absent.session.has_reading());
        assert!(!absent.weekly.has_reading());
        assert_eq!(absent.antigravity_groups.len(), 2);
        assert!(select_antigravity_group(summary(), None)
            .session
            .has_reading());
    }

    #[test]
    fn antigravity_cli_transient_failure_skips_expired_legacy_token_and_avoids_auth_error() {
        let now = parse_iso8601(Some("2026-12-21T03:25:00Z")).unwrap();
        let result = poll_antigravity_with(
            Some(PathBuf::from(r"C:\agy\agy.exe")),
            |_| AntigravityCliOutcome::Failed(PollError::NetworkUnavailable),
            || {
                Some(AntigravityTokenData {
                    access_token: "stale-legacy-token".into(),
                    expiry: Some("2026-12-21T02:55:18+08:00".into()),
                })
            },
            || true,
            |_| panic!("expired legacy token must not be sent after a transient CLI failure"),
            now,
        );
        assert_eq!(result.unwrap_err(), PollError::NetworkUnavailable);
    }

    #[test]
    fn antigravity_cli_transient_failure_uses_fresh_legacy_token_fallback() {
        let now = parse_iso8601(Some("2026-12-21T03:25:00Z")).unwrap();
        let mut expected = UsageData::default();
        expected.session = UsageSection::reported(25.0, None);
        let result = poll_antigravity_with(
            Some(PathBuf::from(r"C:\agy\agy.exe")),
            |_| AntigravityCliOutcome::Failed(PollError::RequestFailed),
            || {
                Some(AntigravityTokenData {
                    access_token: "fresh-legacy-token".into(),
                    expiry: Some("2026-12-21T12:00:00+08:00".into()),
                })
            },
            || true,
            |token| {
                assert_eq!(token, "fresh-legacy-token");
                Ok(expected.clone())
            },
            now,
        );
        assert_eq!(result.unwrap().session.percentage, 25.0);
    }

    #[test]
    fn antigravity_cli_transient_failure_keeps_retryable_error_when_fallback_returns_auth_required()
    {
        let now = parse_iso8601(Some("2026-12-21T03:25:00Z")).unwrap();
        let result = poll_antigravity_with(
            Some(PathBuf::from(r"C:\agy\agy.exe")),
            |_| AntigravityCliOutcome::Failed(PollError::NetworkUnavailable),
            || {
                Some(AntigravityTokenData {
                    access_token: "revoked-legacy-token".into(),
                    expiry: None,
                })
            },
            || true,
            |_| Err(PollError::AuthRequired),
            now,
        );
        assert_eq!(result.unwrap_err(), PollError::NetworkUnavailable);
    }

    #[test]
    fn antigravity_cli_transient_failure_with_unified_slot_only_keeps_retryable_error() {
        let now = parse_iso8601(Some("2026-12-21T03:25:00Z")).unwrap();
        let result = poll_antigravity_with(
            Some(PathBuf::from(r"C:\agy\agy.exe")),
            |_| AntigravityCliOutcome::Failed(PollError::NetworkUnavailable),
            || None,
            || true,
            |_| panic!("HTTP fallback should not run when legacy token is absent"),
            now,
        );
        assert_eq!(result.unwrap_err(), PollError::NetworkUnavailable);
    }

    #[test]
    fn antigravity_cli_auth_error_detection_matches_login_failures_without_false_positives() {
        assert!(is_antigravity_cli_auth_error(
            b"",
            b"Error: not logged in. Please run login."
        ));
        assert!(is_antigravity_cli_auth_error(
            br#"{"status":"ERROR","response":"UNAUTHENTICATED"}"#,
            b""
        ));
        assert!(!is_antigravity_cli_auth_error(
            b"",
            b"Error: context deadline exceeded"
        ));
        assert!(!is_antigravity_cli_auth_error(
            br#"{"status":"SUCCESS"}"#,
            b""
        ));
    }

    #[test]
    fn antigravity_credential_watch_detects_unified_slot_updates() {
        let cli = Some(std::path::Path::new(r"C:\agy\agy.exe"));
        let before = format_antigravity_credential_watch_signature(
            cli,
            &[
                (ANTIGRAVITY_CREDENTIAL_TARGET, Some("legacy-v1".into())),
                (
                    ANTIGRAVITY_UNIFIED_CREDENTIAL_TARGET,
                    Some("unified-v1".into()),
                ),
            ],
        );
        let after = format_antigravity_credential_watch_signature(
            cli,
            &[
                (ANTIGRAVITY_CREDENTIAL_TARGET, Some("legacy-v1".into())),
                (
                    ANTIGRAVITY_UNIFIED_CREDENTIAL_TARGET,
                    Some("unified-v2".into()),
                ),
            ],
        );
        assert_ne!(before, after);
    }

    #[test]
    fn antigravity_rfc3339_expiry_detection_handles_valid_and_missing_values() {
        let now = parse_iso8601(Some("2026-12-21T03:25:00Z")).unwrap();
        assert!(is_rfc3339_token_expired(
            Some("2026-12-21T02:55:18.2177481+08:00"),
            now
        ));
        assert!(!is_rfc3339_token_expired(
            Some("2026-12-21T11:33:07.4504135+08:00"),
            now
        ));
        assert!(!is_rfc3339_token_expired(None, now));
        assert!(!is_rfc3339_token_expired(Some("not-a-timestamp"), now));
    }
}
