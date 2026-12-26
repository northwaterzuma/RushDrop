use crate::rate_limiter::SharedRateLimiter;
use crate::transfer::{
    HttpDialogueRecord, TransferProgress, acquire_rate_budget, resolve_collision_safe_path,
    stream_sha256_file,
};
use mdm_ipc::{CollisionPolicy, ErrorCode, ErrorDetail, redact_sensitive_url, sanitize_file_name};
use native_tls::TlsConnector as NativeTlsConnector;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_native_tls::{TlsConnector, TlsStream};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FtpTransferMode {
    PassivePasv,
    PassiveEpsv,
    ActivePort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FtpsSecurity {
    PlainFtp,
    ExplicitTlsAuthTls,
    ImplicitTls990,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FtpCapabilities {
    pub supports_rest: bool,
    pub supports_size: bool,
    pub supports_mdtm: bool,
    pub supports_epsv: bool,
    pub supports_auth_tls: bool,
    pub max_sessions_per_host: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FtpResumeCheck {
    pub remote_size: Option<u64>,
    pub remote_mdtm: Option<String>,
    pub can_resume_with_rest: bool,
}

/// Evaluates whether an interrupted FTP/FTPS transfer can safely resume via `REST <offset>`
/// or must restart from byte 0 without splicing mismatched files.
pub fn evaluate_ftp_resume(
    caps: &FtpCapabilities,
    security: FtpsSecurity,
    tls_cert_valid: bool,
    baseline_size: Option<u64>,
    baseline_mdtm: Option<&str>,
    current_size: Option<u64>,
    current_mdtm: Option<&str>,
) -> Result<FtpResumeCheck, ErrorDetail> {
    if security != FtpsSecurity::PlainFtp && !tls_cert_valid {
        return Err(ErrorDetail {
            code: ErrorCode::NetworkError,
            message: "FTPS TLS certificate validation failed; refusing plaintext downgrade".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    if baseline_size.is_some() && baseline_size != current_size {
        return Err(ErrorDetail {
            code: ErrorCode::ResourceChanged,
            message: "FTP remote SIZE changed; refusing to append to stale part file".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    if let (Some(m1), Some(m2)) = (baseline_mdtm, current_mdtm) {
        if m1 != m2 {
            return Err(ErrorDetail {
                code: ErrorCode::ResourceChanged,
                message: "FTP remote MDTM modification timestamp changed; refusing to splice".to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
    }
    let can_resume = caps.supports_rest && caps.supports_size && current_size.is_some() && baseline_mdtm == current_mdtm;
    Ok(FtpResumeCheck {
        remote_size: current_size,
        remote_mdtm: current_mdtm.map(|s| s.to_string()),
        can_resume_with_rest: can_resume,
    })
}

const FTP_IO_BUF_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct FtpTransferConfig {
    pub task_id: String,
    pub url: String,
    pub output_dir: PathBuf,
    pub file_name_hint: String,
    pub mode: FtpTransferMode,
    pub collision_policy: CollisionPolicy,
    pub expected_sha256: Option<String>,
    pub compute_sha256: bool,
    pub connect_timeout_secs: u64,
    pub io_timeout_secs: u64,
}

impl FtpTransferConfig {
    pub fn new(
        task_id: impl Into<String>,
        url: impl Into<String>,
        output_dir: PathBuf,
        file_name_hint: impl Into<String>,
    ) -> Self {
        Self {
            task_id: task_id.into(),
            url: url.into(),
            output_dir,
            file_name_hint: file_name_hint.into(),
            mode: FtpTransferMode::PassiveEpsv,
            collision_policy: CollisionPolicy::Rename,
            expected_sha256: None,
            compute_sha256: true,
            connect_timeout_secs: 15,
            io_timeout_secs: 30,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtpTransferResult {
    pub final_path: PathBuf,
    pub bytes_received: u64,
    pub total_bytes: Option<u64>,
    pub sha256: String,
    pub resumed_from_bytes: u64,
    pub security: FtpsSecurity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FtpCheckpointMeta {
    remote_size: Option<u64>,
    remote_mdtm: Option<String>,
    bytes_downloaded: u64,
}

enum FtpStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl FtpStream {
    async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf).await,
            Self::Tls(s) => s.read(buf).await,
        }
    }

    async fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.write_all(buf).await,
            Self::Tls(s) => s.write_all(buf).await,
        }
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.flush().await,
            Self::Tls(s) => s.flush().await,
        }
    }

    async fn shutdown(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.shutdown().await,
            Self::Tls(s) => s.shutdown().await,
        }
    }

    async fn upgrade_tls(self, host: &str, timeout_dur: Duration) -> Result<Self, ErrorDetail> {
        let tcp = match self {
            Self::Plain(tcp) => tcp,
            tls @ Self::Tls(_) => return Ok(tls),
        };
        let native = NativeTlsConnector::new().map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed to initialize FTPS TLS connector: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;
        let connector = TlsConnector::from(native);
        let tls_stream = tokio::time::timeout(timeout_dur, connector.connect(host, tcp))
            .await
            .map_err(|_| ErrorDetail {
                code: ErrorCode::NetworkError,
                message: format!("FTPS TLS handshake timed out for {}", host),
                retryable: true,
                retry_after_ms: Some(3_000),
            })?
            .map_err(|e| ErrorDetail {
                code: ErrorCode::AuthRequired,
                message: format!(
                    "FTPS TLS handshake failed (plaintext downgrade refused): {}",
                    e
                ),
                retryable: false,
                retry_after_ms: None,
            })?;
        Ok(Self::Tls(Box::new(tls_stream)))
    }
}

struct FtpControlConn {
    stream: FtpStream,
    buf: Vec<u8>,
    io_timeout: Duration,
    redacted_url: String,
}

impl FtpControlConn {
    fn new(stream: FtpStream, io_timeout: Duration, redacted_url: String) -> Self {
        Self {
            stream,
            buf: Vec::with_capacity(2048),
            io_timeout,
            redacted_url,
        }
    }

    async fn read_line(&mut self) -> Result<String, ErrorDetail> {
        let mut temp = [0u8; 4096];
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let mut line_bytes: Vec<u8> = self.buf.drain(..=pos).collect();
                while matches!(line_bytes.last(), Some(b'\n' | b'\r')) {
                    line_bytes.pop();
                }
                return Ok(String::from_utf8_lossy(&line_bytes).into_owned());
            }
            let n = tokio::time::timeout(self.io_timeout, self.stream.read(&mut temp))
                .await
                .map_err(|_| ErrorDetail {
                    code: ErrorCode::NetworkError,
                    message: "Timed out waiting for FTP control response".to_string(),
                    retryable: true,
                    retry_after_ms: Some(3_000),
                })?
                .map_err(|e| ErrorDetail {
                    code: ErrorCode::NetworkError,
                    message: format!("FTP control read failed: {}", e),
                    retryable: true,
                    retry_after_ms: Some(3_000),
                })?;
            if n == 0 {
                if !self.buf.is_empty() {
                    let mut line_bytes = std::mem::take(&mut self.buf);
                    while matches!(line_bytes.last(), Some(b'\n' | b'\r')) {
                        line_bytes.pop();
                    }
                    return Ok(String::from_utf8_lossy(&line_bytes).into_owned());
                }
                return Err(ErrorDetail {
                    code: ErrorCode::NetworkError,
                    message: "FTP control connection closed unexpectedly".to_string(),
                    retryable: true,
                    retry_after_ms: Some(3_000),
                });
            }
            self.buf.extend_from_slice(&temp[..n]);
        }
    }

    async fn read_response(&mut self) -> Result<(u16, Vec<String>), ErrorDetail> {
        let first = self.read_line().await?;
        let code_str: String = first.chars().take(3).collect();
        let code = code_str.parse::<u16>().map_err(|_| ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("Invalid FTP response line: {}", first),
            retryable: false,
            retry_after_ms: None,
        })?;
        let mut lines = vec![first.clone()];
        let is_multiline = first.as_bytes().get(3) == Some(&b'-');
        if is_multiline {
            let end_prefix = format!("{:03} ", code);
            for _ in 0..512 {
                let next = self.read_line().await?;
                let done = next.starts_with(&end_prefix) || next == format!("{:03}", code);
                lines.push(next);
                if done {
                    break;
                }
            }
        }
        Ok((code, lines))
    }

    async fn send_cmd<F>(
        &mut self,
        cmd: &str,
        logged_cmd: Option<&str>,
        on_dialogue: &F,
    ) -> Result<(u16, Vec<String>), ErrorDetail>
    where
        F: Fn(HttpDialogueRecord) + Send + Sync,
    {
        let display_cmd = logged_cmd.unwrap_or(cmd).to_string();
        let t0 = Instant::now();
        on_dialogue(HttpDialogueRecord {
            event: "ftp_command".to_string(),
            method: Some(display_cmd.clone()),
            url: self.redacted_url.clone(),
            segment_id: None,
            status_code: None,
            req_headers: BTreeMap::new(),
            resp_headers: BTreeMap::new(),
            latency_ms: None,
            bytes_transferred: None,
            error_code: None,
            hint_for_ai: None,
        });

        let wire = format!("{}\r\n", cmd);
        tokio::time::timeout(self.io_timeout, self.stream.write_all(wire.as_bytes()))
            .await
            .map_err(|_| ErrorDetail {
                code: ErrorCode::NetworkError,
                message: format!("Timed out sending FTP command '{}'", display_cmd),
                retryable: true,
                retry_after_ms: Some(3_000),
            })?
            .map_err(|e| ErrorDetail {
                code: ErrorCode::NetworkError,
                message: format!("Failed to send FTP command '{}': {}", display_cmd, e),
                retryable: true,
                retry_after_ms: Some(3_000),
            })?;
        let _ = self.stream.flush().await;

        let (code, lines) = self.read_response().await?;
        let latency_ms = t0.elapsed().as_millis() as u64;
        on_dialogue(HttpDialogueRecord {
            event: "ftp_response".to_string(),
            method: Some(display_cmd),
            url: self.redacted_url.clone(),
            segment_id: None,
            status_code: Some(code),
            req_headers: BTreeMap::new(),
            resp_headers: BTreeMap::new(),
            latency_ms: Some(latency_ms),
            bytes_transferred: None,
            error_code: if code >= 400 {
                Some(format!("FTP_{}", code))
            } else {
                None
            },
            hint_for_ai: Some(lines.join(" | ")),
        });
        Ok((code, lines))
    }

    async fn upgrade_tls(self, host: &str) -> Result<Self, ErrorDetail> {
        let timeout_dur = self.io_timeout;
        let redacted = self.redacted_url;
        let stream = self.stream.upgrade_tls(host, timeout_dur).await?;
        Ok(Self {
            stream,
            buf: Vec::with_capacity(2048),
            io_timeout: timeout_dur,
            redacted_url: redacted,
        })
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn sanitize_task_token(task_id: &str) -> String {
    let token: String = task_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(24)
        .collect();
    if token.is_empty() {
        "ftp_task".to_string()
    } else {
        token
    }
}

fn parse_feat_lines(lines: &[String]) -> FtpCapabilities {
    let mut caps = FtpCapabilities {
        supports_rest: false,
        supports_size: false,
        supports_mdtm: false,
        supports_epsv: false,
        supports_auth_tls: false,
        max_sessions_per_host: 1,
    };
    for line in lines {
        let upper = line.trim().to_ascii_uppercase();
        if upper.contains("REST STREAM") {
            caps.supports_rest = true;
        }
        if upper == "SIZE" || upper.ends_with(" SIZE") || upper.starts_with("SIZE ") {
            caps.supports_size = true;
        }
        if upper == "MDTM" || upper.ends_with(" MDTM") || upper.starts_with("MDTM ") {
            caps.supports_mdtm = true;
        }
        if upper == "EPSV" || upper.ends_with(" EPSV") || upper.starts_with("EPSV ") {
            caps.supports_epsv = true;
        }
        if upper.contains("AUTH TLS") {
            caps.supports_auth_tls = true;
        }
    }
    caps
}

fn parse_epsv_port(lines: &[String]) -> Option<u16> {
    let joined = lines.join(" ");
    let start = joined.find('(')?;
    let end = joined[start + 1..].find(')')? + start + 1;
    let inner = &joined[start + 1..end];
    let mut chars = inner.chars();
    let delim = chars.next()?;
    let parts: Vec<&str> = inner.split(delim).collect();
    // Format: <empty> <net-prt> <net-addr> <tcp-port> <empty> => e.g. |||12345|
    parts
        .iter()
        .rev()
        .find(|p| !p.trim().is_empty())
        .and_then(|p| p.trim().parse::<u16>().ok())
}

fn parse_pasv_port(lines: &[String]) -> Option<u16> {
    let joined = lines.join(" ");
    let start = joined.rfind('(')?;
    let end = joined[start + 1..].find(')')? + start + 1;
    let nums: Vec<u16> = joined[start + 1..end]
        .split(',')
        .filter_map(|s| s.trim().parse::<u16>().ok())
        .collect();
    if nums.len() != 6 || nums.iter().any(|&v| v > 255) {
        return None;
    }
    Some((nums[4] << 8) | nums[5])
}

fn parse_size_reply(lines: &[String]) -> Option<u64> {
    let first = lines.first()?;
    let rest = first.get(4..)?.trim();
    rest.parse::<u64>().ok()
}

fn parse_mdtm_reply(lines: &[String]) -> Option<String> {
    let first = lines.first()?;
    let rest = first.get(4..)?.trim();
    if rest.is_empty() {
        None
    } else {
        Some(rest.to_string())
    }
}

fn classify_ftp_error(code: u16, lines: &[String], context: &str) -> ErrorDetail {
    let msg = format!("{}: FTP {} ({})", context, code, lines.join(" | "));
    match code {
        530 | 532 | 534 | 535 | 430 => ErrorDetail {
            code: ErrorCode::AuthRequired,
            message: msg,
            retryable: false,
            retry_after_ms: None,
        },
        550 | 450 => ErrorDetail {
            code: ErrorCode::NotFound,
            message: msg,
            retryable: false,
            retry_after_ms: None,
        },
        421 | 425 | 426 | 451 => ErrorDetail {
            code: ErrorCode::NetworkError,
            message: msg,
            retryable: true,
            retry_after_ms: Some(3_000),
        },
        _ => ErrorDetail {
            code: ErrorCode::NetworkError,
            message: msg,
            retryable: code >= 400 && code < 500,
            retry_after_ms: None,
        },
    }
}

async fn open_passive_data_tcp<F>(
    ctrl: &mut FtpControlConn,
    host: &str,
    mode: FtpTransferMode,
    caps: &FtpCapabilities,
    connect_timeout: Duration,
    on_dialogue: &F,
) -> Result<TcpStream, ErrorDetail>
where
    F: Fn(HttpDialogueRecord) + Send + Sync,
{
    if mode == FtpTransferMode::ActivePort {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "FTP Active PORT mode is disabled; use PASV or EPSV".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }

    let try_epsv = mode == FtpTransferMode::PassiveEpsv || caps.supports_epsv;
    let mut data_port = None;

    if try_epsv && mode == FtpTransferMode::PassiveEpsv {
        let (code, lines) = ctrl.send_cmd("EPSV", None, on_dialogue).await?;
        if code == 229 {
            data_port = parse_epsv_port(&lines);
        } else if !matches!(code, 500 | 501 | 502 | 504 | 522) {
            return Err(classify_ftp_error(code, &lines, "EPSV failed"));
        }
    }

    let port = match data_port {
        Some(p) => p,
        None => {
            let (code, lines) = ctrl.send_cmd("PASV", None, on_dialogue).await?;
            if code != 227 {
                return Err(classify_ftp_error(code, &lines, "PASV failed"));
            }
            parse_pasv_port(&lines).ok_or_else(|| ErrorDetail {
                code: ErrorCode::NetworkError,
                message: format!("Malformed PASV response: {}", lines.join(" | ")),
                retryable: false,
                retry_after_ms: None,
            })?
        }
    };

    tokio::time::timeout(connect_timeout, TcpStream::connect((host, port)))
        .await
        .map_err(|_| ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("Timed out connecting FTP data port {}:{}", host, port),
            retryable: true,
            retry_after_ms: Some(3_000),
        })?
        .map_err(|e| ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("Failed to connect FTP data port {}:{}: {}", host, port, e),
            retryable: true,
            retry_after_ms: Some(3_000),
        })
}

fn save_ftp_meta(meta_path: &Path, meta: &FtpCheckpointMeta) -> Result<(), ErrorDetail> {
    let body = serde_json::to_string_pretty(meta).map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Failed to serialize FTP checkpoint metadata: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;
    let tmp = meta_path.with_extension("ftpmeta.tmp");
    fs::write(&tmp, body).map_err(|e| ErrorDetail {
        code: ErrorCode::DiskFull,
        message: format!("Failed to write FTP checkpoint metadata: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;
    fs::rename(&tmp, meta_path).map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Failed to commit FTP checkpoint metadata: {}", e),
        retryable: false,
        retry_after_ms: None,
    })
}

/// Executes an FTP/FTPS file transfer with strict FTPS non-downgrade, `FEAT` capability check,
/// `REST` breakpoint resume verified via `MDTM`/`SIZE`, `SharedRateLimiter` throttling, and SHA-256 commit.
pub async fn execute_ftp_download<P, F>(
    config: FtpTransferConfig,
    limiter: SharedRateLimiter,
    cancel_flag: Arc<AtomicBool>,
    on_progress: P,
    on_dialogue: F,
) -> Result<FtpTransferResult, ErrorDetail>
where
    P: Fn(TransferProgress) + Send + Sync + 'static,
    F: Fn(HttpDialogueRecord) + Send + Sync + 'static,
{
    if cancel_flag.load(Ordering::Acquire) {
        return Err(ErrorDetail {
            code: ErrorCode::Cancelled,
            message: "Download cancelled before launch".to_string(),
            retryable: true,
            retry_after_ms: None,
        });
    }

    let parsed = Url::parse(&config.url).map_err(|e| ErrorDetail {
        code: ErrorCode::InvalidRequest,
        message: format!("Invalid FTP URL: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "ftp" | "ftps") {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: format!("Unsupported scheme '{}' for FTP engine", scheme),
            retryable: false,
            retry_after_ms: None,
        });
    }

    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "FTP URL missing host".to_string(),
            retryable: false,
            retry_after_ms: None,
        })?
        .to_string();

    let security = if scheme == "ftp" {
        FtpsSecurity::PlainFtp
    } else if parsed.port().is_none() || parsed.port() == Some(990) {
        FtpsSecurity::ImplicitTls990
    } else {
        FtpsSecurity::ExplicitTlsAuthTls
    };

    let port = parsed.port().unwrap_or(match security {
        FtpsSecurity::ImplicitTls990 => 990,
        FtpsSecurity::PlainFtp | FtpsSecurity::ExplicitTlsAuthTls => 21,
    });

    let remote_path = percent_decode(parsed.path());
    if remote_path.trim().is_empty() || remote_path == "/" {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "FTP URL missing remote file path".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }

    let username = if parsed.username().is_empty() {
        "anonymous".to_string()
    } else {
        percent_decode(parsed.username())
    };
    let password = parsed
        .password()
        .map(percent_decode)
        .unwrap_or_else(|| "rushdrop@localhost".to_string());

    let redacted_url = redact_sensitive_url(&config.url);
    let url_fallback_name = remote_path
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("download.bin");
    let raw_hint = if config.file_name_hint.trim().is_empty() {
        url_fallback_name
    } else {
        config.file_name_hint.as_str()
    };
    let clean_name = sanitize_file_name(raw_hint)?;

    fs::create_dir_all(&config.output_dir).map_err(|e| ErrorDetail {
        code: ErrorCode::DiskFull,
        message: format!("Failed to create output directory: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;

    let connect_timeout = Duration::from_secs(config.connect_timeout_secs.max(1));
    let io_timeout = Duration::from_secs(config.io_timeout_secs.max(2));

    let raw_tcp = tokio::time::timeout(connect_timeout, TcpStream::connect((host.as_str(), port)))
        .await
        .map_err(|_| ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("FTP connection timed out for {}:{}", host, port),
            retryable: true,
            retry_after_ms: Some(3_000),
        })?
        .map_err(|e| ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("Failed to connect FTP server {}:{}: {}", host, port, e),
            retryable: true,
            retry_after_ms: Some(3_000),
        })?;

    let initial_stream = match security {
        FtpsSecurity::ImplicitTls990 => {
            FtpStream::Plain(raw_tcp).upgrade_tls(&host, connect_timeout).await?
        }
        FtpsSecurity::PlainFtp | FtpsSecurity::ExplicitTlsAuthTls => FtpStream::Plain(raw_tcp),
    };

    let mut ctrl = FtpControlConn::new(initial_stream, io_timeout, redacted_url.clone());
    let (banner_code, banner_lines) = ctrl.read_response().await?;
    on_dialogue(HttpDialogueRecord {
        event: "ftp_response".to_string(),
        method: Some("CONNECT".to_string()),
        url: redacted_url.clone(),
        segment_id: None,
        status_code: Some(banner_code),
        req_headers: BTreeMap::new(),
        resp_headers: BTreeMap::new(),
        latency_ms: None,
        bytes_transferred: None,
        error_code: if banner_code >= 400 {
            Some(format!("FTP_{}", banner_code))
        } else {
            None
        },
        hint_for_ai: Some(banner_lines.join(" | ")),
    });
    if banner_code != 220 {
        return Err(classify_ftp_error(banner_code, &banner_lines, "FTP banner rejected"));
    }

    if security == FtpsSecurity::ExplicitTlsAuthTls {
        let (auth_code, auth_lines) = ctrl.send_cmd("AUTH TLS", None, &on_dialogue).await?;
        if auth_code != 234 {
            return Err(ErrorDetail {
                code: ErrorCode::AuthRequired,
                message: format!(
                    "FTPS explicit AUTH TLS rejected with FTP {} ({}); plaintext downgrade refused",
                    auth_code,
                    auth_lines.join(" | ")
                ),
                retryable: false,
                retry_after_ms: None,
            });
        }
        ctrl = ctrl.upgrade_tls(&host).await?;
    }

    if security != FtpsSecurity::PlainFtp {
        let (pbsz_code, pbsz_lines) = ctrl.send_cmd("PBSZ 0", None, &on_dialogue).await?;
        if !(200..300).contains(&pbsz_code) {
            return Err(ErrorDetail {
                code: ErrorCode::AuthRequired,
                message: format!(
                    "FTPS PBSZ 0 rejected ({}); refusing unencrypted data channel",
                    pbsz_lines.join(" | ")
                ),
                retryable: false,
                retry_after_ms: None,
            });
        }
        let (prot_code, prot_lines) = ctrl.send_cmd("PROT P", None, &on_dialogue).await?;
        if !(200..300).contains(&prot_code) {
            return Err(ErrorDetail {
                code: ErrorCode::AuthRequired,
                message: format!(
                    "FTPS PROT P rejected ({}); refusing plaintext data channel downgrade",
                    prot_lines.join(" | ")
                ),
                retryable: false,
                retry_after_ms: None,
            });
        }
    }

    let (user_code, user_lines) = ctrl
        .send_cmd(&format!("USER {}", username), None, &on_dialogue)
        .await?;
    match user_code {
        230 => {}
        331 => {
            let (pass_code, pass_lines) = ctrl
                .send_cmd(
                    &format!("PASS {}", password),
                    Some("PASS REDACTED"),
                    &on_dialogue,
                )
                .await?;
            if pass_code != 230 {
                return Err(classify_ftp_error(pass_code, &pass_lines, "FTP login failed"));
            }
        }
        _ => return Err(classify_ftp_error(user_code, &user_lines, "FTP USER failed")),
    }

    let (feat_code, feat_lines) = ctrl.send_cmd("FEAT", None, &on_dialogue).await?;
    let mut caps = if feat_code == 211 {
        parse_feat_lines(&feat_lines)
    } else {
        FtpCapabilities {
            supports_rest: false,
            supports_size: false,
            supports_mdtm: false,
            supports_epsv: false,
            supports_auth_tls: security != FtpsSecurity::PlainFtp,
            max_sessions_per_host: 1,
        }
    };
    if security != FtpsSecurity::PlainFtp {
        caps.supports_auth_tls = true;
    }

    let (type_code, type_lines) = ctrl.send_cmd("TYPE I", None, &on_dialogue).await?;
    if !(200..300).contains(&type_code) {
        return Err(classify_ftp_error(type_code, &type_lines, "FTP TYPE I failed"));
    }

    let (size_code, size_lines) = ctrl
        .send_cmd(&format!("SIZE {}", remote_path), None, &on_dialogue)
        .await?;
    let remote_size = if size_code == 213 {
        caps.supports_size = true;
        parse_size_reply(&size_lines)
    } else {
        None
    };

    let (mdtm_code, mdtm_lines) = ctrl
        .send_cmd(&format!("MDTM {}", remote_path), None, &on_dialogue)
        .await?;
    let remote_mdtm = if mdtm_code == 213 {
        caps.supports_mdtm = true;
        parse_mdtm_reply(&mdtm_lines)
    } else {
        None
    };

    let stem = clean_name
        .rsplit_once('.')
        .map(|(s, _)| s)
        .filter(|s| !s.is_empty())
        .unwrap_or(&clean_name);
    let task_tok = sanitize_task_token(&config.task_id);
    let part_path = config
        .output_dir
        .join(format!("{}.{}.part", stem, task_tok));
    let meta_path = config
        .output_dir
        .join(format!("{}.{}.ftpmeta.json", stem, task_tok));

    let mut resume_offset = 0u64;
    if part_path.exists() {
        let existing_len = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
        if existing_len > 0 && meta_path.exists() {
            if let Ok(raw_meta) = fs::read_to_string(&meta_path) {
                if let Ok(saved) = serde_json::from_str::<FtpCheckpointMeta>(&raw_meta) {
                    let decision = evaluate_ftp_resume(
                        &caps,
                        security,
                        true,
                        saved.remote_size,
                        saved.remote_mdtm.as_deref(),
                        remote_size,
                        remote_mdtm.as_deref(),
                    );
                    match decision {
                        Ok(check) if check.can_resume_with_rest => {
                            if let Some(total) = remote_size {
                                if existing_len <= total {
                                    resume_offset = existing_len;
                                } else {
                                    let _ = fs::remove_file(&part_path);
                                }
                            }
                        }
                        Ok(_) | Err(_) => {
                            on_dialogue(HttpDialogueRecord {
                                event: "ftp_resume_reset".to_string(),
                                method: Some("REST".to_string()),
                                url: redacted_url.clone(),
                                segment_id: None,
                                status_code: None,
                                req_headers: BTreeMap::new(),
                                resp_headers: BTreeMap::new(),
                                latency_ms: None,
                                bytes_transferred: Some(existing_len),
                                error_code: Some("ResourceChanged".to_string()),
                                hint_for_ai: Some(
                                    "Remote MDTM/SIZE changed or REST unsupported; reset stale .part to 0"
                                        .to_string(),
                                ),
                            });
                            let _ = fs::remove_file(&part_path);
                            let _ = fs::remove_file(&meta_path);
                        }
                    }
                }
            }
        } else if existing_len > 0 {
            let _ = fs::remove_file(&part_path);
        }
    }

    if let (Some(total), true) = (remote_size, resume_offset > 0 && remote_size == Some(resume_offset)) {
        let do_hash = config.compute_sha256 || config.expected_sha256.is_some();
        let actual_sha = if do_hash {
            let hp = part_path.clone();
            tokio::task::spawn_blocking(move || stream_sha256_file(&hp))
                .await
                .map_err(|e| ErrorDetail {
                    code: ErrorCode::InternalError,
                    message: format!("FTP SHA-256 task panicked: {}", e),
                    retryable: false,
                    retry_after_ms: None,
                })??
        } else {
            String::new()
        };
        if let Some(ref exp) = config.expected_sha256 {
            if &actual_sha != exp {
                return Err(ErrorDetail {
                    code: ErrorCode::InternalError,
                    message: format!("SHA-256 mismatch: expected {}, got {}", exp, actual_sha),
                    retryable: false,
                    retry_after_ms: None,
                });
            }
        }
        let _ = ctrl.send_cmd("QUIT", None, &on_dialogue).await;
        let _ = fs::remove_file(&meta_path);
        let final_path =
            resolve_collision_safe_path(&config.output_dir, &clean_name, config.collision_policy);
        fs::rename(&part_path, &final_path).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed to commit completed FTP file: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;
        on_progress(TransferProgress {
            bytes_received: total,
            total_bytes: Some(total),
            speed_bps: 0,
            active_segments: 0,
        });
        return Ok(FtpTransferResult {
            final_path,
            bytes_received: total,
            total_bytes: Some(total),
            sha256: actual_sha,
            resumed_from_bytes: resume_offset,
            security,
        });
    }

    save_ftp_meta(
        &meta_path,
        &FtpCheckpointMeta {
            remote_size,
            remote_mdtm: remote_mdtm.clone(),
            bytes_downloaded: resume_offset,
        },
    )?;

    let data_tcp = open_passive_data_tcp(
        &mut ctrl,
        &host,
        config.mode,
        &caps,
        connect_timeout,
        &on_dialogue,
    )
    .await?;

    if resume_offset > 0 {
        let (rest_code, rest_lines) = ctrl
            .send_cmd(&format!("REST {}", resume_offset), None, &on_dialogue)
            .await?;
        if rest_code != 350 {
            drop(data_tcp);
            let _ = fs::remove_file(&part_path);
            let _ = save_ftp_meta(
                &meta_path,
                &FtpCheckpointMeta {
                    remote_size,
                    remote_mdtm: remote_mdtm.clone(),
                    bytes_downloaded: 0,
                },
            );
            return Err(classify_ftp_error(rest_code, &rest_lines, "FTP REST rejected"));
        }
    }

    let (retr_code, retr_lines) = ctrl
        .send_cmd(&format!("RETR {}", remote_path), None, &on_dialogue)
        .await?;
    if !matches!(retr_code, 125 | 150) {
        return Err(classify_ftp_error(retr_code, &retr_lines, "FTP RETR failed"));
    }

    let mut data_stream = if security != FtpsSecurity::PlainFtp {
        FtpStream::Plain(data_tcp)
            .upgrade_tls(&host, connect_timeout)
            .await?
    } else {
        FtpStream::Plain(data_tcp)
    };

    let mut file = if resume_offset > 0 {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&part_path)
            .map_err(|e| ErrorDetail {
                code: ErrorCode::DiskFull,
                message: format!("Failed to reopen FTP part file for resume: {}", e),
                retryable: false,
                retry_after_ms: None,
            })?;
        f.seek(SeekFrom::Start(resume_offset)).map_err(|e| ErrorDetail {
            code: ErrorCode::DiskFull,
            message: format!("Failed to seek FTP part file: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;
        f
    } else {
        File::create(&part_path).map_err(|e| ErrorDetail {
            code: ErrorCode::DiskFull,
            message: format!("Failed to create FTP part file: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?
    };

    let mut total_written = resume_offset;
    let started_at = Instant::now();
    let mut last_emit = started_at
        .checked_sub(Duration::from_millis(200))
        .unwrap_or(started_at);
    let mut read_buf = vec![0u8; FTP_IO_BUF_BYTES];

    loop {
        if cancel_flag.load(Ordering::Acquire) {
            let _ = file.flush();
            let _ = file.sync_all();
            let _ = save_ftp_meta(
                &meta_path,
                &FtpCheckpointMeta {
                    remote_size,
                    remote_mdtm: remote_mdtm.clone(),
                    bytes_downloaded: total_written,
                },
            );
            let _ = data_stream.shutdown().await;
            drop(data_stream);
            let _ = ctrl.send_cmd("QUIT", None, &on_dialogue).await;
            return Err(ErrorDetail {
                code: ErrorCode::Cancelled,
                message: "FTP download paused or cancelled".to_string(),
                retryable: true,
                retry_after_ms: None,
            });
        }

        let n = tokio::time::timeout(io_timeout, data_stream.read(&mut read_buf))
            .await
            .map_err(|_| ErrorDetail {
                code: ErrorCode::NetworkError,
                message: "Timed out reading FTP data stream".to_string(),
                retryable: true,
                retry_after_ms: Some(3_000),
            })?
            .map_err(|e| ErrorDetail {
                code: ErrorCode::NetworkError,
                message: format!("FTP data read failed: {}", e),
                retryable: true,
                retry_after_ms: Some(3_000),
            })?;
        if n == 0 {
            break;
        }

        let mut pos = 0usize;
        while pos < n {
            let granted = acquire_rate_budget(&limiter, n - pos, &cancel_flag).await?;
            file.write_all(&read_buf[pos..pos + granted]).map_err(|e| ErrorDetail {
                code: ErrorCode::DiskFull,
                message: format!("Failed to write FTP part file: {}", e),
                retryable: false,
                retry_after_ms: None,
            })?;
            pos += granted;
            total_written += granted as u64;
        }

        let now = Instant::now();
        if now.duration_since(last_emit) >= Duration::from_millis(100) {
            last_emit = now;
            let elapsed = started_at.elapsed().as_secs_f64().max(0.05);
            let session_bytes = total_written.saturating_sub(resume_offset);
            on_progress(TransferProgress {
                bytes_received: total_written,
                total_bytes: remote_size,
                speed_bps: ((session_bytes as f64) / elapsed) as u64,
                active_segments: 1,
            });
        }
    }

    let _ = data_stream.shutdown().await;
    drop(data_stream);
    file.sync_all().map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Failed to sync FTP part file: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;
    drop(file);

    let (done_code, done_lines) = ctrl.read_response().await?;
    on_dialogue(HttpDialogueRecord {
        event: "ftp_response".to_string(),
        method: Some("RETR_DONE".to_string()),
        url: redacted_url.clone(),
        segment_id: None,
        status_code: Some(done_code),
        req_headers: BTreeMap::new(),
        resp_headers: BTreeMap::new(),
        latency_ms: None,
        bytes_transferred: Some(total_written),
        error_code: if !matches!(done_code, 226 | 250) {
            Some(format!("FTP_{}", done_code))
        } else {
            None
        },
        hint_for_ai: Some(done_lines.join(" | ")),
    });
    if !matches!(done_code, 226 | 250) {
        let _ = save_ftp_meta(
            &meta_path,
            &FtpCheckpointMeta {
                remote_size,
                remote_mdtm,
                bytes_downloaded: total_written,
            },
        );
        return Err(classify_ftp_error(done_code, &done_lines, "FTP RETR completion failed"));
    }

    let _ = ctrl.send_cmd("QUIT", None, &on_dialogue).await;

    if let Some(expected) = remote_size {
        if total_written != expected {
            let _ = save_ftp_meta(
                &meta_path,
                &FtpCheckpointMeta {
                    remote_size,
                    remote_mdtm,
                    bytes_downloaded: total_written,
                },
            );
            return Err(ErrorDetail {
                code: ErrorCode::NetworkError,
                message: format!(
                    "FTP transfer incomplete: expected {} bytes, got {}",
                    expected, total_written
                ),
                retryable: true,
                retry_after_ms: Some(3_000),
            });
        }
    }

    let do_hash = config.compute_sha256 || config.expected_sha256.is_some();
    let actual_sha = if do_hash {
        let hp = part_path.clone();
        tokio::task::spawn_blocking(move || stream_sha256_file(&hp))
            .await
            .map_err(|e| ErrorDetail {
                code: ErrorCode::InternalError,
                message: format!("FTP SHA-256 task panicked: {}", e),
                retryable: false,
                retry_after_ms: None,
            })??
    } else {
        String::new()
    };
    if let Some(ref exp) = config.expected_sha256 {
        if &actual_sha != exp {
            return Err(ErrorDetail {
                code: ErrorCode::InternalError,
                message: format!("SHA-256 mismatch: expected {}, got {}", exp, actual_sha),
                retryable: false,
                retry_after_ms: None,
            });
        }
    }

    let _ = fs::remove_file(&meta_path);
    let final_path =
        resolve_collision_safe_path(&config.output_dir, &clean_name, config.collision_policy);
    fs::rename(&part_path, &final_path).map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Failed to commit FTP final file: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;

    on_progress(TransferProgress {
        bytes_received: total_written,
        total_bytes: remote_size.or(Some(total_written)),
        speed_bps: ((total_written.saturating_sub(resume_offset) as f64)
            / started_at.elapsed().as_secs_f64().max(0.05)) as u64,
        active_segments: 0,
    });

    Ok(FtpTransferResult {
        final_path,
        bytes_received: total_written,
        total_bytes: remote_size.or(Some(total_written)),
        sha256: actual_sha,
        resumed_from_bytes: resume_offset,
        security,
    })
}
