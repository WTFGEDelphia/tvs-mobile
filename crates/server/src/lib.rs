//! HTTP serving: a public subscription surface and an admin surface,
//! bound on separate listeners by the CLI.
//!
//! The public surface serves `/healthz` and
//! `/s/<token>/sub/<client>/<scope>[-fast].<ext>`. Tokens are scoped:
//! a `family` token can never read `adult`/`all`. No request logging
//! middleware is installed, so token-bearing paths never reach a log.
//!
//! The admin surface serves the embedded `/admin` page and `/api/v1`.
//! A single admin token (stored only as a SHA-256 hash) exchanges for a
//! session cookie (`HttpOnly`, `SameSite=Strict`) plus a CSRF token
//! that cookie-authenticated mutations must present; `Authorization:
//! Bearer <admin token>` also authenticates API calls directly.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use tvs_mobile_adapters::{Client, Scope, render_filtered, render_scored};
use tvs_mobile_core::{AdultStatus, SourceGroup};
use tvs_mobile_probe::SpeedTier;
use tvs_mobile_store::{
    SeedRecord, SeedSource, Store, ct_eq, merge_seeds, now_unix, random_hex, sha256_hex,
};

/// Refresh callback supplied by the CLI: fetch seeds, aggregate, probe,
/// persist, and push the new data into [`AppState::set_data`]. Returns a
/// human-readable outcome detail for the job record.
pub type RefreshFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> + Send + Sync>;

/// Serving switches from configuration.
#[derive(Debug, Clone)]
pub struct ServerSettings {
    /// Adult tier enabled; when false, adult/all subscriptions 404.
    pub adult_enabled: bool,
    /// Probing enabled; when false, `-fast` subscriptions 404.
    pub probe_enabled: bool,
    /// Adult sources probed; gates adult/all `-fast`.
    pub probe_adult: bool,
    /// Vantage point whose probe results rank subscriptions.
    pub vantage: String,
    /// Public base URL subscriptions are served from, when it differs
    /// from the admin origin (separate domains). The admin page uses
    /// it to build subscription links; empty means same origin.
    pub public_base_url: String,
    /// Seeds declared in the config file; the admin API merges them
    /// with DB-managed seeds (DB wins on name clash).
    pub config_seeds: Vec<SeedRecord>,
}

/// In-memory serving data, swapped wholesale on each refresh.
#[derive(Debug, Default)]
pub struct RuntimeData {
    /// Aggregated groups (overrides applied).
    pub groups: Vec<SourceGroup>,
    /// Probe scores by `api_url`.
    pub scores: HashMap<String, i64>,
    /// `api_url`s in the Fast tier (the `-fast` subset membership).
    pub fast_urls: HashSet<String>,
    /// Snapshot save time, unix seconds.
    pub snapshot_at: Option<i64>,
    /// Last refresh attempt time, unix seconds.
    pub last_refresh_at: Option<i64>,
    /// Last refresh error, when it failed.
    pub last_error: Option<String>,
}

#[derive(Debug)]
struct Session {
    csrf: String,
    expires_at: i64,
}

#[derive(Debug, Default)]
struct LoginGuard {
    failures: u32,
    locked_until: i64,
    last_failure_at: i64,
}

/// Shared server state for both listeners.
pub struct AppState {
    store: Arc<Store>,
    settings: ServerSettings,
    admin_hash: String,
    data: RwLock<RuntimeData>,
    sessions: Mutex<HashMap<String, Session>>,
    login: Mutex<HashMap<IpAddr, LoginGuard>>,
    refreshing: AtomicBool,
    refresh_fn: RwLock<Option<RefreshFn>>,
    /// Serializes override changes against a refresh landing its
    /// snapshot: whichever runs second sees the other's ruling.
    override_lock: Mutex<()>,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("settings", &self.settings)
            .field("refreshing", &self.is_refreshing())
            .finish_non_exhaustive()
    }
}

impl AppState {
    /// Build state. `admin_hash` is the SHA-256 hex of the admin token.
    #[must_use]
    pub fn new(store: Arc<Store>, settings: ServerSettings, admin_hash: String) -> Arc<Self> {
        Arc::new(Self {
            store,
            settings,
            admin_hash,
            data: RwLock::new(RuntimeData::default()),
            sessions: Mutex::new(HashMap::new()),
            login: Mutex::new(HashMap::new()),
            refreshing: AtomicBool::new(false),
            refresh_fn: RwLock::new(None),
            override_lock: Mutex::new(()),
        })
    }

    /// The backing store.
    #[must_use]
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    /// Replace the serving data (startup snapshot load and refresh).
    ///
    /// # Panics
    /// Panics if the data lock is poisoned.
    pub fn set_data(&self, data: RuntimeData) {
        *self.data.write().expect("data lock") = data;
    }

    /// Land a finished refresh: re-read the override table and apply
    /// it to `groups` before persisting the snapshot and swapping
    /// serving data, all under the same lock `set_override` takes.
    /// An override ruled while the refresh was probing therefore
    /// survives the refresh instead of being overwritten by the
    /// stale groups the refresh aggregated minutes earlier.
    ///
    /// # Errors
    /// Returns a message on database failure.
    ///
    /// # Panics
    /// Panics if an internal lock is poisoned.
    pub fn commit_refresh(
        &self,
        groups: Vec<SourceGroup>,
        scores: HashMap<String, i64>,
        fast_urls: HashSet<String>,
        now: i64,
    ) -> Result<Vec<SourceGroup>, String> {
        let _guard = self.override_lock.lock().expect("override lock");
        let groups = apply_overrides(groups, &self.store.overrides()?);
        self.store.save_snapshot(&groups, now)?;
        self.set_data(RuntimeData {
            groups: groups.clone(),
            scores,
            fast_urls,
            snapshot_at: Some(now),
            last_refresh_at: Some(now),
            last_error: None,
        });
        Ok(groups)
    }

    /// Install the refresh callback (CLI wiring).
    ///
    /// # Panics
    /// Panics if the refresh lock is poisoned.
    pub fn set_refresh_fn(&self, refresh: RefreshFn) {
        *self.refresh_fn.write().expect("refresh lock") = Some(refresh);
    }

    /// Whether a refresh is currently running.
    #[must_use]
    pub fn is_refreshing(&self) -> bool {
        self.refreshing.load(Ordering::SeqCst)
    }

    /// Start a refresh if none is running (single-flight).
    ///
    /// # Errors
    /// Returns a message when a refresh is already running or no
    /// refresh callback is installed.
    ///
    /// # Panics
    /// Panics if an internal lock is poisoned.
    pub fn trigger_refresh(self: &Arc<Self>) -> Result<(), String> {
        let refresh = self
            .refresh_fn
            .read()
            .expect("refresh lock")
            .clone()
            .ok_or_else(|| "refresh not configured".to_owned())?;
        if self
            .refreshing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("refresh already running".to_owned());
        }
        let state = self.clone();
        tokio::spawn(async move {
            // Drop guard: a panic anywhere in the refresh (or in the
            // bookkeeping below) must not wedge `refreshing` forever.
            let _guard = RefreshGuard(state.clone());
            let outcome = refresh().await;
            let now = now_unix();
            {
                let mut data = state.data.write().expect("data lock");
                data.last_refresh_at = Some(now);
                data.last_error = outcome.as_ref().err().cloned();
            }
            let detail = match &outcome {
                Ok(detail) => format!("ok: {detail}"),
                Err(error) => format!("error: {error}"),
            };
            if let Err(e) = state.store.record_job("refresh", &detail, now) {
                eprintln!("warning: record refresh job: {e}");
            }
        });
        Ok(())
    }
}

/// Resets the single-flight flag on drop, panic included.
struct RefreshGuard(Arc<AppState>);

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        self.0.refreshing.store(false, Ordering::SeqCst);
    }
}

/// Apply persisted manual overrides, rebuilding groups so each
/// override is set before its source re-enters a group.
#[must_use]
pub fn apply_overrides<S: std::hash::BuildHasher>(
    groups: Vec<SourceGroup>,
    overrides: &HashMap<String, AdultStatus, S>,
) -> Vec<SourceGroup> {
    groups
        .into_iter()
        .map(|group| {
            SourceGroup::new(
                group
                    .members()
                    .iter()
                    .cloned()
                    .map(|mut source| {
                        source.set_manual_override(overrides.get(source.api_url()).copied());
                        source
                    })
                    .collect(),
            )
        })
        .collect()
}

/// Public router: health and token-protected subscriptions.
pub fn public_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/s/{token}/sub/{client}/{file}", get(subscription))
        .with_state(state)
}

/// Admin router: embedded page plus the JSON API.
pub fn admin_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/admin", get(admin_page))
        .route("/api/v1/login", post(login))
        .route("/api/v1/logout", post(logout))
        .route("/api/v1/status", get(status))
        .route("/api/v1/sources", get(sources))
        .route("/api/v1/refresh", post(refresh))
        .route(
            "/api/v1/subscriptions/tokens",
            get(list_tokens).post(issue_token),
        )
        .route("/api/v1/subscriptions/tokens/{id}", delete(revoke_token))
        .route("/api/v1/overrides", put(set_override))
        .route("/api/v1/seeds", get(list_seeds).post(create_seed))
        .route("/api/v1/seeds/{name}", delete(delete_seed))
        .with_state(state)
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

async fn healthz(State(state): State<Arc<AppState>>) -> Response {
    let data = state.data.read().expect("data lock");
    Json(json!({
        "status": "ok",
        "groups": data.groups.len(),
        "snapshot_at": data.snapshot_at,
    }))
    .into_response()
}

fn client_of(name: &str) -> Option<Client> {
    Client::ALL.into_iter().find(|c| c.file_stem() == name)
}

fn scope_of(name: &str) -> Option<Scope> {
    Scope::ALL.into_iter().find(|s| s.file_stem() == name)
}

async fn subscription(
    State(state): State<Arc<AppState>>,
    Path((token, client_name, file)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(client) = client_of(&client_name) else {
        return json_error(StatusCode::NOT_FOUND, "unknown client");
    };
    let Some((stem, ext)) = file.rsplit_once('.') else {
        return json_error(StatusCode::NOT_FOUND, "unknown document");
    };
    if ext != client.extension() {
        return json_error(StatusCode::NOT_FOUND, "unknown document");
    }
    let (scope_name, fast) = match stem.strip_suffix("-fast") {
        Some(base) => (base, true),
        None => (stem, false),
    };
    let Some(scope) = scope_of(scope_name) else {
        return json_error(StatusCode::NOT_FOUND, "unknown scope");
    };
    // Verify the token before judging the tier: an unauthenticated
    // caller must not learn from a 404-vs-401 split whether the
    // adult tier (or probing) is enabled.
    match state.store.verify_token(&token, scope_name, now_unix()) {
        Ok(true) => {}
        Ok(false) => return json_error(StatusCode::UNAUTHORIZED, "invalid token"),
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
    if scope != Scope::Family && !state.settings.adult_enabled {
        return json_error(StatusCode::NOT_FOUND, "adult tier disabled");
    }
    if fast && !state.settings.probe_enabled {
        return json_error(StatusCode::NOT_FOUND, "probing disabled");
    }
    if fast && scope != Scope::Family && !state.settings.probe_adult {
        return json_error(StatusCode::NOT_FOUND, "adult probing disabled");
    }
    let doc = {
        let data = state.data.read().expect("data lock");
        if fast {
            render_filtered(
                &data.groups,
                client,
                scope,
                &data.scores,
                Some(&data.fast_urls),
            )
        } else {
            render_scored(&data.groups, client, scope, &data.scores)
        }
    };
    let etag = format!("\"{}\"", sha256_hex(doc.as_bytes()));
    if let Some(inm) = headers.get(header::IF_NONE_MATCH)
        && inm.to_str().is_ok_and(|v| v == etag)
    {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, "private, no-cache".to_owned()),
            ],
        )
            .into_response();
    }
    let content_type = match client {
        Client::LibreTv | Client::TvBox | Client::Drpy => "application/json; charset=utf-8",
        Client::LunaTv | Client::Plain => "text/plain; charset=utf-8",
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type.to_owned()),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, "private, no-cache".to_owned()),
        ],
        doc,
    )
        .into_response()
}

async fn admin_page() -> Response {
    // Per-request nonce: the page is one embedded file with inline
    // script/style, and the admin surface is reachable through the
    // reverse proxy, so 'unsafe-inline' is not good enough. The
    // nonce is substituted into the script/style tags; there are no
    // inline style attributes or event handlers.
    // A predictable fallback nonce would defeat the CSP, so a
    // randomness failure is a 500, not a degraded page.
    let Ok(nonce) = random_hex(16) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "nonce generation failed").into_response();
    };
    let html = include_str!("admin.html").replace("__CSP_NONCE__", &nonce);
    let csp = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; \
         style-src 'nonce-{nonce}'; connect-src 'self'; \
         img-src 'self' data:; base-uri 'none'; form-action 'self'; \
         frame-ancestors 'none'"
    );
    (
        [
            (header::CONTENT_SECURITY_POLICY, csp),
            (header::X_FRAME_OPTIONS, "DENY".to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ],
        Html(html),
    )
        .into_response()
}

/// How a request authenticated; cookie sessions need CSRF on mutations.
enum Auth {
    Bearer,
    Session { csrf: String },
}

fn authenticate(state: &AppState, headers: &HeaderMap) -> Option<Auth> {
    if let Some(value) = headers.get(header::AUTHORIZATION)
        && let Ok(value) = value.to_str()
        && let Some(token) = value.strip_prefix("Bearer ")
        && ct_eq(&sha256_hex(token.as_bytes()), &state.admin_hash)
    {
        return Some(Auth::Bearer);
    }
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    let session_id = cookie
        .split(';')
        .find_map(|part| part.trim().strip_prefix("tvs_session=").map(str::to_owned))?;
    let mut sessions = state.sessions.lock().expect("sessions lock");
    let now = now_unix();
    sessions.retain(|_, session| session.expires_at >= now);
    let session = sessions.get(&sha256_hex(session_id.as_bytes()))?;
    Some(Auth::Session {
        csrf: session.csrf.clone(),
    })
}

/// Gate for admin API handlers. `mutation` requests authenticated by
/// cookie must carry the session CSRF token.
fn require_auth(state: &AppState, headers: &HeaderMap, mutation: bool) -> Result<(), Response> {
    match authenticate(state, headers) {
        None => Err(json_error(StatusCode::UNAUTHORIZED, "login required")),
        Some(Auth::Bearer) => Ok(()),
        Some(Auth::Session { csrf }) => {
            if mutation {
                let presented = headers
                    .get("x-csrf-token")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if !ct_eq(presented, &csrf) {
                    return Err(json_error(
                        StatusCode::FORBIDDEN,
                        "missing or bad CSRF token",
                    ));
                }
            }
            Ok(())
        }
    }
}

#[derive(Deserialize)]
struct LoginBody {
    token: String,
}

async fn login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<LoginBody>,
) -> Response {
    let now = now_unix();
    // Lockout is per source address: one noisy peer must not lock the
    // admin out.
    let ip = peer.ip();
    {
        let mut guards = state.login.lock().expect("login lock");
        guards.retain(|_, guard| guard.locked_until > now || now - guard.last_failure_at < 3600);
        if guards
            .get(&ip)
            .is_some_and(|guard| guard.locked_until > now)
        {
            return json_error(StatusCode::TOO_MANY_REQUESTS, "login locked, retry later");
        }
    }
    if !ct_eq(&sha256_hex(body.token.as_bytes()), &state.admin_hash) {
        let mut guards = state.login.lock().expect("login lock");
        let guard = guards.entry(ip).or_default();
        guard.failures += 1;
        guard.last_failure_at = now;
        if guard.failures >= 5 {
            guard.failures = 0;
            guard.locked_until = now + 60;
        }
        return json_error(StatusCode::UNAUTHORIZED, "bad admin token");
    }
    state.login.lock().expect("login lock").remove(&ip);
    let (Ok(session_id), Ok(csrf)) = (random_hex(32), random_hex(16)) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "rng failed");
    };
    let mut sessions = state.sessions.lock().expect("sessions lock");
    sessions.retain(|_, session| session.expires_at >= now);
    sessions.insert(
        sha256_hex(session_id.as_bytes()),
        Session {
            csrf: csrf.clone(),
            expires_at: now + 86_400,
        },
    );
    (
        StatusCode::OK,
        [(
            header::SET_COOKIE,
            format!("tvs_session={session_id}; HttpOnly; SameSite=Strict; Path=/; Max-Age=86400"),
        )],
        Json(json!({ "csrf_token": csrf })),
    )
        .into_response()
}

async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = require_auth(&state, &headers, true) {
        return response;
    }
    if let Some(cookie) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok())
        && let Some(session_id) = cookie
            .split(';')
            .find_map(|part| part.trim().strip_prefix("tvs_session="))
    {
        state
            .sessions
            .lock()
            .expect("sessions lock")
            .remove(&sha256_hex(session_id.as_bytes()));
    }
    Json(json!({ "ok": true })).into_response()
}

async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = require_auth(&state, &headers, false) {
        return response;
    }
    let (mut family, mut adult, mut mixed, mut unknown) = (0, 0, 0, 0);
    let (groups, snapshot_at, last_refresh_at, last_error) = {
        let data = state.data.read().expect("data lock");
        for group in &data.groups {
            // A group serving the family tier counts as family even
            // when an unknown sibling makes its group status stricter
            // (mixed/adult siblings block family), so the four counts
            // sum to the group total.
            if group.family().is_some() {
                family += 1;
                continue;
            }
            match group.effective_status() {
                AdultStatus::NonAdult => family += 1,
                AdultStatus::AdultOnly => adult += 1,
                AdultStatus::Mixed => mixed += 1,
                AdultStatus::Unknown => unknown += 1,
            }
        }
        (
            data.groups.len(),
            data.snapshot_at,
            data.last_refresh_at,
            data.last_error.clone(),
        )
    };
    let jobs: Vec<Value> = state
        .store
        .jobs()
        .unwrap_or_default()
        .iter()
        .map(|job| {
            json!({
                "name": job.name,
                "last_run_at": job.last_run_at,
                "detail": job.detail,
            })
        })
        .collect();
    Json(json!({
        "groups": groups,
        "family": family,
        "adult": adult,
        "mixed": mixed,
        "unknown": unknown,
        "snapshot_at": snapshot_at,
        "last_refresh_at": last_refresh_at,
        "last_error": last_error,
        "refreshing": state.is_refreshing(),
        "adult_enabled": state.settings.adult_enabled,
        "probe_enabled": state.settings.probe_enabled,
        "probe_adult": state.settings.probe_adult,
        "vantage": state.settings.vantage,
        "public_base_url": state.settings.public_base_url,
        "jobs": jobs,
    }))
    .into_response()
}

async fn sources(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = require_auth(&state, &headers, false) {
        return response;
    }
    let probes: HashMap<String, Value> = state
        .store
        .probe_results(&state.settings.vantage)
        .unwrap_or_default()
        .into_iter()
        .map(|result| {
            let tier = match result.tier() {
                SpeedTier::Fast => "fast",
                SpeedTier::Ok => "ok",
                SpeedTier::Slow => "slow",
            };
            (
                result.api_url.clone(),
                json!({
                    "ok": result.ok,
                    "latency_ms": result.latency_ms,
                    "bandwidth_bps": result.bandwidth_bps,
                    "throughput_bps": result.throughput_bps,
                    "ttfb_ms": result.ttfb_ms,
                    "tier": tier,
                    "score": result.score(),
                    "error": result.error,
                }),
            )
        })
        .collect();
    let liveness = state
        .store
        .liveness_map(&state.settings.vantage)
        .unwrap_or_default();
    let data = state.data.read().expect("data lock");
    let mut out = Vec::new();
    for group in &data.groups {
        for member in group.members() {
            let mut probe = probes.get(member.api_url()).cloned();
            if let (Some(probe), Some(state_name)) =
                (probe.as_mut(), liveness.get(member.api_url()))
            {
                probe["liveness"] = json!(format!("{state_name:?}").to_lowercase());
            }
            out.push(json!({
                "name": member.name(),
                "api_url": member.api_url(),
                "status": member.effective_status().as_str(),
                "classified": member.classified_status().as_str(),
                "override": member.manual_override().map(AdultStatus::as_str),
                "group_status": group.effective_status().as_str(),
                "detail_url": member.detail_url(),
                "site_type": member.site_type(),
                "probe": probe,
            }));
        }
    }
    Json(json!({ "sources": out })).into_response()
}

fn seed_json(seed: &SeedRecord, source: SeedSource) -> Value {
    json!({
        "name": seed.name,
        "url": seed.url,
        "format": seed.format,
        "tier": seed.tier,
        "subtract": seed.subtract,
        "enabled": seed.enabled,
        "source": source.as_str(),
    })
}

async fn list_seeds(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = require_auth(&state, &headers, false) {
        return response;
    }
    match state.store.list_seeds() {
        Ok(db) => {
            let seeds: Vec<Value> = merge_seeds(&state.settings.config_seeds, &db)
                .iter()
                .map(|(seed, source)| seed_json(seed, *source))
                .collect();
            Json(json!({ "seeds": seeds })).into_response()
        }
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

#[derive(Deserialize)]
struct SeedBody {
    name: String,
    url: String,
    format: String,
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    subtract: Option<String>,
    #[serde(default = "default_true")]
    enabled: bool,
}

fn default_true() -> bool {
    true
}

async fn create_seed(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SeedBody>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers, true) {
        return response;
    }
    let name = body.name.trim().to_owned();
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "seed name must be 1-64 chars of [A-Za-z0-9._-]",
        );
    }
    let url = body.url.trim().to_owned();
    if !(url.starts_with("https://") || url.starts_with("http://")) || url.len() > 2048 {
        return json_error(StatusCode::BAD_REQUEST, "seed url must be http(s)");
    }
    if !matches!(
        body.format.as_str(),
        "libretv" | "lunatv" | "tvbox" | "plain"
    ) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "format must be libretv|lunatv|tvbox|plain",
        );
    }
    let tier = body.tier.unwrap_or_else(|| "unknown".to_owned());
    if !matches!(tier.as_str(), "non_adult" | "adult" | "mixed" | "unknown") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "tier must be non_adult|adult|mixed|unknown",
        );
    }
    let subtract = body
        .subtract
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if let Some(target) = &subtract {
        if target == &name {
            return json_error(StatusCode::BAD_REQUEST, "subtract cannot reference itself");
        }
        let db = state.store.list_seeds().unwrap_or_default();
        let known = merge_seeds(&state.settings.config_seeds, &db)
            .iter()
            .any(|(seed, _)| &seed.name == target);
        if !known {
            return json_error(
                StatusCode::BAD_REQUEST,
                "subtract references an unknown seed",
            );
        }
    }
    if !body.enabled {
        let referrers = subtract_referrers(&state, &name);
        if !referrers.is_empty() {
            return json_error(
                StatusCode::BAD_REQUEST,
                &format!(
                    "seed is referenced by subtract of {}; remove that reference first",
                    referrers.join(", ")
                ),
            );
        }
    }
    let seed = SeedRecord {
        name,
        url,
        format: body.format,
        tier,
        subtract,
        enabled: body.enabled,
    };
    match state.store.upsert_seed(&seed, now_unix()) {
        Ok(()) => (
            StatusCode::CREATED,
            Json(json!({ "seed": seed_json(&seed, SeedSource::Db) })),
        )
            .into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

/// Names of merged seeds whose `subtract` references `name`.
/// Deleting or disabling a referenced seed would break the diff, so
/// both operations are rejected while a reference exists.
fn subtract_referrers(state: &AppState, name: &str) -> Vec<String> {
    let db = state.store.list_seeds().unwrap_or_default();
    merge_seeds(&state.settings.config_seeds, &db)
        .iter()
        .filter(|(seed, _)| seed.name != name && seed.subtract.as_deref() == Some(name))
        .map(|(seed, _)| seed.name.clone())
        .collect()
}

async fn delete_seed(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers, true) {
        return response;
    }
    // Deleting a DB seed that shadows a config seed of the same name
    // leaves the config seed in place, so subtract references to the
    // name still resolve; only guard names with no config fallback.
    let has_config_fallback = state
        .settings
        .config_seeds
        .iter()
        .any(|seed| seed.name == name);
    if !has_config_fallback {
        let referrers = subtract_referrers(&state, &name);
        if !referrers.is_empty() {
            return json_error(
                StatusCode::BAD_REQUEST,
                &format!(
                    "seed is referenced by subtract of {}; remove that reference first",
                    referrers.join(", ")
                ),
            );
        }
    }
    match state.store.delete_seed(&name) {
        Ok(true) => Json(json!({ "deleted": true })).into_response(),
        Ok(false) => {
            if state
                .settings
                .config_seeds
                .iter()
                .any(|seed| seed.name == name)
            {
                json_error(
                    StatusCode::BAD_REQUEST,
                    "config seed: edit the config file to remove it",
                )
            } else {
                json_error(StatusCode::NOT_FOUND, "no such seed")
            }
        }
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

async fn refresh(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = require_auth(&state, &headers, true) {
        return response;
    }
    match state.trigger_refresh() {
        Ok(()) => (StatusCode::ACCEPTED, Json(json!({ "started": true }))).into_response(),
        Err(e) => json_error(StatusCode::CONFLICT, &e),
    }
}

async fn list_tokens(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = require_auth(&state, &headers, false) {
        return response;
    }
    match state.store.list_tokens() {
        Ok(tokens) => {
            let tokens: Vec<Value> = tokens
                .iter()
                .map(|token| {
                    json!({
                        "id": token.id,
                        "scope": token.scope,
                        "masked": token.masked,
                        "created_at": token.created_at,
                        "last_used_at": token.last_used_at,
                        "revoked_at": token.revoked_at,
                    })
                })
                .collect();
            Json(json!({ "tokens": tokens })).into_response()
        }
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

#[derive(Deserialize)]
struct IssueBody {
    scope: String,
}

async fn issue_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<IssueBody>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers, true) {
        return response;
    }
    if body.scope != "family" && !state.settings.adult_enabled {
        return json_error(StatusCode::NOT_FOUND, "adult tier disabled");
    }
    match state.store.issue_token(&body.scope, now_unix()) {
        Ok((id, token)) => {
            // The plaintext and full URLs are returned exactly once and
            // must not be cached anywhere along the way.
            let mut urls = serde_json::Map::new();
            for client in Client::ALL {
                urls.insert(
                    client.file_stem().to_owned(),
                    json!(format!(
                        "/s/{token}/sub/{}/{}.{}",
                        client.file_stem(),
                        body.scope,
                        client.extension()
                    )),
                );
            }
            (
                StatusCode::CREATED,
                [(header::CACHE_CONTROL, "no-store")],
                Json(json!({
                    "id": id,
                    "scope": body.scope,
                    "token": token,
                    "urls": urls,
                })),
            )
                .into_response()
        }
        Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
    }
}

async fn revoke_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers, true) {
        return response;
    }
    match state.store.revoke_token(id, now_unix()) {
        Ok(true) => Json(json!({ "revoked": true })).into_response(),
        Ok(false) => json_error(StatusCode::NOT_FOUND, "no active token with that id"),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

#[derive(Deserialize)]
struct OverrideBody {
    api_url: String,
    status: Option<String>,
}

async fn set_override(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<OverrideBody>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers, true) {
        return response;
    }
    let status = match body.status.as_deref() {
        None => None,
        Some(name) => match AdultStatus::from_name(name) {
            Some(status) => Some(status),
            None => return json_error(StatusCode::BAD_REQUEST, "unknown status"),
        },
    };
    // Serialize against a refresh landing its snapshot: the ruling
    // and the refresh's re-read of the override table must not
    // interleave, or the refresh overwrites this ruling.
    let _guard = state.override_lock.lock().expect("override lock");
    if let Err(e) = state.store.set_override(&body.api_url, status, now_unix()) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e);
    }
    // Apply immediately: rebuild groups with the full override map and
    // persist the snapshot so a restart keeps the ruling.
    let overrides = state.store.overrides().unwrap_or_default();
    let groups = {
        let mut data = state.data.write().expect("data lock");
        data.groups = apply_overrides(std::mem::take(&mut data.groups), &overrides);
        data.groups.clone()
    };
    if let Err(e) = state.store.save_snapshot(&groups, now_unix()) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e);
    }
    Json(json!({ "ok": true })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;
    use tvs_mobile_core::Source;

    const ADMIN: &str = "test-admin-token";

    fn fixture(adult_enabled: bool) -> (Arc<AppState>, String, String) {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let (_, family_token) = store.issue_token("family", 1).unwrap();
        let (_, adult_token) = store.issue_token("adult", 1).unwrap();
        let state = AppState::new(
            store,
            ServerSettings {
                adult_enabled,
                probe_enabled: true,
                probe_adult: true,
                vantage: "oci".to_owned(),
                public_base_url: String::new(),
                config_seeds: vec![SeedRecord {
                    name: "cfg".to_owned(),
                    url: "https://cfg.invalid/x.json".to_owned(),
                    format: "lunatv".to_owned(),
                    tier: "non_adult".to_owned(),
                    subtract: None,
                    enabled: true,
                }],
            },
            sha256_hex(ADMIN.as_bytes()),
        );
        state.set_data(RuntimeData {
            groups: vec![
                SourceGroup::single(Source::new(
                    "clean",
                    "https://a.invalid/api",
                    AdultStatus::NonAdult,
                )),
                SourceGroup::single(Source::new(
                    "adult",
                    "https://b.invalid/api",
                    AdultStatus::AdultOnly,
                )),
            ],
            scores: HashMap::new(),
            fast_urls: HashSet::from(["https://a.invalid/api".to_owned()]),
            snapshot_at: Some(1),
            last_refresh_at: None,
            last_error: None,
        });
        (state, family_token, adult_token)
    }

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[tokio::test]
    async fn seeds_api_auth_validation_and_merge() {
        let (state, _, _) = fixture(true);
        let app = admin_router(state);
        let auth = format!("Bearer {ADMIN}");
        // Unauthenticated list is rejected.
        let response = app
            .clone()
            .oneshot(Request::get("/api/v1/seeds").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        // Config seed is listed with source=config.
        let response = app
            .clone()
            .oneshot(
                Request::get("/api/v1/seeds")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let text = body_text(response).await;
        assert!(text.contains("\"cfg\"") && text.contains("\"config\""));
        // Invalid format / subtract are rejected.
        for body in [
            r#"{"name":"x","url":"https://x.invalid/a","format":"bogus"}"#,
            r#"{"name":"x","url":"ftp://x.invalid/a","format":"lunatv"}"#,
            r#"{"name":"x","url":"https://x.invalid/a","format":"lunatv","subtract":"nope"}"#,
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::post("/api/v1/seeds")
                        .header(header::AUTHORIZATION, &auth)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        }
        // Create a DB seed overriding the config name, then delete it;
        // deleting a pure config seed is a 400.
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/seeds")
                    .header(header::AUTHORIZATION, &auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"name":"cfg","url":"https://new.invalid/a.json","format":"libretv","tier":"mixed"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let response = app
            .clone()
            .oneshot(
                Request::get("/api/v1/seeds")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let text = body_text(response).await;
        assert!(text.contains("new.invalid") && text.contains("\"db\""));
        let response = app
            .clone()
            .oneshot(
                Request::delete("/api/v1/seeds/cfg")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = app
            .oneshot(
                Request::delete("/api/v1/seeds/cfg")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn seed_delete_and_disable_blocked_while_referenced() {
        let (state, _, _) = fixture(true);
        let app = admin_router(state);
        let auth = format!("Bearer {ADMIN}");
        let post = |body: &'static str| {
            Request::post("/api/v1/seeds")
                .header(header::AUTHORIZATION, &auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap()
        };
        // DB seed "plus" subtracts config seed "cfg".
        let response = app
            .clone()
            .oneshot(post(
                r#"{"name":"plus","url":"https://p.invalid/a.json","format":"lunatv","subtract":"cfg"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        // Disabling the referenced seed via upsert is rejected.
        let response = app
            .clone()
            .oneshot(post(
                r#"{"name":"cfg","url":"https://cfg.invalid/x.json","format":"lunatv","enabled":false}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(body_text(response).await.contains("plus"));
        // Deleting a referenced DB seed is rejected too: make "base"
        // referenced by "plus2", then try to delete "base".
        for body in [
            r#"{"name":"base","url":"https://b.invalid/a.json","format":"lunatv"}"#,
            r#"{"name":"plus2","url":"https://p2.invalid/a.json","format":"lunatv","subtract":"base"}"#,
        ] {
            let response = app.clone().oneshot(post(body)).await.unwrap();
            assert_eq!(response.status(), StatusCode::CREATED);
        }
        let response = app
            .clone()
            .oneshot(
                Request::delete("/api/v1/seeds/base")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(body_text(response).await.contains("plus2"));
        // A DB override of the referenced config seed "cfg" can be
        // deleted: the config seed remains, so "plus" still resolves.
        let response = app
            .clone()
            .oneshot(post(
                r#"{"name":"cfg","url":"https://cfg2.invalid/x.json","format":"lunatv"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let response = app
            .clone()
            .oneshot(
                Request::delete("/api/v1/seeds/cfg")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        // Removing the referrer first unblocks the delete.
        for name in ["plus2", "base"] {
            let response = app
                .clone()
                .oneshot(
                    Request::delete(format!("/api/v1/seeds/{name}"))
                        .header(header::AUTHORIZATION, &auth)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{name}");
        }
    }

    #[tokio::test]
    async fn subscription_scope_isolation_and_etag() {
        let (state, family, adult) = fixture(true);
        let app = public_router(state);
        let uri = format!("/s/{family}/sub/libretv/family.json");
        let response = app
            .clone()
            .oneshot(Request::get(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let etag = response
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(body_text(response).await.contains("clean"));

        // If-None-Match revalidation returns 304.
        let response = app
            .clone()
            .oneshot(
                Request::get(&uri)
                    .header(header::IF_NONE_MATCH, &etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

        // DRPY client route: JSON content type, parseable document.
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/s/{family}/sub/drpy/family.json"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json; charset=utf-8"
        );
        let doc: serde_json::Value = serde_json::from_str(&body_text(response).await).unwrap();
        assert!(doc["sites"].as_array().is_some_and(|s| !s.is_empty()));

        // Family token cannot read adult; adult token can.
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/s/{family}/sub/tvbox/adult.json"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/s/{adult}/sub/tvbox/adult-fast.json"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        // -fast subset is membership-filtered: adult source not in set.
        assert!(!body_text(response).await.contains("b.invalid"));

        let response = app
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn adult_disabled_404s_even_with_token() {
        let (state, _family, adult) = fixture(false);
        let app = public_router(state);
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/s/{adult}/sub/tvbox/adult.json"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        // An invalid token gets the same 401 as on the family tier:
        // no 404-vs-401 oracle for whether the adult tier is on.
        let response = app
            .oneshot(
                Request::get("/s/tvs_wrong/sub/tvbox/adult.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn override_ruled_during_refresh_survives_it() {
        let (state, family, _adult) = fixture(true);
        // The refresh aggregated these groups before the ruling below.
        let stale_groups = vec![
            SourceGroup::single(Source::new(
                "clean",
                "https://a.invalid/api",
                AdultStatus::NonAdult,
            )),
            SourceGroup::single(Source::new(
                "adult",
                "https://b.invalid/api",
                AdultStatus::AdultOnly,
            )),
        ];
        // Admin rules the clean source mixed while probing runs.
        let admin = admin_router(state.clone());
        let response = admin
            .oneshot(
                Request::put("/api/v1/overrides")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {ADMIN}"))
                    .body(Body::from(
                        json!({ "api_url": "https://a.invalid/api", "status": "mixed" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        // Refresh lands with its stale groups: the ruling must win in
        // both the serving data and the persisted snapshot.
        state
            .commit_refresh(stale_groups, HashMap::new(), HashSet::new(), 2)
            .unwrap();
        let public = public_router(state.clone());
        let response = public
            .oneshot(
                Request::get(format!("/s/{family}/sub/plain/family.txt"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(!body_text(response).await.contains("a.invalid"));
        let (snapshot, _) = state.store().load_snapshot().unwrap().unwrap();
        assert!(snapshot.iter().all(|group| {
            group.family().is_none()
                || group
                    .members()
                    .iter()
                    .all(|member| member.api_url() != "https://a.invalid/api")
        }));
    }

    #[tokio::test]
    async fn panicking_refresh_does_not_wedge_single_flight() {
        let (state, _family, _adult) = fixture(true);
        state.set_refresh_fn(Arc::new(|| Box::pin(async { panic!("refresh exploded") })));
        state.trigger_refresh().unwrap();
        for _ in 0..100 {
            if !state.is_refreshing() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!state.is_refreshing());
        // A later refresh can start again (and panic again, harmlessly).
        state.trigger_refresh().unwrap();
    }

    #[tokio::test]
    async fn admin_page_carries_security_headers() {
        let (state, _family, _adult) = fixture(true);
        let app = admin_router(state);
        let response = app
            .oneshot(Request::get("/admin").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert!(
            headers
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("frame-ancestors 'none'")
        );
        assert_eq!(headers.get(header::X_FRAME_OPTIONS).unwrap(), "DENY");
        assert_eq!(
            headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
        // CSP carries a per-request nonce matching the HTML, and no
        // 'unsafe-inline' for scripts.
        let csp = headers
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(!csp.contains("unsafe-inline"), "{csp}");
        let nonce = csp
            .split("script-src 'nonce-")
            .nth(1)
            .and_then(|rest| rest.split('\'').next())
            .expect("nonce in CSP")
            .to_owned();
        assert!(nonce.len() >= 16);
        let html = body_text(response).await;
        assert!(html.contains(&format!("nonce=\"{nonce}\"")));
        assert!(!html.contains("__CSP_NONCE__"));
        // A second request gets a different nonce.
        let (state, _f, _a) = fixture(true);
        let response = admin_router(state)
            .oneshot(Request::get("/admin").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let csp2 = response
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(!csp2.contains(&nonce), "nonce must rotate per request");
    }

    #[tokio::test]
    async fn admin_auth_csrf_and_token_issue() {
        let (state, _family, _adult) = fixture(true);
        let app = admin_router(state);

        // Unauthenticated API access is refused.
        let response = app
            .clone()
            .oneshot(Request::get("/api/v1/status").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // Bearer auth works for reads and mutations (no CSRF needed).
        let response = app
            .clone()
            .oneshot(
                Request::get("/api/v1/status")
                    .header(header::AUTHORIZATION, format!("Bearer {ADMIN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Login exchanges the admin token for cookie + CSRF.
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/login")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "token": ADMIN }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let login_body: Value = serde_json::from_str(&body_text(response).await).unwrap();
        let csrf = login_body["csrf_token"].as_str().unwrap().to_owned();

        // Cookie mutation without CSRF is refused; with CSRF it works.
        let issue = |with_csrf: bool| {
            let mut builder = Request::post("/api/v1/subscriptions/tokens")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, &cookie);
            if with_csrf {
                builder = builder.header("x-csrf-token", &csrf);
            }
            builder
                .body(Body::from(json!({ "scope": "family" }).to_string()))
                .unwrap()
        };
        let response = app.clone().oneshot(issue(false)).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = app.clone().oneshot(issue(true)).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let issued: Value = serde_json::from_str(&body_text(response).await).unwrap();
        assert!(issued["token"].as_str().unwrap().starts_with("tvs_"));
        assert!(
            issued["urls"]["tvbox"]
                .as_str()
                .unwrap()
                .ends_with("/sub/tvbox/family.json")
        );

        // Wrong admin token is refused.
        let response = app
            .oneshot(
                Request::post("/api/v1/login")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "token": "wrong" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn override_applies_immediately() {
        let (state, family, _adult) = fixture(true);
        let admin = admin_router(state.clone());
        let response = admin
            .oneshot(
                Request::put("/api/v1/overrides")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {ADMIN}"))
                    .body(Body::from(
                        json!({ "api_url": "https://a.invalid/api", "status": "mixed" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        // The formerly clean source leaves the family document at once.
        let public = public_router(state);
        let response = public
            .oneshot(
                Request::get(format!("/s/{family}/sub/plain/family.txt"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(!body_text(response).await.contains("a.invalid"));
    }
}
