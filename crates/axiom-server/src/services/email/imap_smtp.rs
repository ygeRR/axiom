use super::{
    build_rfc5322_message, parse_rfc5322_email, AccountRuntimeContext, DraftResult, EmailConnector,
    FlagSyncOp, OutboundPayload, RawEmail, RawEmailAttachment, SyncDeltaResult,
};
use crate::error::{AppError, AppResult};
use async_imap::types::{Flag, NameAttribute};
use async_trait::async_trait;
use axiom_shared::MailFolderDto;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::TcpStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TlsMode {
    Plain,
    ImplicitTls,
    StartTls,
}

#[derive(Debug, Clone)]
struct ImapConfig {
    host: String,
    port: u16,
    username: String,
    password: String,
    tls_mode: TlsMode,
}

#[derive(Debug, Clone)]
struct SmtpConfig {
    host: String,
    port: u16,
    username: String,
    password: String,
    tls_mode: TlsMode,
}

#[derive(Debug)]
enum MaybeTlsStream {
    Plain(TcpStream),
    #[cfg(not(windows))]
    Rustls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    #[cfg(windows)]
    NativeTls(tokio_native_tls::TlsStream<TcpStream>),
}

impl AsyncRead for MaybeTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(not(windows))]
            Self::Rustls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            #[cfg(windows)]
            Self::NativeTls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MaybeTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(not(windows))]
            Self::Rustls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            #[cfg(windows)]
            Self::NativeTls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            #[cfg(not(windows))]
            Self::Rustls(s) => Pin::new(s.as_mut()).poll_flush(cx),
            #[cfg(windows)]
            Self::NativeTls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(not(windows))]
            Self::Rustls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            #[cfg(windows)]
            Self::NativeTls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

#[cfg(not(windows))]
fn build_rustls_connector() -> AppResult<tokio_rustls::TlsConnector> {
    use std::sync::Arc;
    let mut root_store = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = root_store.add(cert);
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth();
    Ok(tokio_rustls::TlsConnector::from(Arc::new(config)))
}

async fn upgrade_tcp_to_tls(tcp: TcpStream, host: &str) -> AppResult<MaybeTlsStream> {
    #[cfg(not(windows))]
    {
        let connector = build_rustls_connector()?;
        let server_name = rustls_pki_types::ServerName::try_from(host.to_string())
            .map_err(|_| AppError::BadRequest(format!("Invalid TLS server hostname '{host}'")))?;
        let tls = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| AppError::BadRequest(format!("TLS handshake failed with {host}: {e}")))?;
        Ok(MaybeTlsStream::Rustls(Box::new(tls)))
    }
    #[cfg(windows)]
    {
        let native = native_tls::TlsConnector::new()
            .map_err(|e| AppError::Internal(format!("Failed initializing native TLS: {e}")))?;
        let connector = tokio_native_tls::TlsConnector::from(native);
        let tls = connector
            .connect(host, tcp)
            .await
            .map_err(|e| AppError::BadRequest(format!("TLS handshake failed with {host}: {e}")))?;
        Ok(MaybeTlsStream::NativeTls(tls))
    }
}

fn json_str(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|val| val.as_str()) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn json_u16(v: &Value, keys: &[&str]) -> Option<u16> {
    for k in keys {
        if let Some(val) = v.get(*k) {
            if let Some(n) = val.as_u64() {
                if let Ok(port) = u16::try_from(n) {
                    return Some(port);
                }
            }
            if let Some(s) = val.as_str() {
                if let Ok(port) = s.trim().parse::<u16>() {
                    return Some(port);
                }
            }
        }
    }
    None
}

fn json_bool(v: &Value, keys: &[&str]) -> Option<bool> {
    for k in keys {
        if let Some(val) = v.get(*k) {
            if let Some(b) = val.as_bool() {
                return Some(b);
            }
            if let Some(s) = val.as_str() {
                match s.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" => return Some(true),
                    "false" | "0" | "no" => return Some(false),
                    _ => {}
                }
            }
        }
    }
    None
}

pub struct ImapSmtpConnector {
    ctx: AccountRuntimeContext,
    imap: ImapConfig,
    smtp: Option<SmtpConfig>,
}

impl ImapSmtpConnector {
    pub fn new(ctx: AccountRuntimeContext) -> AppResult<Self> {
        let creds = &ctx.credentials_json;
        let host = json_str(creds, &["imapHost", "host", "server"])
            .ok_or_else(|| AppError::BadRequest("IMAP host is required".to_string()))?;
        let port = json_u16(creds, &["imapPort", "port"]).unwrap_or(993);
        let username = json_str(creds, &["imapUser", "username", "user"])
            .unwrap_or_else(|| ctx.email_address.clone());
        let password = json_str(creds, &["imapPass", "password", "pass"])
            .ok_or_else(|| AppError::BadRequest("IMAP password is required".to_string()))?;

        let explicit_tls = json_bool(creds, &["imapTls", "tls", "useTls", "secure"]);
        let explicit_starttls = json_bool(creds, &["imapStartTls", "startTls"]);
        let tls_mode = match (explicit_tls, explicit_starttls) {
            (Some(false), Some(true)) => TlsMode::StartTls,
            (Some(false), _) => TlsMode::Plain,
            (Some(true), _) => {
                if port == 143 {
                    TlsMode::StartTls
                } else {
                    TlsMode::ImplicitTls
                }
            }
            (None, Some(true)) => TlsMode::StartTls,
            (None, _) => {
                if port == 993 {
                    TlsMode::ImplicitTls
                } else {
                    TlsMode::Plain
                }
            }
        };

        let imap = ImapConfig {
            host: host.clone(),
            port,
            username: username.clone(),
            password: password.clone(),
            tls_mode,
        };

        let smtp = if let Some(smtp_val) = &ctx.smtp_config_json {
            let s_host = json_str(smtp_val, &["smtpHost", "host", "server"])
                .unwrap_or_else(|| host.clone());
            let s_port = json_u16(smtp_val, &["smtpPort", "port"]).unwrap_or(587);
            let s_user = json_str(smtp_val, &["smtpUser", "username", "user"])
                .unwrap_or_else(|| username.clone());
            let s_pass = json_str(smtp_val, &["smtpPass", "password", "pass"])
                .unwrap_or_else(|| password.clone());
            let s_tls = json_bool(smtp_val, &["smtpTls", "tls", "useTls", "secure"]);
            let s_starttls = json_bool(smtp_val, &["smtpStartTls", "startTls"]);
            let s_mode = match (s_tls, s_starttls) {
                (Some(false), Some(true)) => TlsMode::StartTls,
                (Some(false), _) => TlsMode::Plain,
                (Some(true), _) => {
                    if s_port == 465 {
                        TlsMode::ImplicitTls
                    } else {
                        TlsMode::StartTls
                    }
                }
                (None, Some(true)) => TlsMode::StartTls,
                (None, _) => {
                    if s_port == 465 {
                        TlsMode::ImplicitTls
                    } else if s_port == 587 {
                        TlsMode::StartTls
                    } else {
                        TlsMode::Plain
                    }
                }
            };
            Some(SmtpConfig {
                host: s_host,
                port: s_port,
                username: s_user,
                password: s_pass,
                tls_mode: s_mode,
            })
        } else if let Some(s_host) = json_str(creds, &["smtpHost"]) {
            let s_port = json_u16(creds, &["smtpPort"]).unwrap_or(587);
            let s_user = json_str(creds, &["smtpUser"]).unwrap_or_else(|| username.clone());
            let s_pass = json_str(creds, &["smtpPass"]).unwrap_or_else(|| password.clone());
            let s_tls = json_bool(creds, &["smtpTls", "tls", "useTls"]);
            let s_mode = match s_tls {
                Some(false) => TlsMode::Plain,
                Some(true) => {
                    if s_port == 465 {
                        TlsMode::ImplicitTls
                    } else {
                        TlsMode::StartTls
                    }
                }
                None => {
                    if s_port == 465 {
                        TlsMode::ImplicitTls
                    } else {
                        TlsMode::Plain
                    }
                }
            };
            Some(SmtpConfig {
                host: s_host,
                port: s_port,
                username: s_user,
                password: s_pass,
                tls_mode: s_mode,
            })
        } else {
            None
        };

        Ok(Self { ctx, imap, smtp })
    }

    async fn connect_imap(&self) -> AppResult<async_imap::Session<MaybeTlsStream>> {
        let addr = format!("{}:{}", self.imap.host, self.imap.port);
        let tcp = TcpStream::connect(&addr)
            .await
            .map_err(|e| AppError::BadRequest(format!("IMAP connection to {addr} failed: {e}")))?;

        let stream = match self.imap.tls_mode {
            TlsMode::Plain => MaybeTlsStream::Plain(tcp),
            TlsMode::ImplicitTls => upgrade_tcp_to_tls(tcp, &self.imap.host).await?,
            TlsMode::StartTls => {
                let mut reader = BufReader::new(tcp);
                let mut greeting = String::new();
                reader
                    .read_line(&mut greeting)
                    .await
                    .map_err(|e| AppError::BadRequest(format!("IMAP STARTTLS greeting failed: {e}")))?;
                let mut tcp_inner = reader.into_inner();
                tcp_inner
                    .write_all(b"A0 STARTTLS\r\n")
                    .await
                    .map_err(|e| AppError::BadRequest(format!("IMAP STARTTLS write failed: {e}")))?;
                tcp_inner
                    .flush()
                    .await
                    .map_err(|e| AppError::BadRequest(format!("IMAP STARTTLS flush failed: {e}")))?;
                let mut reader2 = BufReader::new(tcp_inner);
                let mut resp = String::new();
                reader2
                    .read_line(&mut resp)
                    .await
                    .map_err(|e| AppError::BadRequest(format!("IMAP STARTTLS response failed: {e}")))?;
                if !resp.to_ascii_uppercase().contains("OK") {
                    return Err(AppError::BadRequest(format!(
                        "IMAP STARTTLS rejected: {}",
                        resp.trim()
                    )));
                }
                let tcp_ready = reader2.into_inner();
                upgrade_tcp_to_tls(tcp_ready, &self.imap.host).await?
            }
        };

        let mut client = async_imap::Client::new(stream);
        // Consume server greeting unless STARTTLS already consumed the initial greeting
        if self.imap.tls_mode != TlsMode::StartTls {
            if let Some(res) = client.read_response().await {
                res.map_err(|e| {
                    AppError::BadRequest(format!("IMAP server greeting failed: {e}"))
                })?;
            }
        }

        let session = client
            .login(&self.imap.username, &self.imap.password)
            .await
            .map_err(|(e, _)| AppError::BadRequest(format!("IMAP authentication failed: {e}")))?;
        Ok(session)
    }

    async fn find_drafts_folder(
        &self,
        session: &mut async_imap::Session<MaybeTlsStream>,
    ) -> String {
        if let Ok(mut list_stream) = session.list(Some(""), Some("*")).await {
            let mut fallback = None;
            while let Some(item) = list_stream.next().await {
                if let Ok(name) = item {
                    let is_drafts_attr = name.attributes().iter().any(|a| {
                        matches!(a, NameAttribute::Extension(c) if c.eq_ignore_ascii_case("\\Drafts") || c.eq_ignore_ascii_case("Drafts"))
                    });
                    let n = name.name();
                    if is_drafts_attr {
                        return n.to_string();
                    }
                    if n.eq_ignore_ascii_case("Drafts") || n.eq_ignore_ascii_case("INBOX.Drafts") {
                        fallback = Some(n.to_string());
                    }
                }
            }
            if let Some(fb) = fallback {
                return fb;
            }
        }
        "Drafts".to_string()
    }
}

async fn read_smtp_response<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> AppResult<(u16, String)> {
    let mut full = String::new();
    let mut code = 0u16;
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| AppError::BadRequest(format!("SMTP read error: {e}")))?;
        if n == 0 {
            return Err(AppError::BadRequest("SMTP connection closed unexpectedly".to_string()));
        }
        full.push_str(&line);
        let bytes = line.as_bytes();
        if bytes.len() >= 3 {
            if let Ok(c) = std::str::from_utf8(&bytes[..3])
                .unwrap_or_default()
                .parse::<u16>()
            {
                code = c;
            }
        }
        if bytes.len() < 4 || bytes[3] != b'-' {
            break;
        }
    }
    Ok((code, full))
}

async fn send_smtp_via_config(
    cfg: &SmtpConfig,
    from_email: &str,
    msg: &OutboundPayload,
    raw_mime: &[u8],
) -> AppResult<()> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let tcp = TcpStream::connect(&addr)
        .await
        .map_err(|e| AppError::BadRequest(format!("SMTP connection to {addr} failed: {e}")))?;

    let stream = match cfg.tls_mode {
        TlsMode::ImplicitTls => upgrade_tcp_to_tls(tcp, &cfg.host).await?,
        TlsMode::Plain | TlsMode::StartTls => MaybeTlsStream::Plain(tcp),
    };

    let mut reader = BufReader::new(stream);
    let (code, resp) = read_smtp_response(&mut reader).await?;
    if code != 220 {
        return Err(AppError::BadRequest(format!("SMTP greeting error ({code}): {}", resp.trim())));
    }

    reader
        .get_mut()
        .write_all(b"EHLO axiom.local\r\n")
        .await
        .map_err(|e| AppError::BadRequest(format!("SMTP EHLO failed: {e}")))?;
    reader.get_mut().flush().await.ok();
    let (code, mut ehlo_resp) = read_smtp_response(&mut reader).await?;
    if code != 250 {
        return Err(AppError::BadRequest(format!("SMTP EHLO error ({code}): {}", ehlo_resp.trim())));
    }

    if cfg.tls_mode == TlsMode::StartTls {
        reader
            .get_mut()
            .write_all(b"STARTTLS\r\n")
            .await
            .map_err(|e| AppError::BadRequest(format!("SMTP STARTTLS failed: {e}")))?;
        reader.get_mut().flush().await.ok();
        let (code, st_resp) = read_smtp_response(&mut reader).await?;
        if code != 220 {
            return Err(AppError::BadRequest(format!(
                "SMTP STARTTLS rejected ({code}): {}",
                st_resp.trim()
            )));
        }
        let plain = match reader.into_inner() {
            MaybeTlsStream::Plain(t) => t,
            _ => unreachable!(),
        };
        let tls_stream = upgrade_tcp_to_tls(plain, &cfg.host).await?;
        reader = BufReader::new(tls_stream);
        reader
            .get_mut()
            .write_all(b"EHLO axiom.local\r\n")
            .await
            .map_err(|e| AppError::BadRequest(format!("SMTP post-TLS EHLO failed: {e}")))?;
        reader.get_mut().flush().await.ok();
        let (code2, ehlo2) = read_smtp_response(&mut reader).await?;
        if code2 != 250 {
            return Err(AppError::BadRequest(format!("SMTP EHLO error ({code2}): {}", ehlo2.trim())));
        }
        ehlo_resp = ehlo2;
    }

    if !cfg.username.is_empty() && !cfg.password.is_empty() {
        let ehlo_upper = ehlo_resp.to_ascii_uppercase();
        if ehlo_upper.contains("AUTH") || cfg.tls_mode != TlsMode::Plain {
            let mut plain_tok = Vec::new();
            plain_tok.push(0u8);
            plain_tok.extend_from_slice(cfg.username.as_bytes());
            plain_tok.push(0u8);
            plain_tok.extend_from_slice(cfg.password.as_bytes());
            let encoded = B64.encode(&plain_tok);
            let cmd = format!("AUTH PLAIN {encoded}\r\n");
            reader
                .get_mut()
                .write_all(cmd.as_bytes())
                .await
                .map_err(|e| AppError::BadRequest(format!("SMTP AUTH write failed: {e}")))?;
            reader.get_mut().flush().await.ok();
            let (auth_code, auth_resp) = read_smtp_response(&mut reader).await?;
            if auth_code == 504 || auth_code == 502 {
                // Fallback to AUTH LOGIN (fail-closed on every I/O and protocol challenge step; SYN-021)
                reader
                    .get_mut()
                    .write_all(b"AUTH LOGIN\r\n")
                    .await
                    .map_err(|e| AppError::BadRequest(format!("SMTP AUTH LOGIN write failed: {e}")))?;
                reader
                    .get_mut()
                    .flush()
                    .await
                    .map_err(|e| AppError::BadRequest(format!("SMTP AUTH LOGIN flush failed: {e}")))?;
                let (c1, r1) = read_smtp_response(&mut reader).await?;
                if c1 != 334 {
                    return Err(AppError::BadRequest(format!(
                        "SMTP AUTH LOGIN rejected ({c1}): {}",
                        r1.trim()
                    )));
                }
                let u_b64 = format!("{}\r\n", B64.encode(cfg.username.as_bytes()));
                reader
                    .get_mut()
                    .write_all(u_b64.as_bytes())
                    .await
                    .map_err(|e| AppError::BadRequest(format!("SMTP AUTH LOGIN username write failed: {e}")))?;
                reader
                    .get_mut()
                    .flush()
                    .await
                    .map_err(|e| AppError::BadRequest(format!("SMTP AUTH LOGIN username flush failed: {e}")))?;
                let (c2, r2) = read_smtp_response(&mut reader).await?;
                if c2 != 334 {
                    return Err(AppError::BadRequest(format!(
                        "SMTP AUTH LOGIN username challenge failed ({c2}): {}",
                        r2.trim()
                    )));
                }
                let p_b64 = format!("{}\r\n", B64.encode(cfg.password.as_bytes()));
                reader
                    .get_mut()
                    .write_all(p_b64.as_bytes())
                    .await
                    .map_err(|e| AppError::BadRequest(format!("SMTP AUTH LOGIN password write failed: {e}")))?;
                reader
                    .get_mut()
                    .flush()
                    .await
                    .map_err(|e| AppError::BadRequest(format!("SMTP AUTH LOGIN password flush failed: {e}")))?;
                let (c3, r3) = read_smtp_response(&mut reader).await?;
                if c3 != 235 {
                    return Err(AppError::BadRequest(format!(
                        "SMTP AUTH LOGIN failed ({c3}): {}",
                        r3.trim()
                    )));
                }
            } else if auth_code != 235 {
                return Err(AppError::BadRequest(format!(
                    "SMTP AUTH failed ({auth_code}): {}",
                    auth_resp.trim()
                )));
            }
        }
    }

    let mail_from = format!("MAIL FROM:<{}>\r\n", from_email.trim());
    reader
        .get_mut()
        .write_all(mail_from.as_bytes())
        .await
        .map_err(|e| AppError::BadRequest(format!("SMTP MAIL FROM failed: {e}")))?;
    reader.get_mut().flush().await.ok();
    let (code, resp) = read_smtp_response(&mut reader).await?;
    if code != 250 {
        return Err(AppError::BadRequest(format!("SMTP MAIL FROM rejected ({code}): {}", resp.trim())));
    }

    let mut seen = HashSet::new();
    for r in msg.to.iter().chain(msg.cc.iter()).chain(msg.bcc.iter()) {
        let addr = r.address.trim().to_ascii_lowercase();
        if addr.is_empty() || !seen.insert(addr.clone()) {
            continue;
        }
        let rcpt = format!("RCPT TO:<{}>\r\n", r.address.trim());
        reader
            .get_mut()
            .write_all(rcpt.as_bytes())
            .await
            .map_err(|e| AppError::BadRequest(format!("SMTP RCPT TO failed: {e}")))?;
        reader.get_mut().flush().await.ok();
        let (code, resp) = read_smtp_response(&mut reader).await?;
        if code != 250 && code != 251 {
            return Err(AppError::BadRequest(format!(
                "SMTP RCPT TO <{}> rejected ({code}): {}",
                r.address,
                resp.trim()
            )));
        }
    }

    reader
        .get_mut()
        .write_all(b"DATA\r\n")
        .await
        .map_err(|e| AppError::BadRequest(format!("SMTP DATA failed: {e}")))?;
    reader.get_mut().flush().await.ok();
    let (code, resp) = read_smtp_response(&mut reader).await?;
    if code != 354 {
        return Err(AppError::BadRequest(format!("SMTP DATA rejected ({code}): {}", resp.trim())));
    }

    // Dot-stuff SMTP body
    let text = String::from_utf8_lossy(raw_mime);
    let mut stuffed = String::with_capacity(text.len() + 64);
    for line in text.split('\n') {
        let clean = line.trim_end_matches('\r');
        if clean.starts_with('.') {
            stuffed.push('.');
        }
        stuffed.push_str(clean);
        stuffed.push_str("\r\n");
    }
    stuffed.push_str(".\r\n");

    reader
        .get_mut()
        .write_all(stuffed.as_bytes())
        .await
        .map_err(|e| AppError::BadRequest(format!("SMTP message body write failed: {e}")))?;
    reader.get_mut().flush().await.ok();
    let (code, resp) = read_smtp_response(&mut reader).await?;
    if code != 250 {
        return Err(AppError::BadRequest(format!("SMTP send failed ({code}): {}", resp.trim())));
    }

    let _ = reader.get_mut().write_all(b"QUIT\r\n").await;
    let _ = reader.get_mut().flush().await;
    Ok(())
}

fn parse_imap_provider_id(
    provider_message_id: &str,
    fallback_folder: &str,
) -> (String, Option<u32>, String) {
    if let Some((prefix, uid)) = provider_message_id.rsplit_once(':') {
        let (folder, uid_validity) = if let Some((folder_part, maybe_uv)) = prefix.rsplit_once(':') {
            if !maybe_uv.is_empty() && maybe_uv.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(uv) = maybe_uv.parse::<u32>() {
                    (folder_part, Some(uv))
                } else {
                    (prefix, None)
                }
            } else {
                (prefix, None)
            }
        } else {
            (prefix, None)
        };
        let resolved_folder = if folder.is_empty() {
            fallback_folder
        } else {
            folder
        };
        (resolved_folder.to_string(), uid_validity, uid.to_string())
    } else {
        (
            fallback_folder.to_string(),
            None,
            provider_message_id.to_string(),
        )
    }
}

#[async_trait]
impl EmailConnector for ImapSmtpConnector {
    async fn test_connection(&self) -> AppResult<()> {
        let mut session = self.connect_imap().await?;
        let _ = session.logout().await;
        if let Some(smtp) = &self.smtp {
            let addr = format!("{}:{}", smtp.host, smtp.port);
            let tcp = TcpStream::connect(&addr).await.map_err(|e| {
                AppError::BadRequest(format!("SMTP connection to {addr} failed: {e}"))
            })?;
            let stream = match smtp.tls_mode {
                TlsMode::ImplicitTls => upgrade_tcp_to_tls(tcp, &smtp.host).await?,
                TlsMode::Plain | TlsMode::StartTls => MaybeTlsStream::Plain(tcp),
            };
            let mut reader = BufReader::new(stream);
            let (code, resp) = read_smtp_response(&mut reader).await?;
            if code != 220 {
                return Err(AppError::BadRequest(format!(
                    "SMTP greeting failed ({code}): {}",
                    resp.trim()
                )));
            }
            let _ = reader.get_mut().write_all(b"QUIT\r\n").await;
        }
        Ok(())
    }

    async fn list_folders(&self) -> AppResult<Vec<MailFolderDto>> {
        let mut session = self.connect_imap().await?;
        let mut folders = Vec::new();
        {
            let mut list_stream = session
                .list(Some(""), Some("*"))
                .await
                .map_err(|e| AppError::BadRequest(format!("IMAP LIST failed: {e}")))?;
            while let Some(item) = list_stream.next().await {
                if let Ok(name) = item {
                    let no_select = name
                        .attributes()
                        .iter()
                        .any(|a| matches!(a, NameAttribute::NoSelect));
                    if no_select {
                        continue;
                    }
                    let n = name.name().to_string();
                    folders.push(MailFolderDto {
                        id: n.clone(),
                        name: n.clone(),
                        display_name: n,
                        total_count: None,
                        unread_count: None,
                        selectable: true,
                    });
                }
            }
        }
        let _ = session.logout().await;
        if folders.is_empty() {
            folders.push(MailFolderDto {
                id: "INBOX".to_string(),
                name: "INBOX".to_string(),
                display_name: "INBOX".to_string(),
                total_count: None,
                unread_count: None,
                selectable: true,
            });
        }
        Ok(folders)
    }

    async fn sync_delta(
        &self,
        cursor: &Value,
        initial_sync_days: u32,
        selected_folders: &[String],
    ) -> AppResult<SyncDeltaResult> {
        let mut session = self.connect_imap().await?;
        let folders_to_sync: Vec<String> = if selected_folders.is_empty() {
            vec!["INBOX".to_string()]
        } else {
            selected_folders.to_vec()
        };

        let mut new_folders_cursor = cursor
            .get("folders")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let mut all_emails: Vec<RawEmail> = Vec::new();

        for folder in &folders_to_sync {
            let mailbox = match session.select(folder).await {
                Ok(mb) => mb,
                Err(e) => {
                    tracing::warn!(folder = %folder, error = %e, "IMAP SELECT folder failed; skipping");
                    continue;
                }
            };

            let current_uv = mailbox.uid_validity.unwrap_or(1);
            let uid_next = mailbox.uid_next;

            let stored_folder = new_folders_cursor.get(folder);
            let stored_uv = stored_folder
                .and_then(|f| f.get("uidValidity"))
                .and_then(|v| v.as_u64())
                .map(|n| n as u32);
            let mut highest_uid = stored_folder
                .and_then(|f| f.get("highestUid"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;

            let seq_to_fetch: Option<String> = if stored_uv != Some(current_uv) {
                // Initial sync or UIDVALIDITY rotated: reset highest_uid to 0
                highest_uid = 0;
                if stored_uv.is_none() && initial_sync_days > 0 && initial_sync_days < 3650 {
                    let since_dt = Utc::now() - ChronoDuration::days(initial_sync_days as i64);
                    let since_str = since_dt.format("%d-%b-%Y").to_string();
                    match session.uid_search(format!("SINCE {since_str}")).await {
                        Ok(uids) if !uids.is_empty() => {
                            let mut sorted: Vec<u32> = uids.into_iter().collect();
                            sorted.sort_unstable();
                            Some(
                                sorted
                                    .into_iter()
                                    .map(|u| u.to_string())
                                    .collect::<Vec<_>>()
                                    .join(","),
                            )
                        }
                        Ok(_) => {
                            // No messages within initial_sync_days: seed highest_uid from UIDNEXT - 1
                            // (or max existing UID) so the next poll does not trigger `UID FETCH 1:*` (SYN-007).
                            if let Some(next_uid) = uid_next {
                                highest_uid = next_uid.saturating_sub(1);
                            } else if let Ok(all_uids) = session.uid_search("ALL").await {
                                highest_uid = all_uids.into_iter().max().unwrap_or(0);
                            }
                            None
                        }
                        Err(_) => Some("1:*".to_string()),
                    }
                } else {
                    Some("1:*".to_string())
                }
            } else {
                // Incremental delta sync
                if let Some(next_uid) = uid_next {
                    if next_uid <= highest_uid.saturating_add(1) {
                        None
                    } else {
                        Some(format!("{}:*", highest_uid.saturating_add(1)))
                    }
                } else {
                    Some(format!("{}:*", highest_uid.saturating_add(1)))
                }
            };

            if let Some(range) = seq_to_fetch {
                let mut max_fetched = highest_uid;
                let mut fetched_stream = session
                    .uid_fetch(&range, "(UID FLAGS RFC822)")
                    .await
                    .map_err(|e| {
                        AppError::BadRequest(format!("IMAP UID FETCH failed in {folder}: {e}"))
                    })?;

                while let Some(item) = fetched_stream.next().await {
                    let msg = match item {
                        Ok(m) => m,
                        Err(e) => {
                            tracing::warn!(folder = %folder, error = %e, "IMAP fetch item error");
                            continue;
                        }
                    };
                    let Some(uid) = msg.uid else {
                        continue;
                    };
                    if uid <= highest_uid {
                        continue;
                    }
                    let Some(raw_bytes) = msg.body() else {
                        continue;
                    };
                    let mut is_read = false;
                    let mut is_starred = false;
                    for flag in msg.flags() {
                        match flag {
                            Flag::Seen => is_read = true,
                            Flag::Flagged => is_starred = true,
                            _ => {}
                        }
                    }

                    let provider_msg_id = format!("{folder}:{current_uv}:{uid}");
                    match parse_rfc5322_email(
                        raw_bytes,
                        provider_msg_id,
                        folder,
                        &self.ctx.email_address,
                        is_read,
                        is_starred,
                    ) {
                        Ok(parsed) => {
                            if uid > max_fetched {
                                max_fetched = uid;
                            }
                            all_emails.push(parsed);
                        }
                        Err(e) => {
                            tracing::warn!(folder = %folder, uid = uid, error = %e, "Failed parsing IMAP message");
                        }
                    }
                }
                highest_uid = max_fetched;
            }

            new_folders_cursor.insert(
                folder.clone(),
                json!({
                    "uidValidity": current_uv,
                    "highestUid": highest_uid,
                }),
            );
        }

        let _ = session.logout().await;
        Ok(SyncDeltaResult {
            emails: all_emails,
            removed_provider_ids: Vec::new(),
            new_cursor: json!({ "folders": new_folders_cursor }),
        })
    }

    async fn fetch_attachment(
        &self,
        provider_message_id: &str,
        provider_attachment_id: &str,
    ) -> AppResult<RawEmailAttachment> {
        let (folder, parsed_uv, uid_str) = parse_imap_provider_id(provider_message_id, "INBOX");
        let mut session = self.connect_imap().await?;
        let mailbox = session
            .select(&folder)
            .await
            .map_err(|e| AppError::NotFound(format!("IMAP folder '{folder}' not found: {e}")))?;

        if let Some(uv) = parsed_uv {
            if mailbox.uid_validity != Some(uv) {
                let _ = session.logout().await;
                return Err(AppError::NotFound(
                    "IMAP UIDVALIDITY changed; remote message UID is stale".into(),
                ));
            }
        }

        let mut fetched_bytes: Option<Vec<u8>> = None;
        {
            let mut stream = session
                .uid_fetch(&uid_str, "RFC822")
                .await
                .map_err(|e| AppError::NotFound(format!("IMAP fetch attachment failed: {e}")))?;
            if let Some(Ok(msg)) = stream.next().await {
                if let Some(body) = msg.body() {
                    fetched_bytes = Some(body.to_vec());
                }
            }
        }
        let _ = session.logout().await;

        let raw = fetched_bytes
            .ok_or_else(|| AppError::NotFound("Message not found on IMAP server".to_string()))?;
        let parsed = parse_rfc5322_email(
            &raw,
            provider_message_id.to_string(),
            &folder,
            &self.ctx.email_address,
            false,
            false,
        )?;
        parsed
            .attachments
            .into_iter()
            .find(|a| {
                a.provider_attachment_id.as_deref() == Some(provider_attachment_id)
                    || a.filename == provider_attachment_id
            })
            .ok_or_else(|| AppError::NotFound("Attachment not found inside IMAP message".to_string()))
    }

    async fn send_message(&self, msg: &OutboundPayload) -> AppResult<Option<String>> {
        let smtp = self.smtp.as_ref().ok_or_else(|| {
            AppError::BadRequest("SMTP configuration is required to send emails".to_string())
        })?;
        let raw_mime = build_rfc5322_message(
            &self.ctx.email_address,
            &self.ctx.display_name,
            msg,
        )?;
        send_smtp_via_config(smtp, &self.ctx.email_address, msg, &raw_mime).await?;
        Ok(None)
    }

    async fn save_draft(&self, msg: &OutboundPayload) -> AppResult<DraftResult> {
        let raw_mime = build_rfc5322_message(
            &self.ctx.email_address,
            &self.ctx.display_name,
            msg,
        )?;
        let mut session = self.connect_imap().await?;
        let drafts_folder = self.find_drafts_folder(&mut session).await;
        if session
            .append(&drafts_folder, Some("(\\Draft)"), None, &raw_mime)
            .await
            .is_err()
        {
            let _ = session.create(&drafts_folder).await;
            session
                .append(&drafts_folder, Some("(\\Draft)"), None, &raw_mime)
                .await
                .map_err(|e| AppError::BadRequest(format!("IMAP APPEND draft failed: {e}")))?;
        }
        let _ = session.logout().await;
        Ok(DraftResult {
            provider_draft_id: None,
            folder_name: drafts_folder,
        })
    }

    async fn sync_flags(&self, op: &FlagSyncOp) -> AppResult<()> {
        let (folder_from_id, parsed_uv, uid) =
            parse_imap_provider_id(&op.provider_message_id, &op.folder_name);
        let folder = if op.folder_name.is_empty() {
            folder_from_id.as_str()
        } else {
            op.folder_name.as_str()
        };

        let mut session = self.connect_imap().await?;
        let mailbox = session
            .select(folder)
            .await
            .map_err(|e| AppError::BadRequest(format!("IMAP SELECT '{folder}' failed: {e}")))?;

        if let Some(uv) = parsed_uv {
            if mailbox.uid_validity != Some(uv) {
                tracing::warn!(
                    folder = %folder,
                    expected_uid_validity = uv,
                    actual_uid_validity = ?mailbox.uid_validity,
                    uid = %uid,
                    "IMAP UIDVALIDITY mismatch; skipping remote flag sync to avoid mutating wrong message"
                );
                let _ = session.logout().await;
                return Ok(());
            }
        }

        if let Some(read) = op.mark_read {
            let query = if read {
                "+FLAGS (\\Seen)"
            } else {
                "-FLAGS (\\Seen)"
            };
            let mut st = session
                .uid_store(&uid, query)
                .await
                .map_err(|e| AppError::BadRequest(format!("IMAP UID STORE \\Seen failed: {e}")))?;
            while st.next().await.is_some() {}
        }

        if let Some(starred) = op.mark_starred {
            let query = if starred {
                "+FLAGS (\\Flagged)"
            } else {
                "-FLAGS (\\Flagged)"
            };
            let mut st = session
                .uid_store(&uid, query)
                .await
                .map_err(|e| AppError::BadRequest(format!("IMAP UID STORE \\Flagged failed: {e}")))?;
            while st.next().await.is_some() {}
        }

        if op.archive {
            let moved = session.uid_mv(&uid, "Archive").await.is_ok();
            if !moved {
                let _ = session.create("Archive").await;
                if session.uid_mv(&uid, "Archive").await.is_err() {
                    session.uid_copy(&uid, "Archive").await.map_err(|e| {
                        AppError::BadRequest(format!("IMAP archive COPY failed: {e}"))
                    })?;
                    let mut st = session
                        .uid_store(&uid, "+FLAGS (\\Deleted)")
                        .await
                        .map_err(|e| {
                            AppError::BadRequest(format!("IMAP archive DELETE flag failed: {e}"))
                        })?;
                    while st.next().await.is_some() {}
                    drop(st);
                    let exp = session
                        .expunge()
                        .await
                        .map_err(|e| AppError::BadRequest(format!("IMAP EXPUNGE failed: {e}")))?;
                    tokio::pin!(exp);
                    while exp.next().await.is_some() {}
                }
            }
        }

        if op.trash {
            let moved = session.uid_mv(&uid, "Trash").await.is_ok();
            if !moved {
                let mut st = session
                    .uid_store(&uid, "+FLAGS (\\Deleted)")
                    .await
                    .map_err(|e| AppError::BadRequest(format!("IMAP trash flag failed: {e}")))?;
                while st.next().await.is_some() {}
                drop(st);
                let exp = session
                    .expunge()
                    .await
                    .map_err(|e| AppError::BadRequest(format!("IMAP EXPUNGE failed: {e}")))?;
                tokio::pin!(exp);
                while exp.next().await.is_some() {}
            }
        }

        let _ = session.logout().await;
        Ok(())
    }
}
