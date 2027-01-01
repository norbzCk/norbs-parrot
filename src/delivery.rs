//! Notification delivery for scheduled jobs: Telegram Bot API and SMTP email.
//! Credentials come from environment variables and are registered with the
//! redactor before any network call. Delivery failures are reported per
//! channel and never abort the job itself.

use crate::{config::{Config, JobConfig}, redact};
use base64::Engine as _;
use serde_json::json;
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};

const MAX_MESSAGE_BYTES: usize = 16_000;
const TELEGRAM_CHUNK_CHARS: usize = 3_500;
const HTTP_TIMEOUT_SECS: u64 = 15;
const SMTP_TIMEOUT_SECS: u64 = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryReport {
    pub channel: String,
    pub ok: bool,
    pub detail: String,
}

fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…[+{} bytes]", &text[..end], text.len() - end)
}

pub fn format_message(job_name: &str, result: &str, ok: bool) -> String {
    let status = if ok { "ok" } else { "failed" };
    let clean = redact::scrub_str(result.trim());
    let text = format!("[norbs-parrot] {job_name} ({status})\n{clean}");
    clip(&text, MAX_MESSAGE_BYTES)
}

pub fn split_telegram(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let end = (start + max_chars).min(chars.len());
        out.push(chars[start..end].iter().collect());
        start = end;
    }
    out
}

fn scrub_token(text: &str, token: &str) -> String {
    if token.is_empty() {
        return redact::scrub_str(text);
    }
    redact::scrub_str(&text.replace(token, "[redacted]"))
}

async fn send_telegram_chunks(
    api_base: &str,
    token: &str,
    chat_id: &str,
    text: &str,
) -> Result<usize, String> {
    if token.trim().is_empty() {
        return Err("Telegram bot token is empty".into());
    }
    if chat_id.trim().is_empty() {
        return Err("Telegram chat id is empty".into());
    }
    redact::register_secret(token);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
        .build()
        .map_err(|e| scrub_token(&e.without_url().to_string(), token))?;
    let url = format!("{}/bot{}/sendMessage", api_base.trim_end_matches('/'), token);
    let chunks = split_telegram(text, TELEGRAM_CHUNK_CHARS);
    for chunk in &chunks {
        let body = json!({
            "chat_id": chat_id,
            "text": chunk,
            "disable_web_page_preview": true
        });
        let resp = client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("telegram request failed: {}", scrub_token(&e.without_url().to_string(), token)))?;
        let status = resp.status();
        let response_body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "telegram API returned {}: {}",
                status.as_u16(),
                scrub_token(&clip(&response_body, 300), token)
            ));
        }
    }
    Ok(chunks.len())
}

/// Send text through the Telegram Bot API (used by delivery and the gateway).
pub async fn send_telegram(
    api_base: &str,
    token: &str,
    chat_id: &str,
    text: &str,
) -> Result<usize, String> {
    send_telegram_chunks(api_base, token, chat_id, text).await
}

fn env_value(env_name: &str, what: &str) -> Result<String, String> {
    let name = env_name.trim();
    if name.is_empty() {
        return Err(format!("{what} environment variable name is empty"));
    }
    let value = std::env::var(name).map_err(|_| format!("{what} env var {name} is not set"))?;
    if value.trim().is_empty() {
        return Err(format!("{what} env var {name} is empty"));
    }
    redact::register_secret(&value);
    Ok(value)
}

async fn send_telegram_cfg(cfg: &Config, text: &str) -> Result<usize, String> {
    let chat_id = cfg.delivery.telegram_chat_id.trim();
    if chat_id.is_empty() {
        return Err("[delivery] telegram_chat_id is not set".into());
    }
    let token = env_value(&cfg.delivery.telegram_bot_token_env, "Telegram bot token")?;
    send_telegram_chunks(&cfg.delivery.telegram_api_base, &token, chat_id, text).await
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SmtpUrl {
    tls: bool,
    host: String,
    port: u16,
    user: String,
    pass: String,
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
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_smtp_url(raw: &str) -> Result<SmtpUrl, String> {
    let url = url::Url::parse(raw.trim()).map_err(|e| format!("invalid SMTP URL: {e}"))?;
    let tls = match url.scheme() {
        "smtps" | "smtp+tls" => true,
        "smtp" => false,
        other => return Err(format!("unsupported SMTP scheme '{other}'; use smtp:// or smtps://")),
    };
    let host = url
        .host_str()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "SMTP URL is missing a host".to_string())?
        .to_string();
    if host.contains(['\r', '\n', ' ']) {
        return Err("SMTP host contains invalid characters".into());
    }
    let port = url.port().unwrap_or(if tls { 465 } else { 25 });
    if port == 0 {
        return Err("SMTP port must not be zero".into());
    }
    let user = percent_decode(url.username());
    let pass = percent_decode(url.password().unwrap_or(""));
    if user.contains(['\r', '\n']) || pass.contains(['\r', '\n']) {
        return Err("SMTP credentials contain invalid newlines".into());
    }
    Ok(SmtpUrl { tls, host, port, user, pass })
}

fn validate_header(name: &str, value: &str) -> Result<String, String> {
    let v = value.trim();
    if v.is_empty() {
        return Err(format!("{name} must not be empty"));
    }
    if v.contains(['\r', '\n']) {
        return Err(format!("{name} must be a single line"));
    }
    Ok(v.to_string())
}

fn build_email(from: &str, to: &str, subject: &str, body: &str) -> Result<String, String> {
    let from = validate_header("email_from", from)?;
    let to = validate_header("email_to", to)?;
    let subject = validate_header("subject", subject)?;
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n");
    let raw = format!(
        "From: {from}\r\nTo: {to}\r\nSubject: {subject}\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n{normalized}"
    );
    let stuffed = raw
        .split("\r\n")
        .map(|line| if line.starts_with('.') { format!(".{line}") } else { line.to_string() })
        .collect::<Vec<_>>()
        .join("\r\n");
    Ok(format!("{stuffed}\r\n"))
}

async fn read_smtp_reply<S: AsyncRead + Unpin>(stream: &mut S) -> Result<(u16, String), String> {
    let mut all = Vec::new();
    for _ in 0..100 {
        let mut line = Vec::new();
        loop {
            let mut b = [0u8; 1];
            let n = tokio::time::timeout(Duration::from_secs(SMTP_TIMEOUT_SECS), stream.read(&mut b))
                .await
                .map_err(|_| "SMTP timeout".to_string())?
                .map_err(|e| format!("SMTP read failed: {e}"))?;
            if n == 0 {
                return Err("SMTP server closed the connection".into());
            }
            if b[0] == b'\n' {
                break;
            }
            if b[0] != b'\r' {
                line.push(b[0]);
            }
            if line.len() > 4096 {
                return Err("SMTP response line too long".into());
            }
        }
        let line = String::from_utf8_lossy(&line).into_owned();
        let (code, rest) = if line.len() >= 3 {
            (line[..3].parse::<u16>().ok(), line[3..].trim_start_matches([' ', '-']).to_string())
        } else {
            (None, line.clone())
        };
        let Some(code) = code else {
            return Err(format!("malformed SMTP response: {}", clip(&line, 200)));
        };
        all.push(rest);
        if !line.starts_with(&format!("{code}-")) {
            return Ok((code, all.join("\n")));
        }
        if line.len() < 4 {
            return Ok((code, all.join("\n")));
        }
    }
    Err("too many SMTP response lines".into())
}

async fn smtp_write_line<S: AsyncWrite + Unpin>(stream: &mut S, line: &str) -> Result<(), String> {
    stream
        .write_all(line.as_bytes())
        .await
        .map_err(|e| format!("SMTP write failed: {e}"))?;
    stream
        .write_all(b"\r\n")
        .await
        .map_err(|e| format!("SMTP write failed: {e}"))?;
    stream.flush().await.map_err(|e| format!("SMTP flush failed: {e}"))
}

async fn smtp_cmd<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    line: &str,
    expected: &[u16],
) -> Result<String, String> {
    smtp_write_line(stream, line).await?;
    let (code, text) = read_smtp_reply(stream).await?;
    if !expected.contains(&code) {
        return Err(format!(
            "SMTP error {code} during '{}': {}",
            line.split_whitespace().next().unwrap_or("command"),
            redact::scrub_str(&clip(&text, 300))
        ));
    }
    Ok(text)
}

async fn smtp_ehlo<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S) -> Result<String, String> {
    smtp_cmd(stream, "EHLO localhost", &[250]).await
}

async fn smtp_auth_and_send<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    smtp: &SmtpUrl,
    from: &str,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<(), String> {
    if !smtp.user.is_empty() {
        let token = base64::engine::general_purpose::STANDARD
            .encode(format!("\0{}\0{}", smtp.user, smtp.pass));
        smtp_cmd(stream, &format!("AUTH PLAIN {token}"), &[235]).await?;
    }
    smtp_cmd(stream, &format!("MAIL FROM:<{from}>"), &[250]).await?;
    smtp_cmd(stream, &format!("RCPT TO:<{to}>"), &[250, 251]).await?;
    smtp_cmd(stream, "DATA", &[354]).await?;
    let data = build_email(from, to, subject, body)?;
    stream
        .write_all(data.as_bytes())
        .await
        .map_err(|e| format!("SMTP write failed: {e}"))?;
    stream
        .write_all(b".\r\n")
        .await
        .map_err(|e| format!("SMTP write failed: {e}"))?;
    stream.flush().await.map_err(|e| format!("SMTP flush failed: {e}"))?;
    let (code, text) = read_smtp_reply(stream).await?;
    if code != 250 {
        return Err(format!(
            "SMTP DATA rejected ({code}): {}",
            redact::scrub_str(&clip(&text, 300))
        ));
    }
    let _ = smtp_cmd(stream, "QUIT", &[221]).await;
    Ok(())
}

fn tls_connector() -> Result<tokio_rustls::TlsConnector, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("SMTP TLS config failed: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(tokio_rustls::TlsConnector::from(std::sync::Arc::new(config)))
}

async fn tls_wrap(
    tcp: TcpStream,
    host: &str,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    let connector = tls_connector()?;
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| format!("invalid SMTP TLS server name: {e}"))?;
    connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| format!("SMTP TLS handshake failed: {e}"))
}

pub async fn send_email_to(
    smtp_url: &str,
    from: &str,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<(), String> {
    validate_header("email_from", from)?;
    validate_header("email_to", to)?;
    validate_header("subject", subject)?;
    let smtp = parse_smtp_url(smtp_url)?;
    if !smtp.pass.is_empty() {
        redact::register_secret(&smtp.pass);
    }
    let tcp = tokio::time::timeout(
        Duration::from_secs(SMTP_TIMEOUT_SECS),
        TcpStream::connect((smtp.host.as_str(), smtp.port)),
    )
    .await
    .map_err(|_| "SMTP connection timed out".to_string())?
    .map_err(|e| format!("SMTP connection failed: {e}"))?;

    if smtp.tls {
        let mut stream = tls_wrap(tcp, &smtp.host).await?;
        let (code, text) = read_smtp_reply(&mut stream).await?;
        if code != 220 {
            return Err(format!("SMTP greeting error {code}: {}", redact::scrub_str(&clip(&text, 200))));
        }
        let _ = smtp_ehlo(&mut stream).await?;
        return smtp_auth_and_send(&mut stream, &smtp, from, to, subject, body).await;
    }

    let mut stream = tcp;
    let (code, text) = read_smtp_reply(&mut stream).await?;
    if code != 220 {
        return Err(format!("SMTP greeting error {code}: {}", redact::scrub_str(&clip(&text, 200))));
    }
    let ehlo = smtp_ehlo(&mut stream).await?;
    let supports_starttls = ehlo.to_ascii_uppercase().contains("STARTTLS");
    if supports_starttls {
        smtp_cmd(&mut stream, "STARTTLS", &[220]).await?;
        let mut tls = tls_wrap(stream, &smtp.host).await?;
        let _ = smtp_ehlo(&mut tls).await?;
        return smtp_auth_and_send(&mut tls, &smtp, from, to, subject, body).await;
    }
    if !smtp.user.is_empty() {
        return Err(
            "refusing to send SMTP credentials over plaintext; use smtps:// or a server supporting STARTTLS"
                .into(),
        );
    }
    smtp_auth_and_send(&mut stream, &smtp, from, to, subject, body).await
}

async fn send_email_cfg(cfg: &Config, subject: &str, body: &str) -> Result<(), String> {
    let from = validate_header("email_from", &cfg.delivery.email_from)?;
    let to = validate_header("email_to", &cfg.delivery.email_to)?;
    let smtp_url = env_value(&cfg.delivery.smtp_url_env, "SMTP URL")?;
    send_email_to(&smtp_url, &from, &to, subject, body).await
}

/// Deliver one finished scheduled job result to all configured channels.
/// Never panics or aborts the job; each channel gets its own report.
pub async fn deliver_job(
    cfg: &Config,
    job: &JobConfig,
    result: &str,
    ok: bool,
) -> Vec<DeliveryReport> {
    let message = format_message(&job.name, result, ok);
    let status = if ok { "ok" } else { "failed" };
    let subject = format!("[norbs-parrot] {}: {}", job.name, status);
    let mut reports = Vec::new();
    for raw in &job.deliver {
        let channel = raw.trim().to_ascii_lowercase();
        let outcome = match channel.as_str() {
            "telegram" => send_telegram_cfg(cfg, &message).await.map(|_| "sent".to_string()),
            "email" => send_email_cfg(cfg, &subject, &message).await.map(|_| "sent".to_string()),
            other => Err(format!("unknown delivery channel '{other}'")),
        };
        let report = match outcome {
            Ok(detail) => DeliveryReport { channel, ok: true, detail },
            Err(e) => DeliveryReport {
                channel,
                ok: false,
                detail: redact::scrub_str(&clip(&e, 400)),
            },
        };
        reports.push(report);
    }
    reports
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn message_formatting_and_chunking() {
        let msg = format_message("nightly", "line one\nline two", true);
        assert!(msg.contains("nightly (ok)"));
        assert!(msg.contains("line two"));
        let chunks = split_telegram("abcdefghij", 4);
        assert_eq!(chunks, vec!["abcd", "efgh", "ij"]);
        let unicode = split_telegram("ééééé", 2);
        assert_eq!(unicode, vec!["éé", "éé", "é"]);
    }

    #[test]
    fn smtp_url_parsing_and_dot_stuffing() {
        let u = parse_smtp_url("smtp://user:p%40ss@mail.example.com:587").unwrap();
        assert!(!u.tls);
        assert_eq!(u.host, "mail.example.com");
        assert_eq!(u.port, 587);
        assert_eq!(u.user, "user");
        assert_eq!(u.pass, "p@ss");
        let tls = parse_smtp_url("smtps://mail.example.com").unwrap();
        assert!(tls.tls);
        assert_eq!(tls.port, 465);
        assert!(parse_smtp_url("http://x").is_err());
        let mail = build_email("a@b.c", "d@e.f", "Hi", "hello\n.world").unwrap();
        assert!(mail.contains("\r\n..world"));
        assert!(build_email("a@b.c", "d@e.f", "Hi\r\nBcc: x", "body").is_err());
    }

    #[tokio::test]
    async fn sends_plain_smtp_email() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(b"220 mock ESMTP\r\n").await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            let mut data = String::new();
            let mut in_data = false;
            let mut captured = String::new();
            loop {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                loop {
                    if in_data {
                        let text = String::from_utf8_lossy(&buf).into_owned();
                        if let Some(pos) = text.find("\r\n.\r\n") {
                            data.push_str(&text[..pos]);
                            buf.drain(..pos + 5);
                            captured = data.clone();
                            data.clear();
                            in_data = false;
                            sock.write_all(b"250 queued\r\n").await.unwrap();
                        } else {
                            break;
                        }
                    } else if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
                        let line = String::from_utf8_lossy(&buf[..pos]).into_owned();
                        buf.drain(..pos + 2);
                        let resp: &[u8] = if line.starts_with("EHLO") {
                            b"250-mock\r\n250 AUTH PLAIN\r\n"
                        } else if line.starts_with("DATA") {
                            in_data = true;
                            b"354 go\r\n"
                        } else if line.starts_with("QUIT") {
                            b"221 bye\r\n"
                        } else {
                            b"250 ok\r\n"
                        };
                        sock.write_all(resp).await.unwrap();
                    } else {
                        break;
                    }
                }
            }
            data = captured;
            data
        });
        let url = format!("smtp://127.0.0.1:{}", addr.port());
        send_email_to(&url, "from@example.com", "to@example.com", "Test subject", "hello\n.dot line")
            .await
            .unwrap();
        let captured = server.await.unwrap();
        assert!(captured.contains("Subject: Test subject"), "{captured}");
        assert!(captured.contains("..dot line"), "{captured}");
    }

    #[tokio::test]
    async fn telegram_post_and_token_scrub() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .unwrap();
            req
        });
        let base = format!("http://127.0.0.1:{}", addr.port());
        let token = "telegram-secret-token-123";
        send_telegram(&base, token, "12345", "hello phone").await.unwrap();
        let req = server.await.unwrap();
        assert!(req.contains(&format!("/bot{token}/sendMessage")), "{req}");
        assert!(req.contains("\"chat_id\":\"12345\""), "{req}");
        assert!(req.contains("hello phone"), "{req}");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 11\r\nConnection: close\r\n\r\nbad token-1")
                .await
                .unwrap();
        });
        let err = send_telegram(
            &format!("http://127.0.0.1:{}", addr.port()),
            "telegram-secret-token-123",
            "12345",
            "x",
        )
        .await
        .unwrap_err();
        assert!(!err.contains("telegram-secret-token-123"), "{err}");
        server.await.unwrap();
    }
}
