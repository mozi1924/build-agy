use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use argon2::Argon2;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, LOCATION, SET_COOKIE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use clap::ValueEnum;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha256;
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

pub const SESSION_COOKIE_NAME: &str = "agy_gw_session";
pub const BOOT_PASS_COOKIE_NAME: &str = "agy_boot_pass";
pub const DEFAULT_SESSION_TTL_SECS: u64 = 30 * 24 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AuthMode {
    Password,
    Header,
    None,
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn random_bytes_32() -> [u8; 32] {
    let mut buf = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut buf);
    buf
}

pub fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

pub fn hash_password(plain: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(plain.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("failed to hash password: {e}"))?
        .to_string();
    Ok(hash)
}

pub fn verify_password(plain: &str, phc_hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(phc_hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(plain.as_bytes(), &parsed)
        .is_ok()
}

fn sign_payload(secret: &[u8], payload: &str) -> Vec<u8> {
    let mut mac =
        HmacSha256::new_from_slice(secret).expect("HMAC-SHA256 accepts keys of any length");
    mac.update(payload.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

pub fn build_session_token(secret: &[u8], now_secs: u64, ttl_secs: u64) -> String {
    let exp = now_secs.saturating_add(ttl_secs);
    let nonce_hex = random_hex(16);
    let payload = format!("{exp}.{nonce_hex}");
    let sig = sign_payload(secret, &payload);
    format!("{payload}.{}", hex::encode(sig))
}

pub fn issue_session_cookie(secret: &[u8], ttl_secs: u64, secure: bool) -> String {
    let token = build_session_token(secret, now_unix_secs(), ttl_secs);
    let secure_attr = if secure { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={ttl_secs}{secure_attr}"
    )
}

pub fn clear_cookie(name: &str, secure: bool) -> String {
    let secure_attr = if secure { "; Secure" } else { "" };
    format!("{name}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{secure_attr}")
}

pub fn issue_boot_pass_cookie(secure: bool) -> String {
    let secure_attr = if secure { "; Secure" } else { "" };
    format!("{BOOT_PASS_COOKIE_NAME}=1; HttpOnly; SameSite=Lax; Path=/; Max-Age=15{secure_attr}")
}

pub fn get_cookie<'a>(cookie_header: Option<&'a str>, name: &str) -> Option<&'a str> {
    let header = cookie_header?;
    for part in header.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim() == name
        {
            return Some(v.trim());
        }
    }
    None
}

pub fn verify_session_token(token: &str, secret: &[u8], now_secs: u64) -> bool {
    let mut parts = token.split('.');
    let (Some(exp_str), Some(nonce_hex), Some(sig_hex), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let Ok(exp) = exp_str.parse::<u64>() else {
        return false;
    };
    if exp <= now_secs || nonce_hex.is_empty() {
        return false;
    }
    let Ok(provided_sig) = hex::decode(sig_hex) else {
        return false;
    };
    let payload = format!("{exp_str}.{nonce_hex}");
    let expected_sig = sign_payload(secret, &payload);
    if provided_sig.len() != expected_sig.len() {
        return false;
    }
    provided_sig.ct_eq(&expected_sig).into()
}

pub fn verify_session_cookie(cookie_header: Option<&str>, secret: &[u8], now_secs: u64) -> bool {
    let Some(token) = get_cookie(cookie_header, SESSION_COOKIE_NAME) else {
        return false;
    };
    verify_session_token(token, secret, now_secs)
}

pub fn strip_gateway_cookies(cookie_header: &str) -> Option<String> {
    let kept: Vec<&str> = cookie_header
        .split(';')
        .map(str::trim)
        .filter(|part| {
            if part.is_empty() {
                return false;
            }
            let name = part.split_once('=').map_or(*part, |(k, _)| k.trim());
            name != SESSION_COOKIE_NAME && name != BOOT_PASS_COOKIE_NAME
        })
        .collect();
    if kept.is_empty() {
        None
    } else {
        Some(kept.join("; "))
    }
}

pub fn sanitize_next_path(raw: Option<&str>) -> String {
    let Some(next) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "/".to_string();
    };
    if !next.starts_with('/') || next.starts_with("//") || next.contains('\\') {
        return "/".to_string();
    }
    if next.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return "/".to_string();
    }
    next.to_string()
}

pub fn percent_encode_query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn is_allowed_gateway_origin(
    origin: &str,
    host: Option<&str>,
    extra_origins: &[String],
) -> bool {
    let trimmed = origin.trim();
    if trimmed.is_empty() {
        return false;
    }
    if extra_origins
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(trimmed))
    {
        return true;
    }
    let Some(host_val) = host.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(rest) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    else {
        return false;
    };
    // Ensure origin has no path, query, fragment, or userinfo.
    if rest.contains(['/', '?', '#', '@']) {
        return false;
    }
    rest.eq_ignore_ascii_case(host_val)
}

pub fn render_login_page(next: &str, error: Option<&str>) -> String {
    let safe_next = escape_html(&sanitize_next_path(Some(next)));
    let error_html = match error {
        Some(msg) => format!(r#"<p class="error">{}</p>"#, escape_html(msg)),
        None => String::new(),
    };
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Antigravity Gateway</title>
  <style>
    :root {{ color-scheme: dark; }}
    * {{ box-sizing: border-box; }}
    body {{
      margin: 0;
      min-height: 100vh;
      display: grid;
      place-items: center;
      background: #0d1117;
      color: #e6edf3;
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
      padding: 24px;
    }}
    form {{
      width: 100%;
      max-width: 360px;
      background: #161b22;
      border: 1px solid #30363d;
      border-radius: 10px;
      padding: 28px;
      box-shadow: 0 12px 32px rgba(0, 0, 0, 0.35);
    }}
    h1 {{
      margin: 0 0 6px;
      font-size: 20px;
      font-weight: 600;
    }}
    .sub {{
      margin: 0 0 20px;
      font-size: 13px;
      color: #8b949e;
    }}
    label {{
      display: block;
      margin-bottom: 8px;
      font-size: 13px;
      color: #c9d1d9;
    }}
    input[type="password"] {{
      width: 100%;
      padding: 10px 12px;
      border-radius: 6px;
      border: 1px solid #30363d;
      background: #0d1117;
      color: #e6edf3;
      font-size: 14px;
      margin-bottom: 16px;
    }}
    input[type="password"]:focus {{
      outline: none;
      border-color: #58a6ff;
      box-shadow: 0 0 0 2px rgba(88, 166, 255, 0.25);
    }}
    button {{
      width: 100%;
      padding: 10px 14px;
      border: 0;
      border-radius: 6px;
      background: #238636;
      color: #fff;
      font-size: 14px;
      font-weight: 600;
      cursor: pointer;
    }}
    button:hover {{ background: #2ea043; }}
    .error {{
      margin: 0 0 14px;
      padding: 8px 10px;
      border-radius: 6px;
      background: rgba(248, 81, 73, 0.14);
      border: 1px solid rgba(248, 81, 73, 0.4);
      color: #ff7b72;
      font-size: 13px;
    }}
  </style>
</head>
<body>
  <form method="post" action="/_agy/login">
    <h1>Antigravity</h1>
    <p class="sub">Sign in to access the headless workspace.</p>
    {error_html}
    <input type="hidden" name="next" value="{safe_next}">
    <label for="password">Gateway Password</label>
    <input id="password" name="password" type="password" autocomplete="current-password" autofocus required>
    <button type="submit">Sign In</button>
  </form>
</body>
</html>
"#
    )
}

pub fn html_response(status: StatusCode, html: String) -> Response {
    let mut resp = (status, html).into_response();
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub fn redirect_response(location: &str, set_cookies: &[String]) -> Result<Response> {
    let mut resp = StatusCode::FOUND.into_response();
    let loc_val = HeaderValue::from_str(location).context("invalid redirect location header")?;
    resp.headers_mut().insert(LOCATION, loc_val);
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    for cookie in set_cookies {
        let val = HeaderValue::from_str(cookie).context("invalid Set-Cookie header value")?;
        resp.headers_mut().append(SET_COOKIE, val);
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_argon2_hash_and_verify() {
        let hash = hash_password("correct-horse-battery-staple").expect("hash should succeed");
        assert!(verify_password("correct-horse-battery-staple", &hash));
        assert!(!verify_password("wrong-password", &hash));
        assert!(!verify_password(
            "correct-horse-battery-staple",
            "not-a-valid-phc"
        ));
    }

    #[test]
    fn test_session_cookie_valid_expired_tampered() {
        let secret = [42u8; 32];
        let now = 1_700_000_000;
        let valid_tok = build_session_token(&secret, now, 3600);
        let header = format!("foo=bar; {SESSION_COOKIE_NAME}={valid_tok}; other=1");

        assert!(verify_session_cookie(Some(&header), &secret, now + 10));
        assert!(!verify_session_cookie(Some(&header), &secret, now + 3600));
        assert!(!verify_session_cookie(Some(&header), &[99u8; 32], now + 10));

        let tampered = format!("{SESSION_COOKIE_NAME}={valid_tok}00");
        assert!(!verify_session_cookie(Some(&tampered), &secret, now + 10));
        assert!(!verify_session_cookie(None, &secret, now + 10));
    }

    #[test]
    fn test_strip_gateway_cookies() {
        let raw = "agy_ui_session_42000=abc; agy_gw_session=secret; agy_boot_pass=1; theme=dark";
        assert_eq!(
            strip_gateway_cookies(raw).as_deref(),
            Some("agy_ui_session_42000=abc; theme=dark")
        );

        let only_gw = "agy_gw_session=secret; agy_boot_pass=1";
        assert_eq!(strip_gateway_cookies(only_gw), None);
    }

    #[test]
    fn test_sanitize_next_path() {
        assert_eq!(sanitize_next_path(None), "/");
        assert_eq!(sanitize_next_path(Some("")), "/");
        assert_eq!(sanitize_next_path(Some("/workspace?a=1")), "/workspace?a=1");
        assert_eq!(sanitize_next_path(Some("//evil.com/phish")), "/");
        assert_eq!(sanitize_next_path(Some("https://evil.com")), "/");
        assert_eq!(sanitize_next_path(Some("/foo\\bar")), "/");
        assert_eq!(sanitize_next_path(Some("/bad\r\nheader")), "/");
    }

    #[test]
    fn test_gateway_origin_check() {
        let extras = vec!["https://agy.example.com".to_string()];
        assert!(is_allowed_gateway_origin(
            "http://127.0.0.1:8787",
            Some("127.0.0.1:8787"),
            &extras
        ));
        assert!(is_allowed_gateway_origin(
            "https://127.0.0.1:8787",
            Some("127.0.0.1:8787"),
            &extras
        ));
        assert!(is_allowed_gateway_origin(
            "https://agy.example.com",
            Some("127.0.0.1:8787"),
            &extras
        ));
        assert!(!is_allowed_gateway_origin(
            "https://evil.example.com",
            Some("127.0.0.1:8787"),
            &extras
        ));
        assert!(!is_allowed_gateway_origin(
            "http://127.0.0.1:8787/extra",
            Some("127.0.0.1:8787"),
            &extras
        ));
        assert!(!is_allowed_gateway_origin(
            "http://user@127.0.0.1:8787",
            Some("127.0.0.1:8787"),
            &extras
        ));
    }
}
