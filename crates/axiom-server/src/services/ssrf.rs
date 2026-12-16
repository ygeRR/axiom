use crate::error::AppError;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlPolicy {
    /// Untrusted URLs (List-Unsubscribe, Discord/Slack/Generic webhooks).
    /// Blocks all loopback, private, link-local, unspecified, CGNAT, ULA, and IPv4-mapped private IPs.
    StrictExternal,
    /// Admin/user-configured LLM provider endpoints (`llm_providers.base_url`).
    /// Permits localhost / LAN Ollama & LM Studio servers while enforcing http/https schemes.
    AllowAdminLocalAi,
}

type OriginTuple = (String, String, Option<u16>);

#[derive(Clone, Default)]
pub struct SsrfGuard {
    allowed_test_origins: std::sync::Arc<std::sync::RwLock<Vec<OriginTuple>>>,
}

#[cfg(not(windows))]
fn ensure_rustls_provider() {
    static RUSTLS_INIT: std::sync::Once = std::sync::Once::new();
    RUSTLS_INIT.call_once(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[cfg(windows)]
fn ensure_rustls_provider() {}

fn allow_loopback_urls_for_test() -> bool {
    matches!(
        std::env::var("AXIOM_TEST_ALLOW_LOOPBACK_URLS")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1") | Some("true")
    )
}

fn url_origin_tuple(url: &Url) -> Option<(String, String, Option<u16>)> {
    let host_raw = url.host_str()?;
    let host_clean = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host_clean.is_empty() {
        return None;
    }
    Some((
        url.scheme().to_ascii_lowercase(),
        host_clean,
        url.port_or_known_default(),
    ))
}

impl SsrfGuard {
    pub fn new() -> Self {
        ensure_rustls_provider();
        Self::default()
    }

    pub fn allow_loopback_for_test_enabled(&self) -> bool {
        allow_loopback_urls_for_test()
    }

    pub fn is_test_origin_allowed(&self, raw_url: &str, env_override_urls: &[String]) -> bool {
        if let Ok(u) = Url::parse(raw_url.trim()) {
            self.is_origin_explicitly_allowed(&u, env_override_urls, false)
        } else {
            false
        }
    }

    pub fn allow_test_origin(&self, raw_url: &str) {
        if let Ok(u) = Url::parse(raw_url.trim()) {
            if let Some(t) = url_origin_tuple(&u) {
                if let Ok(mut g) = self.allowed_test_origins.write() {
                    if !g.contains(&t) {
                        g.push(t);
                    }
                }
            }
        }
    }

    fn is_origin_explicitly_allowed(&self, url: &Url, env_override_urls: &[String], allow_http_ws_equiv: bool) -> bool {
        let Some((scheme, host, port)) = url_origin_tuple(url) else {
            return false;
        };
        let matches_target = |(os, oh, op): &(String, String, Option<u16>)| -> bool {
            if oh != &host || *op != port {
                return false;
            }
            if os == &scheme {
                return true;
            }
            allow_http_ws_equiv
                && ((os == "http" && scheme == "ws")
                    || (os == "https" && scheme == "wss")
                    || (os == "ws" && scheme == "http")
                    || (os == "wss" && scheme == "https"))
        };
        for raw in env_override_urls {
            if let Ok(u) = Url::parse(raw.trim()) {
                if let Some(t) = url_origin_tuple(&u) {
                    if matches_target(&t) {
                        return true;
                    }
                }
            }
        }
        if let Ok(g) = self.allowed_test_origins.read() {
            if g.iter().any(matches_target) {
                return true;
            }
        }
        false
    }

    pub async fn validate_external_or_allowed_url(
        &self,
        raw_url: &str,
        env_override_urls: &[String],
        timeout: Duration,
    ) -> Result<(Url, reqwest::Client), AppError> {
        ensure_rustls_provider();
        let url = Url::parse(raw_url.trim())
            .map_err(|_| AppError::SsrfBlocked("Invalid URL format".to_string()))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(AppError::SsrfBlocked(format!(
                "Unsupported URL scheme '{}'; only http and https are permitted",
                url.scheme()
            )));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(AppError::SsrfBlocked(
                "Embedded credentials in URLs are not permitted".to_string(),
            ));
        }
        if self.is_origin_explicitly_allowed(&url, env_override_urls, false) {
            let client = reqwest::Client::builder()
                .connect_timeout(compute_connect_timeout(timeout))
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| AppError::Internal(format!("Failed building HTTP client: {e}")))?;
            return Ok((url, client));
        }
        self.validate_and_build_client(raw_url, UrlPolicy::StrictExternal, timeout)
            .await
    }

    pub async fn validate_ws_url(
        &self,
        raw_url: &str,
        env_override_urls: &[String],
    ) -> Result<Url, AppError> {
        let url = Url::parse(raw_url.trim())
            .map_err(|_| AppError::SsrfBlocked("Invalid WebSocket URL format".to_string()))?;
        if !matches!(url.scheme(), "ws" | "wss") {
            return Err(AppError::SsrfBlocked(format!(
                "Unsupported WebSocket scheme '{}'; only ws and wss are permitted",
                url.scheme()
            )));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(AppError::SsrfBlocked(
                "Embedded credentials in URLs are not permitted".to_string(),
            ));
        }
        if self.is_origin_explicitly_allowed(&url, env_override_urls, true) {
            return Ok(url);
        }
        let http_equiv = if url.scheme() == "wss" {
            format!("https://{}", &raw_url.trim()[6..])
        } else {
            format!("http://{}", &raw_url.trim()[5..])
        };
        let _ = self
            .validate_and_build_client(&http_equiv, UrlPolicy::StrictExternal, Duration::from_secs(5))
            .await?;
        Ok(url)
    }

    pub async fn validate_and_build_client(
        &self,
        raw_url: &str,
        policy: UrlPolicy,
        timeout: Duration,
    ) -> Result<(Url, reqwest::Client), AppError> {
        ensure_rustls_provider();
        let trimmed = raw_url.trim();
        let url = Url::parse(trimmed)
            .map_err(|_| AppError::SsrfBlocked("Invalid URL format".to_string()))?;

        match url.scheme() {
            "http" | "https" => {}
            other => {
                return Err(AppError::SsrfBlocked(format!(
                    "Unsupported URL scheme '{other}'; only http and https are permitted"
                )));
            }
        }

        if !url.username().is_empty() || url.password().is_some() {
            return Err(AppError::SsrfBlocked(
                "Embedded credentials in URLs are not permitted".to_string(),
            ));
        }

        let host_raw = url
            .host_str()
            .ok_or_else(|| AppError::SsrfBlocked("URL must contain a valid host".to_string()))?;
        let host_clean = host_raw.trim_start_matches('[').trim_end_matches(']');
        if host_clean.is_empty() {
            return Err(AppError::SsrfBlocked("URL host is empty".to_string()));
        }

        let port = url
            .port_or_known_default()
            .ok_or_else(|| AppError::SsrfBlocked("Unable to determine port".to_string()))?;

        if policy == UrlPolicy::AllowAdminLocalAi {
            let client = reqwest::Client::builder()
                .connect_timeout(compute_connect_timeout(timeout))
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| AppError::Internal(format!("Failed building HTTP client: {e}")))?;
            return Ok((url, client));
        }

        let allow_loopback = allow_loopback_urls_for_test();

        // StrictExternal: block obvious local hostnames immediately before DNS
        let host_norm = host_clean.trim_end_matches('.').to_ascii_lowercase();
        let is_localhost_name = host_norm == "localhost" || host_norm.ends_with(".localhost");
        if host_norm.is_empty()
            || (!allow_loopback && is_localhost_name)
            || host_norm.ends_with(".local")
            || host_norm.ends_with(".internal")
        {
            return Err(AppError::SsrfBlocked(
                "Outbound request to local hostname blocked by SSRF policy".to_string(),
            ));
        }

        let ip_is_blocked = |ip: IpAddr| -> bool {
            if allow_loopback && ip.is_loopback() {
                return false;
            }
            is_forbidden_ip(ip)
        };

        let resolved_addrs: Vec<SocketAddr> = if let Ok(ip) = host_clean.parse::<IpAddr>() {
            if ip_is_blocked(ip) {
                return Err(AppError::SsrfBlocked(format!(
                    "Outbound request to forbidden IP {ip} blocked by SSRF policy"
                )));
            }
            vec![SocketAddr::new(ip, port)]
        } else {
            let addrs_iter = tokio::time::timeout(
                Duration::from_secs(3),
                tokio::net::lookup_host((host_clean, port)),
            )
            .await
            .map_err(|_| AppError::SsrfBlocked("DNS resolution timed out".to_string()))?
            .map_err(|e| AppError::SsrfBlocked(format!("DNS resolution failed: {e}")))?;

            let addrs: Vec<SocketAddr> = addrs_iter.collect();
            if addrs.is_empty() {
                return Err(AppError::SsrfBlocked(
                    "DNS resolution returned no addresses".to_string(),
                ));
            }
            for addr in &addrs {
                if ip_is_blocked(addr.ip()) {
                    return Err(AppError::SsrfBlocked(format!(
                        "Outbound request resolved to forbidden IP {} (blocked by SSRF policy)",
                        addr.ip()
                    )));
                }
            }
            addrs
        };

        let client = reqwest::Client::builder()
            .connect_timeout(compute_connect_timeout(timeout))
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(host_clean, &resolved_addrs)
            .build()
            .map_err(|e| AppError::Internal(format!("Failed building HTTP client: {e}")))?;

        Ok((url, client))
    }
}

pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6),
    }
}

fn is_forbidden_ipv4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || o[0] == 0
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        // CGNAT 100.64.0.0/10
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        // Benchmarking 198.18.0.0/15
        || (o[0] == 198 && (o[1] & 0b1111_1110) == 18)
        // IETF protocol assignments 192.0.0.0/24
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
}

fn is_forbidden_ipv6(v6: Ipv6Addr) -> bool {
    let segs = v6.segments();
    if v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        // Link-local fe80::/10
        || (segs[0] & 0xffc0) == 0xfe80
        // Deprecated IPv6 site-local fec0::/10 (RFC 3879)
        || (segs[0] & 0xffc0) == 0xfec0
        // Unique local fc00::/7
        || (segs[0] & 0xfe00) == 0xfc00
        // Local-use NAT64 64:ff9b:1::/48 (RFC 8215)
        || (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001)
        // Documentation 2001:db8::/32
        || (segs[0] == 0x2001 && segs[1] == 0x0db8)
    {
        return true;
    }

    if let Some(mapped) = v6.to_ipv4_mapped() {
        if is_forbidden_ipv4(mapped) {
            return true;
        }
    }

    if let Some(compat) = v6.to_ipv4() {
        if is_forbidden_ipv4(compat) {
            return true;
        }
    }

    // IPv4-translated IPv6 ::ffff:0:0/96 (RFC 2765)
    if segs[0..6] == [0, 0, 0, 0, 0xffff, 0] {
        let embedded = Ipv4Addr::from(((segs[6] as u32) << 16) | (segs[7] as u32));
        if is_forbidden_ipv4(embedded) {
            return true;
        }
    }

    // Well-known NAT64 64:ff9b::/96 (RFC 6052)
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
        let embedded = Ipv4Addr::from(((segs[6] as u32) << 16) | (segs[7] as u32));
        if is_forbidden_ipv4(embedded) {
            return true;
        }
    }

    // 6to4 2002::/16 (RFC 3056): embedded IPv4 in segs[1..3]
    if segs[0] == 0x2002 {
        let embedded = Ipv4Addr::from(((segs[1] as u32) << 16) | (segs[2] as u32));
        if is_forbidden_ipv4(embedded) {
            return true;
        }
    }

    // Teredo 2001:0000::/32 (RFC 4380): XOR-inverted client IPv4 in segs[6..8]
    if segs[0] == 0x2001 && segs[1] == 0x0000 {
        let embedded = Ipv4Addr::from(
            (((segs[6] ^ 0xffff) as u32) << 16) | ((segs[7] ^ 0xffff) as u32),
        );
        if is_forbidden_ipv4(embedded) {
            return true;
        }
    }

    false
}

pub fn compute_connect_timeout(timeout: Duration) -> Duration {
    let cap = Duration::from_secs(5);
    if timeout > cap {
        cap
    } else {
        timeout
            .saturating_sub(Duration::from_millis(500))
            .max(timeout / 2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_connect_timeout_stays_strictly_below_total_timeout_at_5s_minimum() {
        let ct_120 = compute_connect_timeout(Duration::from_secs(120));
        assert_eq!(ct_120, Duration::from_secs(5));

        let ct_5 = compute_connect_timeout(Duration::from_secs(5));
        assert!(
            ct_5 < Duration::from_secs(5) && ct_5 >= Duration::from_secs(4),
            "At 5s minimum timeout, connect_timeout ({ct_5:?}) must be strictly < 5s so reqwest classifies blackholed connects with is_connect() == true"
        );

        let ct_1 = compute_connect_timeout(Duration::from_secs(1));
        assert!(
            ct_1 < Duration::from_secs(1) && ct_1 >= Duration::from_millis(400),
            "At 1s timeout, connect_timeout ({ct_1:?}) must remain strictly < 1s"
        );
    }
}
