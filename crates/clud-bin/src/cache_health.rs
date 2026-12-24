//! Bounded, content-free cache-credit health tracking for bridge traffic.
//!
//! This deliberately owns aggregate counts only. It never receives prompts,
//! response text, credentials, or a raw harness session identifier.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

/// Provider-reported token counts for one completed request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenUsage {
    /// Total provider input, including cache reads when the provider reports
    /// that convention.
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
}

/// Cumulative, provider-reported terminal usage for one bounded conversation
/// entry. The tracker owns these values only; callers never provide prompt
/// text, cache keys, credentials, or raw harness session identifiers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsageTotals {
    pub request_count: u64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
}

impl TokenUsage {
    pub fn is_valid(self) -> bool {
        self.cached_input_tokens <= self.input_tokens
    }

    pub fn uncached_input_tokens(self) -> u64 {
        self.input_tokens.saturating_sub(self.cached_input_tokens)
    }
}

/// Public, non-sensitive cache condition for one logical conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheHealth {
    Cold,
    Healthy,
    Degraded,
    FuseTripped,
}

const MAX_CONVERSATIONS: usize = 256;
const LARGE_INPUT_TOKENS: u64 = 50_000;
const MAX_LOW_CACHE_PERCENT: u64 = 10;
/// Two consecutive large low-cache turns are required before reporting
/// `Degraded` so a single transient cache eviction does not claim "repeated
/// large requests" (#3384).
const DEGRADED_LOW_CACHE_TURNS: u8 = 2;
pub const CONSECUTIVE_LOW_CACHE_TURNS: u8 = 3;
/// Provider prompt-cache entries expire after ~5 minutes of inactivity. A turn
/// arriving past this idle window starts a fresh cold window instead of
/// tripping the safety fuse (#3277).
pub const IDLE_RESET_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Rich outcome returned by [`CacheHealthTracker::record_detailed_at`] so the
/// bridge can log first-miss telemetry (`before`, `after`, `low_cache_turns`,
/// `idle_gap_secs`, `boundary_reason`) and enrich user notices without
/// duplicating cache-health state (#3397).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheRecordOutcome {
    pub before: CacheHealth,
    pub after: CacheHealth,
    pub low_cache_turns: u8,
    pub is_large_low_cache_miss: bool,
    pub idle_gap_secs: Option<u64>,
    pub boundary_reason: Option<&'static str>,
    pub totals: UsageTotals,
}

#[derive(Clone, Copy)]
struct Window {
    cold_turn_pending: bool,
    low_cache_turns: u8,
    health: CacheHealth,
    totals: UsageTotals,
    last_recorded: Option<Instant>,
    boundary_epoch: Option<u64>,
    pending_boundary_reason: Option<&'static str>,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            cold_turn_pending: true,
            low_cache_turns: 0,
            health: CacheHealth::Cold,
            totals: UsageTotals::default(),
            last_recorded: None,
            boundary_epoch: None,
            pending_boundary_reason: Some("cold_start"),
        }
    }
}

/// A small LRU-like registry. Keys are already hashed `ConversationKey`s; they
/// are kept solely to associate aggregate counters with a live bridge session.
#[derive(Default)]
pub struct CacheHealthTracker {
    windows: HashMap<String, Window>,
    recency: VecDeque<String>,
}

impl CacheHealthTracker {
    /// Return the cached condition before a request is sent.
    pub fn health(&self, conversation: &str) -> CacheHealth {
        self.windows
            .get(conversation)
            .map_or(CacheHealth::Cold, |window| window.health)
    }

    /// Return cumulative valid terminal usage for this active conversation.
    /// A compact/provider boundary starts a fresh aggregate window; clear
    /// removes it altogether.
    pub fn totals(&self, conversation: &str) -> UsageTotals {
        self.windows
            .get(conversation)
            .map_or_else(UsageTotals::default, |window| window.totals)
    }

    /// Record a terminal provider usage report. Missing or impossible data is
    /// ignored so malformed telemetry cannot trip, reset, or poison a later
    /// valid health window.
    pub fn record(&mut self, conversation: &str, usage: TokenUsage) -> CacheHealth {
        self.record_detailed_at(conversation, usage, Instant::now())
            .after
    }

    /// Record a terminal provider usage report and return transition / miss
    /// metadata for forensic logging and toast enrichment (#3397).
    pub fn record_detailed(&mut self, conversation: &str, usage: TokenUsage) -> CacheRecordOutcome {
        self.record_detailed_at(conversation, usage, Instant::now())
    }

    /// Testable time-injected core of [`Self::record`].
    pub fn record_at(
        &mut self,
        conversation: &str,
        usage: TokenUsage,
        now: Instant,
    ) -> CacheHealth {
        self.record_detailed_at(conversation, usage, now).after
    }

    /// Testable time-injected core of [`Self::record_detailed`] (#3397).
    pub fn record_detailed_at(
        &mut self,
        conversation: &str,
        usage: TokenUsage,
        now: Instant,
    ) -> CacheRecordOutcome {
        if !usage.is_valid() {
            return self.unchanged_outcome(conversation, None);
        }
        self.touch(conversation);
        let window = self.windows.entry(conversation.to_string()).or_default();
        let before = window.health;
        add_usage_totals(&mut window.totals, usage);
        let idle_gap_secs = window
            .last_recorded
            .map(|prev| now.saturating_duration_since(prev).as_secs());
        if usage.input_tokens < LARGE_INPUT_TOKENS {
            return CacheRecordOutcome {
                before,
                after: window.health,
                low_cache_turns: window.low_cache_turns,
                is_large_low_cache_miss: false,
                idle_gap_secs,
                boundary_reason: None,
                totals: window.totals,
            };
        }
        evaluate_large_turn(window, before, usage, now, idle_gap_secs)
    }

    fn unchanged_outcome(
        &self,
        conversation: &str,
        idle_gap_secs: Option<u64>,
    ) -> CacheRecordOutcome {
        let health = self.health(conversation);
        CacheRecordOutcome {
            before: health,
            after: health,
            low_cache_turns: self
                .windows
                .get(conversation)
                .map_or(0, |w| w.low_cache_turns),
            is_large_low_cache_miss: false,
            idle_gap_secs,
            boundary_reason: None,
            totals: self.totals(conversation),
        }
    }

    /// An explicit compaction, clear, or provider boundary starts a new cold
    /// window. It does not inherit a prior miss streak into new history.
    pub fn mark_boundary(&mut self, conversation: &str) {
        self.touch(conversation);
        self.windows.insert(
            conversation.to_string(),
            Window {
                pending_boundary_reason: Some("boundary_reset"),
                ..Window::default()
            },
        );
    }

    /// Synchronize `conversation`'s cache-health window with its
    /// `ConversationHistory::boundary_epoch()` (#3396). Returns `true` when an
    /// observed epoch advance reset an active window to a fresh `Cold` state.
    pub fn sync_boundary_epoch(&mut self, conversation: &str, epoch: u64) -> bool {
        self.touch(conversation);
        let window = self.windows.entry(conversation.to_string()).or_default();
        match window.boundary_epoch {
            Some(previous) if epoch <= previous => false,
            Some(_) => {
                *window = Window {
                    boundary_epoch: Some(epoch),
                    pending_boundary_reason: Some("boundary_epoch"),
                    ..Window::default()
                };
                true
            }
            None => {
                let had_activity = !window.cold_turn_pending || window.health != CacheHealth::Cold;
                if had_activity {
                    *window = Window {
                        boundary_epoch: Some(epoch),
                        pending_boundary_reason: Some("boundary_epoch"),
                        ..Window::default()
                    };
                    true
                } else {
                    window.boundary_epoch = Some(epoch);
                    false
                }
            }
        }
    }

    /// A clear applies to every main/agent conversation below its session
    /// prefix. The prefix is a digest-derived value, never the raw session id.
    pub fn clear_session(&mut self, session_prefix: &str) {
        self.windows
            .retain(|conversation, _| !conversation.starts_with(session_prefix));
        self.recency
            .retain(|conversation| !conversation.starts_with(session_prefix));
    }

    fn touch(&mut self, conversation: &str) {
        self.recency.retain(|existing| existing != conversation);
        self.recency.push_back(conversation.to_string());
        while self.recency.len() > MAX_CONVERSATIONS {
            if let Some(expired) = self.recency.pop_front() {
                self.windows.remove(&expired);
            }
        }
    }
}

fn add_usage_totals(totals: &mut UsageTotals, usage: TokenUsage) {
    totals.request_count = totals.request_count.saturating_add(1);
    totals.input_tokens = totals.input_tokens.saturating_add(usage.input_tokens);
    totals.cached_input_tokens = totals
        .cached_input_tokens
        .saturating_add(usage.cached_input_tokens);
    totals.output_tokens = totals.output_tokens.saturating_add(usage.output_tokens);
}

fn evaluate_large_turn(
    window: &mut Window,
    before: CacheHealth,
    usage: TokenUsage,
    now: Instant,
    idle_gap_secs: Option<u64>,
) -> CacheRecordOutcome {
    // Only large turns warm the large prompt prefix; updating `last_recorded`
    // after the size guard ensures small turns during an idle loop cannot
    // defeat `IDLE_RESET_WINDOW` (#3384).
    if window
        .last_recorded
        .is_some_and(|prev| now.saturating_duration_since(prev) >= IDLE_RESET_WINDOW)
    {
        window.cold_turn_pending = true;
        window.low_cache_turns = 0;
        window.health = CacheHealth::Cold;
        window.pending_boundary_reason = Some("idle_reset");
    }
    window.last_recorded = Some(now);
    if window.cold_turn_pending {
        window.cold_turn_pending = false;
        window.low_cache_turns = 0;
        window.health = CacheHealth::Cold;
        let boundary_reason = window.pending_boundary_reason.take();
        return CacheRecordOutcome {
            before,
            after: window.health,
            low_cache_turns: 0,
            is_large_low_cache_miss: false,
            idle_gap_secs,
            boundary_reason,
            totals: window.totals,
        };
    }
    let low_cache = usage.cached_input_tokens.saturating_mul(100)
        < usage.input_tokens.saturating_mul(MAX_LOW_CACHE_PERCENT);
    if low_cache {
        window.low_cache_turns = window.low_cache_turns.saturating_add(1);
        if window.low_cache_turns >= CONSECUTIVE_LOW_CACHE_TURNS {
            window.health = CacheHealth::FuseTripped;
        } else if window.low_cache_turns >= DEGRADED_LOW_CACHE_TURNS {
            window.health = CacheHealth::Degraded;
        }
    } else {
        window.low_cache_turns = 0;
        window.health = CacheHealth::Healthy;
    }
    CacheRecordOutcome {
        before,
        after: window.health,
        low_cache_turns: window.low_cache_turns,
        is_large_low_cache_miss: low_cache,
        idle_gap_secs,
        boundary_reason: None,
        totals: window.totals,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LARGE: TokenUsage = TokenUsage {
        input_tokens: 100_000,
        cached_input_tokens: 0,
        output_tokens: 1,
    };
    const HEALTHY: TokenUsage = TokenUsage {
        input_tokens: 100_000,
        cached_input_tokens: 95_000,
        output_tokens: 1,
    };

    #[test]
    fn incident_trace_trips_before_a_fourth_large_uncached_replay() {
        let mut tracker = CacheHealthTracker::default();
        assert_eq!(
            tracker.record("session-safe-main", LARGE),
            CacheHealth::Cold
        );
        assert_eq!(
            tracker.record("session-safe-main", LARGE),
            CacheHealth::Cold
        );
        assert_eq!(
            tracker.record("session-safe-main", LARGE),
            CacheHealth::Degraded
        );
        assert_eq!(
            tracker.record("session-safe-main", LARGE),
            CacheHealth::FuseTripped
        );
    }

    #[test]
    fn healthy_and_boundary_cold_turns_do_not_trip() {
        let mut tracker = CacheHealthTracker::default();
        assert_eq!(
            tracker.record("session-safe-main", LARGE),
            CacheHealth::Cold
        );
        assert_eq!(
            tracker.record("session-safe-main", HEALTHY),
            CacheHealth::Healthy
        );
        tracker.mark_boundary("session-safe-main");
        assert_eq!(
            tracker.record("session-safe-main", LARGE),
            CacheHealth::Cold
        );
        assert_eq!(
            tracker.record("session-safe-main", HEALTHY),
            CacheHealth::Healthy
        );
    }

    #[test]
    fn a_boundary_clears_an_armed_fuse_before_the_next_cold_turn() {
        let mut tracker = CacheHealthTracker::default();
        for _ in 0..4 {
            tracker.record("session-safe-main", LARGE);
        }
        assert_eq!(
            tracker.health("session-safe-main"),
            CacheHealth::FuseTripped
        );
        tracker.mark_boundary("session-safe-main");
        assert_eq!(tracker.health("session-safe-main"), CacheHealth::Cold);
        assert_eq!(
            tracker.record("session-safe-main", LARGE),
            CacheHealth::Cold
        );
    }

    #[test]
    fn agents_keep_independent_windows_and_bad_usage_is_inert() {
        let mut tracker = CacheHealthTracker::default();
        for _ in 0..4 {
            tracker.record("session-safe-agent-a", LARGE);
        }
        assert_eq!(
            tracker.health("session-safe-agent-a"),
            CacheHealth::FuseTripped
        );
        assert_eq!(tracker.health("session-safe-agent-b"), CacheHealth::Cold);
        assert_eq!(
            tracker.record(
                "session-safe-agent-b",
                TokenUsage {
                    input_tokens: 1,
                    cached_input_tokens: 2,
                    output_tokens: 0,
                },
            ),
            CacheHealth::Cold
        );
        assert_eq!(
            tracker.record("session-safe-agent-b", HEALTHY),
            CacheHealth::Cold
        );
    }

    #[test]
    fn totals_include_each_valid_terminal_report_but_not_malformed_data() {
        let mut tracker = CacheHealthTracker::default();
        tracker.record("session-safe-main", LARGE);
        tracker.record(
            "session-safe-main",
            TokenUsage {
                input_tokens: 20,
                cached_input_tokens: 10,
                output_tokens: 3,
            },
        );
        tracker.record(
            "session-safe-main",
            TokenUsage {
                input_tokens: 1,
                cached_input_tokens: 2,
                output_tokens: 99,
            },
        );
        assert_eq!(
            tracker.totals("session-safe-main"),
            UsageTotals {
                request_count: 2,
                input_tokens: 100_020,
                cached_input_tokens: 10,
                output_tokens: 4,
            }
        );
        tracker.mark_boundary("session-safe-main");
        assert_eq!(tracker.totals("session-safe-main"), UsageTotals::default());
    }

    #[test]
    fn idle_gap_past_cache_ttl_resets_cold_window_instead_of_tripping_fuse() {
        let mut tracker = CacheHealthTracker::default();
        let t0 = Instant::now();
        assert_eq!(tracker.record_at("sess-idle", LARGE, t0), CacheHealth::Cold);
        assert_eq!(
            tracker.record_at("sess-idle", LARGE, t0 + Duration::from_secs(10)),
            CacheHealth::Cold
        );
        assert_eq!(
            tracker.record_at("sess-idle", LARGE, t0 + Duration::from_secs(20)),
            CacheHealth::Degraded
        );
        // After a >5 minute idle gap, the next large uncached turn is cold
        // again rather than tripping FuseTripped (#3277).
        assert_eq!(
            tracker.record_at(
                "sess-idle",
                LARGE,
                t0 + Duration::from_secs(20) + IDLE_RESET_WINDOW
            ),
            CacheHealth::Cold
        );
    }

    #[test]
    fn single_low_cache_turn_after_healthy_does_not_mark_degraded_3384() {
        let mut tracker = CacheHealthTracker::default();
        let t0 = Instant::now();
        assert_eq!(
            tracker.record_at("sess-single", LARGE, t0),
            CacheHealth::Cold
        );
        assert_eq!(
            tracker.record_at("sess-single", HEALTHY, t0 + Duration::from_secs(10)),
            CacheHealth::Healthy
        );
        // One transient low-cache eviction must not immediately claim
        // "repeated large requests" (#3384).
        assert_eq!(
            tracker.record_at("sess-single", LARGE, t0 + Duration::from_secs(20)),
            CacheHealth::Healthy
        );
        // A second consecutive miss is genuinely repeated -> Degraded.
        assert_eq!(
            tracker.record_at("sess-single", LARGE, t0 + Duration::from_secs(30)),
            CacheHealth::Degraded
        );
        // A third consecutive miss arms the safety fuse unchanged.
        assert_eq!(
            tracker.record_at("sess-single", LARGE, t0 + Duration::from_secs(40)),
            CacheHealth::FuseTripped
        );
    }

    #[test]
    fn small_turns_during_idle_gap_do_not_defeat_idle_reset_window_3384() {
        let mut tracker = CacheHealthTracker::default();
        let t0 = Instant::now();
        let small = TokenUsage {
            input_tokens: 4_000,
            cached_input_tokens: 0,
            output_tokens: 20,
        };
        assert_eq!(tracker.record_at("sess-loop", LARGE, t0), CacheHealth::Cold);
        assert_eq!(
            tracker.record_at("sess-loop", HEALTHY, t0 + Duration::from_secs(10)),
            CacheHealth::Healthy
        );
        // Small turns arrive every 2 minutes during a 10-minute loop without
        // warming the large prompt cache.
        assert_eq!(
            tracker.record_at("sess-loop", small, t0 + Duration::from_secs(130)),
            CacheHealth::Healthy
        );
        assert_eq!(
            tracker.record_at("sess-loop", small, t0 + Duration::from_secs(250)),
            CacheHealth::Healthy
        );
        // 6 minutes after the last large turn (> IDLE_RESET_WINDOW), the large
        // uncached turn starts a fresh Cold window instead of counting as a
        // miss streak (#3384).
        assert_eq!(
            tracker.record_at("sess-loop", LARGE, t0 + Duration::from_secs(370)),
            CacheHealth::Cold
        );
        // Even one follow-up miss after that fresh Cold window does not trip
        // Degraded until a 2nd consecutive miss arrives.
        assert_eq!(
            tracker.record_at("sess-loop", LARGE, t0 + Duration::from_secs(380)),
            CacheHealth::Cold
        );
        assert_eq!(
            tracker.record_at("sess-loop", LARGE, t0 + Duration::from_secs(390)),
            CacheHealth::Degraded
        );
    }

    #[test]
    fn state_machine_idle_subagents_and_compaction_epochs_3396() {
        let mut tracker = CacheHealthTracker::default();
        let t0 = Instant::now();
        let small = TokenUsage {
            input_tokens: 8_000,
            cached_input_tokens: 0,
            output_tokens: 50,
        };
        let main = "session-sm-main";

        // 1. Cold seed + healthy turns on epoch 1, then small turns across >5m idle gap.
        let step = |tracker: &mut CacheHealthTracker, usage, secs| {
            tracker.record_at(main, usage, t0 + Duration::from_secs(secs))
        };
        assert!(!tracker.sync_boundary_epoch(main, 1));
        assert_eq!(step(&mut tracker, LARGE, 0), CacheHealth::Cold);
        assert_eq!(step(&mut tracker, HEALTHY, 10), CacheHealth::Healthy);
        assert_eq!(step(&mut tracker, small, 150), CacheHealth::Healthy);
        assert_eq!(step(&mut tracker, LARGE, 360), CacheHealth::Cold);
        assert_eq!(step(&mut tracker, LARGE, 370), CacheHealth::Cold);
        assert_eq!(step(&mut tracker, LARGE, 380), CacheHealth::Degraded);

        // 2. >=33 subagent burst must not evict or perturb main's tracker window.
        for idx in 0..35 {
            let agent = format!("session-sm-agent-{idx}");
            assert!(!tracker.sync_boundary_epoch(&agent, 100 + idx as u64));
            assert_eq!(
                tracker.record_at(&agent, LARGE, t0 + Duration::from_secs(385)),
                CacheHealth::Cold
            );
        }
        assert_eq!(tracker.health(main), CacheHealth::Degraded);

        // 3. PreCompact (epoch 2) -> summary -> SessionStart(compact) (epoch 3).
        assert!(tracker.sync_boundary_epoch(main, 2));
        assert_eq!(step(&mut tracker, LARGE, 390), CacheHealth::Cold);
        assert!(tracker.sync_boundary_epoch(main, 3));
        assert_eq!(step(&mut tracker, LARGE, 395), CacheHealth::Cold);
        assert_eq!(step(&mut tracker, HEALTHY, 400), CacheHealth::Healthy);
    }

    #[test]
    fn state_machine_append_rejection_route_bounce_and_monotonic_epochs_3396() {
        let mut tracker = CacheHealthTracker::default();
        let t0 = Instant::now();
        let main = "session-sm-main";
        let step = |tracker: &mut CacheHealthTracker, usage, secs| {
            tracker.record_at(main, usage, t0 + Duration::from_secs(secs))
        };

        assert!(!tracker.sync_boundary_epoch(main, 1));
        assert_eq!(step(&mut tracker, LARGE, 0), CacheHealth::Cold);
        assert_eq!(step(&mut tracker, HEALTHY, 5), CacheHealth::Healthy);

        // In-pipeline context_length_exceeded retry failure (epoch 4) starts Cold.
        assert!(tracker.sync_boundary_epoch(main, 4));
        assert_eq!(step(&mut tracker, LARGE, 10), CacheHealth::Cold);
        assert_eq!(step(&mut tracker, HEALTHY, 15), CacheHealth::Healthy);

        // History append rejection clear (epoch 5) resets Healthy -> Cold.
        assert!(tracker.sync_boundary_epoch(main, 5));
        assert_eq!(step(&mut tracker, LARGE, 20), CacheHealth::Cold);

        // Fuse trips on 3 consecutive misses, then route switch (epoch 6) clears and recovers.
        assert_eq!(step(&mut tracker, LARGE, 25), CacheHealth::Cold);
        assert_eq!(step(&mut tracker, LARGE, 30), CacheHealth::Degraded);
        assert_eq!(step(&mut tracker, LARGE, 35), CacheHealth::FuseTripped);
        assert!(tracker.sync_boundary_epoch(main, 6));
        assert_eq!(step(&mut tracker, LARGE, 40), CacheHealth::Cold);
        assert_eq!(step(&mut tracker, HEALTHY, 45), CacheHealth::Healthy);

        // Stale / older epochs are ignored and never regress live health.
        assert!(!tracker.sync_boundary_epoch(main, 3));
        assert!(!tracker.sync_boundary_epoch(main, 6));
        assert_eq!(tracker.health(main), CacheHealth::Healthy);
    }
}
