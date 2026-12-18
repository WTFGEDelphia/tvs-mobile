//! Liveness and speed probing with SSRF policy enforced at three layers:
//! URL validation, a DNS resolver that rejects any non-global answer
//! (pinning the checked addresses, so no TOCTOU), and manual redirects
//! re-checked per hop. No proxy is ever used.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tvs_mobile_core::net::is_globally_routable;

/// Observation point a probe ran from. Results from different vantage
/// points are never merged: a source unreachable from `oci` may be fine
/// from `home`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vantage(pub String);

/// Liveness state for one source at one vantage point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// Last probe succeeded.
    Ok,
    /// One failure after success; still served, ranked down.
    Suspect,
    /// Repeated failures; dropped from subscriptions at this vantage.
    Unreachable,
}

impl Liveness {
    /// Advance the state machine on a probe outcome.
    #[must_use]
    pub fn advance(self, success: bool) -> Self {
        match (self, success) {
            (_, true) => Self::Ok,
            (Self::Ok, false) => Self::Suspect,
            (Self::Suspect | Self::Unreachable, false) => Self::Unreachable,
        }
    }
}

/// One probe measurement.
#[derive(Debug, Clone)]
pub struct ProbeResult {
    /// API URL probed.
    pub api_url: String,
    /// Vantage point id.
    pub vantage: Vantage,
    /// Whether the CMS API answered with a usable list.
    pub ok: bool,
    /// API latency in milliseconds, when measured.
    pub latency_ms: Option<u64>,
    /// Playlist BANDWIDTH (bits/s), when found.
    pub bandwidth_bps: Option<u64>,
    /// Measured segment throughput (bits/s), when measured.
    pub throughput_bps: Option<u64>,
    /// Time to first byte of the segment download, milliseconds.
    pub ttfb_ms: Option<u64>,
    /// Failure reason, when not ok.
    pub error: Option<String>,
}

impl ProbeResult {
    /// Ranking score: bitrate headroom dominates, latency breaks ties.
    /// Unreachable sources score below every reachable one.
    #[must_use]
    pub fn score(&self) -> i64 {
        if !self.ok {
            return -1_000_000;
        }
        // Headroom in per-mille, capped at 4x, integer math only.
        let headroom_milli: i64 = match (self.throughput_bps, self.bandwidth_bps) {
            (Some(t), Some(b)) if b > 0 => {
                i64::try_from((t.saturating_mul(1_000) / b).min(4_000)).unwrap_or(4_000)
            }
            // No bandwidth (measured or estimated): same neutral
            // headroom the tier classification assumes (Slow).
            _ => 500,
        };
        let latency_penalty =
            i64::try_from(self.latency_ms.unwrap_or(2_000).min(5_000) / 10).unwrap_or(500);
        headroom_milli * 10 - latency_penalty
    }
}

/// Speed tier from bitrate headroom (throughput / playlist BANDWIDTH).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeedTier {
    /// Headroom >= 2x.
    Fast,
    /// Headroom 1.2x..2x.
    Ok,
    /// Headroom < 1.2x, or unmeasured.
    Slow,
}

impl ProbeResult {
    /// Classify by headroom; unmeasured counts as slow.
    #[must_use]
    pub fn tier(&self) -> SpeedTier {
        match (self.throughput_bps, self.bandwidth_bps) {
            (Some(t), Some(b)) if b > 0 && t >= b.saturating_mul(2) => SpeedTier::Fast,
            (Some(t), Some(b)) if b > 0 && t.saturating_mul(10) >= b.saturating_mul(12) => {
                SpeedTier::Ok
            }
            _ => SpeedTier::Slow,
        }
    }
}

/// DNS resolver rejecting any answer containing a non-global address.
/// The addresses it returns are the ones reqwest connects to, which
/// closes the check-then-connect TOCTOU window.
#[derive(Debug)]
struct GlobalOnlyResolver;

impl reqwest::dns::Resolve for GlobalOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
                .collect();
            if addrs.is_empty() || addrs.iter().any(|a| !is_globally_routable(a.ip())) {
                return Err(format!("{host}: resolves to a non-global address").into());
            }
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// HTTP client with the SSRF policy baked in. Shared by seed fetching
/// and probing so there is exactly one policy implementation.
#[derive(Debug, Clone)]
pub struct PolicyClient {
    inner: reqwest::Client,
}

const BLOCKED_PORTS: &[u16] = &[
    22, 23, 25, 53, 111, 135, 139, 445, 2375, 2376, 3306, 3389, 5432, 5900, 6379, 9200, 9300,
    11_211, 27_017,
];

impl PolicyClient {
    /// Build the client. Installs the ring crypto provider.
    ///
    /// # Errors
    /// Returns a message when the TLS/client setup fails.
    pub fn new() -> Result<Self, String> {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        #[expect(deprecated, reason = "ring chosen deliberately over aws-lc")]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("tls versions: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let inner = reqwest::Client::builder()
            .dns_resolver(Arc::new(GlobalOnlyResolver))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .use_preconfigured_tls(tls)
            .timeout(Duration::from_secs(30))
            .user_agent("tvs-mobile/0.1")
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        Ok(Self { inner })
    }

    /// Validate a URL against the policy and return its normalized form.
    /// Callers must request the returned string, not the original, so
    /// what was checked is what gets fetched.
    ///
    /// # Errors
    /// Returns a message for non-http(s), userinfo, blocked ports, or
    /// non-global IP literals.
    pub fn check_url(raw: &str) -> Result<String, String> {
        let parsed = url::Url::parse(raw).map_err(|e| format!("{raw}: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!("{raw}: scheme not allowed"));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(format!("{raw}: userinfo not allowed"));
        }
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| format!("{raw}: missing port"))?;
        if BLOCKED_PORTS.contains(&port) {
            return Err(format!("{raw}: port {port} blocked"));
        }
        match parsed.host() {
            Some(url::Host::Ipv4(ip)) if !is_globally_routable(ip.into()) => {
                Err(format!("{raw}: non-global IP literal"))
            }
            Some(url::Host::Ipv6(ip)) if !is_globally_routable(ip.into()) => {
                Err(format!("{raw}: non-global IP literal"))
            }
            Some(_) => Ok(parsed.to_string()),
            None => Err(format!("{raw}: missing host")),
        }
    }

    /// GET with manual redirects (max 5), re-checking policy per hop,
    /// capping the body at `max_bytes`.
    ///
    /// # Errors
    /// Returns a message on policy, network, or size failure.
    pub async fn get_bytes(&self, raw_url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        let mut current = Self::check_url(raw_url)?;
        for _ in 0..=5 {
            let mut response = self
                .inner
                .get(&current)
                .send()
                .await
                .map_err(|e| format!("fetch {current}: {e}"))?;
            if response.status().is_redirection() {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| format!("fetch {current}: redirect without Location"))?
                    .to_owned();
                let joined = url::Url::parse(&current)
                    .and_then(|base| base.join(&location))
                    .map_err(|e| format!("redirect {location}: {e}"))?;
                current = Self::check_url(joined.as_str())?;
                continue;
            }
            if !response.status().is_success() {
                return Err(format!("fetch {current}: HTTP {}", response.status()));
            }
            let mut body = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| format!("fetch {current}: {e}"))?
            {
                body.extend_from_slice(&chunk);
                if body.len() > max_bytes {
                    return Err(format!("fetch {current}: body over {max_bytes} bytes"));
                }
            }
            return Ok(body);
        }
        Err(format!("fetch {raw_url}: too many redirects"))
    }

    /// GET reading at most `max_bytes`; hitting the cap is success with
    /// a truncated body (for throughput measurement), not an error.
    /// Returns (bytes, ttfb).
    ///
    /// # Errors
    /// Returns a message on policy or network failure.
    pub async fn get_bytes_capped(
        &self,
        raw_url: &str,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, Duration, Option<u64>), String> {
        let mut current = Self::check_url(raw_url)?;
        for _ in 0..=5 {
            let started = Instant::now();
            let mut response = self
                .inner
                .get(&current)
                .send()
                .await
                .map_err(|e| format!("fetch {current}: {e}"))?;
            let ttfb = started.elapsed();
            if response.status().is_redirection() {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| format!("fetch {current}: redirect without Location"))?
                    .to_owned();
                let joined = url::Url::parse(&current)
                    .and_then(|base| base.join(&location))
                    .map_err(|e| format!("redirect {location}: {e}"))?;
                current = Self::check_url(joined.as_str())?;
                continue;
            }
            if !response.status().is_success() {
                return Err(format!("fetch {current}: HTTP {}", response.status()));
            }
            let content_length = response.content_length();
            let mut body = Vec::new();
            while body.len() < max_bytes {
                match response.chunk().await {
                    Ok(Some(chunk)) => {
                        let take = (max_bytes - body.len()).min(chunk.len());
                        body.extend_from_slice(&chunk[..take]);
                    }
                    Ok(None) => break,
                    Err(e) => return Err(format!("fetch {current}: {e}")),
                }
            }
            return Ok((body, ttfb, content_length));
        }
        Err(format!("fetch {raw_url}: too many redirects"))
    }

    /// Probe one CMS source: list latency, then playlist bandwidth and
    /// first-segment throughput when a play URL is available.
    pub async fn probe_source(&self, api_url: &str, vantage: &Vantage) -> ProbeResult {
        let mut result = ProbeResult {
            api_url: api_url.to_owned(),
            vantage: vantage.clone(),
            ok: false,
            latency_ms: None,
            bandwidth_bps: None,
            throughput_bps: None,
            ttfb_ms: None,
            error: None,
        };
        let list_url = append_query(api_url, "ac=detail&pg=1");
        let started = Instant::now();
        let body = match self.get_bytes(&list_url, 4 * 1024 * 1024).await {
            Ok(body) => body,
            Err(e) => {
                result.error = Some(e);
                return result;
            }
        };
        result.latency_ms = Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        let text = String::from_utf8_lossy(&body);
        let Some(play_url) = extract_play_url(&text) else {
            // API answered but no playable item on page 1: still alive.
            result.ok = text.contains("\"list\"") || text.contains("<list");
            if !result.ok {
                result.error = Some("no list in API response".to_owned());
            }
            return result;
        };
        result.ok = true;
        self.measure_speed(&play_url, &mut result).await;
        result
    }

    async fn measure_speed(&self, play_url: &str, result: &mut ProbeResult) {
        if let Ok(playlist) = self.get_bytes(play_url, 1024 * 1024).await {
            let mut playlist = String::from_utf8_lossy(&playlist).into_owned();
            let mut playlist_url = play_url.to_owned();
            if playlist.contains("#EXT-X-STREAM-INF") {
                // Master playlist: follow the highest-BANDWIDTH variant
                // so measured segments match the recorded bandwidth.
                // If the media playlist cannot be fetched, abandon the
                // speed measurement instead of timing sub-playlists.
                let Some((bandwidth, variant)) = best_variant(&playlist, &playlist_url) else {
                    return;
                };
                result.bandwidth_bps = Some(bandwidth);
                match self.get_bytes(&variant, 1024 * 1024).await {
                    Ok(media) => {
                        playlist = String::from_utf8_lossy(&media).into_owned();
                        playlist_url = variant;
                    }
                    Err(_) => return,
                }
                if playlist.contains("#EXT-X-STREAM-INF") {
                    return;
                }
            } else {
                result.bandwidth_bps = parse_bandwidth(&playlist);
            }
            let segments = segments(&playlist, &playlist_url, 3);
            if !segments.is_empty() {
                let started = Instant::now();
                let mut total = 0usize;
                let mut ttfb = None;
                let mut estimated_bps: Option<u64> = None;
                for (segment, duration) in &segments {
                    match self.get_bytes_capped(segment, 4 * 1024 * 1024).await {
                        Ok((bytes, first, content_length)) => {
                            ttfb.get_or_insert(first);
                            total += bytes.len();
                            // Estimate bitrate from a fully-read segment
                            // and its EXTINF duration when the playlist
                            // carries no BANDWIDTH (the common CMS case).
                            // Full segment size from Content-Length when
                            // present (a 10s 1080p segment exceeds the
                            // read cap), else the fully-read body.
                            let full_len = content_length
                                .map(|len| usize::try_from(len).unwrap_or(usize::MAX))
                                .or_else(|| (bytes.len() < 4 * 1024 * 1024).then_some(bytes.len()));
                            if result.bandwidth_bps.is_none()
                                && estimated_bps.is_none()
                                && let Some(full_len) = full_len
                                && let Some(duration) = duration
                                && *duration > 0.0
                            {
                                #[expect(
                                    clippy::cast_possible_truncation,
                                    clippy::cast_precision_loss,
                                    clippy::cast_sign_loss,
                                    reason = "bitrate estimate from segment size"
                                )]
                                {
                                    estimated_bps = Some((full_len as f64 * 8.0 / duration) as u64);
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                if result.bandwidth_bps.is_none() {
                    result.bandwidth_bps = estimated_bps;
                }
                if total > 0 {
                    let secs = started.elapsed().as_secs_f64().max(0.001);
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_precision_loss,
                        clippy::cast_sign_loss,
                        reason = "throughput estimate, bounded by segment caps"
                    )]
                    {
                        result.throughput_bps = Some((total as f64 * 8.0 / secs) as u64);
                    }
                    result.ttfb_ms = ttfb.map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                }
            }
        }
    }
}

fn append_query(api_url: &str, query: &str) -> String {
    if api_url.contains('?') {
        format!("{api_url}&{query}")
    } else {
        format!("{api_url}?{query}")
    }
}

/// First http(s) play URL from a `MacCMS` detail response. Play URLs are
/// packed as `name$url#name$url` inside `vod_play_url`.
fn extract_play_url(text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let list = value.get("list")?.as_array()?;
    for item in list {
        if let Some(packed) = item.get("vod_play_url").and_then(serde_json::Value::as_str) {
            for part in packed.split(['#', '$']) {
                let part = part.trim();
                if (part.starts_with("http://") || part.starts_with("https://"))
                    && part.contains(".m3u8")
                {
                    return Some(part.to_owned());
                }
            }
        }
    }
    None
}

fn parse_bandwidth(playlist: &str) -> Option<u64> {
    playlist
        .lines()
        .filter_map(|line| {
            line.split("BANDWIDTH=")
                .nth(1)?
                .split([',', ' '])
                .next()?
                .parse::<u64>()
                .ok()
        })
        .max()
}

/// Highest-BANDWIDTH variant of a master playlist, resolved.
fn best_variant(playlist: &str, playlist_url: &str) -> Option<(u64, String)> {
    let mut best: Option<(u64, String)> = None;
    let mut pending: Option<u64> = None;
    for line in playlist.lines().map(str::trim) {
        if line.starts_with("#EXT-X-STREAM-INF") {
            pending = line
                .split("BANDWIDTH=")
                .nth(1)
                .and_then(|v| v.split([',', ' ']).next())
                .and_then(|v| v.parse().ok());
        } else if !line.is_empty()
            && !line.starts_with('#')
            && let Some(bandwidth) = pending.take()
            && best.as_ref().is_none_or(|(b, _)| bandwidth > *b)
            && let Ok(joined) = url::Url::parse(playlist_url).and_then(|base| base.join(line))
        {
            best = Some((bandwidth, joined.to_string()));
        }
    }
    best
}

/// First `limit` media segments with their EXTINF durations, resolved.
fn segments(playlist: &str, playlist_url: &str, limit: usize) -> Vec<(String, Option<f64>)> {
    let mut out = Vec::new();
    let mut duration: Option<f64> = None;
    for line in playlist.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            duration = rest.split(',').next().and_then(|v| v.parse().ok());
        } else if !line.is_empty()
            && !line.starts_with('#')
            && let Ok(joined) = url::Url::parse(playlist_url).and_then(|base| base.join(line))
        {
            out.push((joined.to_string(), duration.take()));
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn liveness_state_machine() {
        assert_eq!(Liveness::Ok.advance(false), Liveness::Suspect);
        assert_eq!(Liveness::Suspect.advance(false), Liveness::Unreachable);
        assert_eq!(Liveness::Unreachable.advance(true), Liveness::Ok);
    }

    #[test]
    fn score_prefers_headroom_then_latency() {
        let base = ProbeResult {
            api_url: "https://a.invalid/api".into(),
            vantage: Vantage("oci".into()),
            ok: true,
            latency_ms: Some(100),
            bandwidth_bps: Some(2_000_000),
            throughput_bps: Some(10_000_000),
            ttfb_ms: Some(50),
            error: None,
        };
        let mut slow = base.clone();
        slow.throughput_bps = Some(1_000_000);
        assert!(base.score() > slow.score());
        let mut dead = base.clone();
        dead.ok = false;
        assert!(dead.score() < slow.score());
    }

    #[test]
    fn check_url_policy() {
        assert!(PolicyClient::check_url("https://example.com/api").is_ok());
        assert!(PolicyClient::check_url("http://127.0.0.1/api").is_err());
        assert!(PolicyClient::check_url("http://[::1]/api").is_err());
        assert!(PolicyClient::check_url("https://user@example.com/").is_err());
        assert!(PolicyClient::check_url("https://example.com:2375/").is_err());
        assert!(PolicyClient::check_url("file:///etc/passwd").is_err());
        // Normalized form is returned for the actual request.
        assert_eq!(
            PolicyClient::check_url("HTTPS://EXAMPLE.COM/api").unwrap(),
            "https://example.com/api"
        );
    }

    #[test]
    fn playlist_parsing() {
        let playlist = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720\nhi.m3u8\n";
        assert_eq!(parse_bandwidth(playlist), Some(2_500_000));
        let (bandwidth, variant) =
            best_variant(playlist, "https://cdn.invalid/v/index.m3u8").unwrap();
        assert_eq!(bandwidth, 2_500_000);
        assert_eq!(variant, "https://cdn.invalid/v/hi.m3u8");
        let media = "#EXTM3U\n#EXTINF:6,\nseg1.ts\n#EXTINF:6,\nseg2.ts\n";
        assert_eq!(
            segments(media, "https://cdn.invalid/v/hi.m3u8", 3),
            vec![
                ("https://cdn.invalid/v/seg1.ts".to_owned(), Some(6.0)),
                ("https://cdn.invalid/v/seg2.ts".to_owned(), Some(6.0))
            ]
        );
    }

    #[test]
    fn extract_play_url_from_maccms() {
        let text = r#"{"list":[{"vod_play_url":"第1集$https://cdn.invalid/a/index.m3u8#第2集$https://cdn.invalid/b/index.m3u8"}]}"#;
        assert_eq!(
            extract_play_url(text).unwrap(),
            "https://cdn.invalid/a/index.m3u8"
        );
    }
}
