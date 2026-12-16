use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

const TEST_CERT_PEM: &[u8] = b"-----BEGIN CERTIFICATE-----\n\
MIIDKDCCAhCgAwIBAgIUIN0k3WChJ5erTCWCZcQ7nCQzvgYwDQYJKoZIhvcNAQEL\n\
BQAwFDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTIwNTEzMTEwOFoYDzIwOTUw\n\
NTE3MTMxMTA4WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwggEiMA0GCSqGSIb3DQEB\n\
AQUAA4IBDwAwggEKAoIBAQDNNHPKNrQb9lU1JlFtTS6UmlkmLx4WOSb+SFg66noY\n\
ffAVLvW+zlB72agXZ36EhN6TmlGwzx0ot3EEVU6g6YPo/BeTz/zlTJg861jnNkzH\n\
KbPQPvfD70xj5gYiKJefcwVjymgOTA8fLjvshfy/hWYh19M2YYiv91gbtMX2jK/5\n\
5I/mt+6mQmkc6N8SxCNs6NSBeIV7pj8aCq/mXAu/fN3pKwLltslQkLir0d8zt6Mx\n\
/hT0v+Xdf3eXfkR22FFA5HaKd8vG9Lo1lOunbRLSpjK8gOUhPKoUvGaY7RzWEP4Z\n\
xuoBS1RfI6GBdHEdv1EeMEiwxDEr0GCHVXCk70+Os0dDAgMBAAGjcDBuMB0GA1Ud\n\
DgQWBBS3TS4IRD//uqjJBD33rT+nYKLdvDAaBgNVHREEEzARgglsb2NhbGhvc3SH\n\
BH8AAAEwDAYDVR0TAQH/BAIwADAOBgNVHQ8BAf8EBAMCBaAwEwYDVR0lBAwwCgYI\n\
KwYBBQUHAwEwDQYJKoZIhvcNAQELBQADggEBAJs3bWJQqAlIzxLhzhBkhqGvqRk9\n\
L5SikGLE44fYuBasnGtv21gb4Uqmp4UZWAb1cqMw+VftVQPJUXjkT2E5C5BIOxpq\n\
GVqnZrLn9zWT6P/GY3fbG6pP6NjuXt+8rOMzW5/4Qc6NBjj4rXR+HwUZDrYAA9Jg\n\
lkXDI8JLJmyIC9QDXO0i7XG6LluanW2MEuRTrNFWQdzCWg4p1PD6LhqTOZfkpT2g\n\
7qU7Ll38Jy6yNPSFUQ/kjO0AKw1+C3/vU//9GjckeFkWhFerxBmQIFkry92tfXGH\n\
U1M08ZFv7rpHTYZQSJL9tdGdqQ90GWslPSH7dkw7m6NBVcIiIHc63Mih1Ms=\n\
-----END CERTIFICATE-----\n";

const TEST_KEY_PEM: &[u8] = b"-----BEGIN PRIVATE KEY-----\n\
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDNNHPKNrQb9lU1\n\
JlFtTS6UmlkmLx4WOSb+SFg66noYffAVLvW+zlB72agXZ36EhN6TmlGwzx0ot3EE\n\
VU6g6YPo/BeTz/zlTJg861jnNkzHKbPQPvfD70xj5gYiKJefcwVjymgOTA8fLjvs\n\
hfy/hWYh19M2YYiv91gbtMX2jK/55I/mt+6mQmkc6N8SxCNs6NSBeIV7pj8aCq/m\n\
XAu/fN3pKwLltslQkLir0d8zt6Mx/hT0v+Xdf3eXfkR22FFA5HaKd8vG9Lo1lOun\n\
bRLSpjK8gOUhPKoUvGaY7RzWEP4ZxuoBS1RfI6GBdHEdv1EeMEiwxDEr0GCHVXCk\n\
70+Os0dDAgMBAAECggEAYHK91ZZekyH1rJSFAx2avifJrQPKXWGhbTTtm0tn9akD\n\
tcErqfHorD2CHvX65ihZQQDwUm0WZHPL/+Bko4b+A/ywzD2evNuCVme7knjYH2f/\n\
Zuqho4sO2Ylc6qMvmLcEGoIg5E9lcB9X9PSI9i+p8FAzqsSu7R4RYHxX62j2sTmf\n\
jB8xnxBjtPByfi8hnueMof7ZRdy5UZtikvT0tCPYSHoahHcwUa4n3CRT5o5F+1Nz\n\
0qiSbLTtYFYGVHsK0jZoGng5QD2icxYp3OBsIWQXFfB7p79MDEG1if3fQjzFymA6\n\
MwSpOUSLzOhzdZ3tTpxfAOj3sgBzymZtKBQBN7vjUQKBgQDyPtZ+prePfIjY6RdL\n\
WiIfxnpttoTgPLezZhIyQQRL/ROPQ2d5qYRhaIKXy25q2hUKVAMEG7CCR+D1SX/4\n\
8/wQ5F/v5Ven4r38SkL4A5cBd4CiZ+bSTcdfaqMT/rjPB01P4lv/lNsRb0R/xIvy\n\
pwCc3s4o9kxX92aIFMRrupB+GQKBgQDY2zXz9Mm7bAgqiuYh7owzhEUMhP7N2oR+\n\
I8JRj3yyboTyk/WY1LZpAzKwbLKY+jF4NtZaoM+yfUVoa9+AkqR6Wiuso265cOlc\n\
U9h5p3TH2qZ5KIbnWN+N75aopFC+0v8R6Wwb1hhZzjgElEmtEL2dqhXw2PCM4YcT\n\
dbAPnu/juwKBgQCeCTaf653HIySX9gD3bLbkafTHDJLFQ3dIt2dZl6b4+ALBrOSd\n\
r2Sos6i25MWFOf8N/N722CWf6Mqu2yN8w5eHYaXg+IrmAPuW0s+7w4PJNjAaQ5SH\n\
UKyn6Aa57aydi5L5caA5LeB5EFDs1cnDJQY2UPjIKl6F6OXgE0RNT6oiSQKBgQCz\n\
Ns5q04UYOBqzleDEcBE7zfcGdq7hTtKqMEE6CDwEdiO3GaIhcMFjHbp5ZQtgM3xI\n\
ngEeGsIq/y4qMuQdrJLzbqujW9l4taCVpdFEEKkJNWDYxi5e6OqvsS4wJsN4QIV9\n\
twuaIaA0L6HJ3wbYWPprXxIM3ixGMWfhJCShdDdKWwKBgGOB+h8YF1HahLv3Sifm\n\
8gz6SVMkCpQYrVsQaog8b3vKctAui6L+bTjWXN0iIPHvqrUWfU4c3nNw9hwF5L0+\n\
haYag8qG7gxoLpj1Yq435numugAqKG6sEL0383bvRHEKddEqed4AU2BADwjsJbdK\n\
qYI20D553qtE5emhJcQBlc56\n\
-----END PRIVATE KEY-----\n";

#[derive(Debug, Clone)]
pub struct MockImapMessage {
    pub uid: u32,
    pub flags: BTreeSet<String>,
    pub internal_date: String,
    pub raw_rfc5322: Vec<u8>,
    pub fetch_count: usize,
}

#[derive(Debug, Clone)]
pub struct CapturedSmtpMessage {
    pub auth_user: Option<String>,
    pub mail_from: String,
    pub rcpt_to: Vec<String>,
    pub raw_bytes: Vec<u8>,
    pub raw_text: String,
}

#[derive(Debug, Clone)]
struct FolderState {
    name: String,
    uid_validity: u32,
    next_uid: u32,
    messages: Vec<MockImapMessage>,
}

impl FolderState {
    fn new(name: &str, uid_validity: u32) -> Self {
        Self {
            name: name.to_string(),
            uid_validity,
            next_uid: 1,
            messages: Vec::new(),
        }
    }
}

struct MockImapSmtpState {
    folders: BTreeMap<String, FolderState>,
    expected_credentials: Option<(String, String)>,
    smtp_error: Option<(u16, String)>,
    imap_next_error: Option<String>,
    recorded_imap_commands: Vec<String>,
    captured_smtp: Vec<CapturedSmtpMessage>,
}

impl Default for MockImapSmtpState {
    fn default() -> Self {
        let mut folders = BTreeMap::new();
        for name in ["INBOX", "Sent", "Drafts", "Archive"] {
            folders.insert(name.to_string(), FolderState::new(name, 1));
        }
        Self {
            folders,
            expected_credentials: None,
            smtp_error: None,
            imap_next_error: None,
            recorded_imap_commands: Vec::new(),
            captured_smtp: Vec::new(),
        }
    }
}

impl MockImapSmtpState {
    fn resolve_folder_key(&self, folder: &str) -> Option<String> {
        if self.folders.contains_key(folder) {
            return Some(folder.to_string());
        }
        let lower = folder.to_ascii_lowercase();
        self.folders
            .keys()
            .find(|k| k.to_ascii_lowercase() == lower)
            .cloned()
    }

    fn get_or_create_folder_mut(&mut self, folder: &str) -> &mut FolderState {
        if let Some(key) = self.resolve_folder_key(folder) {
            return self.folders.get_mut(&key).expect("folder key");
        }
        let key = folder.to_string();
        self.folders
            .insert(key.clone(), FolderState::new(&key, 1));
        self.folders.get_mut(&key).expect("inserted folder")
    }
}

pub struct MockImapSmtpServer {
    imap_addr: SocketAddr,
    smtp_addr: SocketAddr,
    tls_enabled: bool,
    state: Arc<Mutex<MockImapSmtpState>>,
    shutdown_tx: Option<watch::Sender<bool>>,
    tasks: Vec<JoinHandle<()>>,
}

impl MockImapSmtpServer {
    /// Starts plaintext loopback IMAP4rev1 + SMTP listeners on `127.0.0.1:0`.
    pub async fn start() -> anyhow::Result<Self> {
        Self::start_internal(false).await
    }

    /// Starts implicit-TLS (`tokio-rustls`) IMAP + SMTP listeners on `127.0.0.1:0` with embedded localhost PEM.
    pub async fn start_with_tls() -> anyhow::Result<Self> {
        Self::start_internal(true).await
    }

    async fn start_internal(tls_enabled: bool) -> anyhow::Result<Self> {
        crate::init_crypto();
        let tls_acceptor = if tls_enabled {
            let cert = CertificateDer::from_pem_slice(TEST_CERT_PEM)?;
            let key = PrivateKeyDer::from_pem_slice(TEST_KEY_PEM)?;
            let config = rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![cert], key)?;
            Some(TlsAcceptor::from(Arc::new(config)))
        } else {
            None
        };

        let imap_listener = TcpListener::bind("127.0.0.1:0").await?;
        let smtp_listener = TcpListener::bind("127.0.0.1:0").await?;
        let imap_addr = imap_listener.local_addr()?;
        let smtp_addr = smtp_listener.local_addr()?;

        let state = Arc::new(Mutex::new(MockImapSmtpState::default()));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let imap_task = {
            let state = Arc::clone(&state);
            let mut rx = shutdown_rx.clone();
            let acceptor = tls_acceptor.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        changed = rx.changed() => {
                            if changed.is_err() || *rx.borrow() {
                                break;
                            }
                        }
                        accept_res = imap_listener.accept() => {
                            let Ok((stream, _)) = accept_res else { break; };
                            let st = Arc::clone(&state);
                            let acc = acceptor.clone();
                            tokio::spawn(async move {
                                if let Some(acc) = acc {
                                    if let Ok(tls_stream) = acc.accept(stream).await {
                                        let _ = handle_imap_conn(tls_stream, st).await;
                                    }
                                } else {
                                    let _ = handle_imap_conn(stream, st).await;
                                }
                            });
                        }
                    }
                }
            })
        };

        let smtp_task = {
            let state = Arc::clone(&state);
            let mut rx = shutdown_rx;
            let acceptor = tls_acceptor;
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        changed = rx.changed() => {
                            if changed.is_err() || *rx.borrow() {
                                break;
                            }
                        }
                        accept_res = smtp_listener.accept() => {
                            let Ok((stream, _)) = accept_res else { break; };
                            let st = Arc::clone(&state);
                            let acc = acceptor.clone();
                            tokio::spawn(async move {
                                if let Some(acc) = acc {
                                    if let Ok(tls_stream) = acc.accept(stream).await {
                                        let _ = handle_smtp_conn(tls_stream, st).await;
                                    }
                                } else {
                                    let _ = handle_smtp_conn(stream, st).await;
                                }
                            });
                        }
                    }
                }
            })
        };

        Ok(Self {
            imap_addr,
            smtp_addr,
            tls_enabled,
            state,
            shutdown_tx: Some(shutdown_tx),
            tasks: vec![imap_task, smtp_task],
        })
    }

    /// Returns the embedded localhost certificate PEM bytes (for TLS self-tests).
    pub fn test_cert_pem() -> &'static [u8] {
        TEST_CERT_PEM
    }

    pub fn imap_addr(&self) -> SocketAddr {
        self.imap_addr
    }

    pub fn imap_port(&self) -> u16 {
        self.imap_addr.port()
    }

    pub fn smtp_addr(&self) -> SocketAddr {
        self.smtp_addr
    }

    pub fn smtp_port(&self) -> u16 {
        self.smtp_addr.port()
    }

    pub fn host(&self) -> &'static str {
        "127.0.0.1"
    }

    pub fn is_tls(&self) -> bool {
        self.tls_enabled
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        for t in self.tasks.drain(..) {
            let _ = t.await;
        }
    }

    // ── Auth & Fault Configuration ──
    pub fn set_expected_credentials(&self, creds: Option<(String, String)>) {
        self.state.lock().expect("imap state").expected_credentials = creds;
    }

    pub fn set_smtp_error(&self, error: Option<(u16, String)>) {
        self.state.lock().expect("imap state").smtp_error = error;
    }

    pub fn set_imap_next_error(&self, msg: Option<String>) {
        self.state.lock().expect("imap state").imap_next_error = msg;
    }

    // ── IMAP Mailbox State Mutators & Inspectors ──
    pub fn ensure_folder(&self, folder: &str, uid_validity: u32) {
        let mut st = self.state.lock().expect("imap state");
        let f = st.get_or_create_folder_mut(folder);
        f.uid_validity = uid_validity;
    }

    pub fn seed_email(&self, folder: &str, raw_rfc5322: Vec<u8>, flags: &[&str]) -> u32 {
        let mut st = self.state.lock().expect("imap state");
        let f = st.get_or_create_folder_mut(folder);
        let uid = f.next_uid;
        f.next_uid += 1;
        let flag_set: BTreeSet<String> = flags.iter().map(|s| s.to_string()).collect();
        f.messages.push(MockImapMessage {
            uid,
            flags: flag_set,
            internal_date: "05-Dec-2026 12:00:00 +0000".to_string(),
            raw_rfc5322,
            fetch_count: 0,
        });
        uid
    }

    /// Convenience alias for `seed_email("INBOX", raw_rfc5322, &[])`.
    pub fn add_inbox_email(&self, raw_rfc5322: Vec<u8>) -> u32 {
        self.seed_email("INBOX", raw_rfc5322, &[])
    }

    pub fn set_uid_validity(&self, folder: &str, uid_validity: u32) {
        let mut st = self.state.lock().expect("imap state");
        let f = st.get_or_create_folder_mut(folder);
        f.uid_validity = uid_validity;
    }

    pub fn uid_validity(&self, folder: &str) -> Option<u32> {
        let st = self.state.lock().expect("imap state");
        let key = st.resolve_folder_key(folder)?;
        st.folders.get(&key).map(|f| f.uid_validity)
    }

    pub fn get_message(&self, folder: &str, uid: u32) -> Option<MockImapMessage> {
        let st = self.state.lock().expect("imap state");
        let key = st.resolve_folder_key(folder)?;
        st.folders
            .get(&key)?
            .messages
            .iter()
            .find(|m| m.uid == uid)
            .cloned()
    }

    pub fn get_message_flags(&self, folder: &str, uid: u32) -> Option<BTreeSet<String>> {
        self.get_message(folder, uid).map(|m| m.flags)
    }

    pub fn fetch_count(&self, folder: &str, uid: u32) -> usize {
        self.get_message(folder, uid)
            .map(|m| m.fetch_count)
            .unwrap_or(0)
    }

    pub fn folder_messages(&self, folder: &str) -> Vec<MockImapMessage> {
        let st = self.state.lock().expect("imap state");
        let Some(key) = st.resolve_folder_key(folder) else {
            return Vec::new();
        };
        st.folders
            .get(&key)
            .map(|f| f.messages.clone())
            .unwrap_or_default()
    }

    pub fn drafts(&self) -> Vec<MockImapMessage> {
        self.folder_messages("Drafts")
    }

    pub fn clear_folder(&self, folder: &str) {
        let mut st = self.state.lock().expect("imap state");
        if let Some(key) = st.resolve_folder_key(folder) {
            if let Some(f) = st.folders.get_mut(&key) {
                f.messages.clear();
            }
        }
    }

    pub fn recorded_imap_commands(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("imap state")
            .recorded_imap_commands
            .clone()
    }

    // ── SMTP Inspectors ──
    pub fn captured_smtp_messages(&self) -> Vec<CapturedSmtpMessage> {
        self.state
            .lock()
            .expect("imap state")
            .captured_smtp
            .clone()
    }

    /// Convenience alias for [`Self::captured_smtp_messages`].
    pub fn captured_smtp(&self) -> Vec<CapturedSmtpMessage> {
        self.captured_smtp_messages()
    }

    pub fn clear_captured_smtp(&self) {
        self.state.lock().expect("imap state").captured_smtp.clear();
    }
}

impl Drop for MockImapSmtpServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
    }
}

fn check_creds(state: &MockImapSmtpState, user: &str, pass: &str) -> bool {
    match &state.expected_credentials {
        Some((eu, ep)) => eu == user && ep == pass,
        None => !user.is_empty() && !pass.is_empty(),
    }
}

fn decode_sasl_plain(b64: &str) -> Option<(String, String)> {
    let raw = BASE64_STANDARD.decode(b64.trim()).ok()?;
    let parts: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    if parts.len() >= 3 {
        let user = String::from_utf8_lossy(parts[1]).to_string();
        let pass = String::from_utf8_lossy(parts[2]).to_string();
        Some((user, pass))
    } else if parts.len() == 2 {
        let user = String::from_utf8_lossy(parts[0]).to_string();
        let pass = String::from_utf8_lossy(parts[1]).to_string();
        Some((user, pass))
    } else {
        None
    }
}

/// Parses an RFC 3501 sequence/UID set against `max_val`.
/// Resolves `*` to `max_val` and normalizes `a:b` to `min(a,b)..=max(a,b)`.
fn match_seq_set(set_str: &str, max_val: u32, val: u32) -> bool {
    if max_val == 0 {
        return false;
    }
    for part in set_str.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((a_str, b_str)) = part.split_once(':') {
            let a = parse_seq_num(a_str, max_val);
            let b = parse_seq_num(b_str, max_val);
            if let (Some(a), Some(b)) = (a, b) {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                if val >= lo && val <= hi {
                    return true;
                }
            }
        } else if let Some(n) = parse_seq_num(part, max_val) {
            if val == n {
                return true;
            }
        }
    }
    false
}

fn parse_seq_num(tok: &str, max_val: u32) -> Option<u32> {
    let t = tok.trim();
    if t == "*" {
        Some(max_val)
    } else {
        t.parse::<u32>().ok()
    }
}

fn unquote_imap(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t[1..t.len() - 1]
            .replace(r#"\""#, "\"")
            .replace(r"\\", "\\")
    } else {
        t.to_string()
    }
}

/// Splits top-level IMAP tokens respecting `"quoted"` and `(parenthesized)` groups.
fn tokenize_imap_args(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        if chars[i] == '"' {
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                if chars[i] == '"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(chars[start..i].iter().collect());
        } else if chars[i] == '(' {
            let start = i;
            let mut depth = 0usize;
            let mut in_quote = false;
            while i < chars.len() {
                let ch = chars[i];
                if ch == '"' {
                    in_quote = !in_quote;
                } else if !in_quote {
                    if ch == '(' {
                        depth += 1;
                    } else if ch == ')' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                }
                i += 1;
            }
            tokens.push(chars[start..i].iter().collect());
        } else {
            let start = i;
            let mut bracket_depth = 0usize;
            while i < chars.len() {
                let ch = chars[i];
                if ch == '[' {
                    bracket_depth += 1;
                } else if ch == ']' && bracket_depth > 0 {
                    bracket_depth -= 1;
                } else if ch.is_ascii_whitespace() && bracket_depth == 0 {
                    break;
                }
                i += 1;
            }
            tokens.push(chars[start..i].iter().collect());
        }
    }
    tokens
}

fn split_headers_and_body(raw: &[u8]) -> (&[u8], &[u8]) {
    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        (&raw[..pos + 4], &raw[pos + 4..])
    } else if let Some(pos) = raw.windows(2).position(|w| w == b"\n\n") {
        (&raw[..pos + 2], &raw[pos + 2..])
    } else {
        (raw, &[])
    }
}

fn extract_rfc5322_header(raw: &[u8], name: &str) -> String {
    let (hdrs, _) = split_headers_and_body(raw);
    let text = String::from_utf8_lossy(hdrs);
    let prefix = format!("{}:", name.to_ascii_lowercase());
    for line in text.lines() {
        if line.to_ascii_lowercase().starts_with(&prefix) {
            return line[prefix.len()..].trim().replace('"', "");
        }
    }
    String::new()
}

fn parse_literal_len(tok: &str) -> Option<(usize, bool)> {
    let t = tok.trim();
    if t.starts_with('{') && t.ends_with('}') {
        let inner = &t[1..t.len() - 1];
        if let Some(num_str) = inner.strip_suffix('+') {
            let len = num_str.parse::<usize>().ok()?;
            Some((len, true))
        } else {
            let len = inner.parse::<usize>().ok()?;
            Some((len, false))
        }
    } else {
        None
    }
}

async fn handle_imap_conn<S>(stream: S, state: Arc<Mutex<MockImapSmtpState>>) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);

    writer
        .write_all(
            b"* OK [CAPABILITY IMAP4rev1 AUTH=PLAIN LITERAL+ UIDPLUS] Axiom Mock IMAP4rev1 Ready\r\n",
        )
        .await?;
    writer.flush().await?;

    let mut selected_folder: Option<String> = None;
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }

        {
            state
                .lock()
                .expect("imap state")
                .recorded_imap_commands
                .push(trimmed.to_string());
        }

        let Some((tag, rest)) = trimmed.split_once(' ') else {
            writer.write_all(b"* BAD Empty command\r\n").await?;
            writer.flush().await?;
            continue;
        };
        let rest = rest.trim_start();
        let (cmd_raw, args_str) = match rest.split_once(' ') {
            Some((c, a)) => (c, a.trim_start()),
            None => (rest, ""),
        };
        let mut cmd = cmd_raw.to_ascii_uppercase();
        let mut eff_args = args_str;
        let mut is_uid = false;

        if cmd == "UID" {
            is_uid = true;
            match args_str.split_once(' ') {
                Some((sub, sub_args)) => {
                    cmd = sub.to_ascii_uppercase();
                    eff_args = sub_args.trim_start();
                }
                None => {
                    cmd = args_str.to_ascii_uppercase();
                    eff_args = "";
                }
            }
        }

        // Check injected next-command error
        let injected_err = state.lock().expect("imap state").imap_next_error.take();
        if let Some(err_msg) = injected_err {
            writer
                .write_all(format!("{tag} NO {err_msg}\r\n").as_bytes())
                .await?;
            writer.flush().await?;
            continue;
        }

        match cmd.as_str() {
            "CAPABILITY" => {
                writer
                    .write_all(
                        format!(
                            "* CAPABILITY IMAP4rev1 AUTH=PLAIN LITERAL+ UIDPLUS\r\n{tag} OK CAPABILITY completed\r\n"
                        )
                        .as_bytes(),
                    )
                    .await?;
            }
            "NOOP" => {
                writer
                    .write_all(format!("{tag} OK NOOP completed\r\n").as_bytes())
                    .await?;
            }
            "LOGOUT" => {
                writer
                    .write_all(
                        format!(
                            "* BYE Axiom Mock IMAP4rev1 logging out\r\n{tag} OK LOGOUT completed\r\n"
                        )
                        .as_bytes(),
                    )
                    .await?;
                writer.flush().await?;
                break;
            }
            "LOGIN" => {
                let toks = tokenize_imap_args(eff_args);
                if toks.len() < 2 {
                    writer
                        .write_all(format!("{tag} BAD LOGIN requires username and password\r\n").as_bytes())
                        .await?;
                } else {
                    let user = unquote_imap(&toks[0]);
                    let pass = unquote_imap(&toks[1]);
                    let ok = {
                        let st = state.lock().expect("imap state");
                        check_creds(&st, &user, &pass)
                    };
                    if ok {
                        writer
                            .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                            .await?;
                    } else {
                        writer
                            .write_all(
                                format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n")
                                    .as_bytes(),
                            )
                            .await?;
                    }
                }
            }
            "AUTHENTICATE" => {
                let toks = tokenize_imap_args(eff_args);
                let mech = toks.first().map(|s| s.to_ascii_uppercase()).unwrap_or_default();
                if mech != "PLAIN" {
                    writer
                        .write_all(format!("{tag} NO Unsupported auth mechanism\r\n").as_bytes())
                        .await?;
                } else {
                    let b64 = if toks.len() >= 2 {
                        toks[1].clone()
                    } else {
                        writer.write_all(b"+\r\n").await?;
                        writer.flush().await?;
                        let mut auth_line = String::new();
                        reader.read_line(&mut auth_line).await?;
                        auth_line.trim().to_string()
                    };
                    let ok = decode_sasl_plain(&b64)
                        .map(|(u, p)| {
                            let st = state.lock().expect("imap state");
                            check_creds(&st, &u, &p)
                        })
                        .unwrap_or(false);
                    if ok {
                        writer
                            .write_all(format!("{tag} OK AUTHENTICATE completed\r\n").as_bytes())
                            .await?;
                    } else {
                        writer
                            .write_all(
                                format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n")
                                    .as_bytes(),
                            )
                            .await?;
                    }
                }
            }
            "LIST" | "LSUB" => {
                let toks = tokenize_imap_args(eff_args);
                let pattern = toks.get(1).map(|s| unquote_imap(s)).unwrap_or_else(|| "*".to_string());
                let resp_kw = if cmd == "LSUB" { "LSUB" } else { "LIST" };
                let folder_names: Vec<String> = {
                    let st = state.lock().expect("imap state");
                    st.folders.values().map(|f| f.name.clone()).collect()
                };
                for name in folder_names {
                    let matches = pattern == "*"
                        || pattern == "%"
                        || name.eq_ignore_ascii_case(&pattern);
                    if matches {
                        writer
                            .write_all(
                                format!("* {resp_kw} (\\HasNoChildren) \"/\" \"{name}\"\r\n")
                                    .as_bytes(),
                            )
                            .await?;
                    }
                }
                writer
                    .write_all(format!("{tag} OK {cmd} completed\r\n").as_bytes())
                    .await?;
            }
            "CREATE" => {
                let toks = tokenize_imap_args(eff_args);
                if let Some(raw_name) = toks.first() {
                    let folder = unquote_imap(raw_name);
                    state
                        .lock()
                        .expect("imap state")
                        .get_or_create_folder_mut(&folder);
                    writer
                        .write_all(format!("{tag} OK CREATE completed\r\n").as_bytes())
                        .await?;
                } else {
                    writer
                        .write_all(format!("{tag} BAD Missing folder name\r\n").as_bytes())
                        .await?;
                }
            }
            "SELECT" | "EXAMINE" => {
                let toks = tokenize_imap_args(eff_args);
                let req_folder = toks.first().map(|s| unquote_imap(s)).unwrap_or_default();
                let info = {
                    let st = state.lock().expect("imap state");
                    st.resolve_folder_key(&req_folder).and_then(|k| {
                        st.folders
                            .get(&k)
                            .map(|f| (k, f.messages.len(), f.uid_validity, f.next_uid))
                    })
                };
                if let Some((key, exists, uv, uid_next)) = info {
                    selected_folder = Some(key);
                    let access = if cmd == "EXAMINE" { "READ-ONLY" } else { "READ-WRITE" };
                    let out = format!(
                        "* {exists} EXISTS\r\n\
                         * 0 RECENT\r\n\
                         * OK [UIDVALIDITY {uv}] UIDs valid\r\n\
                         * OK [UIDNEXT {uid_next}] Predicted next UID\r\n\
                         * FLAGS (\\Seen \\Answered \\Flagged \\Deleted \\Draft)\r\n\
                         * OK [PERMANENTFLAGS (\\Seen \\Answered \\Flagged \\Deleted \\Draft \\*)] Limited\r\n\
                         {tag} OK [{access}] {cmd} completed\r\n"
                    );
                    writer.write_all(out.as_bytes()).await?;
                } else {
                    writer
                        .write_all(format!("{tag} NO Mailbox does not exist\r\n").as_bytes())
                        .await?;
                }
            }
            "STATUS" => {
                let toks = tokenize_imap_args(eff_args);
                let req_folder = toks.first().map(|s| unquote_imap(s)).unwrap_or_default();
                let info = {
                    let st = state.lock().expect("imap state");
                    st.resolve_folder_key(&req_folder).and_then(|k| {
                        st.folders.get(&k).map(|f| {
                            let unseen = f
                                .messages
                                .iter()
                                .filter(|m| !m.flags.contains("\\Seen"))
                                .count();
                            (f.name.clone(), f.messages.len(), f.next_uid, f.uid_validity, unseen)
                        })
                    })
                };
                if let Some((name, msgs, next_uid, uv, unseen)) = info {
                    writer
                        .write_all(
                            format!(
                                "* STATUS \"{name}\" (MESSAGES {msgs} UIDNEXT {next_uid} UIDVALIDITY {uv} UNSEEN {unseen})\r\n\
                                 {tag} OK STATUS completed\r\n"
                            )
                            .as_bytes(),
                        )
                        .await?;
                } else {
                    writer
                        .write_all(format!("{tag} NO Mailbox does not exist\r\n").as_bytes())
                        .await?;
                }
            }
            "APPEND" => {
                let toks = tokenize_imap_args(eff_args);
                if toks.len() < 2 {
                    writer
                        .write_all(format!("{tag} BAD Invalid APPEND syntax\r\n").as_bytes())
                        .await?;
                } else {
                    let folder = unquote_imap(&toks[0]);
                    let mut flags: BTreeSet<String> = BTreeSet::new();
                    let mut internal_date = "05-Dec-2026 12:00:00 +0000".to_string();
                    let mut lit_info: Option<(usize, bool)> = None;

                    for tok in &toks[1..] {
                        if let Some((len, is_plus)) = parse_literal_len(tok) {
                            lit_info = Some((len, is_plus));
                        } else if tok.starts_with('(') && tok.ends_with(')') {
                            let inner = &tok[1..tok.len() - 1];
                            for f in inner.split_whitespace() {
                                if !f.is_empty() {
                                    flags.insert(f.to_string());
                                }
                            }
                        } else if tok.starts_with('"') {
                            internal_date = unquote_imap(tok);
                        }
                    }

                    if let Some((len, is_plus)) = lit_info {
                        if !is_plus {
                            writer.write_all(b"+ Ready for literal data\r\n").await?;
                            writer.flush().await?;
                        }
                        let mut buf = vec![0u8; len];
                        reader.read_exact(&mut buf).await?;
                        // Consume trailing CRLF after literal
                        let mut trailer = String::new();
                        let _ = reader.read_line(&mut trailer).await?;

                        let (uv, uid) = {
                            let mut st = state.lock().expect("imap state");
                            let f = st.get_or_create_folder_mut(&folder);
                            let uid = f.next_uid;
                            f.next_uid += 1;
                            f.messages.push(MockImapMessage {
                                uid,
                                flags,
                                internal_date,
                                raw_rfc5322: buf,
                                fetch_count: 0,
                            });
                            (f.uid_validity, uid)
                        };
                        writer
                            .write_all(
                                format!("{tag} OK [APPENDUID {uv} {uid}] APPEND completed\r\n")
                                    .as_bytes(),
                            )
                            .await?;
                    } else {
                        writer
                            .write_all(format!("{tag} BAD Missing literal in APPEND\r\n").as_bytes())
                            .await?;
                    }
                }
            }
            "FETCH" => {
                let Some(ref folder_key) = selected_folder else {
                    writer
                        .write_all(format!("{tag} BAD No mailbox selected\r\n").as_bytes())
                        .await?;
                    writer.flush().await?;
                    continue;
                };
                let toks = tokenize_imap_args(eff_args);
                if toks.is_empty() {
                    writer
                        .write_all(format!("{tag} BAD Missing FETCH sequence set\r\n").as_bytes())
                        .await?;
                } else {
                    let set_str = &toks[0];
                    let items_raw = if toks.len() > 1 {
                        toks[1..].join(" ")
                    } else {
                        "FAST".to_string()
                    };
                    let items_upper = items_raw.to_ascii_uppercase();

                    let matched: Vec<(usize, MockImapMessage)> = {
                        let mut st = state.lock().expect("imap state");
                        let f = st.folders.get_mut(folder_key).expect("selected folder");
                        let max_val = if is_uid {
                            f.messages.iter().map(|m| m.uid).max().unwrap_or(0)
                        } else {
                            f.messages.len() as u32
                        };
                        let mut out = Vec::new();
                        for (idx, msg) in f.messages.iter_mut().enumerate() {
                            let seq = (idx + 1) as u32;
                            let target = if is_uid { msg.uid } else { seq };
                            if match_seq_set(set_str, max_val, target) {
                                msg.fetch_count += 1;
                                out.push((seq as usize, msg.clone()));
                            }
                        }
                        out
                    };

                    let want_all = items_upper.contains("ALL");
                    let want_full = items_upper.contains("FULL");
                    let want_fast = items_upper.contains("FAST");
                    let want_uid = is_uid || items_upper.contains("UID");
                    let want_flags =
                        want_all || want_full || want_fast || items_upper.contains("FLAGS");
                    let want_date =
                        want_all || want_full || want_fast || items_upper.contains("INTERNALDATE");
                    let want_size =
                        want_all || want_full || want_fast || items_upper.contains("RFC822.SIZE");
                    let want_envelope =
                        want_all || want_full || items_upper.contains("ENVELOPE");
                    let want_header = items_upper.contains("BODY[HEADER")
                        || items_upper.contains("BODY.PEEK[HEADER")
                        || items_upper.contains("RFC822.HEADER");
                    let want_text = items_upper.contains("BODY[TEXT]")
                        || items_upper.contains("BODY.PEEK[TEXT]");
                    let want_body = items_upper.contains("BODY[]")
                        || items_upper.contains("BODY.PEEK[]")
                        || (items_upper.contains("RFC822")
                            && !items_upper.contains("RFC822.SIZE")
                            && !items_upper.contains("RFC822.HEADER"))
                        || items_upper.contains("BODY[");

                    for (seq, msg) in matched {
                        let mut parts: Vec<Vec<u8>> = Vec::new();
                        if want_uid {
                            parts.push(format!("UID {}", msg.uid).into_bytes());
                        }
                        if want_flags {
                            let flags_str: Vec<&str> =
                                msg.flags.iter().map(|s| s.as_str()).collect();
                            parts.push(format!("FLAGS ({})", flags_str.join(" ")).into_bytes());
                        }
                        if want_date {
                            parts.push(
                                format!("INTERNALDATE \"{}\"", msg.internal_date).into_bytes(),
                            );
                        }
                        if want_size {
                            parts.push(
                                format!("RFC822.SIZE {}", msg.raw_rfc5322.len()).into_bytes(),
                            );
                        }
                        if want_envelope {
                            let date = extract_rfc5322_header(&msg.raw_rfc5322, "Date");
                            let subj = extract_rfc5322_header(&msg.raw_rfc5322, "Subject");
                            parts.push(
                                format!(
                                    "ENVELOPE (\"{}\" \"{}\" NIL NIL NIL NIL NIL NIL NIL NIL)",
                                    date, subj
                                )
                                .into_bytes(),
                            );
                        }
                        if want_header {
                            let (hdrs, _) = split_headers_and_body(&msg.raw_rfc5322);
                            let mut p = format!("BODY[HEADER] {{{}}}\r\n", hdrs.len()).into_bytes();
                            p.extend_from_slice(hdrs);
                            parts.push(p);
                        } else if want_text {
                            let (_, body) = split_headers_and_body(&msg.raw_rfc5322);
                            let mut p = format!("BODY[TEXT] {{{}}}\r\n", body.len()).into_bytes();
                            p.extend_from_slice(body);
                            parts.push(p);
                        } else if want_body {
                            let mut p =
                                format!("BODY[] {{{}}}\r\n", msg.raw_rfc5322.len()).into_bytes();
                            p.extend_from_slice(&msg.raw_rfc5322);
                            parts.push(p);
                        }

                        writer
                            .write_all(format!("* {seq} FETCH (").as_bytes())
                            .await?;
                        for (i, part) in parts.iter().enumerate() {
                            if i > 0 {
                                writer.write_all(b" ").await?;
                            }
                            writer.write_all(part).await?;
                        }
                        writer.write_all(b")\r\n").await?;
                    }
                    let op_name = if is_uid { "UID FETCH" } else { "FETCH" };
                    writer
                        .write_all(format!("{tag} OK {op_name} completed\r\n").as_bytes())
                        .await?;
                }
            }
            "SEARCH" => {
                let Some(ref folder_key) = selected_folder else {
                    writer
                        .write_all(format!("{tag} BAD No mailbox selected\r\n").as_bytes())
                        .await?;
                    writer.flush().await?;
                    continue;
                };
                let upper = eff_args.to_ascii_uppercase();
                let ids: Vec<u32> = {
                    let st = state.lock().expect("imap state");
                    let f = st.folders.get(folder_key).expect("selected folder");
                    f.messages
                        .iter()
                        .enumerate()
                        .filter(|(_, m)| {
                            if upper.contains("UNSEEN") {
                                !m.flags.contains("\\Seen")
                            } else if upper.contains("SEEN") {
                                m.flags.contains("\\Seen")
                            } else if upper.contains("FLAGGED") {
                                m.flags.contains("\\Flagged")
                            } else if upper.contains("DELETED") {
                                m.flags.contains("\\Deleted")
                            } else {
                                true
                            }
                        })
                        .map(|(i, m)| if is_uid { m.uid } else { (i + 1) as u32 })
                        .collect()
                };
                let id_strs: Vec<String> = ids.into_iter().map(|id| id.to_string()).collect();
                if id_strs.is_empty() {
                    writer.write_all(b"* SEARCH\r\n").await?;
                } else {
                    writer
                        .write_all(format!("* SEARCH {}\r\n", id_strs.join(" ")).as_bytes())
                        .await?;
                }
                writer
                    .write_all(format!("{tag} OK SEARCH completed\r\n").as_bytes())
                    .await?;
            }
            "STORE" => {
                let Some(ref folder_key) = selected_folder else {
                    writer
                        .write_all(format!("{tag} BAD No mailbox selected\r\n").as_bytes())
                        .await?;
                    writer.flush().await?;
                    continue;
                };
                let toks = tokenize_imap_args(eff_args);
                if toks.len() < 3 {
                    writer
                        .write_all(format!("{tag} BAD Invalid STORE syntax\r\n").as_bytes())
                        .await?;
                } else {
                    let set_str = &toks[0];
                    let op_upper = toks[1].to_ascii_uppercase();
                    let silent = op_upper.contains(".SILENT");
                    let raw_flags = toks[2..].join(" ");
                    let trimmed_flags = raw_flags
                        .trim()
                        .trim_start_matches('(')
                        .trim_end_matches(')');
                    let mod_flags: Vec<String> = trimmed_flags
                        .split_whitespace()
                        .map(|s| s.to_string())
                        .collect();

                    let updated: Vec<(usize, u32, BTreeSet<String>)> = {
                        let mut st = state.lock().expect("imap state");
                        let f = st.folders.get_mut(folder_key).expect("selected folder");
                        let max_val = if is_uid {
                            f.messages.iter().map(|m| m.uid).max().unwrap_or(0)
                        } else {
                            f.messages.len() as u32
                        };
                        let mut out = Vec::new();
                        for (idx, msg) in f.messages.iter_mut().enumerate() {
                            let seq = (idx + 1) as u32;
                            let target = if is_uid { msg.uid } else { seq };
                            if match_seq_set(set_str, max_val, target) {
                                if op_upper.starts_with("+FLAGS") {
                                    for fl in &mod_flags {
                                        msg.flags.insert(fl.clone());
                                    }
                                } else if op_upper.starts_with("-FLAGS") {
                                    for fl in &mod_flags {
                                        msg.flags.remove(fl);
                                    }
                                } else {
                                    msg.flags = mod_flags.iter().cloned().collect();
                                }
                                out.push((seq as usize, msg.uid, msg.flags.clone()));
                            }
                        }
                        out
                    };

                    if !silent {
                        for (seq, uid, flags) in updated {
                            let fl: Vec<&str> = flags.iter().map(|s| s.as_str()).collect();
                            writer
                                .write_all(
                                    format!(
                                        "* {seq} FETCH (UID {uid} FLAGS ({}))\r\n",
                                        fl.join(" ")
                                    )
                                    .as_bytes(),
                                )
                                .await?;
                        }
                    }
                    writer
                        .write_all(format!("{tag} OK STORE completed\r\n").as_bytes())
                        .await?;
                }
            }
            "EXPUNGE" | "CLOSE" => {
                if let Some(ref folder_key) = selected_folder {
                    let expunged_seqs: Vec<usize> = {
                        let mut st = state.lock().expect("imap state");
                        let f = st.folders.get_mut(folder_key).expect("selected folder");
                        let mut seqs = Vec::new();
                        let mut idx = 0usize;
                        f.messages.retain(|m| {
                            idx += 1;
                            if m.flags.contains("\\Deleted") {
                                // Emit sequence numbers adjusted for prior removals
                                seqs.push(idx - seqs.len());
                                false
                            } else {
                                true
                            }
                        });
                        seqs
                    };
                    if cmd == "EXPUNGE" {
                        for seq in expunged_seqs {
                            writer
                                .write_all(format!("* {seq} EXPUNGE\r\n").as_bytes())
                                .await?;
                        }
                    } else {
                        selected_folder = None;
                    }
                    writer
                        .write_all(format!("{tag} OK {cmd} completed\r\n").as_bytes())
                        .await?;
                } else {
                    writer
                        .write_all(format!("{tag} BAD No mailbox selected\r\n").as_bytes())
                        .await?;
                }
            }
            "COPY" | "MOVE" => {
                let Some(ref folder_key) = selected_folder else {
                    writer
                        .write_all(format!("{tag} BAD No mailbox selected\r\n").as_bytes())
                        .await?;
                    writer.flush().await?;
                    continue;
                };
                let toks = tokenize_imap_args(eff_args);
                if toks.len() < 2 {
                    writer
                        .write_all(format!("{tag} BAD Invalid {cmd} syntax\r\n").as_bytes())
                        .await?;
                } else {
                    let set_str = &toks[0];
                    let dest = unquote_imap(&toks[1]);
                    {
                        let mut st = state.lock().expect("imap state");
                        let mut copied = Vec::new();
                        let is_move = cmd == "MOVE";
                        {
                            let src = st.folders.get_mut(folder_key).expect("selected folder");
                            let max_val = if is_uid {
                                src.messages.iter().map(|m| m.uid).max().unwrap_or(0)
                            } else {
                                src.messages.len() as u32
                            };
                            let mut idx = 0usize;
                            src.messages.retain(|m| {
                                idx += 1;
                                let target = if is_uid { m.uid } else { idx as u32 };
                                if match_seq_set(set_str, max_val, target) {
                                    copied.push(m.clone());
                                    !is_move
                                } else {
                                    true
                                }
                            });
                        }
                        let dst = st.get_or_create_folder_mut(&dest);
                        for mut m in copied {
                            m.uid = dst.next_uid;
                            dst.next_uid += 1;
                            dst.messages.push(m);
                        }
                    }
                    writer
                        .write_all(format!("{tag} OK {cmd} completed\r\n").as_bytes())
                        .await?;
                }
            }
            _ => {
                writer
                    .write_all(format!("{tag} BAD Unsupported command {cmd}\r\n").as_bytes())
                    .await?;
            }
        }
        writer.flush().await?;
    }

    Ok(())
}

async fn handle_smtp_conn<S>(stream: S, state: Arc<Mutex<MockImapSmtpState>>) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);

    writer.write_all(b"220 localhost ESMTP AxiomMock\r\n").await?;
    writer.flush().await?;

    let mut auth_user: Option<String> = None;
    let mut mail_from = String::new();
    let mut rcpt_to: Vec<String> = Vec::new();
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let upper = trimmed.to_ascii_uppercase();

        if upper.starts_with("EHLO") {
            writer
                .write_all(
                    b"250-localhost\r\n250-AUTH PLAIN LOGIN\r\n250-SIZE 35651584\r\n250 8BITMIME\r\n",
                )
                .await?;
        } else if upper.starts_with("HELO") {
            writer.write_all(b"250 localhost\r\n").await?;
        } else if upper.starts_with("AUTH PLAIN") {
            let arg = trimmed[10..].trim();
            let b64 = if arg.is_empty() {
                writer.write_all(b"334 \r\n").await?;
                writer.flush().await?;
                let mut l = String::new();
                reader.read_line(&mut l).await?;
                l.trim().to_string()
            } else {
                arg.to_string()
            };
            let ok = decode_sasl_plain(&b64).and_then(|(u, p)| {
                let st = state.lock().expect("smtp state");
                if check_creds(&st, &u, &p) {
                    Some(u)
                } else {
                    None
                }
            });
            if let Some(u) = ok {
                auth_user = Some(u);
                writer
                    .write_all(b"235 2.7.0 Authentication successful\r\n")
                    .await?;
            } else {
                writer
                    .write_all(b"535 5.7.8 Authentication credentials invalid\r\n")
                    .await?;
            }
        } else if upper.starts_with("AUTH LOGIN") {
            let arg = trimmed[10..].trim();
            let user_b64 = if arg.is_empty() {
                writer.write_all(b"334 VXNlcm5hbWU6\r\n").await?;
                writer.flush().await?;
                let mut l = String::new();
                reader.read_line(&mut l).await?;
                l.trim().to_string()
            } else {
                arg.to_string()
            };
            writer.write_all(b"334 UGFzc3dvcmQ6\r\n").await?;
            writer.flush().await?;
            let mut pass_line = String::new();
            reader.read_line(&mut pass_line).await?;
            let user = BASE64_STANDARD
                .decode(user_b64.trim())
                .ok()
                .map(|b| String::from_utf8_lossy(&b).to_string())
                .unwrap_or_default();
            let pass = BASE64_STANDARD
                .decode(pass_line.trim())
                .ok()
                .map(|b| String::from_utf8_lossy(&b).to_string())
                .unwrap_or_default();
            let ok = {
                let st = state.lock().expect("smtp state");
                check_creds(&st, &user, &pass)
            };
            if ok {
                auth_user = Some(user);
                writer
                    .write_all(b"235 2.7.0 Authentication successful\r\n")
                    .await?;
            } else {
                writer
                    .write_all(b"535 5.7.8 Authentication credentials invalid\r\n")
                    .await?;
            }
        } else if upper.starts_with("MAIL FROM:") {
            mail_from = extract_smtp_addr(trimmed[10..].trim());
            rcpt_to.clear();
            writer.write_all(b"250 2.1.0 Ok\r\n").await?;
        } else if upper.starts_with("RCPT TO:") {
            let smtp_err = state.lock().expect("smtp state").smtp_error.clone();
            if let Some((code, msg)) = smtp_err {
                writer
                    .write_all(format!("{code:03} {msg}\r\n").as_bytes())
                    .await?;
            } else {
                rcpt_to.push(extract_smtp_addr(trimmed[8..].trim()));
                writer.write_all(b"250 2.1.5 Ok\r\n").await?;
            }
        } else if upper == "DATA" {
            let smtp_err = state.lock().expect("smtp state").smtp_error.clone();
            if let Some((code, msg)) = smtp_err {
                writer
                    .write_all(format!("{code:03} {msg}\r\n").as_bytes())
                    .await?;
                writer.flush().await?;
                continue;
            }
            writer
                .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                .await?;
            writer.flush().await?;

            let mut raw_bytes = Vec::new();
            let mut data_line = String::new();
            loop {
                data_line.clear();
                let m = reader.read_line(&mut data_line).await?;
                if m == 0 {
                    break;
                }
                if data_line == ".\r\n" || data_line == ".\n" || data_line == "." {
                    break;
                }
                let unstuffed = if let Some(rest) = data_line.strip_prefix("..") {
                    format!(".{rest}")
                } else {
                    data_line.clone()
                };
                raw_bytes.extend_from_slice(unstuffed.as_bytes());
            }

            let raw_text = String::from_utf8_lossy(&raw_bytes).to_string();
            state.lock().expect("smtp state").captured_smtp.push(
                CapturedSmtpMessage {
                    auth_user: auth_user.clone(),
                    mail_from: mail_from.clone(),
                    rcpt_to: rcpt_to.clone(),
                    raw_bytes,
                    raw_text,
                },
            );
            writer.write_all(b"250 2.0.0 Ok: queued\r\n").await?;
        } else if upper == "RSET" {
            mail_from.clear();
            rcpt_to.clear();
            writer.write_all(b"250 2.0.0 Ok\r\n").await?;
        } else if upper == "NOOP" {
            writer.write_all(b"250 2.0.0 Ok\r\n").await?;
        } else if upper == "QUIT" {
            writer.write_all(b"221 2.0.0 Bye\r\n").await?;
            writer.flush().await?;
            break;
        } else {
            writer
                .write_all(b"500 5.5.2 Command not recognized\r\n")
                .await?;
        }
        writer.flush().await?;
    }
    Ok(())
}

fn extract_smtp_addr(raw: &str) -> String {
    let t = raw.split_whitespace().next().unwrap_or(raw);
    t.trim_start_matches('<')
        .trim_end_matches('>')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpStream;
    use tokio_rustls::TlsConnector;

    async fn read_until_tag<R: AsyncBufReadExt + Unpin>(
        reader: &mut R,
        tag: &str,
    ) -> String {
        let mut out = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await.expect("read line");
            assert!(n > 0, "unexpected EOF before {tag}");
            out.push_str(&line);
            if line.starts_with(&format!("{tag} ")) {
                return out;
            }
        }
    }

    #[tokio::test]
    async fn imap_plaintext_uid_fetch_clamping_append_store_and_expunge() {
        let srv = MockImapSmtpServer::start().await.expect("start");
        srv.set_expected_credentials(Some(("alice".to_string(), "secret".to_string())));

        for i in 1..=5 {
            let msg = format!(
                "From: sender@example.com\r\nTo: alice@example.com\r\nSubject: Msg {i}\r\n\r\nBody {i}\r\n"
            );
            let uid = srv.add_inbox_email(msg.into_bytes());
            assert_eq!(uid, i);
        }

        let stream = TcpStream::connect(srv.imap_addr()).await.expect("connect");
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);

        let mut greeting = String::new();
        reader.read_line(&mut greeting).await.unwrap();
        assert!(greeting.contains("IMAP4rev1"));

        // LOGIN
        w.write_all(b"A1 LOGIN \"alice\" \"secret\"\r\n").await.unwrap();
        assert!(read_until_tag(&mut reader, "A1").await.contains("A1 OK"));

        // SELECT INBOX
        w.write_all(b"A2 SELECT INBOX\r\n").await.unwrap();
        let sel = read_until_tag(&mut reader, "A2").await;
        assert!(sel.contains("5 EXISTS"));
        assert!(sel.contains("[UIDVALIDITY 1]"));

        // RFC 3501 UID FETCH 6:* when max_uid == 5 returns UID 5 and increments fetch_count
        w.write_all(b"A3 UID FETCH 6:* (UID FLAGS BODY.PEEK[])\r\n").await.unwrap();
        let f_res = read_until_tag(&mut reader, "A3").await;
        assert!(f_res.contains("UID 5"));
        assert!(f_res.contains("Body 5"));
        assert_eq!(srv.fetch_count("INBOX", 5), 1);
        assert_eq!(srv.fetch_count("INBOX", 4), 0);

        // UID STORE +FLAGS (\Seen \Deleted) on UID 1
        w.write_all(b"A4 UID STORE 1 +FLAGS (\\Seen \\Deleted)\r\n").await.unwrap();
        assert!(read_until_tag(&mut reader, "A4").await.contains("A4 OK"));
        let flags = srv.get_message_flags("INBOX", 1).unwrap();
        assert!(flags.contains("\\Seen"));
        assert!(flags.contains("\\Deleted"));

        // EXPUNGE removes UID 1
        w.write_all(b"A5 EXPUNGE\r\n").await.unwrap();
        let exp = read_until_tag(&mut reader, "A5").await;
        assert!(exp.contains("* 1 EXPUNGE"));
        assert!(srv.get_message("INBOX", 1).is_none());

        // APPEND (\Draft) synchronized {len}
        let draft1 = b"Subject: Draft 1\r\n\r\nHello Draft 1\r\n";
        w.write_all(format!("A6 APPEND Drafts (\\Draft) {{{}}}\r\n", draft1.len()).as_bytes())
            .await
            .unwrap();
        let mut cont = String::new();
        reader.read_line(&mut cont).await.unwrap();
        assert!(cont.starts_with('+'));
        w.write_all(draft1).await.unwrap();
        w.write_all(b"\r\n").await.unwrap();
        assert!(read_until_tag(&mut reader, "A6").await.contains("APPENDUID"));

        // APPEND (\Draft) LITERAL+ {len+}
        let draft2 = b"Subject: Draft 2\r\n\r\nHello Draft 2\r\n";
        w.write_all(format!("A7 APPEND Drafts (\\Draft) {{{}+}}\r\n", draft2.len()).as_bytes())
            .await
            .unwrap();
        w.write_all(draft2).await.unwrap();
        w.write_all(b"\r\n").await.unwrap();
        assert!(read_until_tag(&mut reader, "A7").await.contains("APPENDUID"));
        assert_eq!(srv.drafts().len(), 2);

        // uid_validity mutation
        srv.set_uid_validity("INBOX", 42);
        assert_eq!(srv.uid_validity("INBOX"), Some(42));

        w.write_all(b"A8 LOGOUT\r\n").await.unwrap();
        assert!(read_until_tag(&mut reader, "A8").await.contains("A8 OK"));

        srv.shutdown().await;
    }

    #[tokio::test]
    async fn smtp_auth_plain_login_dot_unstuffing_and_550_fault() {
        let srv = MockImapSmtpServer::start().await.expect("start");
        srv.set_expected_credentials(Some(("bob".to_string(), "pw".to_string())));

        let stream = TcpStream::connect(srv.smtp_addr()).await.expect("connect");
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);

        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("220"));

        w.write_all(b"EHLO localhost\r\n").await.unwrap();
        loop {
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            if line.starts_with("250 ") {
                break;
            }
        }

        // AUTH PLAIN
        let token = BASE64_STANDARD.encode(b"\0bob\0pw");
        w.write_all(format!("AUTH PLAIN {token}\r\n").as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("235"));

        w.write_all(b"MAIL FROM:<bob@example.com>\r\n").await.unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("250"));

        w.write_all(b"RCPT TO:<dest@example.com>\r\n").await.unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("250"));

        w.write_all(b"DATA\r\n").await.unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("354"));

        w.write_all(b"Subject: Test\r\n\r\n..dot line\r\n.\r\n")
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("250"));

        let captured = srv.captured_smtp_messages();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].auth_user.as_deref(), Some("bob"));
        assert!(captured[0].raw_text.contains("\n.dot line"));
        assert!(!captured[0].raw_text.contains("..dot line"));

        // Inject 550 error
        srv.set_smtp_error(Some((550, "5.1.1 User unknown".to_string())));
        w.write_all(b"MAIL FROM:<bob@example.com>\r\n").await.unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        w.write_all(b"RCPT TO:<bad@example.com>\r\n").await.unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("550"));

        // AUTH LOGIN on fresh connection
        srv.set_smtp_error(None);
        let stream2 = TcpStream::connect(srv.smtp_addr()).await.expect("connect2");
        let (r2, mut w2) = stream2.into_split();
        let mut reader2 = BufReader::new(r2);
        line.clear();
        reader2.read_line(&mut line).await.unwrap();
        w2.write_all(b"AUTH LOGIN\r\n").await.unwrap();
        line.clear();
        reader2.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("334"));
        w2.write_all(format!("{}\r\n", BASE64_STANDARD.encode("bob")).as_bytes())
            .await
            .unwrap();
        line.clear();
        reader2.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("334"));
        w2.write_all(format!("{}\r\n", BASE64_STANDARD.encode("pw")).as_bytes())
            .await
            .unwrap();
        line.clear();
        reader2.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("235"));

        srv.shutdown().await;
    }

    #[tokio::test]
    async fn imap_tls_handshake_and_capability_logout() {
        let srv = MockImapSmtpServer::start_with_tls()
            .await
            .expect("start tls");
        assert!(srv.is_tls());

        let mut root_store = rustls::RootCertStore::empty();
        let cert = CertificateDer::from_pem_slice(MockImapSmtpServer::test_cert_pem())
            .expect("parse cert");
        root_store.add(cert).expect("add cert");

        let client_cfg = rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client_cfg));

        let tcp = TcpStream::connect(srv.imap_addr()).await.expect("tcp");
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let tls = connector.connect(server_name, tcp).await.expect("tls");

        let (r, mut w) = tokio::io::split(tls);
        let mut reader = BufReader::new(r);
        let mut greeting = String::new();
        reader.read_line(&mut greeting).await.unwrap();
        assert!(greeting.contains("IMAP4rev1"));

        w.write_all(b"T1 CAPABILITY\r\n").await.unwrap();
        assert!(read_until_tag(&mut reader, "T1").await.contains("T1 OK"));

        w.write_all(b"T2 LOGOUT\r\n").await.unwrap();
        assert!(read_until_tag(&mut reader, "T2").await.contains("T2 OK"));

        srv.shutdown().await;
    }
}
