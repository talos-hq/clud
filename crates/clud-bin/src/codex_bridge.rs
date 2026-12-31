//! Authenticated loopback bridge used by Codex-provider launches through the
//! Claude harness (issue #626).

use crate::anthropic_usage::{Provider as AnthropicUsageProvider, StreamingUsage};
use crate::backend::ModelProvider;
use crate::bridge_log::{unix_ms, BridgeLog};
use crate::cache_health::{CacheHealth, CacheHealthTracker, TokenUsage, UsageTotals};
use crate::codex_history::{ConversationKey, ConversationRoute, ConversationStore, HistoryLimits};
use crate::codex_model::ModelSpec;
use crate::codex_pipeline::{Pipeline, PipelineError, ProviderFailure};
use crate::codex_sse::{InBandFailure, ProviderKind};
use crate::codex_upstream::{
    ApiKeyCredentials, CredentialSource, FailureClass, ImagesStreamOutcome, ResolvedCredentials,
    UpstreamClient, UpstreamConfig, UpstreamError, UpstreamFailure, UpstreamTarget,
};
use crate::failover::{FailoverLadder, FailoverRung};
use crate::provider_catalog;
use crate::provider_registry::AnthropicCompatRoute;
use crate::route_health::{RouteLedger, RouteState, RouteVerdict};
use crate::secret_redaction::stream::{lock_session, SharedSession};
use crate::serve_transport::SocketRegistry;
use crate::sync::{self, Deadline, JoinError, Mutex, MutexGuard, WaitError};

use crate::accept_retry::AcceptFailures;

mod cache_notices;
mod context_control;
mod diagnostics;
mod exhausted_cooldown;
use diagnostics::{Operation, RequestTrace};
mod proxy;
mod socket;
use base64::Engine as _;
use cache_notices::*;
use context_control::*;
use proxy::*;
use socket::BridgeSocket;
use std::collections::HashSet;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// The bridge must not be stricter than the endpoint it impersonates. Claude
/// Code sizes its requests against the real Anthropic API, so a cap below what
/// that API accepts turns a legitimate request into a bridge-only `413` that
/// looks like a client bug. A single base64 screenshot already exceeds the
/// fixture-era 1 MiB; see `a_representative_request_fits_the_body_cap`.
const DEFAULT_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_MAX_HEADER_BYTES: usize = 32 * 1024;
/// Header reads stay on a short absolute deadline: it is the slowloris
/// defence, and a well-behaved client sends its headers in one segment.
const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(5);
/// Body reads get their own budget. A large transcript or image upload is
/// legitimately slower than a header, but is still bounded.
const DEFAULT_BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// Streaming responses are governed by an *idle* timeout between frames, not
/// by a total deadline: a model that thinks for ten minutes before its first
/// token is healthy, whereas a socket that accepts no bytes for five minutes
/// is not. Phase 3 replaces the fixture frames but keeps this primitive.
const DEFAULT_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Maximum wait for the first upstream byte. It is deliberately generous:
/// lengthy model reasoning is healthy, but a timeout here still leaves the
/// downstream status uncommitted.
const DEFAULT_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(300);
/// Claude Code issues several requests at once: the foreground turn plus
/// parallel subagents and background side-model calls. Excess upstream turns
/// wait for an upstream concurrency permit rather than failing with 503.
///
/// Set to 8 (#3584) so one foreground streaming turn plus parallel subagents
/// and background side-model traffic do not head-of-line block each other.
/// Request workers are spawned lazily per accepted connection, so an idle
/// bridge holds zero worker threads regardless of this ceiling. Local
/// control-plane endpoints (`/v1/models`, `/v1/messages/count_tokens`,
/// `/_clud/context/*`, `/_clud/route/*`, `/healthz`) bypass this upstream
/// concurrency gate so hooks and model discovery never stall behind active
/// upstream streams.
const DEFAULT_MAX_CONCURRENCY: usize = 8;
/// Extra connection-worker headroom above `max_concurrency` so local
/// control-plane endpoints and queued upstream turns are accepted immediately
/// without head-of-line blocking in the kernel listen backlog while still
/// bounding total concurrent lazy worker threads.
const CONTROL_AND_QUEUE_CONNECTION_HEADROOM: usize = 32;
/// Periodic wakeup slice while waiting for an upstream concurrency permit so
/// waiters recheck shutdown promptly in addition to explicit condvar wakeups.
const ADMISSION_WAIT_SLICE: Duration = Duration::from_millis(100);
const ACCEPT_POLL: Duration = Duration::from_millis(5);
/// Upper bound on a single blocking read. Reads are resumed until their phase
/// deadline expires; the cap exists so a worker parked on a quiet socket still
/// observes shutdown promptly instead of holding teardown for its full budget.
const READ_POLL: Duration = Duration::from_millis(100);
/// Pseudo-status meaning "stop without replying": the connection is being torn
/// down, so there is nobody left to receive an error document.
pub(crate) const ABANDON: u16 = 0;

const BRIDGE_START_BUDGET: Duration = Duration::from_secs(5);
const BRIDGE_SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);
const REQUEST_SHUTDOWN_BUDGET: Duration = Duration::from_secs(4);
// Route, status and cache bookkeeping should release in-memory state quickly.
const STATE_LOCK_BUDGET: Duration = Duration::from_millis(100);
const STATE_HOLD_BUDGET: Duration = Duration::from_millis(250);
// The log serializes filesystem output, but a stalled disk must not park turns.
const LOG_LOCK_BUDGET: Duration = Duration::from_millis(500);
const LOG_HOLD_BUDGET: Duration = Duration::from_secs(1);

#[track_caller]
fn lock_state<T>(state: &Mutex<T>) -> Result<MutexGuard<'_, T>, WaitError> {
    state.lock_for(Deadline::after(STATE_LOCK_BUDGET), STATE_HOLD_BUDGET)
}

type SharedBridgeLog = Arc<Mutex<BridgeLog>>;
type SharedCacheHealth = Arc<Mutex<CacheHealthTracker>>;

pub(crate) const ANTHROPIC_MESSAGES_BASE_URL: &str = "https://api.anthropic.com";
pub const UNIFIED_GATEWAY_TOKEN_HEADER: &str = "X-Clud-Gateway-Token";

/// A launch-scoped multiplexer configuration. Secret material is intentionally
/// opaque in Debug output and never reaches launch plans or daemon wire state.
#[derive(Clone)]
pub struct UnifiedGatewayConfig {
    /// One entry per Anthropic-compatible provider (a `provider_registry`
    /// descriptor) whose key this launch holds. A provider without an entry is
    /// absent from discovery and refused if a stale picker selects it.
    anthropic_routes: Vec<AnthropicCompatRoute>,
    /// Test-only upstream replacements, kept apart from the routes so a key
    /// added after an override still lands on the overridden URL.
    route_base_url_overrides: Vec<(ModelProvider, String)>,
    codex_available: bool,
    anthropic_base_url: String,
    /// Ordered fallback routes. Empty by default, so a launch that did not ask
    /// for failover keeps exactly today's behavior and today's spend.
    failover: FailoverLadder,
    /// `--provider-only` (#1863): the OpenRouter upstream routing object every
    /// request forwarded to OpenRouter must carry. `None` leaves OpenRouter's
    /// own routing alone, which is the pre-#1863 behavior everywhere.
    upstream_routing: Option<crate::route_plan::ProviderRouting>,
    redaction: Option<SharedSession>,
    redaction_override: Option<bool>,
    launch_model: Option<(ModelProvider, String)>,
    /// Which routes can serve right now. Shared across connections because a
    /// route drained on one turn must stay drained for the next one, and
    /// launch-scoped because a wedged account in this session must never
    /// suppress a route in another.
    route_ledger: Arc<Mutex<RouteLedger>>,
}

impl UnifiedGatewayConfig {
    pub fn new(deepseek_api_key: Option<String>, codex_available: bool) -> Self {
        Self {
            anthropic_routes: Vec::new(),
            route_base_url_overrides: Vec::new(),
            codex_available,
            anthropic_base_url: ANTHROPIC_MESSAGES_BASE_URL.to_string(),
            failover: FailoverLadder::default(),
            upstream_routing: None,
            redaction: None,
            redaction_override: None,
            launch_model: None,
            route_ledger: Arc::new(Mutex::new(RouteLedger::new())),
        }
        .with_route(ModelProvider::DeepSeek, deepseek_api_key)
    }

    /// OpenRouter's key, when the launch has one. Absent leaves the route out
    /// of discovery entirely rather than advertising a row that cannot serve.
    pub fn with_openrouter(self, api_key: Option<String>) -> Self {
        self.with_route(ModelProvider::OpenRouter, api_key)
    }

    /// Set (or, with `None`, remove) one Anthropic-compatible provider's
    /// route. A provider with no registry descriptor has no direct route and
    /// is ignored: Claude is served natively and Codex through translation.
    pub fn with_route(mut self, provider: ModelProvider, api_key: Option<String>) -> Self {
        self.anthropic_routes
            .retain(|route| route.provider != provider);
        let Some(descriptor) = crate::provider_registry::descriptor_for(provider) else {
            return self;
        };
        if let Some(api_key) = api_key {
            let base_url = self
                .base_url_override(provider)
                .unwrap_or(descriptor.anthropic_base_url)
                .to_string();
            self.anthropic_routes.push(AnthropicCompatRoute {
                provider,
                base_url,
                api_key,
            });
        }
        self
    }

    fn base_url_override(&self, provider: ModelProvider) -> Option<&str> {
        self.route_base_url_overrides
            .iter()
            .find(|(candidate, _)| *candidate == provider)
            .map(|(_, url)| url.as_str())
    }

    fn override_route_base_url(&mut self, provider: ModelProvider, base_url: String) {
        self.route_base_url_overrides
            .retain(|(candidate, _)| *candidate != provider);
        for route in &mut self.anthropic_routes {
            if route.provider == provider {
                route.base_url = base_url.clone();
            }
        }
        self.route_base_url_overrides.push((provider, base_url));
    }

    /// The direct route for `provider`, when this launch holds its key.
    fn route_for(&self, provider: ModelProvider) -> Option<&AnthropicCompatRoute> {
        self.anthropic_routes
            .iter()
            .find(|route| route.provider == provider)
    }

    /// Whether the gateway can serve `provider` at all. The single source for
    /// discovery, the error-path ID list, and dispatch, so the three cannot
    /// disagree about which rows exist.
    fn provider_available(&self, provider: ModelProvider) -> bool {
        match provider {
            // Native Claude IDs pass through untouched and are never
            // advertised as clud rows.
            ModelProvider::Claude => false,
            ModelProvider::Codex => self.codex_available,
            other => self.route_for(other).is_some(),
        }
    }

    pub fn with_failover(mut self, failover: FailoverLadder) -> Self {
        self.failover = failover;
        self
    }

    /// The upstream routing object this gateway must inject (#1863).
    pub fn with_upstream_routing(
        mut self,
        routing: Option<crate::route_plan::ProviderRouting>,
    ) -> Self {
        self.upstream_routing = routing;
        self
    }

    /// Configure after credentials and test upstream overrides have resolved.
    pub fn with_redaction(
        mut self,
        explicit: Option<bool>,
    ) -> Result<Self, kernal_api::random::RandomError> {
        self.redaction_override = explicit;
        self.redaction = if explicit == Some(false) {
            None
        } else {
            let keys = self
                .anthropic_routes
                .iter()
                .map(|route| route.api_key.clone())
                .collect();
            Some(Arc::new(Mutex::new(
                crate::secret_redaction::reversible::Session::new(keys)?,
            )))
        };
        Ok(self)
    }

    /// Keep a user-selected provider wire ID routable without a static catalog row.
    pub fn with_launch_model(mut self, provider: ModelProvider, wire: Option<&str>) -> Self {
        self.launch_model = wire.map(|wire| (provider, wire.to_string()));
        self
    }

    fn redactor_for(&self, provider: ModelProvider, model: Option<&str>) -> Option<&SharedSession> {
        let training_allowed = provider == ModelProvider::OpenRouter
            && self
                .upstream_routing
                .as_ref()
                .is_some_and(|routing| routing.data_collection.as_deref() == Some("allow"));
        crate::secret_redaction::policy::Policy::resolve(
            provider,
            model,
            self.redaction_override,
            training_allowed,
        )
        .enabled
        .then_some(self.redaction.as_ref())
        .flatten()
    }

    /// The body to forward for `provider`: the client's own bytes, or -- for an
    /// OpenRouter route with a `--provider-only` pin -- the same document with
    /// `provider` merged in. A body that is not a JSON object is forwarded
    /// untouched rather than refused: the pin is a routing hint, not a
    /// validation gate, and the upstream's own error is more useful.
    fn routed_body(&self, provider: ModelProvider, body: &[u8]) -> Option<Vec<u8>> {
        if provider != ModelProvider::OpenRouter {
            return None;
        }
        let routing = self.upstream_routing.as_ref()?;
        #[derive(serde::Serialize, serde::Deserialize)]
        struct OpenRouterRequestEnvelope {
            #[serde(flatten)]
            fields: serde_json::Map<String, serde_json::Value>,
        }
        let mut envelope: OpenRouterRequestEnvelope = serde_json::from_slice(body).ok()?;
        envelope.fields.insert(
            "provider".to_string(),
            serde_json::to_value(routing).expect("routing contains only JSON values"),
        );
        serde_json::to_vec(&envelope).ok()
    }

    /// Point every unified proxy destination at the deterministic foreground
    /// integration fakes.  The only caller obtains this value through the
    /// debug-and-explicit-opt-in process gate below; production launches never
    /// receive fixture credentials or fixture URLs.
    pub(crate) fn with_integration_test_upstreams(
        mut self,
        upstreams: &UnifiedIntegrationUpstreams,
    ) -> Self {
        // #901: with the test vault active, keys come from what `clud auth`
        // stored there, so a logout really removes its route from discovery.
        if !crate::provider_auth::test_vault_active() {
            self = self
                .with_route(
                    ModelProvider::DeepSeek,
                    Some("clud-test-deepseek-key".to_string()),
                )
                .with_route(
                    ModelProvider::OpenRouter,
                    Some("clud-test-openrouter-key".to_string()),
                );
            if upstreams.kimi_base_url.is_some() {
                self = self.with_route(ModelProvider::Kimi, Some("clud-test-kimi-key".to_string()));
            }
        }
        self.codex_available = true;
        self.anthropic_base_url = upstreams.anthropic_base_url.clone();
        self.override_route_base_url(ModelProvider::DeepSeek, upstreams.deepseek_base_url.clone());
        self.override_route_base_url(
            ModelProvider::OpenRouter,
            upstreams.openrouter_base_url.clone(),
        );
        match &upstreams.kimi_base_url {
            Some(url) => self.override_route_base_url(ModelProvider::Kimi, url.clone()),
            // The Kimi fake is optional; with none, a vault-held Kimi key must
            // not reach the real Moonshot endpoint from a test run.
            None => self = self.with_route(ModelProvider::Kimi, None),
        }
        self
    }

    /// Point the standalone server at explicitly enabled integration fakes.
    pub(crate) fn with_standalone_test_upstreams(
        mut self,
        upstreams: &UnifiedIntegrationUpstreams,
    ) -> Self {
        self.anthropic_base_url = upstreams.anthropic_base_url.clone();
        self.override_route_base_url(ModelProvider::DeepSeek, upstreams.deepseek_base_url.clone());
        self.override_route_base_url(
            ModelProvider::OpenRouter,
            upstreams.openrouter_base_url.clone(),
        );
        if let Some(url) = &upstreams.kimi_base_url {
            self.override_route_base_url(ModelProvider::Kimi, url.clone());
        }
        self
    }

    #[cfg(test)]
    fn with_upstreams(mut self, anthropic_base_url: String, deepseek_base_url: String) -> Self {
        self.anthropic_base_url = anthropic_base_url;
        self.override_route_base_url(ModelProvider::DeepSeek, deepseek_base_url);
        self
    }

    #[cfg(test)]
    fn with_openrouter_upstream(mut self, base_url: String) -> Self {
        self.override_route_base_url(ModelProvider::OpenRouter, base_url);
        self
    }

    #[cfg(test)]
    fn with_route_upstream(mut self, provider: ModelProvider, base_url: String) -> Self {
        self.override_route_base_url(provider, base_url);
        self
    }

    /// Record a verdict against a route and report the state it leaves behind.
    /// An unavailable ledger degrades to "no health known" rather than killing the
    /// turn: failover is a recovery mechanism and must not become a new way to
    /// fail.
    fn record_route(&self, route: ConversationRoute, verdict: RouteVerdict) -> Option<RouteState> {
        let mut ledger = lock_state(&self.route_ledger).ok()?;
        Some(ledger.record(route, verdict, Instant::now()))
    }

    fn record_route_success(&self, route: ConversationRoute) {
        if let Ok(mut ledger) = lock_state(&self.route_ledger) {
            ledger.record_success(route);
        }
    }

    /// The next rung below `after` that the ledger says can serve.
    fn next_rung(&self, after: Option<&str>, current: ConversationRoute) -> Option<FailoverRung> {
        let ledger = lock_state(&self.route_ledger).ok()?;
        self.failover
            .next_available_excluding(after, Some(current), &ledger, Instant::now())
            .cloned()
    }
}

impl fmt::Debug for UnifiedGatewayConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UnifiedGatewayConfig")
            .field(
                "configured_routes",
                &self
                    .anthropic_routes
                    .iter()
                    .map(|route| route.provider.as_str())
                    .collect::<Vec<_>>(),
            )
            .field("codex_available", &self.codex_available)
            .field("failover_rungs", &self.failover.rungs().len())
            .finish()
    }
}

#[derive(Clone, Debug)]
enum GatewayMode {
    Codex,
    Unified(Box<UnifiedGatewayConfig>),
}

/// Credential obtained by a standalone gateway for a native Claude request.
/// Kept separate from the credential that authenticates the local client.
pub enum StandaloneClaudeCredential {
    ApiKey(String),
    Bearer(String),
}

/// Resolves an upstream credential per request, allowing rotating credentials.
/// Failure carries no provider response or secret into the client error.
pub trait StandaloneClaudeCredentialSource: Send + Sync {
    fn credential(&self) -> Option<StandaloneClaudeCredential>;
}

/// Resource and test-seam policy for one bridge launch.
#[derive(Clone)]
pub struct BridgeConfig {
    pub max_body_bytes: usize,
    pub max_header_bytes: usize,
    pub header_timeout: Duration,
    pub body_timeout: Duration,
    pub stream_idle_timeout: Duration,
    pub first_frame_timeout: Duration,
    pub max_concurrency: usize,
    /// Default model+effort selection, from `--model` on the launch. `None`
    /// keeps the built-in default. A request that names its own model still
    /// wins over this.
    default_model: Option<ModelSpec>,
    selected_model_cli_id: Option<String>,
    /// Every model a request may name on this bridge (#1257). Empty means
    /// unconstrained -- byte-for-byte the pre-#1257 behavior. The
    /// codex-via-claude route folds in its own injected role rows when it
    /// builds this (DD-038's substitutions are inside the boundary by
    /// construction).
    allowed_models: Vec<String>,
    gateway_mode: GatewayMode,
    standalone_client_auth: bool,
    standalone_port: u16,
    standalone_client_token: Option<String>,
    standalone_request_ids: Arc<AtomicUsize>,
    standalone_upstreams: Arc<crate::serve_transport::SocketRegistry>,
    standalone_claude_credential: Option<Arc<dyn StandaloneClaudeCredentialSource>>,
    history_limits: HistoryLimits,
    log_path: Option<std::path::PathBuf>,
    log_max_bytes: usize,
    test_upstream_url: Option<String>,
    status_usage: SharedStatusUsage,
    /// How many `POST /v1/messages` turns the harness has asked this bridge to
    /// serve. Shared with [`BridgeHandle`] so a launch that exited without ever
    /// asking can be told apart from one that asked and was refused (#998).
    turn_requests: Arc<AtomicUsize>,
    /// A committed in-band auth failure cannot replay its turn. The next
    /// request forces a credential check before sending new model input.
    auth_recheck: Arc<Mutex<Option<UpstreamTarget>>>,
    /// Distinct `(requested, served)` model-substitution pairs already written
    /// to `bridge.jsonl` for this bridge instance (#3585). Bounded to
    /// [`MAX_RECORDED_MODEL_SUBSTITUTIONS`] so repeated turns do not repeat the
    /// same ambient line on every request.
    recorded_model_substitutions: Arc<Mutex<HashSet<(String, String)>>>,
    /// Credential-scoped local exhaustion fuse for direct / non-probing Codex
    /// routes (#3589). Fresh per [`BridgeHandle::start`] so cloned configs do
    /// not share cooldown state.
    exhausted_cooldown: exhausted_cooldown::SharedExhaustedCooldown,
    #[cfg(test)]
    exhausted_cooldown_override: Option<Duration>,
    #[cfg(test)]
    test_upstream_api_key: Option<Arc<Mutex<String>>>,
    #[cfg(test)]
    request_hold: Duration,
    #[cfg(test)]
    frame_hold: Duration,
    #[cfg(test)]
    admission_notifier: Option<std::sync::mpsc::SyncSender<()>>,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            max_header_bytes: DEFAULT_MAX_HEADER_BYTES,
            header_timeout: DEFAULT_HEADER_TIMEOUT,
            body_timeout: DEFAULT_BODY_TIMEOUT,
            stream_idle_timeout: DEFAULT_STREAM_IDLE_TIMEOUT,
            first_frame_timeout: DEFAULT_FIRST_FRAME_TIMEOUT,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            default_model: None,
            selected_model_cli_id: None,
            allowed_models: Vec::new(),
            gateway_mode: GatewayMode::Codex,
            standalone_client_auth: false,
            standalone_port: 0,
            standalone_client_token: None,
            standalone_request_ids: Arc::new(AtomicUsize::new(0)),
            standalone_upstreams: Arc::new(crate::serve_transport::SocketRegistry::default()),
            standalone_claude_credential: None,
            history_limits: HistoryLimits::default(),
            log_path: default_bridge_log_path(),
            log_max_bytes: crate::bridge_log::DEFAULT_MAX_BYTES,
            test_upstream_url: test_upstream_override_from_process(),
            status_usage: Arc::new(Mutex::new(StatusUsageState::default())),
            turn_requests: Arc::new(AtomicUsize::new(0)),
            auth_recheck: Arc::new(Mutex::new(None)),
            recorded_model_substitutions: Arc::new(Mutex::new(HashSet::new())),
            exhausted_cooldown: exhausted_cooldown::new_shared(),
            #[cfg(test)]
            exhausted_cooldown_override: None,
            #[cfg(test)]
            test_upstream_api_key: None,
            #[cfg(test)]
            request_hold: Duration::ZERO,
            #[cfg(test)]
            frame_hold: Duration::ZERO,
            #[cfg(test)]
            admission_notifier: None,
        }
    }
}

impl BridgeConfig {
    /// Pin the selection used when a request carries no model of its own.
    pub fn with_default_model(mut self, model: Option<ModelSpec>) -> Self {
        self.default_model = model;
        self
    }

    /// Catalog row selected at launch. The discovery ID for this row must
    /// retain the resolved launch wire ID, including an explicit --model pin.
    pub fn with_selected_model_cli_id(mut self, cli_id: Option<String>) -> Self {
        self.selected_model_cli_id = cli_id;
        self
    }

    /// Constrain every request's model to the launch's allowlist (#1257).
    /// Empty leaves the bridge unconstrained.
    pub fn with_allowed_models(mut self, allowed: Vec<String>) -> Self {
        self.allowed_models = allowed;
        self
    }

    /// Turn the existing launch-scoped bridge into the unified multiplexer.
    /// This remains an in-process foreground listener; it is never a daemon.
    pub fn with_unified_gateway(mut self, config: UnifiedGatewayConfig) -> Self {
        self.gateway_mode = GatewayMode::Unified(Box::new(config));
        self
    }

    /// Authenticate independent API clients using their bearer or API key.
    pub fn with_standalone_client_auth(mut self) -> Self {
        self.standalone_client_auth = true;
        self
    }

    /// Set a loopback port and a caller-supplied client token for the API server.
    pub fn with_standalone_listener(
        mut self,
        port: u16,
        token: String,
    ) -> Result<Self, BridgeError> {
        if token.len() < 32 || !token.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
            return Err(BridgeError::Settings(
                "client token must contain at least 32 printable non-space ASCII characters"
                    .to_string(),
            ));
        }
        self.standalone_port = port;
        self.standalone_client_token = Some(token);
        self.standalone_client_auth = true;
        Ok(self)
    }

    /// Supply the standalone server's upstream Claude credential source.
    pub fn with_standalone_claude_credential(
        mut self,
        source: Arc<dyn StandaloneClaudeCredentialSource>,
    ) -> Self {
        self.standalone_claude_credential = Some(source);
        self
    }

    /// Bind the existing Responses fixture seam to an already validated
    /// all-provider foreground integration configuration. This avoids a
    /// partial test launch ever treating the real Codex credential source as a
    /// fake upstream.
    pub(crate) fn with_integration_test_codex_upstream(
        mut self,
        upstreams: &UnifiedIntegrationUpstreams,
    ) -> Self {
        self.test_upstream_url = Some(upstreams.codex_base_url.clone());
        self
    }

    #[cfg(test)]
    fn with_test_upstream_url(mut self, url: Option<String>) -> Self {
        self.test_upstream_url = url;
        self
    }

    #[cfg(test)]
    fn with_test_upstream_api_key(mut self, key: Arc<Mutex<String>>) -> Self {
        self.test_upstream_api_key = Some(key);
        self
    }

    #[cfg(test)]
    fn with_exhausted_cooldown_override(mut self, cooldown: Duration) -> Self {
        self.exhausted_cooldown_override = Some(cooldown);
        self
    }

    #[cfg(test)]
    fn with_history_limits(mut self, limits: HistoryLimits) -> Self {
        self.history_limits = limits;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_log_path(mut self, path: std::path::PathBuf) -> Self {
        self.log_path = Some(path);
        self
    }

    #[cfg(test)]
    fn with_log_max_bytes(mut self, max_bytes: usize) -> Self {
        self.log_max_bytes = max_bytes;
        self
    }

    #[cfg(test)]
    fn with_request_hold(mut self, hold: Duration) -> Self {
        self.request_hold = hold;
        self
    }

    /// Delay inserted between streamed frames so a test can observe partial
    /// delivery. Without it, a fixture stream completes too fast to prove the
    /// difference between progressive flushing and one buffered write.
    #[cfg(test)]
    fn with_frame_hold(mut self, hold: Duration) -> Self {
        self.frame_hold = hold;
        self
    }

    #[cfg(test)]
    fn with_admission_notifier(mut self, notifier: std::sync::mpsc::SyncSender<()>) -> Self {
        self.admission_notifier = Some(notifier);
        self
    }
}

impl fmt::Debug for BridgeConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BridgeConfig")
            .field("max_body_bytes", &self.max_body_bytes)
            .field("max_header_bytes", &self.max_header_bytes)
            .field("header_timeout", &self.header_timeout)
            .field("body_timeout", &self.body_timeout)
            .field("stream_idle_timeout", &self.stream_idle_timeout)
            .field("first_frame_timeout", &self.first_frame_timeout)
            .field("max_concurrency", &self.max_concurrency)
            .field(
                "default_model",
                &self.default_model.as_ref().map(ModelSpec::display),
            )
            .field("gateway_mode", &self.gateway_mode)
            .field("history_limits", &self.history_limits)
            .field(
                "test_upstream_url",
                &self.test_upstream_url.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

/// Startup/shutdown failures deliberately contain no endpoint or token text.
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("failed to bind loopback bridge: {0}")]
    Bind(io::Error),
    #[error("failed to create bridge credentials: {0}")]
    Random(String),
    #[error("failed to start bridge worker: {0}")]
    Spawn(io::Error),
    #[error("bridge worker panicked during shutdown")]
    Join,
    #[error("bridge {0} timed out")]
    Timeout(&'static str),
    #[error("bridge socket cancellation failed: {0}")]
    Cancel(io::Error),
    /// The launch named a model or effort that does not parse. Carries the
    /// selector's own message, which names the valid values.
    #[error("{0}")]
    Model(String),
    /// The launch supplied Claude settings that could not be composed with
    /// the bridge's session-local lifecycle hooks.
    #[error("{0}")]
    Settings(String),
    /// Descriptor-backed provider credentials could not be read at the
    /// child-spawn boundary. The error is provider-neutral and secret-free.
    #[error("provider credentials are unavailable at the child-spawn boundary")]
    AnthropicCompatCredentials,
    /// Direct Codex-via-Claude admission failed before the listener or child
    /// exists. The renderer is shared by foreground and daemon launches.
    #[error("{0}")]
    CodexBridgeCredentials(crate::codex_upstream::CodexBridgeCredentialError),
    /// The caller has explicitly disabled the discovery request unified mode
    /// needs, so launching would silently present a misleading picker.
    #[error("this Claude gateway requires model discovery, but CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC is enabled")]
    DiscoveryDisabled,
    /// The launch declared a failover rung the gateway cannot route. Carries
    /// the ladder's own message, which names the offending rung.
    #[error("--failover: {0}")]
    Failover(String),
}

/// Owns the listener, bearer, shutdown signal, and join handle for a launch.
/// Debug output is intentionally structural: even the ephemeral base URL is
/// omitted so error snapshots cannot become an accidental credential map.
pub struct BridgeHandle {
    #[cfg(test)]
    socket_addr: std::net::SocketAddr,
    base_url: String,
    bearer_token: String,
    shutdown: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
    upstream_admission: Arc<UpstreamAdmission>,
    conversations: ConversationStore,
    connections: Arc<SocketRegistry>,
    upstream_sockets: Arc<crate::serve_transport::SocketRegistry>,
    log: Option<SharedBridgeLog>,
    turn_requests: Arc<AtomicUsize>,
    status_usage: SharedStatusUsage,
    cleanup_pending: bool,
    join: Option<JoinHandle<Result<(), BridgeError>>>,
}

impl BridgeHandle {
    pub fn start(mut config: BridgeConfig) -> Result<Self, BridgeError> {
        // A cloned configuration must not share per-listener state across bridges.
        config.standalone_upstreams = Arc::new(crate::serve_transport::SocketRegistry::default());
        config.recorded_model_substitutions = Arc::new(Mutex::new(HashSet::new()));
        config.exhausted_cooldown = exhausted_cooldown::new_shared();
        // Resolve the bounded remote/local model checks before the listener is
        // handed to Claude. A first /v1/messages request must not spend its
        // short response deadline waiting for Codex app-server model/list.
        if !config.standalone_client_auth {
            let _ = crate::codex_runtime::active_choice();
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, config.standalone_port))
            .map_err(BridgeError::Bind)?;
        listener.set_nonblocking(true).map_err(BridgeError::Bind)?;
        let socket_addr = listener.local_addr().map_err(BridgeError::Bind)?;
        debug_assert_eq!(socket_addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));

        let bearer_token = match &config.standalone_client_token {
            Some(token) => token.clone(),
            None => {
                let mut token_bytes = [0_u8; 32];
                kernal_api::random::SecureRandom::fill(&mut token_bytes)
                    .map_err(|error| BridgeError::Random(error.to_string()))?;
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token_bytes)
            }
        };
        let mut fallback_bytes = [0_u8; 16];
        kernal_api::random::SecureRandom::fill(&mut fallback_bytes)
            .map_err(|error| BridgeError::Random(error.to_string()))?;
        // This is intentionally independent from the bearer: it is safe to
        // send upstream as the root of a headerless conversation but remains
        // stable only for this bridge listener's lifetime.
        let fallback_root = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(fallback_bytes);
        let base_url = format!("http://{socket_addr}");
        let shutdown = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicUsize::new(0));
        let upstream_admission = Arc::new(UpstreamAdmission::new(config.max_concurrency));
        let conversations = ConversationStore::new(config.history_limits);
        let connections = Arc::new(SocketRegistry::default());
        let log = config.log_path.clone().map(|path| {
            Arc::new(Mutex::new(BridgeLog::with_max_bytes(
                path,
                config.log_max_bytes,
            )))
        });
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let turn_requests = Arc::clone(&config.turn_requests);
        let status_usage = Arc::clone(&config.status_usage);
        let upstream_sockets = Arc::clone(&config.standalone_upstreams);
        let cache_health = Arc::new(Mutex::new(CacheHealthTracker::default()));
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_active = Arc::clone(&active);
        let thread_upstream_admission = Arc::clone(&upstream_admission);
        let thread_conversations = conversations.clone();
        let thread_connections = Arc::clone(&connections);
        let thread_log = log.clone();
        let thread_token = bearer_token.clone();
        let thread_fallback_root = fallback_root.clone();
        let thread_cache_health = Arc::clone(&cache_health);
        let join = thread::Builder::new()
            .name("clud-codex-bridge".to_string())
            .spawn(move || {
                let _ = ready_tx.send(());
                serve(
                    listener,
                    config,
                    thread_token,
                    thread_shutdown,
                    thread_active,
                    thread_upstream_admission,
                    thread_conversations,
                    thread_connections,
                    thread_log,
                    thread_fallback_root,
                    thread_cache_health,
                )
            })
            .map_err(BridgeError::Spawn)?;
        if let Err(error) = sync::recv(&ready_rx, Deadline::after(BRIDGE_START_BUDGET)) {
            shutdown.store(true, Ordering::Release);
            upstream_admission.notify_shutdown();
            let _ = connections.cancel();
            let _ = upstream_sockets.cancel();
            match sync::join(join, Deadline::after(BRIDGE_SHUTDOWN_BUDGET)) {
                Ok(_) | Err(JoinError::TimedOut(_) | JoinError::Panicked(_)) => {}
            }
            return Err(match error {
                std::sync::mpsc::RecvTimeoutError::Timeout => BridgeError::Timeout("startup"),
                std::sync::mpsc::RecvTimeoutError::Disconnected => BridgeError::Join,
            });
        }

        Ok(Self {
            #[cfg(test)]
            socket_addr,
            base_url,
            bearer_token,
            shutdown,
            active,
            upstream_admission,
            conversations,
            connections,
            upstream_sockets,
            log,
            turn_requests,
            status_usage,
            cleanup_pending: true,
            join: Some(join),
        })
    }

    #[cfg(test)]
    pub(crate) fn socket_addr(&self) -> std::net::SocketAddr {
        self.socket_addr
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn bearer_token(&self) -> &str {
        &self.bearer_token
    }

    /// How many `POST /v1/messages` turns the harness asked this bridge for.
    /// Zero on a launch that never reached the gateway -- see
    /// `launch_log::silent_bridge_reason` (#998).
    pub(crate) fn turn_requests(&self) -> usize {
        self.turn_requests.load(Ordering::Acquire)
    }

    /// Attach the launch-owned status writer after the bridge starts. This is
    /// intentionally a late binding because foreground startup creates the
    /// bridge before composing Claude's launch-scoped settings file.
    pub(crate) fn set_status_usage_writer(
        &self,
        writer: Arc<crate::toast::statusline::StatusStateWriter>,
    ) {
        if let Ok(mut status) = lock_state(&self.status_usage) {
            status.writer = Some(writer);
        }
    }

    /// Attach the launch-owned toast sink so live bridge warnings surface
    /// through the compositor / status line instead of writing raw stderr
    /// across an interactive child TUI (#3384).
    pub(crate) fn set_toast_sink(&self, sink: crate::toast::ToastSink) {
        if let Ok(mut status) = lock_state(&self.status_usage) {
            status.toast_sink = sink;
        }
    }

    #[cfg(test)]
    fn active_requests(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn active_upstream_requests(&self) -> usize {
        self.upstream_admission.in_flight()
    }

    #[cfg(test)]
    pub(crate) fn cleanup_pending(&self) -> bool {
        self.cleanup_pending
    }

    #[cfg(test)]
    pub(crate) fn record_notable_log_for_test(&self, detail: &str) {
        if let Some(log) = &self.log {
            if let Ok(mut guard) = lock_log(log) {
                guard.record(serde_json::json!({
                    "event": "test_notable",
                    "detail": detail,
                }));
            }
        }
    }

    pub fn shutdown(&mut self) -> Result<(), BridgeError> {
        self.shutdown.store(true, Ordering::Release);
        self.upstream_admission.notify_shutdown();
        let downstream = self.connections.cancel();
        let upstream = self.upstream_sockets.cancel();
        if let Some(join) = self.join.take() {
            match sync::join(join, Deadline::after(BRIDGE_SHUTDOWN_BUDGET)) {
                Ok(result) => result?,
                Err(JoinError::TimedOut(join)) => {
                    self.join = Some(join);
                    return Err(BridgeError::Timeout("shutdown"));
                }
                Err(JoinError::Panicked(_)) => return Err(BridgeError::Join),
            }
        }
        downstream.and(upstream).map_err(BridgeError::Cancel)?;
        if self.cleanup_pending {
            self.conversations
                .clear()
                .map_err(|_| BridgeError::Timeout("history cleanup"))?;
            if let Some(log) = &self.log {
                let mut log = lock_log(log).map_err(|_| BridgeError::Timeout("log flush"))?;
                log.flush();
                let notable_path = log.has_notable_records().then(|| log.path().to_path_buf());
                drop(log);
                if let Some(path) = notable_path {
                    crate::loop_console::diagnostic!("[clud] codex bridge log: {}", path.display());
                }
            }
            self.cleanup_pending = false;
        }
        Ok(())
    }
}

impl fmt::Debug for BridgeHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BridgeHandle")
            .field("active", &self.join.is_some())
            .field("active_requests", &self.active.load(Ordering::Acquire))
            .finish()
    }
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
fn serve(
    listener: TcpListener,
    config: BridgeConfig,
    bearer_token: String,
    shutdown: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
    upstream_admission: Arc<UpstreamAdmission>,
    conversations: ConversationStore,
    connections: Arc<SocketRegistry>,
    log: Option<SharedBridgeLog>,
    fallback_root: String,
    cache_health: SharedCacheHealth,
) -> Result<(), BridgeError> {
    let mut workers = Vec::<JoinHandle<()>>::new();
    // Accept connections up to a lightweight worker cap (`max_concurrency` +
    // control/queue headroom) so local control-plane endpoints never block
    // behind active upstream streams and queued upstream turns measure their
    // own exact permit wait time (#3584). Workers are spawned lazily per open
    // connection, so an idle bridge allocates zero threads.
    let connection_limit = config
        .max_concurrency
        .max(1)
        .saturating_add(CONTROL_AND_QUEUE_CONNECTION_HEADROOM);
    let mut accept_failures = AcceptFailures::default();
    while !shutdown.load(Ordering::Acquire) {
        workers.retain(|worker| !worker.is_finished());
        if active.load(Ordering::Acquire) >= connection_limit {
            thread::sleep(ACCEPT_POLL);
            continue;
        }
        // Reserve before accepting. The check above is only a hint: an old
        // worker can exit (or a new worker can reserve) between it and this
        // point. Reserving first means no accepted socket is ever discarded
        // because admission raced after `accept`.
        if !reserve_worker(&active, connection_limit) {
            continue;
        }
        match listener.accept() {
            Ok((stream, _peer)) => {
                accept_failures.succeeded();
                // The listener is non-blocking so the accept loop can poll for
                // shutdown. On Windows an accepted socket inherits that mode,
                // and a non-blocking socket ignores SO_RCVTIMEO: every read
                // that outruns the client's next segment returns WouldBlock,
                // which the readers below classify as a timeout. The result is
                // an instant 408 for any request whose body lands in a
                // separate segment from its headers. Restore blocking mode per
                // connection so the read deadlines are the real bound.
                if stream.set_nonblocking(false).is_err() {
                    active.fetch_sub(1, Ordering::AcqRel);
                    continue;
                }
                let socket = match connections.register(&stream) {
                    Ok(socket) => socket,
                    Err(_) => {
                        active.fetch_sub(1, Ordering::AcqRel);
                        continue;
                    }
                };
                let worker_active = Arc::clone(&active);
                let worker_upstream_admission = Arc::clone(&upstream_admission);
                let worker_conversations = conversations.clone();
                let worker_shutdown = Arc::clone(&shutdown);
                let worker_config = config.clone();
                let worker_token = bearer_token.clone();
                let worker_log = log.clone();
                let worker_fallback_root = fallback_root.clone();
                let worker_cache_health = Arc::clone(&cache_health);
                match thread::Builder::new()
                    .name("clud-codex-bridge-request".to_string())
                    .spawn(move || {
                        let _guard = ActiveWorker {
                            active: worker_active,
                            _socket: socket,
                        };
                        handle_connection(
                            stream,
                            &worker_config,
                            &worker_token,
                            &worker_shutdown,
                            &worker_upstream_admission,
                            &worker_conversations,
                            worker_log.as_ref(),
                            &worker_fallback_root,
                            &worker_cache_health,
                        );
                    }) {
                    Ok(worker) => workers.push(worker),
                    Err(_) => {
                        active.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                active.fetch_sub(1, Ordering::AcqRel);
                accept_failures.succeeded();
                thread::sleep(ACCEPT_POLL);
            }
            // Never give up: nothing would restart this listener, and
            // ending the process would take the user's session with it.
            Err(error) => {
                active.fetch_sub(1, Ordering::AcqRel);
                let failure = accept_failures.failed(std::time::Instant::now());
                if failure.first {
                    record_accept_failure(log.as_ref(), &error);
                }
                thread::sleep(failure.delay);
            }
        }
    }
    drop(listener);
    let deadline = Deadline::after(REQUEST_SHUTDOWN_BUDGET);
    for worker in workers {
        match sync::join(worker, deadline) {
            Ok(()) => {}
            Err(JoinError::TimedOut(_)) => return Err(BridgeError::Timeout("request shutdown")),
            Err(JoinError::Panicked(_)) => return Err(BridgeError::Join),
        }
    }
    Ok(())
}

fn record_accept_failure(log: Option<&SharedBridgeLog>, error: &io::Error) {
    if let Some(log) = log {
        with_log(log, |log| {
            log.record(serde_json::json!({
                "ts_ms": unix_ms(),
                "event": "accept_failed",
                "error": error.to_string(),
            }))
        });
    }
}

struct UpstreamAdmissionState {
    in_flight: usize,
    closed: bool,
}

/// Bounded concurrency gate for upstream-dispatching endpoints (#3584).
///
/// Local control-plane endpoints bypass this gate so `/v1/models`,
/// `/v1/messages/count_tokens`, `/_clud/context/*`, `/_clud/route/*`, and
/// `/healthz` never head-of-line block behind long-lived upstream SSE streams.
/// Queued upstream requests record their own exact wait elapsed from permit
/// enqueue until permit acquisition rather than pool-saturation age.
struct UpstreamAdmission {
    limit: usize,
    state: Mutex<UpstreamAdmissionState>,
    available: sync::Condvar,
}

struct UpstreamPermit {
    admission: Arc<UpstreamAdmission>,
}

impl UpstreamAdmission {
    fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            state: Mutex::new(UpstreamAdmissionState {
                in_flight: 0,
                closed: false,
            }),
            available: sync::Condvar::new(),
        }
    }

    fn notify_shutdown(&self) {
        if let Ok(mut state) = lock_state(&self.state) {
            state.closed = true;
        }
        self.available.notify_all();
    }

    #[cfg(test)]
    fn in_flight(&self) -> usize {
        lock_state(&self.state)
            .map(|state| state.in_flight)
            .unwrap_or(0)
    }

    fn acquire(
        self: &Arc<Self>,
        shutdown: &AtomicBool,
        log: Option<&SharedBridgeLog>,
        #[cfg(test)] request_hold: Duration,
    ) -> Option<UpstreamPermit> {
        let mut queued_since: Option<Instant> = None;
        loop {
            if shutdown.load(Ordering::Acquire) {
                return None;
            }
            let Ok(mut state) = lock_state(&self.state) else {
                continue;
            };
            if state.closed || shutdown.load(Ordering::Acquire) {
                return None;
            }
            if state.in_flight < self.limit {
                state.in_flight += 1;
                drop(state);
                if let Some(wait) = queued_since.map(|started| started.elapsed()) {
                    record_admission_acquired(log, wait);
                }
                let permit = UpstreamPermit {
                    admission: Arc::clone(self),
                };
                #[cfg(test)]
                if !request_hold.is_zero() {
                    hold_for_test(request_hold, shutdown);
                    if shutdown.load(Ordering::Acquire) {
                        return None;
                    }
                }
                return Some(permit);
            }
            queued_since.get_or_insert_with(Instant::now);
            match sync::wait_until(
                &self.available,
                state,
                Deadline::after(ADMISSION_WAIT_SLICE),
            ) {
                Ok(guard) => drop(guard),
                Err(sync::WaitError::TimedOut) => {
                    // Slice elapsed; loop re-checks shutdown and permit availability.
                }
            }
        }
    }
}

impl Drop for UpstreamPermit {
    fn drop(&mut self) {
        if let Ok(mut state) = lock_state(&self.admission.state) {
            state.in_flight = state.in_flight.saturating_sub(1);
        }
        self.admission.available.notify_all();
    }
}

#[cfg(test)]
fn hold_for_test(hold: Duration, shutdown: &AtomicBool) {
    let deadline = Instant::now() + hold;
    while !shutdown.load(Ordering::Acquire) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

fn reserve_worker(active: &AtomicUsize, limit: usize) -> bool {
    active
        .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            (current < limit).then_some(current + 1)
        })
        .is_ok()
}

struct ActiveWorker {
    active: Arc<AtomicUsize>,
    _socket: crate::serve_transport::SocketLease,
}

impl Drop for ActiveWorker {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_connection(
    stream: TcpStream,
    config: &BridgeConfig,
    bearer_token: &str,
    shutdown: &AtomicBool,
    upstream_admission: &Arc<UpstreamAdmission>,
    conversations: &ConversationStore,
    log: Option<&SharedBridgeLog>,
    fallback_root: &str,
    cache_health: &SharedCacheHealth,
) {
    #[cfg(test)]
    if let Some(notifier) = &config.admission_notifier {
        let _ = notifier.try_send(());
    }
    // Each phase gets its own budget. Sharing one deadline across header read,
    // body read, and response write is what made a real (multi-minute) model
    // response indistinguishable from a stalled socket.
    let header_deadline = Instant::now() + config.header_timeout;
    let mut stream = BridgeSocket::new(stream, config.header_timeout);

    let Some(parsed) = admit_request(
        &mut stream,
        config,
        bearer_token,
        shutdown,
        log,
        header_deadline,
    ) else {
        drain_before_close(&mut stream);
        return;
    };
    let standalone_root =
        (config.standalone_client_auth && parsed.session_id.is_none()).then(|| {
            format!(
                "{}-{}",
                fallback_root,
                config
                    .standalone_request_ids
                    .fetch_add(1, Ordering::Relaxed)
            )
        });
    let conversation_key = conversation_key_from_headers(
        parsed.session_id.as_deref(),
        parsed.agent_id.as_deref(),
        standalone_root.as_deref().unwrap_or(fallback_root),
    );
    let request_conversations = standalone_root
        .as_ref()
        .map(|_| ConversationStore::new(config.history_limits));
    let connection = ConnectionContext {
        config,
        shutdown,
        upstream_admission,
        conversations: request_conversations.as_ref().unwrap_or(conversations),
        log,
        fallback_root,
        cache_health,
        sessionless_standalone: standalone_root.is_some(),
    };
    route_request(&mut stream, &connection, parsed, &conversation_key);
    drain_before_close(&mut stream);
}

const CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);
const CLOSE_DRAIN_LIMIT: usize = 1 << 20;

/// Finish the response, then consume what the client is still sending. A
/// handler can answer without reading the body, and closing a socket with
/// unread data sends a reset that can destroy the response before the client
/// has read it. Windows does this routinely. Bounded in time and bytes.
fn drain_before_close(stream: &mut BridgeSocket) {
    if stream.shutdown(Shutdown::Write).is_err() {
        return;
    }
    let mut buffer = [0u8; 8192];
    let mut drained = 0;
    stream.set_read_deadline(Deadline::after(CLOSE_DRAIN_TIMEOUT));
    while drained < CLOSE_DRAIN_LIMIT {
        match stream.read(&mut buffer) {
            Ok(read) if read > 0 => drained += read,
            _ => return,
        }
    }
}

/// The per-connection state every route handler reads.
struct ConnectionContext<'a> {
    config: &'a BridgeConfig,
    shutdown: &'a AtomicBool,
    upstream_admission: &'a Arc<UpstreamAdmission>,
    conversations: &'a ConversationStore,
    log: Option<&'a SharedBridgeLog>,
    fallback_root: &'a str,
    cache_health: &'a SharedCacheHealth,
    /// A standalone request without a session header (#2554).
    sessionless_standalone: bool,
}

impl ConnectionContext<'_> {
    /// The prefix-stable key a sessionless standalone turn uses instead of
    /// its per-request one (#2554); `None` keeps the header-derived key.
    fn turn_key(
        &self,
        request: &serde_json::Value,
        parsed: &ParsedRequest,
    ) -> Option<ConversationKey> {
        self.sessionless_standalone.then(|| {
            sessionless_conversation_key(request, parsed.agent_id.as_deref(), self.fallback_root)
        })
    }
}

fn request_route_path(path: &str) -> &str {
    path.split('?').next().unwrap_or_default()
}

fn has_any_credential_header(parsed: &ParsedRequest) -> bool {
    parsed.authorization.is_some()
        || parsed.headers.iter().any(|(name, _)| {
            name.eq_ignore_ascii_case("authorization")
                || name.eq_ignore_ascii_case("x-api-key")
                || name.eq_ignore_ascii_case(UNIFIED_GATEWAY_TOKEN_HEADER)
        })
}

/// Claude Code's Bun runtime sends an unauthenticated bodyless
/// `HEAD /api/hello` preconnect/reachability probe before `GET /v1/models` in
/// both Codex and Unified modes (#3586). Answering it before auth avoids
/// logging a false-positive notable 401 on every session startup while keeping
/// every credentialed, non-HEAD, or body-bearing variant on the strict auth
/// path.
fn is_unauthenticated_hello_probe(parsed: &ParsedRequest) -> bool {
    parsed.method == "HEAD"
        && request_route_path(&parsed.path) == "/api/hello"
        && parsed.content_length == 0
        && parsed.body_prefix.is_empty()
        && parsed.header("transfer-encoding").is_none()
        && !has_any_credential_header(parsed)
}

/// Read the request headers and admit the request: size and credential
/// checks. A refusal is recorded and answered here; `None` means the
/// connection is done.
fn admit_request(
    stream: &mut BridgeSocket,
    config: &BridgeConfig,
    bearer_token: &str,
    shutdown: &AtomicBool,
    log: Option<&SharedBridgeLog>,
    header_deadline: Instant,
) -> Option<ParsedRequest> {
    let mut parsed =
        match read_bridge_headers(stream, config.max_header_bytes, header_deadline, shutdown) {
            Ok(parsed) => parsed,
            Err(ABANDON) => return None,
            Err(status) => {
                record_rejection(log, status, "request_headers");
                let _ = write_bridge_error(stream, status);
                return None;
            }
        };

    if parsed.content_length > config.max_body_bytes {
        record_request_rejection(log, 413, "request_body_too_large", &parsed);
        let _ = write_bridge_error(stream, 413);
        return None;
    }
    if is_unauthenticated_hello_probe(&parsed) {
        let _ = write_response(stream, 200, "application/json", b"", true);
        return None;
    }
    let authenticated = if config.standalone_client_auth {
        standalone_request_is_authenticated(&parsed, bearer_token)
    } else {
        request_is_authenticated(&parsed, bearer_token, &config.gateway_mode)
    };
    if !authenticated {
        let reason = match config.gateway_mode {
            GatewayMode::Codex => "bearer_mismatch",
            GatewayMode::Unified(_) => "gateway_token_mismatch",
        };
        record_request_rejection(log, 401, reason, &parsed);
        if config.standalone_client_auth {
            let remaining = parsed
                .content_length
                .saturating_sub(parsed.body_prefix.len());
            stream.drain_rejected_body(remaining, shutdown);
        }
        let _ = write_bridge_error(stream, 401);
        return None;
    }
    if config.standalone_client_auth {
        // These credentials authenticate the local caller, not an upstream.
        parsed.headers.retain(|(name, _)| {
            !name.eq_ignore_ascii_case("authorization") && !name.eq_ignore_ascii_case("x-api-key")
        });
        parsed.authorization = None;
    }
    Some(parsed)
}

fn is_upstream_route(method: &str, route: &str) -> bool {
    match (method, route) {
        (
            "POST",
            "/v1/messages"
            | "/v1/chat/completions"
            | "/v1/responses"
            | "/v1/responses/compact"
            | "/v1/completions"
            | "/v1/images/generations"
            | "/v1/images/edits"
            | "/v1/alpha/search"
            | "/backend-api/codex/alpha/search",
        ) => true,
        ("POST", path) if path.starts_with(GEMINI_ROUTE_PREFIX) => true,
        _ => false,
    }
}

fn acquire_upstream_permit_if_needed(
    connection: &ConnectionContext<'_>,
    method: &str,
    route: &str,
) -> Option<Option<UpstreamPermit>> {
    if !is_upstream_route(method, route) {
        return Some(None);
    }
    connection
        .upstream_admission
        .acquire(
            connection.shutdown,
            connection.log,
            #[cfg(test)]
            connection.config.request_hold,
        )
        .map(Some)
}

/// Dispatch one admitted request to its route handler.
fn route_request(
    stream: &mut BridgeSocket,

    connection: &ConnectionContext<'_>,
    mut parsed: ParsedRequest,
    conversation_key: &ConversationKey,
) {
    let (config, log) = (connection.config, connection.log);
    // Route on the path alone. Claude Code sends `POST /v1/messages?beta=true`,
    // so matching the raw request target 404s a request that is perfectly
    // valid -- a defect only a live client surfaces, since the mock probe
    // sends a bare path.
    let route = request_route_path(&parsed.path).to_string();
    let method = parsed.method.clone();
    let Some(_upstream_permit) = acquire_upstream_permit_if_needed(connection, &method, &route)
    else {
        return;
    };
    match (method.as_str(), route.as_str()) {
        (
            "POST",
            "/_clud/context/compact" | "/_clud/context/clear" | "/_clud/context/compact-finished",
        ) => {
            route_context_control(stream, connection, &mut parsed, conversation_key, &route);
        }
        ("GET", "/v1/models") => serve_catalog(stream, config, log),
        ("GET", path) if path.starts_with(MODELS_DETAIL_PREFIX) => {
            serve_model_detail(stream, config, log, &path[MODELS_DETAIL_PREFIX.len()..]);
        }
        ("GET", "/_clud/route/status") => serve_route_status_or_404(stream, config, log),
        ("POST", "/_clud/route/clear") => route_clear(stream, connection, &mut parsed),
        ("GET", "/healthz") => serve_health(stream, false),
        ("HEAD", "/healthz") => serve_health(stream, true),
        ("HEAD", "/v1/messages" | "/api/hello") => {
            let _ = write_response(stream, 200, "application/json", b"", true);
        }
        ("POST", "/v1/messages/count_tokens") => {
            route_count_tokens(stream, connection, &mut parsed, conversation_key);
        }
        ("POST", "/v1/messages") => {
            route_messages(stream, connection, &mut parsed, conversation_key);
        }
        ("POST", "/v1/chat/completions") => {
            route_chat_completions(stream, connection, &mut parsed, conversation_key);
        }
        ("POST", "/v1/responses") => {
            route_responses(stream, connection, &mut parsed, conversation_key);
        }
        ("POST", "/v1/responses/compact") => {
            route_responses_compact(stream, connection, &mut parsed, conversation_key);
        }
        ("POST", "/v1/completions") => {
            route_completions(stream, connection, &mut parsed, conversation_key);
        }
        // Gemini names its verb in the path, so this is a prefix route rather
        // than a literal one. A path under the prefix with an unknown verb is
        // still a Gemini client talking to us: answer it in Gemini's shape
        // instead of dropping it into the generic 404.
        ("POST", path) if path.starts_with(GEMINI_ROUTE_PREFIX) => route_generate_content_path(
            stream,
            connection,
            &mut parsed,
            path,
            conversation_key,
            log,
        ),
        // Gemini's discovery doors are GETs on the same prefix. A client lists
        // models before it calls one, so an unlisted surface leaves the
        // generation door unreachable for a stock Gemini SDK.
        ("GET", "/v1beta/models") => serve_gemini_models(stream, config, log),
        ("GET", path) if path.starts_with(GEMINI_ROUTE_PREFIX) => {
            serve_gemini_model_detail(stream, config, path, log);
        }
        ("POST", "/v1/images/generations") => {
            route_images_generations(stream, connection, &mut parsed, conversation_key);
        }
        ("POST", "/v1/images/edits") => {
            route_images_edits(stream, connection, &mut parsed, conversation_key);
        }
        // The Codex CLI's own base (`chatgpt_base_url`) exposes the same search
        // door under `/backend-api/codex`; upstream registers both aliases
        // (`internal/api/server_routes.go:90` and `:127`).
        ("POST", "/v1/alpha/search" | "/backend-api/codex/alpha/search") => {
            route_alpha_search(stream, connection, &mut parsed, conversation_key);
        }
        _ => {
            if std::env::var_os("CLUD_CODEX_BRIDGE_DEBUG").is_some_and(|value| value == "1") {
                crate::loop_console::diagnostic!(
                    "[clud] codex bridge: unhandled {} {}",
                    parsed.method,
                    parsed.path
                );
            }
            record_request_rejection(log, 404, "unrouted_request", &parsed);
            let _ = write_bridge_error(stream, 404);
        }
    }
}

/// Answer `GET /v1/models` in whichever catalog shape the launch serves.
fn serve_catalog(stream: &mut BridgeSocket, config: &BridgeConfig, log: Option<&SharedBridgeLog>) {
    match &config.gateway_mode {
        GatewayMode::Codex => serve_codex_catalog(stream, config, log),
        GatewayMode::Unified(_) => serve_unified_catalog(stream, config, log),
    }
}

/// Answer `GET /_clud/route/status`; a Codex-only launch has no route plan.
fn serve_route_status_or_404(
    stream: &mut BridgeSocket,
    config: &BridgeConfig,
    log: Option<&SharedBridgeLog>,
) {
    match &config.gateway_mode {
        GatewayMode::Unified(unified) => serve_route_status(stream, unified),
        GatewayMode::Codex => {
            record_rejection(log, 404, "route_status_unsupported");
            let _ = write_bridge_error(stream, 404);
        }
    }
}

/// Read a request body under the body budget. A failure is recorded under
/// `reason` and answered here; `None` means the connection is done.
fn read_request_body(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    reason: &'static str,
) -> Option<Vec<u8>> {
    let body_deadline = Instant::now() + connection.config.body_timeout;
    match read_bridge_body(
        stream,
        std::mem::take(&mut parsed.body_prefix),
        parsed.content_length,
        body_deadline,
        connection.shutdown,
    ) {
        Ok(body) => Some(body),
        Err(ABANDON) => None,
        Err(status) => {
            record_rejection(connection.log, status, reason);
            let _ = write_bridge_error(stream, status);
            None
        }
    }
}

/// `POST /_clud/route/clear`: unified gateway only.
fn route_clear(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
) {
    let Some(body) = read_request_body(stream, connection, parsed, "route_control_body") else {
        return;
    };
    match &connection.config.gateway_mode {
        GatewayMode::Unified(unified) => serve_route_clear(stream, unified, &body),
        GatewayMode::Codex => {
            record_rejection(connection.log, 404, "route_clear_unsupported");
            let _ = write_bridge_error(stream, 404);
        }
    }
}

/// `POST /v1/messages/count_tokens`: unified gateway only.
fn route_count_tokens(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    conversation_key: &ConversationKey,
) {
    if !matches!(connection.config.gateway_mode, GatewayMode::Unified(_)) {
        record_token_counting_unsupported(connection.log);
        let _ = write_response(
            stream,
            404,
            "application/json",
            br#"{"error":{"type":"not_found_error","message":"token counting is not supported by the Codex bridge"}}"#,
            false,
        );
        return;
    }
    let Some(body) = read_request_body(stream, connection, parsed, "request_body") else {
        return;
    };
    serve_unified_count_tokens(stream, connection, &body, conversation_key, &parsed.headers);
}

/// Typed header probe for `/v1/responses` and `/v1/completions` routing (DCT).
#[derive(serde::Deserialize)]
struct ModelStreamHeader {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    stream: Option<bool>,
}

/// Typed top-level JSON object envelope decoded at HTTP ingress boundaries (DCT).
#[derive(serde::Serialize, serde::Deserialize)]
struct JsonObjectBody {
    #[serde(flatten)]
    fields: serde_json::Map<String, serde_json::Value>,
}

impl JsonObjectBody {
    fn into_value(self) -> serde_json::Value {
        serde_json::Value::Object(self.fields)
    }
}

fn decode_json_object_body(body: &[u8]) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::from_slice::<JsonObjectBody>(body).map(JsonObjectBody::into_value)
}

/// `POST /v1/messages`: one model turn, through the unified gateway or the
/// Codex discovery translator.
fn route_messages(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    conversation_key: &ConversationKey,
) {
    let (config, log) = (connection.config, connection.log);
    // Counted before the body is read, so a turn the bridge later
    // refuses still counts as "the harness talked to us" (#998). The
    // discovery route's own refusals are the bridge log's story; the
    // classification this feeds is only for total silence.
    config.turn_requests.fetch_add(1, Ordering::Release);
    let Some(body) = read_request_body(stream, connection, parsed, "request_body") else {
        return;
    };
    let mut json = match decode_json_object_body(&body) {
        Ok(json) => json,
        Err(_) => {
            record_rejection(log, 400, "invalid_json");
            let _ = write_bridge_error(stream, 400);
            return;
        }
    };
    // CLIProxyAPI's `requests.payload` parity: rewrite the body before a route
    // is chosen, so the rules see exactly what the caller sent. A launch with no
    // `CLUD_PAYLOAD_RULES` gets its bytes back untouched.
    let requested_model = json
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let (body, rules_outcome) = crate::payload_rules::rewrite_body_with_source(
        &requested_model,
        "claude",
        "claude",
        &parsed.headers,
        body,
        &mut json,
    );
    // A rule that cannot be applied is an operator mistake, not a client one:
    // the request keeps going with every change that did land.
    for problem in &rules_outcome.problems {
        crate::loop_console::diagnostic!("payload rules: {problem}");
    }
    record_request_effort(&config.status_usage, &json, parsed.agent_id.is_some());
    let derived = connection.turn_key(&json, parsed);
    let conversation_key = derived.as_ref().unwrap_or(conversation_key);
    let streaming = json.get("stream").and_then(serde_json::Value::as_bool) == Some(true);
    if matches!(config.gateway_mode, GatewayMode::Unified(_)) {
        serve_unified_messages(
            stream,
            connection,
            UnifiedMessagesRequest {
                body: &body,
                streaming,
                conversation_key,
                headers: &parsed.headers,
                chat: None,
            },
        );
    } else {
        serve_codex_discovery_messages(
            stream,
            config,
            connection.shutdown,
            connection.conversations,
            &body,
            streaming,
            conversation_key,
            log,
            connection.cache_health,
        );
    }
}

/// `POST /v1/chat/completions`: an OpenAI-shaped turn.
///
/// clud's routing, failover, catalog and credentials all speak Anthropic
/// Messages, so an OpenAI client is served by translating its request into that
/// shape at the door (`openai_ingress::translate_chat_request`) and translating
/// the answer back on the way out. This is CLIProxyAPI's
/// `internal/api/server_routes.go:73` (`v1.POST("/chat/completions")`) ported
/// onto the gateway clud already has: no route in the ladder learns a second
/// protocol, and nothing here changes the launch-scoped contract.
fn route_chat_completions(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    conversation_key: &ConversationKey,
) {
    let (config, log) = (connection.config, connection.log);
    config.turn_requests.fetch_add(1, Ordering::Release);
    let Some(body) = read_request_body(stream, connection, parsed, "request_body") else {
        return;
    };
    let request = match decode_json_object_body(&body) {
        Ok(request) => request,
        Err(_) => {
            record_rejection(log, 400, "invalid_json");
            refuse_chat(stream, 400, "request body is not valid JSON");
            return;
        }
    };
    let Some(model) = request.get("model").and_then(serde_json::Value::as_str) else {
        record_rejection(log, 400, "missing_model");
        refuse_chat(stream, 400, "request is missing a model");
        return;
    };
    let model = model.to_string();
    let derived = connection.turn_key(&request, parsed);
    let conversation_key = derived.as_ref().unwrap_or(conversation_key);
    let streaming = request.get("stream").and_then(serde_json::Value::as_bool) == Some(true);
    if !matches!(config.gateway_mode, GatewayMode::Unified(_)) {
        record_rejection(log, 501, "chat_completions_unsupported");
        refuse_chat(
            stream,
            501,
            "POST /v1/chat/completions needs the unified gateway; this launch exposes the Codex discovery bridge only",
        );
        return;
    }
    let translated = match crate::openai_ingress::translate_chat_request(&body) {
        Ok(translated) => translated,
        Err(error) => {
            record_rejection(log, 400, "untranslatable_request");
            refuse_chat(stream, 400, &error.to_string());
            return;
        }
    };
    let translated = serde_json::to_vec(&translated).unwrap_or_default();
    // CLIProxyAPI applies payload rules in the executor, on the body it is
    // about to forward, with `protocol` = the target protocol and
    // `fromProtocol` = the shape the client spoke
    // (`payload_helpers.go`: `ApplyPayloadConfigWithRequest`). Do the same on
    // the translated Messages body so a rule can target chat callers only
    // (`from-protocol: openai`) instead of every Messages request.
    let (translated, rules_outcome) = match decode_json_object_body(&translated) {
        Ok(mut translated_json) => crate::payload_rules::rewrite_body_with_source(
            &model,
            "claude",
            "openai",
            &parsed.headers,
            translated,
            &mut translated_json,
        ),
        Err(_) => (translated, crate::payload_rules::Outcome::default()),
    };
    for problem in &rules_outcome.problems {
        crate::loop_console::diagnostic!("payload rules: {problem}");
    }
    serve_unified_messages(
        stream,
        connection,
        UnifiedMessagesRequest {
            body: &translated,
            streaming,
            conversation_key,
            headers: &parsed.headers,
            chat: Some(ChatTranslation {
                model: &model,
                dialect: ClientDialect::OpenAi,
            }),
        },
    );
}

/// One Gemini `generateContent` call, as named by its URL.
///
/// Gemini puts the verb in the path (`/v1beta/models/<model>:generateContent`),
/// not in the body, so the route has to read it before the body is parsed. The
/// model is whatever the caller named -- clud resolves it exactly as it would a
/// Messages `model` (catalog id, `@effort`, `(budget)` suffix), so a client is
/// expected to name a clud-routable model rather than a Google one: clud has no
/// Gemini provider, only Gemini-shaped framing over its own ladder.
#[derive(Debug, PartialEq, Eq)]
struct GeminiCall<'a> {
    model: &'a str,
    stream: bool,
}

const GEMINI_ROUTE_PREFIX: &str = "/v1beta/models/";

fn parse_generate_content_route(path: &str) -> Option<GeminiCall<'_>> {
    let rest = path.strip_prefix(GEMINI_ROUTE_PREFIX)?;
    let (model, verb) = rest.rsplit_once(':')?;
    // A Gemini client echoes the name it read from `GET /v1beta/models`,
    // i.e. `models/<id>`. Discovery and generation must agree on the spelling,
    // so the prefix is accepted here rather than advertised without being
    // servable.
    let model = model.trim();
    let model = model.strip_prefix("models/").unwrap_or(model);
    if model.is_empty() {
        return None;
    }
    let stream = match verb {
        "generateContent" => false,
        "streamGenerateContent" => true,
        _ => return None,
    };
    Some(GeminiCall { model, stream })
}

/// `POST /v1beta/models/<model>:generateContent` — a Gemini-shaped turn.
///
/// CLIProxyAPI serves this path from `internal/api/server_routes.go` and
/// translates it in `internal/translator/claude/gemini/`. clud has no Gemini
/// provider, so the same door is opened over clud's existing ladder: the body
/// becomes a Messages request (`gemini_client_ingress`), the unified route
/// serves it, and the answer is rendered back as a `GenerateContentResponse`.
/// Additive only: no route in the ladder learns a second protocol and the
/// launch-scoped gateway contract is untouched.
fn route_generate_content(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    call: &GeminiCall<'_>,
    conversation_key: &ConversationKey,
) {
    let (config, log) = (connection.config, connection.log);
    config.turn_requests.fetch_add(1, Ordering::Release);
    let Some(body) = read_request_body(stream, connection, parsed, "request_body") else {
        return;
    };
    if !matches!(config.gateway_mode, GatewayMode::Unified(_)) {
        record_rejection(log, 501, "generate_content_unsupported");
        refuse_gemini(
            stream,
            501,
            "POST /v1beta/models/<model>:generateContent needs the unified gateway; this launch exposes the Codex discovery bridge only",
        );
        return;
    }
    let translated = match crate::gemini_client_ingress::translate_generate_content_request(
        call.model,
        call.stream,
        &body,
    ) {
        Ok(translated) => translated,
        Err(error) => {
            record_rejection(log, 400, "untranslatable_request");
            refuse_gemini(stream, 400, &error.to_string());
            return;
        }
    };
    let translated = serde_json::to_vec(&translated).unwrap_or_default();
    serve_unified_messages(
        stream,
        connection,
        UnifiedMessagesRequest {
            body: &translated,
            streaming: call.stream,
            conversation_key,
            headers: &parsed.headers,
            chat: Some(ChatTranslation {
                model: call.model,
                dialect: ClientDialect::Gemini,
            }),
        },
    );
}

/// Answer a refused `generateContent` turn in the shape its client speaks.
fn refuse_gemini(stream: &mut BridgeSocket, status: u16, message: &str) {
    let envelope = crate::gemini_client_ingress::render_generate_content_error(status, message);
    let _ = write_response(stream, status, "application/json", &envelope, false);
}

/// Answer a refused `/v1/chat/completions` turn in the shape its client speaks.
fn refuse_chat(stream: &mut BridgeSocket, status: u16, message: &str) {
    // Every refusal on this route is an OpenAI error envelope: the client did
    // not ask for, and cannot parse, an Anthropic one.
    let envelope = crate::openai_ingress::render_chat_error(status, message);
    let _ = write_response(stream, status, "application/json", &envelope, false);
}

/// `POST /v1/responses`: an OpenAI Responses-shaped turn.
///
/// Upstream capability: CLIProxyAPI serves `POST /v1/responses`
/// (`internal/api/server_routes.go:87`) over a subscription account, translating
/// the item-based body into a Claude Messages request and the answer back into a
/// `response` object or `response.*` event stream. clud's relay, ladder, failover
/// and credentials all speak Messages, so the door translates in
/// (`responses_ingress::translate_responses_request`) and out
/// (`responses_ingress::render_response_body` / `render_response_stream`) and
/// reuses the same relay as `/v1/messages` and `/v1/chat/completions`. Nothing in
/// the ladder learns a second protocol and the launch-scoped contract is
/// untouched; `clud serve` inherits the door through the shared route table.
///
/// The websocket verb upstream also serves at `/v1/responses` is deliberately not
/// ported: clud's bridge is plain HTTP/1.1 and a websocket transport is a
/// different lifecycle.
fn route_responses(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    conversation_key: &ConversationKey,
) {
    let (config, log) = (connection.config, connection.log);
    config.turn_requests.fetch_add(1, Ordering::Release);
    let Some(body) = read_request_body(stream, connection, parsed, "request_body") else {
        return;
    };
    let header: ModelStreamHeader = match serde_json::from_slice(&body) {
        Ok(header) => header,
        Err(_) => {
            record_rejection(log, 400, "invalid_json");
            refuse_responses(stream, 400, "request body is not valid JSON");
            return;
        }
    };
    let Some(model) = header.model else {
        record_rejection(log, 400, "missing_model");
        refuse_responses(stream, 400, "request is missing a model");
        return;
    };
    let streaming = header.stream == Some(true);
    if !matches!(config.gateway_mode, GatewayMode::Unified(_)) {
        record_rejection(log, 501, "responses_unsupported");
        refuse_responses(
            stream,
            501,
            "POST /v1/responses needs the unified gateway; this launch exposes the Codex discovery bridge only",
        );
        return;
    }
    let translated = match crate::responses_ingress::translate_responses_request(&body) {
        Ok(translated) => translated,
        Err(error) => {
            record_rejection(log, 400, "untranslatable_request");
            refuse_responses(stream, 400, &error.to_string());
            return;
        }
    };
    let translated = serde_json::to_vec(&translated).unwrap_or_default();
    serve_unified_messages(
        stream,
        connection,
        UnifiedMessagesRequest {
            body: &translated,
            streaming,
            conversation_key,
            headers: &parsed.headers,
            chat: Some(ChatTranslation {
                model: &model,
                dialect: ClientDialect::Responses,
            }),
        },
    );
}

/// Answer a refused `/v1/responses` turn in the Responses error envelope.
fn refuse_responses(stream: &mut BridgeSocket, status: u16, message: &str) {
    let envelope = crate::responses_ingress::render_response_error(status, message);
    let _ = write_response(stream, status, "application/json", &envelope, false);
}

/// `POST /v1/responses/compact`: the Responses context-compaction door.
///
/// Upstream capability: CLIProxyAPI serves `POST /v1/responses/compact`
/// (`internal/api/server_routes.go:88`) and forwards the body to
/// `<codex base>/responses/compact` with the `responses/compact` action
/// (`sdk/api/handlers/openai/openai_responses_handlers.go:917`), refusing
/// `stream: true` and relaying the answer byte-for-byte.
///
/// Unlike `POST /v1/responses` this is NOT a translation: the body is already a
/// Responses payload and only the Codex backend can compact a Codex history.
/// clud already called that endpoint for its own auto-compaction, so this route
/// is the missing client-facing half -- one non-retried upstream call and the
/// upstream's own envelope back, in the shape its client parses.
fn route_responses_compact(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    conversation_key: &ConversationKey,
) {
    let (config, log) = (connection.config, connection.log);
    config.turn_requests.fetch_add(1, Ordering::Release);
    let Some(body) = read_request_body(stream, connection, parsed, "request_body") else {
        return;
    };
    let codex_available = match &config.gateway_mode {
        GatewayMode::Codex => true,
        GatewayMode::Unified(unified) => unified.codex_available,
    };
    if !codex_available {
        record_rejection(log, 501, "responses_compact_route_missing");
        refuse_responses(
            stream,
            501,
            "POST /v1/responses/compact needs the Codex route; start the gateway with --codex",
        );
        return;
    }
    let prepared = match crate::responses_compact::prepare_compact_request(&body) {
        Ok(prepared) => prepared,
        Err(error) => {
            record_rejection(log, 400, "invalid_compact_request");
            refuse_responses(stream, 400, &error.to_string());
            return;
        }
    };
    let client = match codex_upstream_client(
        config,
        &RequestTrace::new(log, Operation::ResponsesCompact),
        conversation_key,
        codex_redactor(config),
    ) {
        Ok(client) => client,
        Err(error) => {
            let (status, message) = compact_failure(&error);
            record_rejection(log, status, "responses_compact_credentials");
            refuse_responses(stream, status, message);
            return;
        }
    };
    match client.compact_body(&prepared, connection.shutdown) {
        // The upstream's envelope is the client contract, on success and on
        // failure alike: a Responses client parses `{"error": ...}` from a 4xx.
        Ok(reply) => {
            let _ = write_response(stream, reply.status, "application/json", &reply.body, false);
        }
        Err(UpstreamError::Cancelled) => {}
        Err(error) => {
            let (status, message) = compact_failure(&error);
            record_rejection(log, status, "responses_compact_upstream_failure");
            refuse_responses(stream, status, message);
        }
    }
}

/// How a failed compaction door is reported. The statuses are the ones the
/// other Codex passthrough doors use, so a client sees one behaviour across
/// them; a missing credential names the command that fixes it rather than
/// reporting an upstream fault.
fn compact_failure(error: &UpstreamError) -> (u16, &'static str) {
    match error {
        UpstreamError::Credentials(_) => (
            503,
            "Codex credentials are unavailable; run `clud auth login codex`",
        ),
        UpstreamError::Timeout => (
            504,
            "the Codex upstream timed out before returning a compaction",
        ),
        _ => (
            502,
            "the Codex upstream failed before returning a compaction",
        ),
    }
}

/// `POST /v1/completions`: OpenAI's legacy text-completions door.
///
/// Upstream capability: CLIProxyAPI serves it at
/// `internal/api/server_routes.go:74` (`v1.POST("/completions")`) as a thin
/// adapter over its chat-completions handler
/// (`sdk/api/handlers/openai/openai_handlers.go:203`
/// `convertCompletionsRequestToChatCompletions`, and :268 for the answer).
/// clud had no such door at all, so an OpenAI SDK configured with
/// `client.completions` saw a 404. This route rewrites the one-prompt body into
/// the Messages request the ladder already serves and answers in
/// `text_completion` shape on the way back.
///
/// `n`, `echo`, `suffix`, `best_of`, `logprobs` and a token-id prompt are
/// refused by name rather than answered differently; see
/// [`crate::completions_ingress`].
fn route_completions(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    conversation_key: &ConversationKey,
) {
    let (config, log) = (connection.config, connection.log);
    config.turn_requests.fetch_add(1, Ordering::Release);
    let Some(body) = read_request_body(stream, connection, parsed, "request_body") else {
        return;
    };
    let header: ModelStreamHeader = match serde_json::from_slice(&body) {
        Ok(header) => header,
        Err(_) => {
            record_rejection(log, 400, "invalid_json");
            refuse_completions(stream, 400, "request body is not valid JSON");
            return;
        }
    };
    let Some(model) = header.model else {
        record_rejection(log, 400, "missing_model");
        refuse_completions(stream, 400, "request is missing a model");
        return;
    };
    let streaming = header.stream == Some(true);
    if !matches!(config.gateway_mode, GatewayMode::Unified(_)) {
        record_rejection(log, 501, "completions_unsupported");
        refuse_completions(
            stream,
            501,
            "POST /v1/completions needs the unified gateway; this launch exposes the Codex discovery bridge only",
        );
        return;
    }
    let translated = match crate::completions_ingress::translate_completions_request(&body) {
        Ok(translated) => translated,
        Err(error) => {
            record_rejection(log, 400, "untranslatable_request");
            refuse_completions(stream, 400, &error.to_string());
            return;
        }
    };
    let translated = serde_json::to_vec(&translated).unwrap_or_default();
    serve_unified_messages(
        stream,
        connection,
        UnifiedMessagesRequest {
            body: &translated,
            streaming,
            conversation_key,
            headers: &parsed.headers,
            chat: Some(ChatTranslation {
                model: &model,
                dialect: ClientDialect::Completions,
            }),
        },
    );
}

/// Answer a refused `/v1/completions` turn in the OpenAI error envelope.
fn refuse_completions(stream: &mut BridgeSocket, status: u16, message: &str) {
    let envelope = crate::completions_ingress::render_completions_error(status, message);
    let _ = write_response(stream, status, "application/json", &envelope, false);
}

/// Dispatch a path under [`GEMINI_ROUTE_PREFIX`]: a known verb reaches the
/// route, an unknown one is answered in Gemini's own error shape rather than
/// the generic Anthropic 404, because a path under the prefix still means a
/// Gemini client is talking to us.
fn route_generate_content_path(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    path: &str,
    conversation_key: &ConversationKey,
    log: Option<&SharedBridgeLog>,
) {
    match parse_generate_content_route(path) {
        Some(call) => {
            route_generate_content(stream, connection, parsed, &call, conversation_key);
        }
        None => {
            record_rejection(log, 404, "unrouted_generate_content");
            refuse_gemini(
                stream,
                404,
                "the path must be /v1beta/models/<model>:generateContent or :streamGenerateContent",
            );
        }
    }
}

/// Models this launch advertises on the Gemini surface.
///
/// The same provider-availability and #1257 allowlist filters
/// [`serve_unified_catalog`] applies, because discovery may only offer rows the
/// route would also serve. `None` means this launch has no Gemini door at all:
/// the `generateContent` route refuses a Codex-only launch by name, so its
/// listing must refuse too instead of advertising a surface that cannot answer.
fn gemini_advertised_rows(
    config: &BridgeConfig,
) -> Option<Vec<&'static provider_catalog::CatalogModel>> {
    let GatewayMode::Unified(unified) = &config.gateway_mode else {
        return None;
    };
    Some(
        provider_catalog::MODELS
            .iter()
            .filter(|entry| unified.provider_available(entry.provider))
            .filter(|entry| {
                entry.discovery_id.is_some_and(|id| {
                    provider_catalog::model_allowlist_allows(&config.allowed_models, id)
                })
            })
            .collect(),
    )
}

/// `GET /v1beta/models` -- Gemini's model listing.
///
/// Upstream capability: CLIProxyAPI registers `v1beta.GET("/models", ...)`
/// (`internal/api/server_routes.go:134`) and answers it from
/// `sdk/api/handlers/gemini/gemini_handlers.go: GeminiModels`, which normalises
/// each registry row to `models/<name>` and fills in the display fields a
/// Gemini client reads. clud had no discovery door, so a Gemini SDK could not
/// find a model to call even though `generateContent` answered. The row shape
/// lives in [`crate::gemini_models`]; this function owns the mode gate, the
/// advertisement record and the response.
fn serve_gemini_models(
    stream: &mut BridgeSocket,
    config: &BridgeConfig,
    log: Option<&SharedBridgeLog>,
) {
    let Some(rows) = gemini_advertised_rows(config) else {
        record_rejection(log, 501, "gemini_models_unsupported");
        refuse_gemini(
            stream,
            501,
            "GET /v1beta/models needs the unified gateway; this launch exposes the Codex discovery bridge only",
        );
        return;
    };
    record_catalog_advertised(
        log,
        &rows
            .iter()
            .filter_map(|entry| entry.discovery_id)
            .collect::<Vec<_>>(),
    );
    let body = crate::gemini_models::list_body(&rows);
    let _ = write_response(stream, 200, "application/json", &body, false);
}

/// `GET /v1beta/models/<model>` -- one advertised row.
///
/// Upstream capability: `v1beta.GET("/models/*action", ...)`
/// (`internal/api/server_routes.go:137`) -> `GeminiGetHandler`, which matches
/// the action with or without the `models/` prefix and answers `404` with
/// Gemini's own error envelope for an unknown name. Only advertised rows
/// resolve, so a client cannot read a row the listing would not offer.
fn serve_gemini_model_detail(
    stream: &mut BridgeSocket,
    config: &BridgeConfig,
    path: &str,
    log: Option<&SharedBridgeLog>,
) {
    let Some(rows) = gemini_advertised_rows(config) else {
        record_rejection(log, 501, "gemini_models_unsupported");
        refuse_gemini(
            stream,
            501,
            "GET /v1beta/models needs the unified gateway; this launch exposes the Codex discovery bridge only",
        );
        return;
    };
    let Some(crate::gemini_models::ModelQuery::Detail(requested)) =
        crate::gemini_models::parse_model_query(path)
    else {
        record_rejection(log, 400, "gemini_model_missing_name");
        refuse_gemini(
            stream,
            400,
            "the path must be /v1beta/models or /v1beta/models/<model>",
        );
        return;
    };
    let Some(entry) = crate::gemini_models::find(&rows, requested) else {
        record_rejection(log, 404, "gemini_model_not_found");
        refuse_gemini(stream, 404, &format!("model not found: {requested}"));
        return;
    };
    let Some(body) = crate::gemini_models::detail_body(entry) else {
        record_rejection(log, 404, "gemini_model_not_found");
        refuse_gemini(stream, 404, &format!("model not found: {requested}"));
        return;
    };
    let _ = write_response(stream, 200, "application/json", &body, false);
}

/// `POST /v1/images/generations` -- OpenAI's images API on the Codex lane.
///
/// Upstream capability: CLIProxyAPI answers `/v1/images/generations` from the
/// Codex executor (`internal/runtime/executor/codex_openai_images.go:341`
/// `executeDirectOpenAIImage`, routed at `internal/api/server_routes.go`).
/// clud had no image door at all. This route forwards the validated body to the
/// Codex images endpoint and hands the upstream's own envelope back, so an
/// OpenAI images client works unchanged. Only the Codex lane can spend an image
/// model -- Claude, DeepSeek, Kimi and OpenRouter do not expose one -- so a
/// launch without `--codex` refuses by name instead of pretending to answer.
///
/// A `stream: true` request is forwarded as `true` and the upstream SSE body is
/// relayed as it arrives: see [`serve_images_stream`].
fn route_images_generations(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    conversation_key: &ConversationKey,
) {
    serve_images(
        stream,
        connection,
        parsed,
        conversation_key,
        ImagesDoor::Generations,
    );
}

/// `POST /v1/images/edits` -- the multipart half of OpenAI's images API.
///
/// Upstream capability: CLIProxyAPI routes `/v1/images/edits` through the same
/// Codex executor and rewrites the multipart form into the JSON contract
/// (`internal/runtime/executor/codex_openai_images.go:556`
/// `codexPrepareDirectOpenAIImageEditPayload`). clud accepted only JSON
/// generations before this door. The upstream answer is forwarded verbatim, as
/// on the generations door, and an edit is never retried because a retry is a
/// second billed image.
fn route_images_edits(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    conversation_key: &ConversationKey,
) {
    serve_images(
        stream,
        connection,
        parsed,
        conversation_key,
        ImagesDoor::Edits,
    );
}

/// Which images contract a request arrived on. The two doors differ only in how
/// the client's body is validated and rewritten; the credential, upstream and
/// error handling are shared so they cannot drift apart.
#[derive(Clone, Copy)]
enum ImagesDoor {
    Generations,
    Edits,
}

impl ImagesDoor {
    /// The path a refusal names, so the client sees its own door.
    fn path(self) -> &'static str {
        match self {
            Self::Generations => "/v1/images/generations",
            Self::Edits => "/v1/images/edits",
        }
    }
}

/// Shared body of both images doors: codex availability, validation, one
/// non-retried upstream call, and the OpenAI error envelope on refusal.
fn serve_images(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    conversation_key: &ConversationKey,
    door: ImagesDoor,
) {
    let (config, log) = (connection.config, connection.log);
    let content_type = parsed
        .header("content-type")
        .unwrap_or_default()
        .to_string();
    let Some(body) = read_request_body(stream, connection, parsed, "request_body") else {
        return;
    };
    let codex_available = match &config.gateway_mode {
        GatewayMode::Codex => true,
        GatewayMode::Unified(unified) => unified.codex_available,
    };
    if !codex_available {
        record_rejection(log, 501, "images_route_missing");
        refuse_images(
            stream,
            501,
            &format!(
                "POST {} needs the Codex route; start the gateway with --codex",
                door.path()
            ),
        );
        return;
    }
    let prepared = match door {
        ImagesDoor::Generations => crate::images_ingress::prepare_generation(&body),
        ImagesDoor::Edits => crate::images_ingress::prepare_edit(&body, &content_type),
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            record_rejection(log, 400, "invalid_image_request");
            refuse_images(stream, 400, &error.to_string());
            return;
        }
    };
    let client = match codex_upstream_client(
        config,
        &RequestTrace::new(log, Operation::Images),
        conversation_key,
        codex_redactor(config),
    ) {
        Ok(client) => client,
        Err(error) => {
            let (status, message) = images_failure(&error);
            record_rejection(log, status, "images_credentials");
            refuse_images(stream, status, message);
            return;
        }
    };
    if prepared.stream {
        serve_images_stream(
            stream,
            &client,
            &prepared.body,
            connection,
            config.stream_idle_timeout,
        );
        return;
    }
    match client.images(&prepared.body, connection.shutdown) {
        // The upstream's envelope is the client contract, on success and on
        // failure alike: an images client parses `{"error": ...}` from a 4xx.
        Ok(reply) => {
            let _ = write_response(stream, reply.status, "application/json", &reply.body, false);
        }
        Err(UpstreamError::Cancelled) => {}
        Err(error) => {
            let (status, message) = images_failure(&error);
            record_rejection(log, status, "images_upstream_failure");
            refuse_images(stream, status, message);
        }
    }
}

/// Relay a streaming (`stream: true`) images answer.
///
/// The upstream body is SSE and is forwarded as it arrives
/// (`executeDirectOpenAIImageStream`, `codex_openai_images.go:413`). Nothing is
/// written until the upstream's first byte lands, so a failure before that
/// point is still a clean OpenAI error envelope; after the head is out the
/// response is committed and an upstream failure only terminates the chunked
/// body (DD-029's rule, as on the Messages relay). Never retried: a retry is a
/// second billed image.
fn serve_images_stream(
    stream: &mut BridgeSocket,
    client: &UpstreamClient<ResolvedCredentials>,
    body: &[u8],
    connection: &ConnectionContext<'_>,
    idle_timeout: Duration,
) {
    let log = connection.log;
    let mut writer = ChunkedImagesBody::new(stream, idle_timeout);
    let outcome = {
        let mut sink = |chunk: &[u8]| {
            writer.write_chunk(chunk).map_err(|_| {
                UpstreamError::Transport(crate::codex_upstream::TransportFailure::ClientWentAway)
            })
        };
        client.images_stream(body, connection.shutdown, &mut sink)
    };
    match outcome {
        Ok(ImagesStreamOutcome::Streamed(_)) | Err(UpstreamError::Cancelled) => {
            let _ = writer.finish();
        }
        // The upstream's own envelope is the client contract, on failure too.
        Ok(ImagesStreamOutcome::Rejected(reply)) => {
            let _ = write_response(
                writer.stream,
                reply.status,
                "application/json",
                &reply.body,
                false,
            );
        }
        Err(error) => {
            if writer.started {
                record_rejection(log, 502, "images_stream_upstream_failure");
                let _ = writer.finish();
            } else {
                let (status, message) = images_failure(&error);
                record_rejection(log, status, "images_upstream_failure");
                refuse_images(writer.stream, status, message);
            }
        }
    }
}

/// Write an SSE images answer as an HTTP/1.1 chunked body.
///
/// `started` is what makes the pre-commit rule work: the head is written with
/// the first chunk, so callers know whether a failure still fits in an error
/// envelope.
struct ChunkedImagesBody<'a> {
    stream: &'a mut BridgeSocket,
    started: bool,
    idle_timeout: Duration,
}

impl<'a> ChunkedImagesBody<'a> {
    fn new(stream: &'a mut BridgeSocket, idle_timeout: Duration) -> Self {
        Self {
            stream,
            started: false,
            idle_timeout,
        }
    }

    fn write_chunk(&mut self, chunk: &[u8]) -> io::Result<()> {
        self.stream.set_write_budget(self.idle_timeout);
        if !self.started {
            self.stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            )?;
            self.stream.flush()?;
            self.started = true;
        }
        write!(self.stream, "{:x}\r\n", chunk.len())?;
        self.stream.write_all(chunk)?;
        self.stream.write_all(b"\r\n")?;
        self.stream.flush()
    }

    /// Seal the body. A no-op when nothing was written, so a refusal can still
    /// own the response.
    fn finish(&mut self) -> io::Result<()> {
        if !self.started {
            return Ok(());
        }
        self.stream.start_write();
        self.stream.write_all(b"0\r\n\r\n")?;
        self.stream.flush()?;
        let _ = self.stream.shutdown(Shutdown::Both);
        Ok(())
    }
}

/// Map an upstream failure to a status and a message that names no credential.
fn images_failure(error: &UpstreamError) -> (u16, &'static str) {
    match error {
        UpstreamError::Credentials(_) => (
            503,
            "Codex credentials are unavailable; run `clud auth login codex`",
        ),
        UpstreamError::Timeout => (
            504,
            "the Codex upstream timed out before returning an image",
        ),
        _ => (502, "the Codex upstream failed before returning an image"),
    }
}

/// Answer a refused images turn in the OpenAI error envelope its client parses.
fn refuse_images(stream: &mut BridgeSocket, status: u16, message: &str) {
    let envelope = crate::images_ingress::render_error(status, message);
    let _ = write_response(stream, status, "application/json", &envelope, false);
}

/// The client shape a translated turn is answered in.
/// `POST /v1/alpha/search` -- Codex's standalone web-search door.
///
/// Upstream capability: CLIProxyAPI forwards this body unchanged (minus the two
/// prompt-cache fields) to `chatgpt.com/backend-api/codex/alpha/search` and
/// relays the answer with its own status and content type
/// (`codexAlphaSearch`, `internal/api/server_routes.go:360`; routes at `:90`
/// and the `chatgpt_base_url` alias at `:127`). clud served no search door at
/// all, so a current Codex client's standalone search fell through to 404.
///
/// This is deliberately a passthrough, not a translation: the payload is
/// already in Codex search format and must not pass through a protocol
/// translator. Only the Codex lane can run a search -- Claude, DeepSeek, Kimi
/// and OpenRouter have no such endpoint -- so a launch without `--codex`
/// refuses by name instead of pretending to answer.
fn route_alpha_search(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    conversation_key: &ConversationKey,
) {
    let (config, log) = (connection.config, connection.log);
    let Some(body) = read_request_body(stream, connection, parsed, "alpha_search_body") else {
        return;
    };
    let codex_available = match &config.gateway_mode {
        GatewayMode::Codex => true,
        GatewayMode::Unified(unified) => unified.codex_available,
    };
    if !codex_available {
        record_rejection(log, 501, "alpha_search_route_missing");
        refuse_search(
            stream,
            501,
            "POST /v1/alpha/search needs the Codex route; start the gateway with --codex",
        );
        return;
    }
    let prepared = crate::alpha_search_ingress::prepare_search(&body);
    let client = match codex_upstream_client(
        config,
        &RequestTrace::new(log, Operation::Search),
        conversation_key,
        codex_redactor(config),
    ) {
        Ok(client) => client,
        Err(error) => {
            let (status, message) = search_failure(&error);
            record_rejection(log, status, "alpha_search_credentials");
            refuse_search(stream, status, message);
            return;
        }
    };
    match client.alpha_search(&prepared, connection.shutdown) {
        // The upstream's own envelope and content type are the client
        // contract, on success and on failure alike.
        Ok(reply) => {
            let content_type = reply.content_type.as_deref().unwrap_or("application/json");
            let _ = write_response(stream, reply.status, content_type, &reply.body, false);
        }
        Err(UpstreamError::Cancelled) => {}
        Err(error) => {
            let (status, message) = search_failure(&error);
            record_rejection(log, status, "alpha_search_upstream_failure");
            refuse_search(stream, status, message);
        }
    }
}

/// How a search failure is answered. `UpstreamError` is shared with the images
/// doors, so this maps the same classes to search wording instead of reusing
/// messages that talk about an image the caller never asked for.
fn search_failure(error: &UpstreamError) -> (u16, &'static str) {
    match error {
        UpstreamError::Credentials(_) => (
            503,
            "Codex credentials are unavailable; run `clud auth login codex`",
        ),
        UpstreamError::Timeout => (
            504,
            "the Codex upstream timed out before returning a search answer",
        ),
        _ => (
            502,
            "the Codex upstream failed before returning a search answer",
        ),
    }
}

/// Answer a refused search turn in the envelope the Codex search client parses.
fn refuse_search(stream: &mut BridgeSocket, status: u16, message: &str) {
    let envelope = crate::alpha_search_ingress::render_search_error(message);
    let _ = write_response(stream, status, "application/json", &envelope, false);
}

/// The client shape a translated `/v1/chat/completions` turn is answered in.
///
/// clud routes and credentials speak Anthropic Messages. A caller that speaks
/// another dialect is translated in at the door and back out at the response,
/// so the same route ladder serves `/v1/chat/completions` (OpenAI),
/// `/v1/responses` (OpenAI Responses), `/v1/completions` (legacy OpenAI
/// completions) and `/v1beta/models/<model>:generateContent` (Gemini).
///
/// `model` is whatever the client asked for: OpenAI's reply echoes it and
/// Gemini's `modelVersion` names it, so a provider that renames the wire model
/// must not leak that name back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClientDialect {
    OpenAi,
    Gemini,
    Responses,
    Completions,
}
#[derive(Clone, Copy)]
struct ChatTranslation<'a> {
    model: &'a str,
    dialect: ClientDialect,
}

/// `GET|HEAD /healthz` -- liveness for a client or monitor holding the token.
///
/// CLIProxyAPI registers an unauthenticated `GET|HEAD /healthz`
/// (`internal/api/server_routes.go:53-64`) that answers `{"status":"ok"}`.
/// clud keeps one admission contract instead of carving an unauthenticated
/// hole: a probe carries the same client token as every other request, so a
/// refused connection still means "down" and a 401 still means "wrong token".
/// It reads no provider, no route state and no credential, so it answers 200
/// even while every route is cooling -- that is the point of a probe.
fn serve_health(stream: &mut BridgeSocket, head_only: bool) {
    let _ = write_response(
        stream,
        200,
        "application/json",
        br#"{"status":"ok"}"#,
        head_only,
    );
}

/// `GET /_clud/route/status` -- the configured ladder and each route's health.
///
/// Sits beside `/_clud/context/*` and carries the same gateway-token
/// requirement. Deliberately names only the public route, its cost owner, and a
/// reset clock: never a credential, base URL, prompt, or response body.
fn serve_route_status(stream: &mut BridgeSocket, unified: &UnifiedGatewayConfig) {
    let Ok(ledger) = lock_state(&unified.route_ledger) else {
        let _ = write_bridge_error(stream, 503);
        return;
    };
    let now = Instant::now();
    let ladder: Vec<serde_json::Value> = unified
        .failover
        .rungs()
        .iter()
        .map(|rung| {
            let state = ledger.state(rung.route, now);
            serde_json::json!({
                "spec": rung.spec,
                "route": rung.route.as_str(),
                "cost": rung.cost.as_str(),
                "withheld_for_consent": !unified.failover.allows_metered()
                    && rung.cost == crate::failover::CostOwner::Metered,
                "state": route_state_json(state),
            })
        })
        .collect();
    let routes: Vec<_> = ledger
        .snapshot(now)
        .into_iter()
        .map(|(route, state)| {
            serde_json::json!({
                "route": route.as_str(),
                "state": route_state_json(state),
            })
        })
        .collect();
    drop(ledger);
    let body = serde_json::json!({ "ladder": ladder, "routes": routes }).to_string();
    let _ = write_response(stream, 200, "application/json", body.as_bytes(), false);
}

fn route_state_json(state: RouteState) -> serde_json::Value {
    match state {
        RouteState::Available => serde_json::json!({"status": "available"}),
        RouteState::Cooling { remaining, reason } => serde_json::json!({
            "status": "cooling",
            "reason": reason,
            "retry_in_seconds": remaining.as_secs(),
        }),
        RouteState::Down { reason } => serde_json::json!({
            "status": "down",
            "reason": reason,
        }),
    }
}

/// `POST /_clud/route/clear` -- forget one route's health.
///
/// The escape hatch for a wedged session: a route marked drained has no clock,
/// so after the operator tops up a balance or replaces a key nothing else can
/// bring it back.
fn serve_route_clear(stream: &mut BridgeSocket, unified: &UnifiedGatewayConfig, body: &[u8]) {
    #[derive(serde::Deserialize)]
    struct RouteClearBody {
        #[serde(default)]
        route: Option<String>,
    }
    let requested = serde_json::from_slice::<RouteClearBody>(body)
        .ok()
        .and_then(|parsed| parsed.route);
    let route = match requested.as_deref() {
        Some("claude") => Some(ConversationRoute::Claude),
        Some("codex") => Some(ConversationRoute::Codex),
        Some("deepseek") => Some(ConversationRoute::DeepSeek),
        Some("kimi") => Some(ConversationRoute::Kimi),
        Some("openrouter") => Some(ConversationRoute::OpenRouter),
        _ => None,
    };
    let Some(route) = route else {
        let _ = write_response(
            stream,
            400,
            "application/json",
            br#"{"error":{"type":"invalid_request_error","message":"route must be one of claude, codex, deepseek, kimi, openrouter"}}"#,
            false,
        );
        return;
    };
    let Ok(mut ledger) = lock_state(&unified.route_ledger) else {
        let _ = write_bridge_error(stream, 503);
        return;
    };
    ledger.clear(route);
    drop(ledger);
    let body = serde_json::json!({"cleared": route.as_str()}).to_string();
    let _ = write_response(stream, 200, "application/json", body.as_bytes(), false);
}

/// The rows this launch advertises on `GET /v1/models`, plus that listing's
/// `has_more` flag.
///
/// `serve_unified_catalog`, `serve_codex_catalog` and `serve_model_detail` all
/// answer from this one function: a model-detail lookup that built its own row
/// set could 404 an id the listing offers, or answer an id it never advertised.
fn catalog_rows(
    config: &BridgeConfig,
    log: Option<&SharedBridgeLog>,
) -> Result<(Vec<serde_json::Value>, bool), ()> {
    let advertised = provider_catalog::MODELS
        .iter()
        .filter(|entry| match &config.gateway_mode {
            GatewayMode::Codex => entry.provider == ModelProvider::Codex,
            GatewayMode::Unified(unified) => unified.provider_available(entry.provider),
        })
        .filter_map(|entry| entry.discovery_id.map(|id| (id, *entry)))
        // #1257: a pinned launch may only be *advertised* rows it would also
        // serve. Discovery adds rows and cannot subtract them from the
        // harness's built-in catalog (DD-054), but the gateway's own listing
        // is clud's to filter -- and the refusal path backs it up for any row
        // the harness already knew.
        .filter(|(id, _)| provider_catalog::model_allowlist_allows(&config.allowed_models, id))
        .collect::<Vec<_>>();
    // #1021: unified had no `catalog_advertised` entry, which mattered more
    // here than on the direct route -- that one advertises a fixed three rows,
    // while this set varies with which provider credentials happen to be
    // stored. "What did the gateway actually offer?" is not answerable after
    // the fact without it.
    record_catalog_advertised(
        log,
        &advertised.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
    );
    let mut data = advertised
        .iter()
        .map(|(id, entry)| {
            // Claude uses discovery names in /model and in its status line
            // before the first usage event. Keep the stable routing id, but
            // resolve its label exactly as a messages request would.
            if entry.provider == ModelProvider::Codex {
                let wire = codex_discovery_wire_model(config, *entry, id);
                catalog_row(id, &crate::codex_runtime::discovery_label(&wire))
            } else {
                catalog_row(id, entry.display_name)
            }
        })
        .collect::<Vec<_>>();
    let mut has_more = false;
    if let GatewayMode::Unified(unified) = &config.gateway_mode {
        if config.standalone_claude_credential.is_some() {
            let (mut native, more) = fetch_standalone_claude_models(config, unified)?;
            native.append(&mut data);
            data = native;
            has_more = more;
        }
    }
    Ok((data, has_more))
}

fn catalog_row(id: &str, display_name: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "display_name": display_name,
        "type": "model",
    })
}

fn serve_unified_catalog(
    stream: &mut BridgeSocket,
    config: &BridgeConfig,
    log: Option<&SharedBridgeLog>,
) {
    let Ok((data, has_more)) = catalog_rows(config, log) else {
        let _ = write_bridge_error(stream, 502);
        return;
    };
    let body = if config.standalone_client_auth {
        let first = data.first().and_then(|row| row.get("id")).cloned();
        let last = data.last().and_then(|row| row.get("id")).cloned();
        serde_json::json!({"data": data, "has_more": has_more, "first_id": first, "last_id": last})
    } else {
        serde_json::json!({"data": data, "has_more": has_more})
    }
    .to_string();
    let _ = write_response(stream, 200, "application/json", body.as_bytes(), false);
}

/// `GET /v1/models/<id>` -- OpenAI's model-retrieve door.
///
/// Upstream CLIProxyAPI registers `v1.GET("/models/*model")`
/// (internal/api/server_routes.go:70) and answers it by selecting out of the
/// listing it would have just served, 404ing with `code="model_not_found"`
/// otherwise (sdk/api/handlers/handlers_interceptors.go:736). clud had only the
/// listing, so an OpenAI SDK client calling `models.retrieve()` saw a bare 404
/// for a model the gateway serves.
fn serve_model_detail(
    stream: &mut BridgeSocket,
    config: &BridgeConfig,
    log: Option<&SharedBridgeLog>,
    model: &str,
) {
    let model = model.trim_end_matches('/');
    let Ok((rows, _)) = catalog_rows(config, log) else {
        let _ = write_bridge_error(stream, 502);
        return;
    };
    let selected = rows
        .iter()
        .find(|row| row.get("id").and_then(serde_json::Value::as_str) == Some(model));
    let Some(row) = selected else {
        record_rejection(log, 404, "model_not_found");
        let _ = write_response(
            stream,
            404,
            "application/json",
            MODEL_NOT_FOUND_BODY.as_bytes(),
            false,
        );
        return;
    };
    let body = row.to_string();
    let _ = write_response(stream, 200, "application/json", body.as_bytes(), false);
}

/// The OpenAI-shaped refusal for a model id this launch does not advertise.
const MODEL_NOT_FOUND_BODY: &str = r#"{"error":{"message":"Model not found","type":"invalid_request_error","code":"model_not_found"}}"#;

/// Path prefix of the model-retrieve door. Kept beside the refusal it feeds so
/// the route arm and the message cannot drift.
const MODELS_DETAIL_PREFIX: &str = "/v1/models/";

/// Fetch native Claude inventory using the server's credential, not the client's.
fn fetch_standalone_claude_models(
    config: &BridgeConfig,
    unified: &UnifiedGatewayConfig,
) -> Result<(Vec<serde_json::Value>, bool), ()> {
    let mut rows = Vec::new();
    let mut cursor = None;
    for _ in 0..50 {
        let page = fetch_standalone_claude_model_page(config, unified, cursor.as_deref())?;
        let page_rows = page
            .get("data")
            .and_then(serde_json::Value::as_array)
            .ok_or(())?;
        if page_rows
            .iter()
            .any(|row| row.get("id").and_then(serde_json::Value::as_str).is_none())
        {
            return Err(());
        }
        rows.extend(page_rows.iter().cloned());
        if rows.len() > 10_000 {
            return Err(());
        }
        if !page
            .get("has_more")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return Ok((rows, false));
        }
        let next = page
            .get("last_id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or(())?;
        if cursor.as_deref() == Some(next) {
            return Err(());
        }
        cursor = Some(next.to_string());
    }
    Err(())
}

fn fetch_standalone_claude_model_page(
    config: &BridgeConfig,
    unified: &UnifiedGatewayConfig,
    cursor: Option<&str>,
) -> Result<serde_json::Value, ()> {
    let headers = standalone_claude_headers(config, ConversationRoute::Claude, &[])?.ok_or(())?;
    let builder = ureq::AgentBuilder::new().timeout(Duration::from_secs(15));
    let agent = crate::serve_transport::tracked_agent(builder, &config.standalone_upstreams);
    let mut request = agent
        .get(&format!(
            "{}/v1/models",
            unified.anthropic_base_url.trim_end_matches('/')
        ))
        .set("anthropic-version", "2023-06-01");
    if let Some(cursor) = cursor {
        request = request.query("after_id", cursor);
    }
    for (name, value) in headers {
        request = request.set(&name, &value);
    }
    let response = request.call().map_err(|_| ())?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(1_048_577)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() > 1_048_576 {
        return Err(());
    }
    serde_json::from_slice(&bytes).map_err(|_| ())
}

fn serve_codex_catalog(
    stream: &mut BridgeSocket,
    config: &BridgeConfig,
    log: Option<&SharedBridgeLog>,
) {
    let Ok((data, _)) = catalog_rows(config, log) else {
        let _ = write_bridge_error(stream, 502);
        return;
    };
    let body = serde_json::json!({"data": data, "has_more": false}).to_string();
    let _ = write_response(stream, 200, "application/json", body.as_bytes(), false);
}

/// Reject ambiguous credentials instead of choosing one of several headers.
fn standalone_request_is_authenticated(request: &ParsedRequest, token: &str) -> bool {
    let mut credentials = request.headers.iter().filter(|(name, _)| {
        name.eq_ignore_ascii_case("x-api-key") || name.eq_ignore_ascii_case("authorization")
    });
    let Some((name, value)) = credentials.next() else {
        return false;
    };
    if credentials.next().is_some() || token.is_empty() {
        return false;
    }
    let provided = if name.eq_ignore_ascii_case("x-api-key") {
        Some(value.as_str())
    } else {
        value.strip_prefix("Bearer ")
    };
    provided.is_some_and(|provided| constant_time_eq(provided.as_bytes(), token.as_bytes()))
}

fn request_is_authenticated(request: &ParsedRequest, token: &str, mode: &GatewayMode) -> bool {
    let provided = match mode {
        GatewayMode::Codex => request.authorization.as_deref(),
        GatewayMode::Unified(_) => request.header(UNIFIED_GATEWAY_TOKEN_HEADER),
    };
    let expected = match mode {
        GatewayMode::Codex => format!("Bearer {token}"),
        GatewayMode::Unified(_) => token.to_string(),
    };
    provided.is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()))
}

fn conversation_key_from_headers(
    session_id: Option<&str>,
    agent_id: Option<&str>,
    fallback_root: &str,
) -> ConversationKey {
    match session_id.filter(|session| !session.is_empty()) {
        Some(session_id) => ConversationKey::from_headers(Some(session_id), agent_id),
        None => ConversationKey::bridge_fallback(fallback_root, agent_id),
    }
}

/// #2554: the conversation key for a standalone client that sent no session
/// header. Each such request gets its own history store, but its upstream
/// prompt-cache key must stay the same across requests that share a prompt
/// prefix, or the provider's cache routing changes on every call. The key is
/// the client's own `prompt_cache_key` or `user` when it sends one, otherwise
/// a digest of the stable prefix: model, system or instructions, tools and the
/// first message. It stays beneath this listener's random root, so it never
/// matches another launch.
fn sessionless_conversation_key(
    request: &serde_json::Value,
    agent_id: Option<&str>,
    fallback_root: &str,
) -> ConversationKey {
    let client_key = ["prompt_cache_key", "user"].iter().find_map(|field| {
        request
            .get(*field)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
    });
    let identity = match client_key {
        Some(key) => format!("client:{key}"),
        None => {
            let first = ["messages", "input"].iter().find_map(|field| {
                request
                    .get(*field)
                    .and_then(serde_json::Value::as_array)
                    .and_then(|items| items.first())
            });
            let prefix = serde_json::json!([
                request.get("model"),
                request.get("system"),
                request.get("instructions"),
                request.get("tools"),
                first,
            ]);
            format!("prefix:{prefix}")
        }
    };
    let digest = kernal_api::hash::Sha256Hasher::digest(identity.as_bytes());
    let short: String = digest
        .as_bytes()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    conversation_key_from_headers(None, agent_id, &format!("{fallback_root}-p{short}"))
}

/// Build the pipeline for one request.
///
/// The debug seam repoints the *upstream base URL* at a Responses-shaped fake.
/// Phase 2 used it to pass an Anthropic body through unchanged, which meant the
/// end-to-end tests proved transport and auth but nothing about translation.
fn build_pipeline(
    config: &BridgeConfig,
    trace: &RequestTrace,
    conversation_key: &ConversationKey,
    redaction: Option<&SharedSession>,
) -> Result<Pipeline<ResolvedCredentials>, UpstreamError> {
    let client = codex_upstream_client(config, trace, conversation_key, redaction)?;
    let mut pipeline = Pipeline::new(client);
    if let Some(model) = config.default_model.clone() {
        pipeline = pipeline.with_default_model(model);
    }
    if trace.log.is_some() {
        let trace_compact = trace.clone();
        let conversation_scope = conversation_key.scope();
        pipeline = pipeline.with_compact_failure_observer(move |error| {
            record_compact_recovery_failed(&trace_compact, conversation_scope, error);
        });
        let trace_recovery = trace.clone();
        pipeline = pipeline.with_context_recovery_observer(move |report| {
            record_context_recovery(&trace_recovery, conversation_scope, report);
        });
    }
    Ok(pipeline)
}

/// Build the upstream client alone, without a Messages pipeline.
///
/// The images door needs the same credential resolution, test-upstream seam and
/// session identity as the Messages path but none of its translation state, so
/// both callers share this one constructor rather than each resolving
/// credentials their own way.
fn codex_upstream_client(
    config: &BridgeConfig,
    trace: &RequestTrace,
    conversation_key: &ConversationKey,
    redaction: Option<&SharedSession>,
) -> Result<UpstreamClient<ResolvedCredentials>, UpstreamError> {
    let mut credentials = match config.test_upstream_url.as_deref() {
        Some(base_url) => ResolvedCredentials::ApiKey(ApiKeyCredentials::new(
            test_upstream_key(config),
            Some(base_url.into()),
        )?),
        None => ResolvedCredentials::resolve_default()?,
    };
    if config.test_upstream_url.is_none()
        && recover_marked_credentials(&credentials, &config.auth_recheck)?
    {
        credentials = ResolvedCredentials::resolve_default()?;
    }
    let upstream_config = UpstreamConfig {
        first_frame_timeout: Some(config.first_frame_timeout),
        read_timeout: config.stream_idle_timeout,
        ..UpstreamConfig::default()
    };
    // A fresh client UUID here would rotate the upstream prompt-cache key and
    // session headers on every turn, defeating cache reuse for a long Claude
    // conversation.
    let mut client = UpstreamClient::new(credentials, upstream_config)
        .with_session_id(conversation_key.id.clone())
        .with_redaction(redaction.cloned());
    if config.standalone_client_auth {
        client = client.with_shutdown_sockets(Arc::clone(&config.standalone_upstreams));
    }
    if trace.log.is_some() {
        client.response_attempts = Arc::clone(&trace.attempts);
        let trace = trace.clone();
        client = client.with_retry_observer(move |endpoint, error, attempt, budget, backoff| {
            record_retry(&trace, endpoint, error, attempt, budget, backoff);
        });
    }
    Ok(client)
}

fn test_upstream_key(config: &BridgeConfig) -> String {
    #[cfg(test)]
    if let Some(key) = &config.test_upstream_api_key {
        if let Ok(guard) = lock_state(key) {
            return guard.clone();
        }
    }
    #[cfg(not(test))]
    let _ = config;
    "clud-test-upstream-key".to_string()
}

fn codex_redactor(config: &BridgeConfig) -> Option<&SharedSession> {
    match &config.gateway_mode {
        GatewayMode::Unified(unified) => unified.redactor_for(ModelProvider::Codex, None),
        _ => None,
    }
}

fn recover_marked_credentials<C: CredentialSource>(
    credentials: &C,
    marker: &Mutex<Option<UpstreamTarget>>,
) -> Result<bool, UpstreamError> {
    let rejected = lock_state(marker)
        .map_err(|_| UpstreamError::Timeout)?
        .take();
    let Some(rejected) = rejected else {
        return Ok(false);
    };
    let result = credentials.recover_after_unauthorized(&rejected);
    if result.is_err() {
        let mut pending = lock_state(marker).map_err(|_| UpstreamError::Timeout)?;
        if pending.is_none() {
            *pending = Some(rejected);
        }
    }
    result.map(|_| true)
}

fn mark_auth_recheck(
    marker: &Mutex<Option<UpstreamTarget>>,
    pipeline: &Pipeline<ResolvedCredentials>,
) {
    if let Ok(target) = pipeline.credential_target() {
        if let Ok(mut pending) = lock_state(marker) {
            *pending = Some(target);
        }
    }
}

struct UnifiedMessagesRequest<'a> {
    body: &'a [u8],
    streaming: bool,
    conversation_key: &'a ConversationKey,
    headers: &'a [(String, String)],
    chat: Option<ChatTranslation<'a>>,
}

/// Route one unified request before the legacy Codex translator sees it.
fn serve_unified_messages(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    req: UnifiedMessagesRequest<'_>,
) {
    let ConnectionContext {
        config,
        shutdown,
        conversations,
        log,
        cache_health,
        ..
    } = *connection;
    let UnifiedMessagesRequest {
        body,
        streaming,
        conversation_key,
        headers,
        chat,
    } = req;
    let GatewayMode::Unified(unified) = &config.gateway_mode else {
        unreachable!("unified request dispatch is guarded by the caller");
    };
    // Isolate auxiliary transcripts before any provider can enter a route epoch.
    let side_store = ConversationStore::new(config.history_limits);
    let side_key = side_call_key(body, conversation_key);
    let (conversations, conversation_key) = side_key
        .as_ref()
        .map_or((conversations, conversation_key), |key| (&side_store, key));
    let mut request = match decode_json_object_body(body) {
        Ok(request) => request,
        Err(_) => {
            let _ = write_bridge_error(stream, 400);
            return;
        }
    };
    let model = match request.get("model").and_then(serde_json::Value::as_str) {
        Some(model) => model,
        None => {
            let _ = write_bridge_error(stream, 400);
            return;
        }
    };
    let resolved = resolve_unified_catalog(model);
    if model.starts_with("clud-claude-") && resolved.entry.is_none() {
        refuse_unknown_gateway_model(stream, log, unified, model);
        return;
    }
    // #1257: a known model that the launch's allowlist does not admit is the
    // pin doing its job -- refused here rather than at the upstream, with the
    // boundary named so the fix is one line to read.
    if refuse_if_outside_allowlist(stream, log, &config.allowed_models, model) {
        return;
    }
    let original_model = model.to_string();
    let attempt = UnifiedAttempt::for_launch(unified, &resolved, model);
    let _redaction_report = redaction_launch_report(config, unified);
    let mut turn = UnifiedTurn {
        config,
        unified,
        shutdown,
        conversations,
        streaming,
        conversation_key,
        selected_route: attempt.route,
        headers,
        log,
        cache_health,
        redaction: None,
        chat,
    };

    dispatch_unified_messages(
        stream,
        &mut turn,
        &mut request,
        &original_model,
        attempt,
        body,
    );
}

fn dispatch_unified_messages(
    stream: &mut BridgeSocket,
    turn: &mut UnifiedTurn<'_>,
    request: &mut serde_json::Value,
    original_model: &str,
    mut attempt: UnifiedAttempt,
    body: &[u8],
) {
    // Descend the ladder. Probing is enabled only while a further rung exists,
    // so a launch that configured no failover takes exactly today's path and
    // never buffers a byte it would not have buffered before.
    loop {
        turn.retain_redaction(&attempt);
        let payload = match &attempt.model {
            Some(model) if model != original_model => {
                request["model"] = serde_json::Value::String(model.clone());
                serde_json::to_vec(request).unwrap_or_default()
            }
            _ => body.to_vec(),
        };
        let fallback = turn
            .unified
            .next_rung(attempt.spec.as_deref(), attempt.route);
        let probe = fallback.is_some();

        let outcome = dispatch_unified_attempt(stream, turn, &attempt, &payload, probe);

        match outcome {
            ProxyOutcome::Committed { status } => {
                // Only a served turn is evidence the route recovered. A
                // committed *failure* -- a malformed request, an upstream
                // outage -- says nothing about the route, so it must not clear
                // a cooldown the ledger is still serving.
                if status < 400 {
                    turn.unified.record_route_success(attempt.route);
                }
                return;
            }
            ProxyOutcome::Declined(verdict) => {
                let state = turn.unified.record_route(attempt.route, verdict);
                // Recomputed after recording, so the route that just declined
                // is skipped on its own merits rather than by position.
                let Some(rung) = turn
                    .unified
                    .next_rung(attempt.spec.as_deref(), attempt.route)
                else {
                    // Nothing left to try. Re-issue against the same route with
                    // probing off so the client receives the real upstream
                    // status instead of a silent hang.
                    warn_route_exhausted(
                        &turn.config.status_usage,
                        attempt.route,
                        verdict,
                        state,
                        None,
                    );
                    if verdict == RouteVerdict::ProviderFault {
                        write_provider_fault(stream, attempt.route);
                        return;
                    }
                    return finish_without_failover(stream, turn, &payload, attempt.route);
                };
                warn_route_exhausted(
                    &turn.config.status_usage,
                    attempt.route,
                    verdict,
                    state,
                    Some(&rung),
                );
                attempt = UnifiedAttempt {
                    provider: rung.provider,
                    route: rung.route,
                    model: Some(rung.wire_id.clone()),
                    spec: Some(rung.spec.clone()),
                };
            }
        }
    }
}

/// The launch's one redaction report, held for the life of a unified turn.
fn redaction_launch_report(
    config: &BridgeConfig,
    unified: &UnifiedGatewayConfig,
) -> crate::secret_redaction::status::Report {
    crate::secret_redaction::status::Report::new(
        unified.redaction.as_ref(),
        lock_state(&config.status_usage)
            .ok()
            .and_then(|status| status.writer.clone()),
    )
}

fn write_provider_fault(stream: &mut BridgeSocket, route: ConversationRoute) {
    let body = serde_json::json!({
        "type": "error",
        "error": {
            "type": "api_error",
            "message": format!(
                "gateway route {} returned a malformed Messages response",
                route.as_str()
            ),
        }
    })
    .to_string();
    let _ = write_response(stream, 502, "application/json", body.as_bytes(), false);
}

/// The catalog row a unified request's model names, plus the legacy
/// `<model>@<effort>` suffix a Codex discovery selection may carry.
struct UnifiedCatalogMatch<'a> {
    entry: Option<provider_catalog::CatalogModel>,
    codex_effort_suffix: Option<&'a str>,
}

fn resolve_unified_catalog(model: &str) -> UnifiedCatalogMatch<'_> {
    let exact_catalog = provider_catalog::model_by_discovery_id(model);
    // A Codex discovery selection may retain the bridge's legacy
    // `<model>@<effort>` override. Resolve the reserved base ID before the
    // translator sees its `claude` substring, then carry the suffix onto the
    // reviewed wire model so `effort_for` remains the sole precedence owner.
    let mut codex_effort_suffix = None;
    let entry = exact_catalog
        .or_else(|| {
            let (base, effort) = provider_catalog::split_effort_suffix(model);
            let effort = effort?;
            let entry = provider_catalog::model_by_discovery_id(base).or_else(|| {
                provider_catalog::non_claude_model_by_any_id(base)
                    .filter(|entry| entry.provider == ModelProvider::Codex)
            })?;
            (entry.provider == ModelProvider::Codex).then(|| {
                codex_effort_suffix = Some(effort);
                entry
            })
        })
        // A persisted or continued session can still name a known provider by
        // wire ID or CLI alias instead of its discovery ID. Resolve those
        // through the shared catalog so they route to their own provider
        // rather than leaking to Anthropic as an "ordinary Claude" model.
        .or_else(|| provider_catalog::non_claude_model_by_any_id(model));
    UnifiedCatalogMatch {
        entry,
        codex_effort_suffix,
    }
}

/// Answer a `clud-claude-*` ID the catalog does not know with 400, quoting
/// the offending ID and the IDs this gateway serves.
fn refuse_unknown_gateway_model(
    stream: &mut BridgeSocket,
    log: Option<&SharedBridgeLog>,
    unified: &UnifiedGatewayConfig,
    model: &str,
) {
    let ids = unified_catalog_ids(unified).join(", ");
    // #1010 item 2: this route kept #1000's single message after #1009
    // gave the direct route two cases and made it quote the offending ID.
    // Only the quoting carries over.
    //
    // The direct route's second case -- "clud knows this model, but this
    // gateway is not serving it" -- is unreachable here, and adding it
    // would be dead code.
    //
    // `exact_catalog` in `resolve_unified_catalog` resolves any discovery ID
    // with no provider filter, and the fallback resolves anything else by cli
    // id, wire id, or legacy alias for every provider except Claude and
    // OpenRouter. So reaching this branch with an ID clud knows would need a
    // `clud-claude-*` alias on a *Claude or OpenRouter* row that is not
    // that row's discovery ID. No such row exists today -- note that
    // `clud-claude-deepseek-v4-pro` is such an alias but on a DeepSeek
    // row, which the fallback resolves, so it never lands here.
    //
    // `only_a_claude_or_openrouter_alias_would_make_the_unified_second_
    // case_reachable` in provider_catalog fails if one is ever added.
    record_model_rejection(log, 400, "unknown_model", model);
    let body = serde_json::json!({
        "type": "error",
        "error": {
            "type": "invalid_request_error",
            "message": format!("unknown clud gateway model '{model}'; available IDs: {ids}"),
        }
    })
    .to_string();
    let _ = write_response(stream, 400, "application/json", body.as_bytes(), false);
}

/// What one descent step will send. `model` is `None` only for an ordinary
/// Claude ID, which stays byte-for-byte caller owned.
struct UnifiedAttempt {
    provider: ModelProvider,
    route: ConversationRoute,
    model: Option<String>,
    spec: Option<String>,
}

impl UnifiedAttempt {
    fn for_launch(
        unified: &UnifiedGatewayConfig,
        resolved: &UnifiedCatalogMatch<'_>,
        model: &str,
    ) -> Self {
        let Some((provider, wire)) = unified
            .launch_model
            .as_ref()
            .filter(|(_, wire)| model == wire)
        else {
            return Self::initial(resolved, model);
        };
        Self {
            provider: *provider,
            route: crate::route_plan::conversation_route(*provider),
            model: Some(wire.clone()),
            spec: Some(wire.clone()),
        }
    }

    /// The first rung: the route the request's own model names.
    fn initial(resolved: &UnifiedCatalogMatch<'_>, model: &str) -> Self {
        let Some(entry) = resolved.entry else {
            return Self {
                provider: ModelProvider::Claude,
                route: ConversationRoute::Claude,
                model: None,
                spec: None,
            };
        };
        let requested_base = provider_catalog::split_effort_suffix(model).0;
        let target = if entry.provider == ModelProvider::Codex
            && (requested_base.eq_ignore_ascii_case(entry.wire_id)
                || requested_base.starts_with("gpt-"))
        {
            requested_base.to_string()
        } else {
            crate::codex_runtime::wire_id(entry.cli_id, entry.wire_id)
        };
        Self {
            provider: entry.provider,
            route: crate::route_plan::conversation_route(entry.provider),
            model: Some(
                resolved
                    .codex_effort_suffix
                    .map_or_else(|| target.clone(), |effort| format!("{target}@{effort}")),
            ),
            spec: None,
        }
    }
}

/// The request-scoped state every unified descent step reads.
struct UnifiedTurn<'a> {
    config: &'a BridgeConfig,
    unified: &'a UnifiedGatewayConfig,
    shutdown: &'a AtomicBool,
    conversations: &'a ConversationStore,
    streaming: bool,
    conversation_key: &'a ConversationKey,
    /// Only the caller's provider selection changes the canonical epoch.
    selected_route: ConversationRoute,
    headers: &'a [(String, String)],
    log: Option<&'a SharedBridgeLog>,
    cache_health: &'a SharedCacheHealth,
    redaction: Option<&'a SharedSession>,
    /// `Some` when the client speaks OpenAI Chat Completions, so every
    /// committed response body is translated back before it is written.
    chat: Option<ChatTranslation<'a>>,
}

impl UnifiedTurn<'_> {
    fn retain_redaction(&mut self, attempt: &UnifiedAttempt) {
        self.redaction = self.redaction.or_else(|| {
            self.unified
                .redactor_for(attempt.provider, attempt.model.as_deref())
        });
    }
}

/// Send one descent step to its provider.
fn dispatch_unified_attempt(
    stream: &mut BridgeSocket,
    turn: &UnifiedTurn<'_>,
    attempt: &UnifiedAttempt,
    payload: &[u8],
    probe: bool,
) -> ProxyOutcome {
    let (config, unified) = (turn.config, turn.unified);
    match attempt.provider {
        ModelProvider::Claude => serve_unified_anthropic_proxy(
            stream,
            UnifiedAnthropicProxyRequest {
                config,
                conversations: turn.conversations,
                conversation_key: turn.conversation_key,
                route: ConversationRoute::Claude,
                selected_route: turn.selected_route,
                base_url: &unified.anthropic_base_url,
                path: "/v1/messages",
                body: payload,
                headers: turn.headers,
                injected_api_key: None,
                idle_timeout: config.stream_idle_timeout,
                shutdown: turn.shutdown,
                probe,
                cache_health: turn.cache_health,
                status_usage: &config.status_usage,
                redaction: turn.redaction,
                chat: turn.chat,
            },
        ),
        provider @ (ModelProvider::DeepSeek | ModelProvider::Kimi | ModelProvider::OpenRouter)
            if unified.route_for(provider).is_some() =>
        {
            let route = unified
                .route_for(provider)
                .expect("guarded by route_for above");
            // #1863: the gateway can honour `--provider-only` itself, because
            // it owns the request path.
            let routed = unified.routed_body(provider, payload);
            serve_unified_anthropic_proxy(
                stream,
                UnifiedAnthropicProxyRequest {
                    config,
                    conversations: turn.conversations,
                    conversation_key: turn.conversation_key,
                    route: attempt.route,
                    selected_route: turn.selected_route,
                    base_url: &route.base_url,
                    path: "/v1/messages",
                    body: routed.as_deref().unwrap_or(payload),
                    headers: turn.headers,
                    injected_api_key: Some(&route.api_key),
                    idle_timeout: config.stream_idle_timeout,
                    shutdown: turn.shutdown,
                    probe,
                    cache_health: turn.cache_health,
                    status_usage: &config.status_usage,
                    redaction: turn.redaction,
                    chat: turn.chat,
                },
            )
        }
        ModelProvider::Codex if unified.codex_available && turn.chat.is_some() => {
            // Codex's pipeline writes Messages frames straight to a socket, so
            // an OpenAI-shaped turn is captured and translated (codex_chat.rs).
            let chat = turn.chat.expect("guarded by is_some above");
            codex_chat::serve_codex_translated(stream, turn, payload, chat)
        }
        ModelProvider::Codex if unified.codex_available => {
            // #3278: propagate pre-commit Codex failure status and honor
            // `probe` so unified failover can advance to the next rung on
            // pre-commit 429/5xx/exhausted failures.
            serve_messages(
                stream,
                ServeMessagesRequest {
                    config,
                    shutdown: turn.shutdown,
                    conversations: turn.conversations,
                    body: payload,
                    streaming: turn.streaming,
                    conversation_key: turn.conversation_key,
                    unified_route: Some(turn.selected_route),
                    log: turn.log,
                    cache_health: turn.cache_health,
                    redaction: turn.redaction,
                    probe,
                },
            )
        }
        // Only a registry provider whose key this launch lacks, or Codex
        // without credentials, reaches here. Defense in depth: such routes
        // are omitted from discovery, but a stale picker must not reach any
        // paid model.
        ModelProvider::DeepSeek
        | ModelProvider::Kimi
        | ModelProvider::OpenRouter
        | ModelProvider::Codex => {
            let body = serde_json::json!({
                "type": "error",
                "error": {
                    "type": "invalid_request_error",
                    "message": "the selected provider is not configured; run `clud auth status`",
                }
            })
            .to_string();
            let _ = write_response(stream, 400, "application/json", body.as_bytes(), false);
            ProxyOutcome::local(400)
        }
    }
}

/// One sanitized line per transition. Names the route, the reason, and the
/// rung taken -- never a credential, prompt, or response body.
fn warn_route_exhausted(
    status_usage: &SharedStatusUsage,
    route: ConversationRoute,
    verdict: RouteVerdict,
    state: Option<RouteState>,
    taken: Option<&FailoverRung>,
) {
    let clock = match state {
        Some(RouteState::Cooling { remaining, .. }) => {
            format!(" (retry in {}s)", remaining.as_secs())
        }
        _ => String::new(),
    };
    match taken {
        Some(rung) => {
            let toast_text = format!(
                "route {} {}{} -> {}",
                route.as_str(),
                verdict.reason(),
                clock,
                rung.label(),
            );
            let fallback = format!(
                "[clud] route: {} {}{} -> continuing on {}",
                route.as_str(),
                verdict.reason(),
                clock,
                rung.label(),
            );
            emit_bridge_notice(
                Some(status_usage),
                "codex_route_failover",
                &toast_text,
                crate::toast::Severity::Warn,
                Some(Duration::from_secs(15)),
                &fallback,
            );
        }
        None => {
            let toast_text = format!(
                "route {} {}{}; no fallback available",
                route.as_str(),
                verdict.reason(),
                clock,
            );
            let fallback = format!(
                "[clud] route: {} {}{}; no configured fallback is available",
                route.as_str(),
                verdict.reason(),
                clock,
            );
            emit_bridge_notice(
                Some(status_usage),
                "codex_route_failover",
                &toast_text,
                crate::toast::Severity::Alert,
                Some(Duration::from_secs(20)),
                &fallback,
            );
        }
    }
}

/// Replay the last attempt with probing disabled so the client sees the real
/// upstream response. Only reached once the ladder is spent.
fn finish_without_failover(
    stream: &mut BridgeSocket,
    turn: &UnifiedTurn<'_>,
    payload: &[u8],
    route: ConversationRoute,
) {
    let UnifiedTurn {
        config,
        unified,
        conversations,
        conversation_key,
        headers,
        selected_route,
        shutdown,
        cache_health,
        redaction,
        chat,
        ..
    } = *turn;
    let direct = match route {
        ConversationRoute::DeepSeek => unified.route_for(ModelProvider::DeepSeek),
        ConversationRoute::Kimi => unified.route_for(ModelProvider::Kimi),
        ConversationRoute::OpenRouter => unified.route_for(ModelProvider::OpenRouter),
        ConversationRoute::Claude | ConversationRoute::Codex => None,
    };
    let (base_url, key) = match direct {
        Some(route) => (route.base_url.as_str(), Some(route.api_key.as_str())),
        None => (unified.anthropic_base_url.as_str(), None),
    };
    let provider = match route {
        ConversationRoute::DeepSeek => ModelProvider::DeepSeek,
        ConversationRoute::Kimi => ModelProvider::Kimi,
        ConversationRoute::OpenRouter => ModelProvider::OpenRouter,
        ConversationRoute::Claude | ConversationRoute::Codex => ModelProvider::Claude,
    };
    let routed = unified.routed_body(provider, payload);
    serve_unified_anthropic_proxy(
        stream,
        UnifiedAnthropicProxyRequest {
            config,
            conversations,
            conversation_key,
            route,
            selected_route,
            base_url,
            path: "/v1/messages",
            body: routed.as_deref().unwrap_or(payload),
            headers,
            injected_api_key: key,
            idle_timeout: config.stream_idle_timeout,
            shutdown,
            probe: false,
            cache_health,
            status_usage: &config.status_usage,
            redaction,
            chat,
        },
    );
}

fn ingress_cached_body(
    body: &[u8],
    route: ConversationRoute,
    chat: Option<ChatTranslation<'_>>,
) -> Option<Vec<u8>> {
    if !matches!(
        route,
        ConversationRoute::Claude | ConversationRoute::OpenRouter
    ) || !chat.is_some_and(|chat| {
        matches!(
            chat.dialect,
            ClientDialect::OpenAi | ClientDialect::Responses
        )
    }) {
        return None;
    }
    let mut request = decode_json_object_body(body).ok()?;
    crate::ingress_cache::add_defaults(&mut request);
    serde_json::to_vec(&request).ok()
}

fn unified_catalog_ids(config: &UnifiedGatewayConfig) -> Vec<&'static str> {
    provider_catalog::MODELS
        .iter()
        .filter(|entry| config.provider_available(entry.provider))
        .filter_map(|entry| entry.discovery_id)
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn serve_codex_discovery_messages(
    stream: &mut BridgeSocket,
    config: &BridgeConfig,
    shutdown: &AtomicBool,
    conversations: &ConversationStore,
    body: &[u8],
    streaming: bool,
    conversation_key: &ConversationKey,
    log: Option<&SharedBridgeLog>,
    cache_health: &SharedCacheHealth,
) {
    let mut request = match decode_json_object_body(body) {
        Ok(request) => request,
        Err(_) => {
            let _ = write_bridge_error(stream, 400);
            return;
        }
    };
    let Some(model) = request.get("model").and_then(serde_json::Value::as_str) else {
        let _ = write_bridge_error(stream, 400);
        return;
    };
    let (base, effort) = provider_catalog::split_effort_suffix(model);
    // #1010 item 3: `codex_translate::resolve_selection` trims and treats an
    // empty selection as "unspecified -> serve the default". Testing the raw
    // string here made `{"model":""}` and `{"model":" claude-opus-5"}` take the
    // refusal instead, the first of which rendered as the nonsense
    // `unknown clud Codex model ''`. Same predicate, same answer.
    let base = base.trim();
    // A persisted or continued session can name a Codex row by wire ID or CLI
    // alias instead of its discovery ID, exactly as on the unified route.
    //
    // Two different questions, deliberately two lookups (#1010 item 1):
    // `discovered` is *routing* -- only a Codex row can be served here.
    // `known_to_clud` is *wording* -- whether clud has heard of the ID at all,
    // which includes the Claude tier aliases and OpenRouter rows that the
    // routing lookup excludes. Using the routing chain for both told a user
    // that `opus` does not exist.
    let discovered = provider_catalog::model_by_discovery_id(base)
        .or_else(|| provider_catalog::non_claude_model_by_any_id(base))
        .filter(|entry| entry.provider == ModelProvider::Codex);
    let known_to_clud = provider_catalog::model_by_any_id(base).is_some();
    // #1022: an ID the user pinned at launch is theirs, even when clud's
    // catalog has no row for it.
    //
    // `ModelSpec::parse` deliberately forwards an unknown *full* id
    // (`codex_model.rs`: "`gpt-5.7-whatever` is how a user reaches a model
    // released after this table was written, and refusing it would make the
    // table a gate we would have to keep updating"). #1005 made the table
    // exactly that gate on the request path, so `--model gpt-5.7-nova`
    // launched fine and then 400d on every turn.
    //
    // Matching on the launch selection rather than restoring blanket
    // passthrough is what keeps #1005's fix intact. The two are distinguished
    // by provenance, not by string shape: an ID the *user* typed is honored,
    // while one the *harness* invented -- Claude Code merges the gateway's
    // rows with its own built-in catalog, so `anthropic.*` rows the user never
    // chose do arrive here -- is still refused (#997). No string test can tell
    // those apart, which is why #1005 could not fix one without breaking the
    // other.
    let pinned_at_launch = config
        .default_model
        .as_ref()
        .is_some_and(|spec| spec.model.trim() == base);
    // Claude Code merges this gateway's rows with its own built-in catalog, so
    // IDs the gateway never advertised do arrive here. Only a `claude*` ID is
    // caller-owned -- `codex_translate::resolve_selection` maps those onto the
    // reviewed default. Anything else the bridge cannot resolve is refused
    // here: forwarding it unrewritten would translate an unknown ID to the
    // Codex upstream, which answers with an error about a model the user never
    // knowingly sent there (#997).
    if discovered.is_none()
        && !pinned_at_launch
        && !base.is_empty()
        && !base.to_ascii_lowercase().starts_with("claude")
    {
        let ids = provider_catalog::models_for_provider(ModelProvider::Codex)
            .filter_map(|entry| entry.discovery_id)
            .collect::<Vec<_>>()
            .join(", ");
        // Two different failures land here and they need different answers
        // (#1000): a model clud has never heard of is the caller's to fix,
        // while a model clud does know but this bridge does not serve is a
        // clud-side limit -- saying so stops the user debugging their own
        // model choice.
        let (message, reason) = if known_to_clud {
            (
                format!(
                    "clud knows the model '{base}', but this Codex gateway is not \
                     serving it; available IDs: {ids}"
                ),
                "model_not_served_here",
            )
        } else {
            (
                format!("unknown clud Codex model '{base}'; available IDs: {ids}"),
                "unknown_model",
            )
        };
        // #999: the terminal names the rejected model and the log did not, so a
        // session wedged by a model selection left no evidence behind. The two
        // cases stay as distinguishable here as they are to the user.
        record_model_rejection(log, 400, reason, base);
        let body = serde_json::json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": message,
            }
        })
        .to_string();
        let _ = write_response(stream, 400, "application/json", body.as_bytes(), false);
        return;
    }
    // #1257: the launch's allowlist governs this route too. Claude-prefixed
    // and haiku ids pass through `allowlist_refusal`'s exemptions, so
    // DD-038's substitution and the harness's side-model calls are untouched.
    if refuse_if_outside_allowlist(stream, log, &config.allowed_models, base) {
        return;
    }
    // #1007 / #3585: a built-in Anthropic row picked in `/model` arrives here
    // as a `claude*` id and is served by the launch selection -- silently,
    // until now. The picker cannot be constrained (DD-054), so the remedy is
    // to detect and report: one terminal line per session, and one ambient log
    // event per distinct `(requested, served)` pair per bridge instance. The
    // substitution itself is unchanged; refusing would break the harness's own
    // side-model calls, which share the prefix.
    if is_anthropic_main_model_pick(base) {
        let served = config.default_model.as_ref().map_or_else(
            || crate::codex_translate::default_model_spec().model,
            ModelSpec::display,
        );
        warn_once_on_anthropic_pick(&config.status_usage, base, &served);
        record_model_substitution(log, &config.recorded_model_substitutions, base, &served);
    }
    if let Some(entry) = discovered {
        let target = codex_discovery_wire_model(config, entry, base);
        let wire_model =
            effort.map_or_else(|| target.clone(), |effort| format!("{target}@{effort}"));
        request["model"] = serde_json::Value::String(wire_model);
    }
    let rewritten = serde_json::to_vec(&request).unwrap_or_default();
    serve_messages(
        stream,
        ServeMessagesRequest {
            config,
            shutdown,
            conversations,
            body: &rewritten,
            streaming,
            conversation_key,
            unified_route: None,
            log,
            cache_health,
            redaction: None,
            probe: false,
        },
    );
}

fn codex_discovery_wire_model(
    config: &BridgeConfig,
    entry: provider_catalog::CatalogModel,
    requested: &str,
) -> String {
    crate::codex_runtime::discovery_wire_model(
        entry,
        requested,
        config.selected_model_cli_id.as_deref(),
        config
            .default_model
            .as_ref()
            .map(|spec| spec.model.as_str()),
    )
}

pub(super) struct ServeMessagesRequest<'a> {
    pub(super) config: &'a BridgeConfig,
    pub(super) shutdown: &'a AtomicBool,
    pub(super) conversations: &'a ConversationStore,
    pub(super) body: &'a [u8],
    pub(super) streaming: bool,
    pub(super) conversation_key: &'a ConversationKey,
    pub(super) unified_route: Option<ConversationRoute>,
    pub(super) log: Option<&'a SharedBridgeLog>,
    pub(super) cache_health: &'a SharedCacheHealth,
    pub(super) redaction: Option<&'a SharedSession>,
    pub(super) probe: bool,
}

/// Serve one `POST /v1/messages`.
///
/// The status is chosen only while nothing has been written. Once the writer
/// has emitted a frame the response is committed, so a later failure is
/// reported in-band by the translator's own `error` event (already appended by
/// the pipeline) and the chunked body is simply terminated.
fn serve_messages(stream: &mut BridgeSocket, req: ServeMessagesRequest<'_>) -> ProxyOutcome {
    let ServeMessagesRequest {
        config,
        shutdown,
        conversations,
        body,
        streaming,
        conversation_key,
        unified_route,
        log,
        cache_health,
        redaction,
        probe,
    } = req;
    let redacted = match redact_request(body, redaction) {
        Ok(body) => body,
        Err(_) => {
            let _ = write_bridge_error(stream, 500);
            return ProxyOutcome::local(500);
        }
    };
    // A tool-less side call (session title, summary) arrives under the main
    // session header. It gets a one-request history store and its own cache
    // key, so it neither splices its transcript into the main conversation
    // nor moves the main cache prefix.
    let side_store;
    let side_key;
    let (conversations, conversation_key) = match side_call_key(&redacted, conversation_key) {
        Some(key) => {
            side_store = ConversationStore::new(config.history_limits);
            side_key = key;
            (&side_store, &side_key)
        }
        None => (conversations, conversation_key),
    };
    let trace = RequestTrace::new(
        log,
        if streaming {
            Operation::MessagesStream
        } else {
            Operation::MessagesComplete
        },
    );
    let pipeline = match build_pipeline(config, &trace, conversation_key, redaction) {
        Ok(pipeline) => pipeline,
        Err(error) => {
            let failure = PipelineError::Upstream(error);
            if probe {
                if let Some(verdict) = codex_pre_commit_failover_verdict(&failure) {
                    return ProxyOutcome::Declined(verdict);
                }
            }
            let status = failure.http_status();
            let _ = write_pipeline_error(stream, &failure, &trace, Some(&config.status_usage));
            return ProxyOutcome::local(status);
        }
    };
    if !probe {
        if let Some(outcome) =
            exhausted_cooldown::maybe_short_circuit(stream, config, &pipeline, &trace)
        {
            return outcome;
        }
    }
    let turn = MessagesTurn {
        config,
        shutdown,
        conversations,
        body: &redacted,
        conversation_key,
        unified_route,
        log,
        cache_health,
        pipeline: &pipeline,
        trace: &trace,
        redaction,
        probe,
    };

    if streaming {
        serve_messages_streaming(stream, &turn)
    } else {
        serve_messages_complete(stream, &turn)
    }
}

/// The key for a Claude Code side call, or `None` for a conversation turn.
///
/// Claude Code's main and subagent turns send their tool list; its side calls
/// (session titles, summaries) send `"tools": []` without thinking or context
/// management controls, under the main session
/// header and with no agent id. Such a call is keyed beneath the main conversation by a
/// digest of its system prompt, so repeated side calls of one kind share a
/// stable cache key without touching the main one.
fn side_call_key(body: &[u8], main: &ConversationKey) -> Option<ConversationKey> {
    #[derive(serde::Deserialize)]
    struct SideCallRequest {
        #[serde(default)]
        tools: Option<Vec<serde::de::IgnoredAny>>,
        #[serde(default)]
        thinking: Option<serde::de::IgnoredAny>,
        #[serde(default)]
        context_management: Option<serde::de::IgnoredAny>,
        #[serde(default)]
        system: Option<serde_json::Value>,
    }
    let request: SideCallRequest = serde_json::from_slice(body).ok()?;
    // Captured from Claude Code 2.1.316: the side call sends `"tools": []`,
    // explicitly empty, without main-turn controls. `--tools ""` main turns
    // still send thinking or context management and must keep canonical history.
    let explicitly_tool_less = request.tools.as_ref().is_some_and(Vec::is_empty);
    if !explicitly_tool_less || request.thinking.is_some() || request.context_management.is_some() {
        return None;
    }
    let system = request
        .system
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let digest = kernal_api::hash::Sha256Hasher::digest(system.as_bytes());
    let short: String = digest
        .as_bytes()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Some(ConversationKey {
        id: format!("{}-side-{short}", main.id),
        session_prefix: main.session_prefix.clone(),
    })
}

/// One `POST /v1/messages` turn, once its pipeline is built.
struct MessagesTurn<'a> {
    config: &'a BridgeConfig,
    shutdown: &'a AtomicBool,
    conversations: &'a ConversationStore,
    body: &'a [u8],
    conversation_key: &'a ConversationKey,
    unified_route: Option<ConversationRoute>,
    log: Option<&'a SharedBridgeLog>,
    cache_health: &'a SharedCacheHealth,
    pipeline: &'a Pipeline<ResolvedCredentials>,
    trace: &'a RequestTrace,
    redaction: Option<&'a SharedSession>,
    probe: bool,
}

/// Classify a pre-commit Codex pipeline failure for unified failover probing (#3278).
///
/// Returns `Some(verdict)` only when nothing has been written to the client
/// stream and the failure means this route cannot serve the turn (so a fallback
/// rung should be tried instead).
fn codex_pre_commit_failover_verdict(error: &PipelineError) -> Option<RouteVerdict> {
    match error {
        PipelineError::Upstream(UpstreamError::Status(failure)) => {
            let verdict = RouteVerdict::from_failure(failure);
            if verdict.fails_over() {
                Some(verdict)
            } else if failure.status() == 429 || failure.status() >= 500 {
                // Codex retries already ran inside `UpstreamClient::stream`;
                // an exhausted 429/5xx on a probed turn should move to the
                // fallback rung instead of failing the turn outright (#3278).
                Some(RouteVerdict::ProviderFault)
            } else {
                None
            }
        }
        PipelineError::Upstream(UpstreamError::Transport(_) | UpstreamError::Timeout) => {
            Some(RouteVerdict::ProviderFault)
        }
        PipelineError::Upstream(err @ UpstreamError::Credentials(_)) => {
            match err.credential_error_kind() {
                Some(crate::codex_upstream::CredentialErrorKind::TemporaryRefresh) => {
                    Some(RouteVerdict::ProviderFault)
                }
                _ => Some(RouteVerdict::Unauthenticated),
            }
        }
        PipelineError::Provider(failure) => match failure.kind {
            ProviderKind::BillingError => Some(RouteVerdict::Drained),
            ProviderKind::RateLimitError
            | ProviderKind::OverloadedError
            | ProviderKind::Generic => Some(RouteVerdict::ProviderFault),
            ProviderKind::AuthenticationError => Some(RouteVerdict::Unauthenticated),
            _ => None,
        },
        _ => None,
    }
}

/// Enter the turn's unified route, marking a cache boundary on a switch, and
/// report whether the conversation's cache fuse has tripped. Runs inside the
/// conversation lock.
fn cache_fuse_tripped_on_entry(
    history: &mut crate::codex_history::ConversationHistory,
    turn: &MessagesTurn<'_>,
) -> Result<bool, crate::codex_history::HistoryError> {
    let conversation_id = &turn.conversation_key.id;
    let route_changed = turn
        .unified_route
        .is_some_and(|route| history.enter_route(route));
    sync_cache_boundary(
        turn.cache_health,
        &turn.config.status_usage,
        conversation_id,
        history.boundary_epoch(),
    );
    if route_changed {
        clear_terminal_failure_notice(&turn.config.status_usage);
    }
    let tripped = {
        let health = lock_state(turn.cache_health)
            .map_err(crate::codex_history::HistoryError::Synchronization)?;
        if std::env::var("CLUD_CACHE_HEALTH_FUSE").ok().as_deref() == Some("0") {
            false
        } else {
            health.health(conversation_id) == CacheHealth::FuseTripped
        }
    };
    Ok(tripped)
}

/// Restore translated frames and drain a partial token even on terminal errors.
fn stream_with_redaction(
    turn: &MessagesTurn<'_>,
    writer: &mut EventStreamWriter<'_>,
    history: &mut crate::codex_history::ConversationHistory,
) -> Result<crate::codex_pipeline::StreamSummary, PipelineError> {
    let mut restoring = turn
        .redaction
        .map(|session| crate::secret_redaction::stream::Frames::new(Arc::clone(session)));
    let result = {
        let mut sink = |frame: &str| -> Result<(), UpstreamError> {
            let restored;
            let frame = if let Some(restoring) = &mut restoring {
                restored = restoring
                    .rewrite(frame)
                    .map_err(|_| UpstreamError::Downstream("secret restoration failed"))?;
                &restored
            } else {
                frame
            };
            writer
                .write_frame(frame)
                .map_err(|_| UpstreamError::Downstream("client write failed"))
        };
        turn.pipeline.stream_with_history(
            turn.body,
            &turn.trace.id,
            turn.shutdown,
            &mut sink,
            history,
        )
    };
    if let Some(restoring) = &mut restoring {
        let tail = restoring.finish().map_err(|_| {
            PipelineError::Upstream(UpstreamError::Downstream("secret restoration failed"))
        })?;
        if !tail.is_empty() {
            writer.write_frame(&tail).map_err(|_| {
                PipelineError::Upstream(UpstreamError::Downstream("client write failed"))
            })?;
        }
    }
    result
}

/// The streaming (`"stream": true`) half of `serve_messages`.
fn serve_messages_streaming(stream: &mut BridgeSocket, turn: &MessagesTurn<'_>) -> ProxyOutcome {
    let (config, log, conversation_key) = (turn.config, turn.log, turn.conversation_key);
    let mut writer = EventStreamWriter::new(stream, config);
    let streamed = with_conversation_history(
        turn.conversations,
        turn.cache_health,
        &config.status_usage,
        log,
        &conversation_key.id,
        |history| {
            if cache_fuse_tripped_on_entry(history, turn)? {
                return Ok(None);
            }
            let streamed = stream_with_redaction(turn, &mut writer, history);
            // Synchronize any in-pipeline compaction boundary BEFORE recording
            // usage — and even if the immediate retry errored (#3384, #3396).
            sync_cache_boundary(
                turn.cache_health,
                &config.status_usage,
                &conversation_key.id,
                history.boundary_epoch(),
            );
            if let Ok(summary) = &streamed {
                // Account this turn's usage against the pre-clear epoch first,
                // then clear rejected history so the NEXT turn re-seeding from
                // scratch observes the advanced `boundary_epoch` as `Cold`
                // (#3396). All inside the conversation lock.
                record_cache_usage(
                    turn.cache_health,
                    &config.status_usage,
                    conversation_key,
                    &summary.model,
                    summary.effort,
                    summary.usage,
                    log,
                );
                if summary.history_append_rejected && writer.started() {
                    let _ = writer.finish();
                    summary.clear_history_after_client_commit(history);
                    sync_cache_boundary(
                        turn.cache_health,
                        &config.status_usage,
                        &conversation_key.id,
                        history.boundary_epoch(),
                    );
                }
            }
            Ok(Some(streamed))
        },
    );
    match streamed {
        Ok(Some(Ok(summary))) => {
            report_stream_summary(turn, &summary);
            if !summary.history_append_rejected {
                let _ = writer.finish();
            }
            ProxyOutcome::local(200)
        }
        Ok(Some(Err(error))) => {
            log_continuation_invariant(&error, conversation_key, log);
            exhausted_cooldown::note_failure(turn, &error);
            if writer.started() {
                // Committed: the pipeline has already emitted a sanitized
                // `error` event, so just close the body cleanly.
                log_pipeline_error(&error, turn.trace, true);
                // ...but a drained account still deserves the banner. This
                // is the same failure as the pre-commit case; the only
                // difference is that a frame had already gone out, which
                // changes the status we can send and nothing else.
                warn_once_on_terminal_failure(&error, Some(&config.status_usage));
                let _ = writer.finish();
                ProxyOutcome::local(200)
            } else {
                handle_pre_commit_messages_error(stream, turn, &error)
            }
        }
        Err(error) => ProxyOutcome::local(write_history_error(stream, error, log)),
        Ok(None) => {
            write_cache_fuse_refusal(stream, log, conversation_key);
            ProxyOutcome::local(CACHE_FUSE_REFUSAL_STATUS)
        }
    }
}

/// Log what a completed stream reported: credential rechecks, repaired or
/// recovered outputs, and in-band failures.
fn report_stream_summary(turn: &MessagesTurn<'_>, summary: &crate::codex_pipeline::StreamSummary) {
    exhausted_cooldown::note_stream_summary(turn, summary);
    let log = turn.log;
    if summary.authentication_failure {
        mark_auth_recheck(&turn.config.auth_recheck, turn.pipeline);
    }
    if summary.orphaned_outputs_repaired > 0 {
        log_orphaned_outputs_repaired(log, summary.orphaned_outputs_repaired);
    }
    if summary.pending_outputs_recovered > 0 {
        log_pending_outputs_recovered(
            log,
            turn.conversation_key,
            summary.pending_outputs_recovered,
        );
    }
    if let Some(failure) = summary.in_band_failure.as_ref() {
        log_in_band_failure(
            turn.trace,
            failure,
            request_phase(turn.body),
            summary.request_shape.clone(),
        );
        let error = PipelineError::Provider(ProviderFailure {
            kind: failure.kind,
            message: failure.client_message().into(),
            diagnostic: Some(Box::new(crate::codex_pipeline::InBandDiagnostic {
                failure: failure.clone(),
                request_shape: summary.request_shape.clone(),
            })),
        });
        log_pipeline_error(&error, turn.trace, true);
        warn_once_on_terminal_failure(&error, Some(&turn.config.status_usage));
    }
}

/// The non-streaming half of `serve_messages`: one complete JSON response.
fn serve_messages_complete(stream: &mut BridgeSocket, turn: &MessagesTurn<'_>) -> ProxyOutcome {
    let (config, log, conversation_key) = (turn.config, turn.log, turn.conversation_key);
    match with_conversation_history(
        turn.conversations,
        turn.cache_health,
        &config.status_usage,
        log,
        &conversation_key.id,
        |history| {
            if cache_fuse_tripped_on_entry(history, turn)? {
                return Ok(None);
            }
            let completed = turn.pipeline.complete_with_history(
                turn.body,
                &turn.trace.id,
                turn.shutdown,
                history,
            );
            sync_cache_boundary(
                turn.cache_health,
                &config.status_usage,
                &conversation_key.id,
                history.boundary_epoch(),
            );
            let completed = completed.and_then(|completion| {
                if completion.pending_outputs_recovered > 0 {
                    log_pending_outputs_recovered(
                        log,
                        conversation_key,
                        completion.pending_outputs_recovered,
                    );
                }
                let rendered = serde_json::to_vec(&completion.message).unwrap_or_default();
                let rendered = if let Some(session) = turn.redaction {
                    restore_response(&rendered, session).map_err(|_| {
                        PipelineError::Upstream(UpstreamError::Downstream(
                            "secret restoration failed",
                        ))
                    })?
                } else {
                    rendered
                };
                let committed =
                    write_response(stream, 200, "application/json", &rendered, false).is_ok();
                // Account this turn's usage against the pre-clear epoch first,
                // then clear rejected history so the NEXT turn re-seeding from
                // scratch observes the advanced `boundary_epoch` as `Cold`
                // (#3396).
                record_cache_usage(
                    turn.cache_health,
                    &config.status_usage,
                    conversation_key,
                    &completion.model,
                    completion.effort,
                    completion.usage,
                    log,
                );
                if committed {
                    completion.clear_history_after_client_commit(history);
                    sync_cache_boundary(
                        turn.cache_health,
                        &config.status_usage,
                        &conversation_key.id,
                        history.boundary_epoch(),
                    );
                }
                Ok(())
            });
            Ok(Some(completed))
        },
    ) {
        Ok(Some(Ok(()))) => {
            exhausted_cooldown::note_success(config);
            ProxyOutcome::local(200)
        }
        Ok(Some(Err(error))) => {
            log_continuation_invariant(&error, conversation_key, log);
            exhausted_cooldown::note_failure(turn, &error);
            handle_pre_commit_messages_error(stream, turn, &error)
        }
        Err(error) => ProxyOutcome::local(write_history_error(stream, error, log)),
        Ok(None) => {
            write_cache_fuse_refusal(stream, log, conversation_key);
            ProxyOutcome::local(CACHE_FUSE_REFUSAL_STATUS)
        }
    }
}

fn handle_pre_commit_messages_error(
    stream: &mut BridgeSocket,
    turn: &MessagesTurn<'_>,
    error: &PipelineError,
) -> ProxyOutcome {
    if let PipelineError::Provider(failure) = error {
        if failure.kind == ProviderKind::AuthenticationError {
            mark_auth_recheck(&turn.config.auth_recheck, turn.pipeline);
        }
        if let Some(diagnostic) = &failure.diagnostic {
            log_in_band_failure(
                turn.trace,
                &diagnostic.failure,
                request_phase(turn.body),
                diagnostic.request_shape.clone(),
            );
        }
    }
    if turn.probe {
        if let Some(verdict) = codex_pre_commit_failover_verdict(error) {
            return ProxyOutcome::Declined(verdict);
        }
    }
    let status = error.http_status();
    let _ = write_pipeline_error(stream, error, turn.trace, Some(&turn.config.status_usage));
    ProxyOutcome::local(status)
}

/// Maximum distinct `(requested, served)` pairs recorded per bridge instance
/// (#3585). Bounds both in-memory tracking and ambient log volume even if a
/// caller cycles through arbitrary model names.
const MAX_RECORDED_MODEL_SUBSTITUTIONS: usize = 32;

/// The forensic half of #1007: which id the harness asked for and which one
/// the bridge served in its place. Ambient, not notable -- the terminal line
/// already carries the user's attention, and a session that keeps working on
/// the substitute should not end with a "problems were recorded" hint.
/// Deduplicated per `(requested, served)` pair per bridge instance (#3585).
fn record_model_substitution(
    log: Option<&SharedBridgeLog>,
    seen: &Mutex<HashSet<(String, String)>>,
    requested: &str,
    served: &str,
) {
    let Some(log) = log else {
        return;
    };
    let requested = requested
        .chars()
        .take(MAX_LOGGED_MODEL_CHARS)
        .collect::<String>();
    let should_record = lock_state(seen).is_ok_and(|mut recorded| {
        if recorded.len() >= MAX_RECORDED_MODEL_SUBSTITUTIONS {
            return false;
        }
        recorded.insert((requested.clone(), served.to_owned()))
    });
    if !should_record {
        return;
    }
    with_log(log, |log| {
        log.record_ambient(serde_json::json!({
            "ts_ms": unix_ms(),
            "event": "model_substituted",
            "requested": requested,
            "served": served,
        }))
    });
}

/// Opt-in diagnostics. The bridge answers the harness with a sanitized error,
/// which is correct but leaves an operator with no way to tell a translation
/// bug from an upstream outage. This prints the classification only -- never an
/// upstream body, which can carry account identifiers.
fn log_pipeline_error(error: &PipelineError, trace: &RequestTrace, committed: bool) {
    let downstream_status = if committed { 200 } else { error.http_status() };
    if let Some(log) = &trace.log {
        let mut outcome = diagnostics::Outcome {
            trace: trace.fields(),
            downstream_status,
            committed,
            upstream_status: None,
            provider_kind: None,
            model_not_found: None,
            reason: None,
        };
        match error {
            PipelineError::Upstream(UpstreamError::Status(failure)) => {
                outcome.upstream_status = Some(failure.status());
                outcome.model_not_found = Some(failure.is_model_not_found());
            }
            PipelineError::Upstream(error) => outcome.reason = diagnostics::reason(error),
            PipelineError::Provider(failure) => {
                outcome.provider_kind = Some(failure.kind);
                outcome.upstream_status = Some(200);
                outcome.model_not_found = failure
                    .diagnostic
                    .as_ref()
                    .map(|d| d.failure.code == Some(crate::codex_sse::ErrorCode::ModelNotFound));
            }
            _ => {}
        }
        let mut event = serde_json::json!(diagnostics::Record {
            ts_ms: unix_ms(),
            kind: pipeline_error_kind(error),
            event: diagnostics::Event::PipelineFailure { outcome },
        });
        if let PipelineError::Upstream(UpstreamError::Status(failure)) = error {
            add_failure_fields(&mut event, failure);
        }
        with_log(log, |log| log.record(event));
    }
    if std::env::var_os("CLUD_CODEX_BRIDGE_DEBUG").is_some_and(|value| value == "1") {
        crate::loop_console::diagnostic!(
            "[clud] codex bridge: {} -> HTTP {}",
            error,
            downstream_status
        );
        // The classification, the correlation ids, and the scrubbed reason.
        // Without this an operator can see *that* a 502 happened but not
        // whether it came from the edge, the provider, or clud itself (#764).
        if let Some(diagnostic) = error.upstream_diagnostic() {
            crate::loop_console::diagnostic!("[clud] codex bridge: upstream {diagnostic}");
        }
    }
}

fn log_continuation_invariant(
    error: &PipelineError,
    conversation_key: &ConversationKey,
    log: Option<&SharedBridgeLog>,
) {
    let PipelineError::ContinuationInvariant(failure) = error else {
        return;
    };
    let event = serde_json::json!({
        "ts_ms": unix_ms(),
        "event": "continuation_invariant_failure",
        "downstream_status": 400,
        "conversation_scope": conversation_key.scope(),
        "input_count": failure.input_count,
        // Sorted by label, the order this log line has always had.
        "input_kinds": failure
            .input_kinds
            .iter()
            .map(|(kind, count)| (kind.label(), count))
            .collect::<std::collections::BTreeMap<_, _>>(),
        "function_call_count": failure.function_call_count,
        "function_call_output_count": failure.function_call_output_count,
        "unmatched_call_count": failure.unmatched_call_count,
        "source": failure.source,
    });
    if let Some(log) = log {
        with_log(log, |log| log.record(event.clone()));
    }
    if std::env::var_os("CLUD_CODEX_BRIDGE_DEBUG").is_some_and(|value| value == "1") {
        crate::loop_console::diagnostic!("[clud] codex bridge: {event}");
    }
}

/// Record that a turn rewrote orphaned tool results to keep the Responses
/// API from rejecting it outright. Counts only — no call ids, no outputs.
///
/// Worth logging because the untreated form of this is a *permanent* 400
/// that wedges a session until the process restarts, and the bridge log is
/// what identified it.
fn log_orphaned_outputs_repaired(log: Option<&SharedBridgeLog>, repaired: usize) {
    let event = serde_json::json!({
        "ts_ms": unix_ms(),
        "event": "orphaned_outputs_repaired",
        "repaired_count": repaired,
        "reason": "history_compaction_elided_the_originating_call",
    });
    if let Some(log) = log {
        with_log(log, |log| log.record(event.clone()));
    }
    if std::env::var_os("CLUD_CODEX_BRIDGE_DEBUG").is_some_and(|value| value == "1") {
        crate::loop_console::diagnostic!("[clud] codex bridge: {event}");
    }
}

/// Record that canonical continuation assembly found real, previously omitted
/// tool outputs in Claude's full replay. Counts and scope only: the identifiers
/// and output payloads remain request-local.
fn log_pending_outputs_recovered(
    log: Option<&SharedBridgeLog>,
    conversation_key: &ConversationKey,
    recovered: usize,
) {
    let event = serde_json::json!({
        "ts_ms": unix_ms(),
        "event": "pending_outputs_recovered",
        "conversation_scope": conversation_key.scope(),
        "recovered_count": recovered,
    });
    if let Some(log) = log {
        with_log(log, |log| log.record(event.clone()));
    }
    if std::env::var_os("CLUD_CODEX_BRIDGE_DEBUG").is_some_and(|value| value == "1") {
        crate::loop_console::diagnostic!("[clud] codex bridge: {event}");
    }
}

fn log_in_band_failure(
    trace: &RequestTrace,
    failure: &InBandFailure,
    phase: diagnostics::Phase,
    request_shape: crate::codex_pipeline::RequestShape,
) {
    let event = serde_json::json!(diagnostics::Event::InBandUpstreamFailure {
        ts_ms: unix_ms(),
        upstream_status: 200,
        bridge_request_id: trace.id.clone(),
        category: failure.category,
        code: failure.code,
        request_id: failure.request_id.clone(),
        phase,
        request_shape,
    });
    if let Some(log) = &trace.log {
        with_log(log, |log| log.record(event.clone()));
    }
    if std::env::var_os("CLUD_CODEX_BRIDGE_DEBUG").is_some_and(|value| value == "1") {
        crate::loop_console::diagnostic!("[clud] codex bridge: {}", event);
    }
}

fn request_phase(body: &[u8]) -> diagnostics::Phase {
    use diagnostics::Phase;
    #[derive(serde::Deserialize)]
    struct Request {
        messages: Vec<Message>,
    }
    #[derive(serde::Deserialize)]
    struct Message {
        role: Role,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Role {
        Assistant,
        #[serde(other)]
        Other,
    }
    match serde_json::from_slice::<Request>(body) {
        Ok(request)
            if request
                .messages
                .iter()
                .any(|m| matches!(m.role, Role::Assistant)) =>
        {
            Phase::Continuation
        }
        Ok(_) => Phase::Initial,
        Err(_) => Phase::Unknown,
    }
}

fn write_history_error(
    stream: &mut BridgeSocket,
    error: crate::codex_history::HistoryError,
    log: Option<&SharedBridgeLog>,
) -> u16 {
    if matches!(
        error,
        crate::codex_history::HistoryError::Synchronization(_)
    ) {
        let _ = write_bridge_error(stream, 503);
        return 503;
    }
    let failure = PipelineError::Translate(crate::codex_translate::TranslateError::Invalid(
        error.to_string(),
    ));
    let status = failure.http_status();
    let _ = write_pipeline_error(
        stream,
        &failure,
        &RequestTrace::new(log, Operation::History),
        None,
    );
    status
}

fn write_pipeline_error(
    stream: &mut BridgeSocket,
    error: &PipelineError,
    trace: &RequestTrace,
    status_usage: Option<&SharedStatusUsage>,
) -> io::Result<()> {
    log_pipeline_error(error, trace, false);
    warn_once_on_terminal_failure(error, status_usage);
    let status = error.http_status();
    let body = serde_json::json!({
        "type": "error",
        "error": {
            "type": error_type_for(error),
            "message": error.client_message(),
        },
    });
    write_response_with(
        stream,
        status,
        "application/json",
        body.to_string().as_bytes(),
        false,
        &pipeline_error_headers(error),
    )
}

/// The Anthropic error type, derived from the *classification* where one
/// exists and only falling back to the status otherwise.
///
/// Re-deriving it from the number alone is what kept `billing_error` from ever
/// reaching the client: a drained account and an ordinary throttle are both
/// 429, and the status has already lost the distinction the pipeline computed.
fn error_type_for(error: &PipelineError) -> &'static str {
    if let PipelineError::Provider(failure) = error {
        return match failure.kind {
            ProviderKind::BillingError => "billing_error",
            ProviderKind::RateLimitError => "rate_limit_error",
            ProviderKind::InvalidRequestError => "invalid_request_error",
            ProviderKind::OverloadedError => "overloaded_error",
            // Keep `api_error` with HTTP 502 on pre-output upstream auth
            // failures so the caller's bridge bearer is not blamed for dead
            // upstream credentials (see `hardening_stream_outcomes` and
            // `PipelineError::http_status`).
            ProviderKind::AuthenticationError | ProviderKind::Generic => "api_error",
        };
    }
    match error.failure_class() {
        Some(FailureClass::Exhausted) => "billing_error",
        _ => anthropic_error_type(error.http_status()),
    }
}

/// Additional response headers for pipeline errors:
/// - `x-should-retry: false` on generic upstream 404s (mapped to 502),
///   terminal account/credential failures, and permanent client-request
///   rejections (such as `cyber_policy` or invalid request/model 4xx) so SDK
///   clients do not enter retry storms against deterministically rejected
///   requests or expired credentials.
/// - `Retry-After`, echoed to the client on a throttle or an exhaustion.
fn pipeline_error_headers(error: &PipelineError) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    // Preserve the permanent 404 retry policy despite the downstream 502, and
    // tell SDK clients not to retry terminal account/credential failures or
    // permanent client-request rejections.
    if error.is_generic_upstream_404()
        || error.is_terminal_account_failure()
        || error.is_context_length_exceeded()
        || is_non_retryable_client_request_error(error)
    {
        headers.push(("x-should-retry".to_string(), "false".to_string()));
    }
    if let Some(seconds) = error.retry_after_seconds() {
        headers.push(("Retry-After".to_string(), seconds.to_string()));
    }
    headers
}

fn is_non_retryable_client_request_error(error: &PipelineError) -> bool {
    match error {
        PipelineError::Provider(failure) => failure.kind == ProviderKind::InvalidRequestError,
        PipelineError::Translate(_) | PipelineError::ContinuationInvariant(_) => true,
        PipelineError::Upstream(UpstreamError::Status(failure)) => {
            matches!(failure.status(), 400 | 403 | 404 | 413 | 422)
                && failure.class() != FailureClass::Transient
        }
        PipelineError::Compaction(_) | PipelineError::Upstream(_) => false,
    }
}

#[track_caller]
fn lock_log(log: &SharedBridgeLog) -> Result<MutexGuard<'_, BridgeLog>, WaitError> {
    log.lock_for(Deadline::after(LOG_LOCK_BUDGET), LOG_HOLD_BUDGET)
}

#[track_caller]
fn with_log(log: &SharedBridgeLog, record: impl FnOnce(&mut BridgeLog)) {
    if let Ok(mut log) = lock_log(log) {
        record(&mut log);
    }
}

fn classify_rejection_method(method: &str) -> &'static str {
    match method {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        "OPTIONS" => "OPTIONS",
        _ => "OTHER",
    }
}

fn classify_rejection_route(path: &str) -> &'static str {
    match request_route_path(path) {
        "/api/hello" => "hello",
        "/healthz" => "healthz",
        "/v1/messages" => "messages",
        "/v1/messages/count_tokens" => "count_tokens",
        "/v1/models" => "models",
        route if route.starts_with(MODELS_DETAIL_PREFIX) => "models",
        "/_clud/context/compact" | "/_clud/context/clear" | "/_clud/context/compact-finished" => {
            "context_control"
        }
        "/_clud/route/status" | "/_clud/route/clear" => "route_control",
        "/v1/chat/completions" => "chat_completions",
        "/v1/responses" => "responses",
        "/v1/responses/compact" => "responses_compact",
        "/v1/completions" => "completions",
        "/v1beta/models" => "gemini_models",
        route if route.starts_with(GEMINI_ROUTE_PREFIX) => "gemini",
        "/v1/images/generations" | "/v1/images/edits" => "images",
        "/v1/alpha/search" | "/backend-api/codex/alpha/search" => "alpha_search",
        _ => "other",
    }
}

fn record_rejection(log: Option<&SharedBridgeLog>, status: u16, reason: &'static str) {
    record_rejection_with_route(log, status, reason, None);
}

fn record_request_rejection(
    log: Option<&SharedBridgeLog>,
    status: u16,
    reason: &'static str,
    parsed: &ParsedRequest,
) {
    record_rejection_with_route(
        log,
        status,
        reason,
        Some((
            classify_rejection_method(&parsed.method),
            classify_rejection_route(&parsed.path),
        )),
    );
}

fn record_rejection_with_route(
    log: Option<&SharedBridgeLog>,
    status: u16,
    reason: &'static str,
    classified: Option<(&'static str, &'static str)>,
) {
    if let Some(log) = log {
        with_log(log, |log| {
            let record = match classified {
                Some((method, route)) => serde_json::json!({
                    "ts_ms": unix_ms(),
                    "event": "request_rejected",
                    "downstream_status": status,
                    "reason": reason,
                    "method": method,
                    "route": route,
                }),
                None => serde_json::json!({
                    "ts_ms": unix_ms(),
                    "event": "request_rejected",
                    "downstream_status": status,
                    "reason": reason,
                }),
            };
            log.record(record);
        });
    }
}

/// Record an intentional DD-043 HTTP 404 on `POST /v1/messages/count_tokens`
/// for synthetic provider routes that do not support token counting (#3587).
///
/// Recorded as ambient context rather than a notable rejection so Claude Code's
/// expected fallback to its local token estimator does not trigger the shutdown
/// notable-log hint or promote otherwise healthy sessions to notable retention.
fn record_token_counting_unsupported(log: Option<&SharedBridgeLog>) {
    if let Some(log) = log {
        with_log(log, |log| {
            log.record_ambient(serde_json::json!({
                "ts_ms": unix_ms(),
                "event": "token_counting_unsupported",
                "downstream_status": 404,
            }))
        });
    }
}

/// Record one queued upstream permit wait. Deliberately distinct from
/// `upstream_attempt`: queue time is local scheduling, not a retried provider
/// request. `wait_ms` measures this request's own wait for an upstream permit
/// and contains no client identity, header, token, or request content (#3584,
/// #3585 collapsed the redundant back-to-back `admission_queued` event into
/// this single record).
fn record_admission_acquired(log: Option<&SharedBridgeLog>, wait: Duration) {
    if let Some(log) = log {
        with_log(log, |log| {
            log.record_ambient(serde_json::json!({
                "ts_ms": unix_ms(),
                "event": "admission_acquired",
                "wait_ms": wait.as_millis() as u64,
            }))
        });
    }
}

/// Longest model ID persisted. The field comes from a request body capped only
/// at `DEFAULT_MAX_BODY_BYTES`, and a single ~1 MiB value would exhaust the
/// log's budget and silence every failure after it -- the incident the log
/// exists for. No real ID is close to this.
const MAX_LOGGED_MODEL_CHARS: usize = 128;

/// A rejection whose cause is the model the caller asked for, recorded with
/// that ID (#999). `reason` alone cannot say *which* selection wedged the
/// session, and the model ID is the one request-body field worth persisting.
fn record_model_rejection(
    log: Option<&SharedBridgeLog>,
    status: u16,
    reason: &'static str,
    model: &str,
) {
    if let Some(log) = log {
        let model = model
            .chars()
            .take(MAX_LOGGED_MODEL_CHARS)
            .collect::<String>();
        with_log(log, |log| {
            log.record(serde_json::json!({
                "ts_ms": unix_ms(),
                "event": "request_rejected",
                "downstream_status": status,
                "reason": reason,
                "model": model,
            }))
        });
    }
}

/// Why `model` may not be served on a pinned launch (#1257), or `None` when
/// it may. An empty allowlist means unconstrained -- byte-for-byte the
/// pre-#1257 behavior.
///
/// Two exemptions, both because the id that reaches an upstream is never
/// billed outside the pin (DD-077):
/// - a `haiku`-named id is the harness's side-model machinery -- the same
///   substring `is_anthropic_main_model_pick` keys on;
/// - a `claude*` id is served *as the launch selection* on the Codex route
///   (DD-038's substitution) and proxied on the caller's own Claude
///   credential on the unified route. Neither touches the pinned provider's
///   key, and refusing would break the harness's own side-model calls, which
///   share the prefix (#1007).
fn allowlist_refusal(allowed: &[String], model: &str) -> Option<String> {
    if allowed.is_empty() {
        return None;
    }
    let lower = model.trim().to_ascii_lowercase();
    if lower.contains("haiku") || lower.starts_with("claude") {
        return None;
    }
    if provider_catalog::model_allowlist_allows(allowed, model) {
        return None;
    }
    Some(provider_catalog::model_allowlist_refusal(allowed, model))
}

/// Write the 400 every pinned route answers with (#1257): an
/// `invalid_request_error` whose message names the allowlist, recorded like
/// every other model rejection so a wedged session still leaves evidence.
/// Returns `true` when a response was written and the caller must return.
fn refuse_if_outside_allowlist(
    stream: &mut BridgeSocket,
    log: Option<&SharedBridgeLog>,
    allowed: &[String],
    model: &str,
) -> bool {
    let Some(message) = allowlist_refusal(allowed, model) else {
        return false;
    };
    record_model_rejection(log, 400, "model_not_allowed", model);
    let body = serde_json::json!({
        "type": "error",
        "error": {
            "type": "invalid_request_error",
            "message": message,
        }
    })
    .to_string();
    let _ = write_response(stream, 400, "application/json", body.as_bytes(), false);
    true
}

/// The model IDs a `GET /v1/models` advertised (#999).
///
/// Not a failure, so it widens the log's contract deliberately: when a model
/// selection wedges a session this is often the only surviving evidence of
/// what the bridge offered, and a refusal is only readable against it. Recorded
/// as ambient context so it does not, on its own, claim an operator's attention
/// through the shutdown hint.
fn record_catalog_advertised(log: Option<&SharedBridgeLog>, model_ids: &[&str]) {
    if let Some(log) = log {
        with_log(log, |log| {
            log.record_ambient(serde_json::json!({
                "ts_ms": unix_ms(),
                "event": "catalog_advertised",
                "model_ids": model_ids,
            }))
        });
    }
}

fn record_retry(
    trace: &RequestTrace,
    endpoint: crate::codex_upstream::UpstreamEndpoint,
    error: &UpstreamError,
    attempt: u32,
    budget: u32,
    backoff: Option<Duration>,
) {
    let Some(log) = &trace.log else {
        return;
    };
    let mut fields = trace.fields();
    if endpoint == crate::codex_upstream::UpstreamEndpoint::ResponsesCompact {
        fields.attempt = attempt;
    }
    let mut event = serde_json::json!(diagnostics::Record {
        ts_ms: unix_ms(),
        kind: upstream_error_kind(error),
        event: diagnostics::Event::UpstreamAttempt {
            trace: fields,
            upstream_endpoint: endpoint,
            reason: diagnostics::reason(error),
            budget,
            decision: if backoff.is_some() {
                diagnostics::Decision::Retry
            } else {
                diagnostics::Decision::Stop
            },
            backoff_ms: backoff.map(|value| value.as_millis() as u64),
        },
    });
    if let UpstreamError::Status(failure) = error {
        add_failure_fields(&mut event, failure);
    }
    with_log(log, |log| log.record(event));
}

fn record_compact_recovery_failed(
    trace: &RequestTrace,
    conversation_scope: crate::codex_history::ConversationScope,
    error: &PipelineError,
) {
    let Some(log) = &trace.log else {
        return;
    };
    let reason = match error {
        PipelineError::Upstream(upstream) => diagnostics::reason(upstream),
        _ => None,
    };
    let mut event = serde_json::json!(diagnostics::Record {
        ts_ms: unix_ms(),
        kind: pipeline_error_kind(error),
        event: diagnostics::Event::CompactRecoveryFailed {
            trace: trace.fields(),
            conversation_scope: conversation_scope.to_string(),
            reason,
        },
    });
    if let PipelineError::Upstream(UpstreamError::Status(failure)) = error {
        add_failure_fields(&mut event, failure);
    }
    with_log(log, |log| log.record(event));
}

fn record_context_recovery(
    trace: &RequestTrace,
    conversation_scope: crate::codex_history::ConversationScope,
    report: crate::codex_pipeline::ContextRecoveryReport,
) {
    let Some(log) = &trace.log else {
        return;
    };
    let event = serde_json::json!(diagnostics::Record {
        ts_ms: unix_ms(),
        kind: diagnostics::RecordKind::ContextRecovery,
        event: diagnostics::Event::ContextRecovery {
            trace: trace.fields(),
            conversation_scope: conversation_scope.to_string(),
            report,
        },
    });
    with_log(log, |log| log.record(event));
}

fn add_failure_fields(event: &mut serde_json::Value, failure: &UpstreamFailure) {
    let Some(fields) = event.as_object_mut() else {
        return;
    };
    fields.insert("upstream_status".into(), failure.status().into());
    fields.insert(
        "class".into(),
        format!("{:?}", failure.class()).to_ascii_lowercase().into(),
    );
    fields.insert("cf_ray".into(), failure.cf_ray().into());
    fields.insert("x_request_id".into(), failure.request_id().into());
    fields.insert(
        "retry_after_ms".into(),
        failure
            .retry_after()
            .map(|value| value.as_millis() as u64)
            .into(),
    );
    fields.insert(
        "resets_in_ms".into(),
        failure
            .resets_in()
            .map(|value| value.as_millis() as u64)
            .into(),
    );
    fields.insert("detail".into(), failure.detail().into());
}

fn upstream_error_kind(error: &UpstreamError) -> diagnostics::RecordKind {
    match error {
        UpstreamError::Credentials(_) => diagnostics::RecordKind::Credentials,
        UpstreamError::Transport(_) => diagnostics::RecordKind::Transport,
        UpstreamError::CompactMalformed => diagnostics::RecordKind::CompactMalformed,
        UpstreamError::Status(_) => diagnostics::RecordKind::Status,
        UpstreamError::Timeout => diagnostics::RecordKind::Timeout,
        UpstreamError::TooLarge => diagnostics::RecordKind::TooLarge,
        UpstreamError::Cancelled => diagnostics::RecordKind::Cancelled,
        UpstreamError::Downstream(_) => diagnostics::RecordKind::Downstream,
    }
}

fn pipeline_error_kind(error: &PipelineError) -> diagnostics::RecordKind {
    match error {
        PipelineError::Translate(_) => diagnostics::RecordKind::Translate,
        PipelineError::Compaction(_) => diagnostics::RecordKind::Compaction,
        PipelineError::ContinuationInvariant(_) => diagnostics::RecordKind::ContinuationInvariant,
        PipelineError::Provider(_) => diagnostics::RecordKind::ProviderInBand,
        PipelineError::Upstream(error) => upstream_error_kind(error),
    }
}

fn default_bridge_log_path() -> Option<std::path::PathBuf> {
    let state_dir = crate::daemon::default_state_dir().ok()?;
    Some(crate::bridge_log::session_bridge_log_path(
        &state_dir,
        std::process::id(),
        crate::process_identity::self_start_time(),
    ))
}

fn anthropic_error_type(status: u16) -> &'static str {
    match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        422 => "invalid_request_error",
        429 => "rate_limit_error",
        // #764 stopped folding these into 502; they need types of their own.
        499 => "request_cancelled",
        504 => "timeout_error",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

/// Per-response identifier. Anthropic clients treat this as opaque; it only has
/// to be unique enough to correlate one turn.
fn new_message_id() -> String {
    let mut bytes = [0_u8; 12];
    if kernal_api::random::SecureRandom::fill(&mut bytes).is_err() {
        return "msg_clud_bridge".to_string();
    }
    format!(
        "msg_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

pub(crate) struct ParsedRequest {
    pub(crate) method: String,
    pub(crate) path: String,
    headers: Vec<(String, String)>,
    authorization: Option<String>,
    session_id: Option<String>,
    agent_id: Option<String>,
    pub(crate) content_length: usize,
    pub(crate) body_prefix: Vec<u8>,
}

impl ParsedRequest {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers
            .iter()
            .filter(move |(candidate, _)| candidate.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

pub(crate) fn read_headers(
    stream: &mut TcpStream,
    limit: usize,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<ParsedRequest, u16> {
    let mut socket = BridgeSocket::new(
        stream.try_clone().map_err(|_| 400_u16)?,
        DEFAULT_HEADER_TIMEOUT,
    );
    read_bridge_headers(&mut socket, limit, deadline, shutdown)
}

fn read_bridge_headers(
    stream: &mut BridgeSocket,
    limit: usize,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<ParsedRequest, u16> {
    let mut buffer = Vec::with_capacity(limit.min(4096));
    let header_end = loop {
        if let Some(index) = find_header_end(&buffer) {
            if index + 4 > limit {
                return Err(431);
            }
            break index + 4;
        }
        if buffer.len() >= limit {
            return Err(431);
        }
        set_remaining_read_timeout(stream, deadline, shutdown)?;
        let mut chunk = [0_u8; 1024];
        match stream.read(&mut chunk) {
            Ok(0) => return Err(400),
            Ok(count) => buffer.extend_from_slice(&chunk[..count]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                match read_expired(deadline, shutdown) {
                    Some(status) => return Err(status),
                    None => continue,
                }
            }
            Err(_) => return Err(400),
        }
    };

    let header_text = std::str::from_utf8(&buffer[..header_end - 4]).map_err(|_| 400_u16)?;
    let mut lines = header_text.split("\r\n");
    let mut request_line = lines.next().ok_or(400_u16)?.split_whitespace();
    let method = request_line.next().ok_or(400_u16)?.to_string();
    let path = request_line.next().ok_or(400_u16)?.to_string();
    if request_line.next().ok_or(400_u16)? != "HTTP/1.1" || request_line.next().is_some() {
        return Err(400);
    }
    let mut headers = Vec::new();
    let mut authorization = None;
    let mut session_id = None;
    let mut agent_id = None;
    let mut content_length = 0_usize;
    for line in lines {
        let (name, value) = line.split_once(':').ok_or(400_u16)?;
        let value = value.trim();
        if value.contains(['\r', '\n']) {
            return Err(400);
        }
        headers.push((name.to_string(), value.to_string()));
        if name.eq_ignore_ascii_case("authorization") {
            authorization = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("x-claude-code-session-id") {
            session_id = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("x-claude-code-agent-id") {
            agent_id = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("x-claude-code-parent-agent-id") {
            // The parent is provenance, not the child's history identity.
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse().map_err(|_| 400_u16)?;
        }
    }
    Ok(ParsedRequest {
        method,
        path,
        headers,
        authorization,
        session_id,
        agent_id,
        content_length,
        body_prefix: buffer[header_end..].to_vec(),
    })
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

pub(crate) fn read_body(
    stream: &mut TcpStream,
    prefix: Vec<u8>,
    content_length: usize,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<Vec<u8>, u16> {
    let mut socket = BridgeSocket::new(
        stream.try_clone().map_err(|_| 400_u16)?,
        DEFAULT_HEADER_TIMEOUT,
    );
    read_bridge_body(&mut socket, prefix, content_length, deadline, shutdown)
}

fn read_bridge_body(
    stream: &mut BridgeSocket,
    mut body: Vec<u8>,
    content_length: usize,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<Vec<u8>, u16> {
    body.truncate(content_length);
    while body.len() < content_length {
        set_remaining_read_timeout(stream, deadline, shutdown)?;
        let remaining = content_length - body.len();
        let mut chunk = [0_u8; 4096];
        match stream.read(&mut chunk[..remaining.min(4096)]) {
            Ok(0) => return Err(400),
            Ok(count) => body.extend_from_slice(&chunk[..count]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                match read_expired(deadline, shutdown) {
                    Some(status) => return Err(status),
                    None => continue,
                }
            }
            Err(_) => return Err(400),
        }
    }
    Ok(body)
}

/// Arm the next read. The timeout is the smaller of the remaining phase budget
/// and [`READ_POLL`], so a caller that sees a timeout must consult the deadline
/// itself before deciding the peer is late — see [`read_expired`].
fn set_remaining_read_timeout(
    stream: &mut BridgeSocket,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<(), u16> {
    if shutdown.load(Ordering::Acquire) {
        return Err(ABANDON);
    }
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or(408_u16)?;
    stream.set_read_deadline(Deadline::after(remaining.min(READ_POLL)));
    Ok(())
}

/// Classify a read timeout: a real deadline breach is 408, a poll-interval
/// expiry is just "nothing yet, look again".
fn read_expired(deadline: Instant, shutdown: &AtomicBool) -> Option<u16> {
    if shutdown.load(Ordering::Acquire) {
        return Some(ABANDON);
    }
    (Instant::now() >= deadline).then_some(408)
}

pub(crate) fn write_error(stream: &mut TcpStream, status: u16) -> io::Result<()> {
    let mut stream = BridgeSocket::new(stream.try_clone()?, DEFAULT_HEADER_TIMEOUT);
    write_bridge_error(&mut stream, status)
}

fn write_bridge_error(stream: &mut BridgeSocket, status: u16) -> io::Result<()> {
    let (error_type, message) = match status {
        400 => ("invalid_request_error", "invalid request"),
        401 => ("authentication_error", "unauthorized"),
        404 => ("not_found_error", "not found"),
        405 => ("invalid_request_error", "method not allowed"),
        408 => ("timeout_error", "request timeout"),
        413 => ("invalid_request_error", "request body too large"),
        429 => ("rate_limit_error", "too many concurrent requests"),
        431 => ("invalid_request_error", "request headers too large"),
        503 => ("api_error", "bridge state temporarily unavailable"),
        // No 502 arm: an upstream failure is written by `write_pipeline_error`,
        // which carries the classified message. This path only serves statuses
        // the connection layer itself chooses.
        _ => ("api_error", "bridge error"),
    };
    let body = format!(r#"{{"error":{{"type":"{error_type}","message":"{message}"}}}}"#);
    write_response(stream, status, "application/json", body.as_bytes(), false)
}

/// Incremental SSE writer.
///
/// `write_response` cannot serve this path: it derives `Content-Length` from a
/// fully materialised body and writes once, so a caller could only ever send a
/// stream that had already finished. Chunked transfer plus a flush per frame is
/// what lets Claude render tokens as they arrive rather than at end-of-turn.
///
/// Headers are deferred until the first frame. That is deliberate: a failure
/// before any output can still choose a status code, and only once a frame is
/// on the wire does the response become committed.
///
/// The write timeout is re-armed per frame, making it an idle timeout: total
/// response duration is unbounded, but a peer that stops reading is still cut
/// off.
struct EventStreamWriter<'a> {
    stream: &'a mut BridgeSocket,
    idle_timeout: Duration,
    started: bool,
    #[cfg(test)]
    frame_hold: Duration,
}

impl<'a> EventStreamWriter<'a> {
    fn new(stream: &'a mut BridgeSocket, config: &BridgeConfig) -> Self {
        let idle_timeout = if config.stream_idle_timeout.is_zero() {
            DEFAULT_STREAM_IDLE_TIMEOUT
        } else {
            config.stream_idle_timeout
        };
        Self {
            stream,
            idle_timeout,
            started: false,
            #[cfg(test)]
            frame_hold: config.frame_hold,
        }
    }

    fn started(&self) -> bool {
        self.started
    }

    fn write_frame(&mut self, frame: &str) -> io::Result<()> {
        // Re-arm per frame so the budget is "silence between frames", not
        // "total time to produce the response".
        self.stream.set_write_budget(self.idle_timeout);
        if !self.started {
            self.stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            )?;
            self.stream.flush()?;
            self.started = true;
        }
        // Chunked framing is CRLF-delimited by specification; an LF-only
        // variant is not merely untidy, clients fail to parse it.
        write!(self.stream, "{:x}\r\n", frame.len())?;
        self.stream.write_all(frame.as_bytes())?;
        self.stream.write_all(b"\r\n")?;
        self.stream.flush()?;
        #[cfg(test)]
        if !self.frame_hold.is_zero() {
            thread::sleep(self.frame_hold);
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        if !self.started {
            return Ok(());
        }
        self.stream.start_write();
        self.stream.write_all(b"0\r\n\r\n")?;
        self.stream.flush()?;
        let _ = self.stream.shutdown(Shutdown::Both);
        Ok(())
    }
}

fn write_response(
    stream: &mut BridgeSocket,
    status: u16,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> io::Result<()> {
    write_response_with(stream, status, content_type, body, head_only, &[])
}

fn write_response_with(
    stream: &mut BridgeSocket,
    status: u16,
    content_type: &str,
    body: &[u8],
    head_only: bool,
    extra_headers: &[(String, String)],
) -> io::Result<()> {
    stream.start_write();
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        499 => "Client Closed Request",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        529 => "Overloaded",
        _ => "Error",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        body.len()
    )?;
    // Header names here are ours, never echoed from upstream, so no folding or
    // injection check is needed beyond that invariant.
    for (name, value) in extra_headers {
        write!(stream, "{name}: {value}\r\n")?;
    }
    write!(stream, "\r\n")?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()?;
    close_after_response(stream);
    Ok(())
}

/// Finish a response without destroying it. A rejection can be written before
/// the request body is read, and closing with bytes unread makes the OS send a
/// reset that can discard the response in flight. Half-close, then drain what
/// the client already sent, bounded so a silent client cannot hold the worker.
fn close_after_response(stream: &mut BridgeSocket) {
    let _ = stream.shutdown(Shutdown::Write);
    stream.set_read_deadline(Deadline::after(RESPONSE_DRAIN_TIMEOUT));
    let mut remaining = RESPONSE_DRAIN_BYTES;
    let mut buffer = [0_u8; 16 * 1024];
    while remaining > 0 {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => remaining = remaining.saturating_sub(read),
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

fn test_upstream_override_from_process() -> Option<String> {
    let integration_enabled =
        std::env::var_os("CLUD_INTEGRATION_TESTS").is_some_and(|value| value == "1");
    let value = std::env::var("CLUD_TEST_CODEX_BRIDGE_UPSTREAM_URL").ok();
    resolve_test_upstream_override(cfg!(debug_assertions), integration_enabled, value)
}

/// The three non-Codex provider-shaped fakes used by the foreground matrix.
/// Codex continues to use `CLUD_TEST_CODEX_BRIDGE_UPSTREAM_URL` because its
/// wire protocol is Responses-shaped and is already independently seamed.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct UnifiedIntegrationUpstreams {
    codex_base_url: String,
    anthropic_base_url: String,
    deepseek_base_url: String,
    openrouter_base_url: String,
    /// Optional, unlike the rest: suites written before Kimi joined the
    /// gateway set only four URLs, and leaving this out just drops Kimi's
    /// route for that launch.
    kimi_base_url: Option<String>,
}

impl UnifiedIntegrationUpstreams {
    pub(crate) fn has_kimi(&self) -> bool {
        self.kimi_base_url.is_some()
    }
}

impl std::fmt::Debug for UnifiedIntegrationUpstreams {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UnifiedIntegrationUpstreams")
            .field("codex_base_url", &"[redacted]")
            .field("anthropic_base_url", &"[redacted]")
            .field("deepseek_base_url", &"[redacted]")
            .field("openrouter_base_url", &"[redacted]")
            .field(
                "kimi_base_url",
                &self.kimi_base_url.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

/// Read an all-or-nothing test-only unified upstream override.  Requiring all
/// three URLs means a stray environment variable cannot partially alter a
/// launch, and the existing debug plus explicit-integration gate makes this
/// unavailable from release builds.
pub(crate) fn unified_integration_upstreams_from_process() -> Option<UnifiedIntegrationUpstreams> {
    let enabled = cfg!(debug_assertions)
        && std::env::var_os("CLUD_INTEGRATION_TESTS").is_some_and(|value| value == "1");
    resolve_unified_integration_upstreams(
        enabled,
        std::env::var("CLUD_TEST_CODEX_BRIDGE_UPSTREAM_URL").ok(),
        std::env::var("CLUD_TEST_UNIFIED_ANTHROPIC_UPSTREAM_URL").ok(),
        std::env::var("CLUD_TEST_UNIFIED_DEEPSEEK_UPSTREAM_URL").ok(),
        std::env::var("CLUD_TEST_UNIFIED_OPENROUTER_UPSTREAM_URL").ok(),
    )
    .map(|mut upstreams| {
        upstreams.kimi_base_url = std::env::var("CLUD_TEST_UNIFIED_KIMI_UPSTREAM_URL")
            .ok()
            .filter(|url| !url.trim().is_empty());
        upstreams
    })
}

fn resolve_unified_integration_upstreams(
    enabled: bool,
    codex_base_url: Option<String>,
    anthropic_base_url: Option<String>,
    deepseek_base_url: Option<String>,
    openrouter_base_url: Option<String>,
) -> Option<UnifiedIntegrationUpstreams> {
    if !enabled {
        return None;
    }
    let usable = |url: Option<String>| url.filter(|url| !url.trim().is_empty());
    Some(UnifiedIntegrationUpstreams {
        codex_base_url: usable(codex_base_url)?,
        anthropic_base_url: usable(anthropic_base_url)?,
        deepseek_base_url: usable(deepseek_base_url)?,
        openrouter_base_url: usable(openrouter_base_url)?,
        kimi_base_url: None,
    })
}

fn resolve_test_upstream_override(
    debug_assertions: bool,
    integration_enabled: bool,
    value: Option<String>,
) -> Option<String> {
    if debug_assertions && integration_enabled {
        value.filter(|url| !url.trim().is_empty())
    } else {
        None
    }
}

mod codex_chat;

#[cfg(test)]
mod tests;
