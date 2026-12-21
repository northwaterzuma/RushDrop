use base64::Engine;
use mdm_ipc::{ErrorCode, ErrorDetail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthScheme {
    Basic,
    Digest,
    Ntlm,
    Kerberos,
    Negotiate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthScopePolicy {
    pub allowed_origin_host: String,
    pub allowed_port: Option<u16>,
    pub require_https_for_basic: bool,
    pub allow_proxy_sso: bool,
}

/// Ensures Authorization / NTLM / Negotiate tokens and scoped cookies are stripped on cross-origin redirects.
pub fn should_forward_credentials_on_redirect(original_url: &str, redirect_target_url: &str) -> bool {
    let (Ok(orig), Ok(target)) = (Url::parse(original_url), Url::parse(redirect_target_url)) else {
        return false;
    };
    if orig.scheme() == "https" && target.scheme() != "https" {
        return false;
    }
    orig.host_str() == target.host_str() && orig.port_or_known_default() == target.port_or_known_default()
}

/// Evaluates server/proxy `WWW-Authenticate` or `Proxy-Authenticate` challenge.
pub fn select_auth_challenge(challenges: &[AuthScheme], is_windows_sspi_available: bool) -> Result<AuthScheme, ErrorDetail> {
    for &scheme in challenges {
        match scheme {
            AuthScheme::Negotiate | AuthScheme::Kerberos | AuthScheme::Ntlm => {
                if is_windows_sspi_available {
                    return Ok(scheme);
                }
            }
            AuthScheme::Digest | AuthScheme::Basic => return Ok(scheme),
        }
    }
    Err(ErrorDetail {
        code: ErrorCode::AuthRequired,
        message: "No supported authentication mechanism available in current OS environment".to_string(),
        retryable: false,
        retry_after_ms: None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthChallenge {
    pub scheme: AuthScheme,
    pub params: BTreeMap<String, String>,
}

fn percent_decode_component(input: &str) -> String {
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

/// Extracts `(username, password)` from `raw_url` if present and returns `(clean_url_without_userinfo, creds)`.
pub fn extract_url_credentials(raw_url: &str) -> (String, Option<(String, String)>) {
    let Ok(mut parsed) = Url::parse(raw_url) else {
        return (raw_url.to_string(), None);
    };
    let has_user = !parsed.username().is_empty();
    let has_pass = parsed.password().is_some();
    if !has_user && !has_pass {
        return (parsed.to_string(), None);
    }
    let user = percent_decode_component(parsed.username());
    let pass = parsed
        .password()
        .map(percent_decode_component)
        .unwrap_or_default();
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    (parsed.to_string(), Some((user, pass)))
}

fn parse_scheme_keyword(word: &str) -> Option<AuthScheme> {
    match word.to_ascii_lowercase().as_str() {
        "basic" => Some(AuthScheme::Basic),
        "digest" => Some(AuthScheme::Digest),
        "ntlm" => Some(AuthScheme::Ntlm),
        "kerberos" => Some(AuthScheme::Kerberos),
        "negotiate" => Some(AuthScheme::Negotiate),
        _ => None,
    }
}

fn split_top_level_commas(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0usize;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        if ch == '"' {
            in_quotes = true;
        } else if ch == ',' {
            parts.push(raw[start..idx].trim());
            start = idx + 1;
        }
    }
    let tail = raw[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn unquote_auth_param(val: &str) -> String {
    let trimmed = val.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        trimmed.to_string()
    }
}

fn parse_kv_param(segment: &str) -> Option<(String, String)> {
    let eq = segment.find('=')?;
    let key = segment[..eq].trim();
    if key.is_empty() || key.chars().any(char::is_whitespace) {
        return None;
    }
    let val = segment[eq + 1..].trim();
    Some((key.to_ascii_lowercase(), unquote_auth_param(val)))
}

/// Parses one or more `WWW-Authenticate` response header values into ordered challenges.
pub fn parse_www_authenticate_headers(values: &[&str]) -> Vec<AuthChallenge> {
    let mut challenges = Vec::new();
    for raw in values {
        for chunk in split_top_level_commas(raw) {
            if chunk.is_empty() {
                continue;
            }
            let first_word_end = chunk
                .find(|c: char| c.is_whitespace())
                .unwrap_or(chunk.len());
            let first_word = &chunk[..first_word_end];
            if let Some(scheme) = parse_scheme_keyword(first_word) {
                let mut params = BTreeMap::new();
                let rest = chunk[first_word_end..].trim();
                if !rest.is_empty() {
                    if let Some((k, v)) = parse_kv_param(rest) {
                        params.insert(k, v);
                    }
                }
                challenges.push(AuthChallenge { scheme, params });
            } else if let Some(last) = challenges.last_mut() {
                if let Some((k, v)) = parse_kv_param(chunk) {
                    last.params.insert(k, v);
                }
            }
        }
    }
    challenges
}

/// Formats an HTTP `Basic` `Authorization` header value.
pub fn build_basic_auth_header(username: &str, password: &str) -> String {
    let token = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", username, password));
    format!("Basic {}", token)
}

fn sha256_hex(input: &str) -> String {
    hex::encode(Sha256::digest(input.as_bytes()))
}

fn escape_quoted(input: &str) -> String {
    input.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Formats an RFC 7616 `SHA-256` / `SHA-256-sess` HTTP `Digest` `Authorization` header value.
pub fn build_digest_auth_header(
    method: &str,
    request_uri: &str,
    username: &str,
    password: &str,
    challenge: &AuthChallenge,
    nc: u32,
    cnonce: &str,
) -> Result<String, ErrorDetail> {
    if challenge.scheme != AuthScheme::Digest {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Expected Digest auth challenge".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }

    let realm = challenge
        .params
        .get("realm")
        .map(String::as_str)
        .unwrap_or("");
    let nonce = challenge
        .params
        .get("nonce")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ErrorDetail {
            code: ErrorCode::AuthRequired,
            message: "HTTP Digest challenge missing nonce".to_string(),
            retryable: false,
            retry_after_ms: None,
        })?;

    let algorithm_raw = challenge
        .params
        .get("algorithm")
        .map(String::as_str)
        .unwrap_or("MD5");
    let algorithm_upper = algorithm_raw.to_ascii_uppercase();
    if !matches!(algorithm_upper.as_str(), "SHA-256" | "SHA-256-SESS") {
        return Err(ErrorDetail {
            code: ErrorCode::AuthRequired,
            message: format!(
                "Unsupported HTTP Digest algorithm '{}' (only SHA-256/SHA-256-sess supported)",
                algorithm_raw
            ),
            retryable: false,
            retry_after_ms: None,
        });
    }

    let mut ha1 = sha256_hex(&format!("{}:{}:{}", username, realm, password));
    if algorithm_upper == "SHA-256-SESS" {
        ha1 = sha256_hex(&format!("{}:{}:{}", ha1, nonce, cnonce));
    }
    let ha2 = sha256_hex(&format!("{}:{}", method.to_ascii_uppercase(), request_uri));

    let qop_options: Vec<String> = challenge
        .params
        .get("qop")
        .map(|s| {
            s.split(',')
                .map(|part| part.trim().to_ascii_lowercase())
                .filter(|part| !part.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let use_qop_auth = qop_options.iter().any(|q| q == "auth");
    if !qop_options.is_empty() && !use_qop_auth {
        return Err(ErrorDetail {
            code: ErrorCode::AuthRequired,
            message: "Unsupported HTTP Digest qop (requires qop=auth)".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }

    let nc_hex = format!("{:08x}", nc);
    let response = if use_qop_auth {
        sha256_hex(&format!("{}:{}:{}:{}:auth:{}", ha1, nonce, nc_hex, cnonce, ha2))
    } else {
        sha256_hex(&format!("{}:{}:{}", ha1, nonce, ha2))
    };

    let mut header = format!(
        "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", algorithm={}, response=\"{}\"",
        escape_quoted(username),
        escape_quoted(realm),
        escape_quoted(nonce),
        escape_quoted(request_uri),
        algorithm_raw,
        response
    );
    if use_qop_auth {
        header.push_str(&format!(", qop=auth, nc={}, cnonce=\"{}\"", nc_hex, escape_quoted(cnonce)));
    }
    if let Some(opaque) = challenge.params.get("opaque") {
        header.push_str(&format!(", opaque=\"{}\"", escape_quoted(opaque)));
    }

    Ok(header)
}
