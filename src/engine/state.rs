//! Per engine runtime state: suspensions and statistics, ported from the
//! error handling in `searx/engines/__init__.py` (`ban_time_on_fail`,
//! `max_ban_time_on_fail` and `suspended_times`).

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::FailureKind;
use crate::settings::{CircuitSettings, Search};

/// Consecutive suspensions of one engine climb this ladder and stop at the
/// last entry: 1 h, 6 h, 24 h, 7 days. The first suspension uses the window
/// from `search.suspended_times` and later steps never go below it. A
/// successful request resets the ladder.
const SUSPENSION_BACKOFF_SECONDS: [u64; 4] = [3_600, 21_600, 86_400, 604_800];

/// Counters kept per engine.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EngineStats {
    pub requests: u64,
    pub results: u64,
    pub errors: u64,
    pub timeouts: u64,
    pub http_errors: u64,
    pub total_time: f64,
}

impl EngineStats {
    /// Average response time in seconds.
    pub fn average_time(&self) -> f64 {
        if self.requests == 0 {
            0.0
        } else {
            self.total_time / self.requests as f64
        }
    }
}

/// Circuit breaker phase of one engine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CircuitState {
    /// Normal operation.
    #[default]
    Closed,
    /// The engine is skipped until the open period is over.
    Open,
    /// The open period is over: one trial is allowed, its outcome decides.
    HalfOpen,
}

impl CircuitState {
    /// Stable label used by `/stats` and the unresponsive-engine reason.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Open => "open",
            Self::HalfOpen => "half-open",
        }
    }
}

/// What the circuit breaker decides for the engine that is about to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitAdmission {
    /// Run the engine; it is part of the normal rotation.
    Allow,
    /// Run the engine as the single half-open trial.
    Trial,
    /// Leave the engine out of this search.
    Skip {
        /// `Open`, or `HalfOpen` while another trial is running.
        state: CircuitState,
        /// Time until the circuit may allow the next trial.
        remaining: Duration,
    },
}

/// Rolling outcome window and transition bookkeeping of one engine.
#[derive(Debug, Clone, Default)]
struct Circuit {
    state: CircuitState,
    /// The last outcomes, oldest first; `true` marks a failure.
    outcomes: VecDeque<bool>,
    /// When an open circuit allows its trial.
    open_until: Option<Instant>,
    /// Deadline of the half-open trial that was handed out.
    trial_until: Option<Instant>,
    /// Consecutive re-openings, the position in the open-period ladder.
    open_streak: u32,
}

impl Circuit {
    fn failures(&self) -> usize {
        self.outcomes.iter().filter(|failed| **failed).count()
    }

    fn failure_ratio(&self) -> f64 {
        if self.outcomes.is_empty() {
            0.0
        } else {
            self.failures() as f64 / self.outcomes.len() as f64
        }
    }

    fn push(&mut self, failed: bool, settings: &CircuitSettings) {
        self.outcomes.push_back(failed);
        while self.outcomes.len() > settings.effective_window() {
            self.outcomes.pop_front();
        }
    }

    fn overtaxed(&self, settings: &CircuitSettings) -> bool {
        self.outcomes.len() >= settings.effective_minimum_samples()
            && self.failures() > 0
            && self.failure_ratio() >= settings.effective_failure_ratio()
    }

    fn open_period(&self, settings: &CircuitSettings) -> Duration {
        let base = settings.effective_open_seconds();
        let ceiling = settings.effective_max_open_seconds();
        let doubled = base.saturating_mul(1u64 << self.open_streak.min(32));
        Duration::from_secs(doubled.min(ceiling))
    }

    fn open(&mut self, settings: &CircuitSettings, now: Instant) {
        self.state = CircuitState::Open;
        self.open_until = Some(now + self.open_period(settings));
        self.trial_until = None;
    }

    fn close(&mut self) {
        self.state = CircuitState::Closed;
        self.open_until = None;
        self.trial_until = None;
        self.open_streak = 0;
        self.outcomes.clear();
    }

    fn record(&mut self, failed: bool, counted: bool, settings: &CircuitSettings, now: Instant) {
        match self.state {
            CircuitState::Open => {}
            CircuitState::HalfOpen => {
                self.trial_until = None;
                if failed {
                    self.open_streak = self.open_streak.saturating_add(1);
                    self.open(settings, now);
                } else {
                    self.close();
                }
            }
            CircuitState::Closed if counted => {
                self.push(failed, settings);
                if self.overtaxed(settings) {
                    self.open_streak = 0;
                    self.open(settings, now);
                }
            }
            CircuitState::Closed => {}
        }
    }

    fn admission(&mut self, settings: &CircuitSettings, now: Instant) -> CircuitAdmission {
        match self.state {
            CircuitState::Closed => CircuitAdmission::Allow,
            CircuitState::Open => match self.open_until {
                Some(until) if until > now => CircuitAdmission::Skip {
                    state: CircuitState::Open,
                    remaining: until - now,
                },
                _ => self.grant_trial(settings, now),
            },
            CircuitState::HalfOpen => match self.trial_until {
                Some(until) if until > now => CircuitAdmission::Skip {
                    state: CircuitState::HalfOpen,
                    remaining: until - now,
                },
                _ => self.grant_trial(settings, now),
            },
        }
    }

    fn grant_trial(&mut self, settings: &CircuitSettings, now: Instant) -> CircuitAdmission {
        self.state = CircuitState::HalfOpen;
        self.trial_until = Some(now + self.open_period(settings));
        CircuitAdmission::Trial
    }

    fn report_state(&self, now: Instant) -> CircuitState {
        match self.state {
            CircuitState::Open if self.open_until.is_none_or(|until| until <= now) => {
                CircuitState::HalfOpen
            }
            state => state,
        }
    }

    fn remaining_open(&self, now: Instant) -> Duration {
        match self.state {
            CircuitState::Open => self
                .open_until
                .map(|until| until.saturating_duration_since(now))
                .unwrap_or_default(),
            _ => Duration::ZERO,
        }
    }
}

/// Hard blocks suspend through `suspended_times`; the circuit judges the
/// softer failures that a suspension does not cover well.
fn feeds_circuit(kind: FailureKind) -> bool {
    !matches!(
        kind,
        FailureKind::AccessDenied | FailureKind::Captcha | FailureKind::TooManyRequests
    )
}

fn observe_circuit(state: &mut EngineState, failed: bool, counted: bool, settings: &Search) {
    if settings.circuit.enabled {
        state
            .circuit
            .record(failed, counted, &settings.circuit, Instant::now());
    }
}

#[derive(Debug, Clone, Default)]
struct EngineState {
    consecutive_failures: u64,
    /// Successful answers that carried no results. An engine that keeps
    /// answering nothing is costing every search its timeout for free.
    empty_streak: u64,
    /// When the engine may rejoin the rotation.
    quiet_until: Option<Instant>,
    suspended_until: Option<Instant>,
    suspension_reason: Option<String>,
    /// Number of consecutive hard-block suspensions, the backoff ladder
    /// position. Reset by a successful request.
    suspension_streak: u64,
    circuit: Circuit,
    stats: EngineStats,
}

/// A read-only view of one engine's state, used by `/stats`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineSnapshot {
    pub engine: String,
    pub stats: EngineStats,
    pub consecutive_failures: u64,
    pub suspended: bool,
    pub suspended_for: f64,
    pub suspension_reason: Option<String>,
    /// Engine is resting due to repeated empty results.
    pub resting: bool,
    /// Remaining rest time in seconds.
    pub resting_for: f64,
    /// Circuit breaker phase (`closed`, `open` or `half_open`).
    pub circuit: CircuitState,
    /// Seconds until a half-open trial is allowed; 0 unless the circuit is open.
    pub circuit_open_for: f64,
    /// Failure share of the rolling window.
    pub circuit_failure_ratio: f64,
    /// Outcomes currently in the rolling window.
    pub circuit_samples: u64,
}

impl EngineSnapshot {
    /// The state of a configured engine that has not run yet.
    pub fn idle(engine: &str) -> Self {
        Self {
            engine: engine.to_string(),
            stats: EngineStats::default(),
            consecutive_failures: 0,
            suspended: false,
            suspended_for: 0.0,
            suspension_reason: None,
            resting: false,
            resting_for: 0.0,
            circuit: CircuitState::Closed,
            circuit_open_for: 0.0,
            circuit_failure_ratio: 0.0,
            circuit_samples: 0,
        }
    }

    /// The state of a configured engine that could not be initialised.
    pub fn unavailable(engine: &str, reason: &str) -> Self {
        Self {
            suspended: true,
            suspension_reason: Some(format!("could not be initialised: {reason}")),
            ..Self::idle(engine)
        }
    }

    /// Circuit phase as a human-readable label (see [`CircuitState::as_str`]).
    pub fn circuit_label(&self) -> &'static str {
        self.circuit.as_str()
    }

    /// Failure share of the rolling window as a percentage, rounded to one
    /// decimal for display.
    pub fn circuit_failure_percent(&self) -> f64 {
        (self.circuit_failure_ratio * 1_000.0).round() / 10.0
    }

    /// Remaining open time rounded up to whole seconds; 0 unless the circuit
    /// is open.
    pub fn circuit_open_seconds(&self) -> u64 {
        self.circuit_open_for.ceil() as u64
    }
}

/// Thread safe map of engine states.
#[derive(Debug, Default)]
pub struct EngineStates {
    states: Mutex<HashMap<String, EngineState>>,
}

impl EngineStates {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_state<T>(&self, engine: &str, action: impl FnOnce(&mut EngineState) -> T) -> T {
        // A panic elsewhere must not turn every later search into a panic:
        // recover the guard like the response cache does.
        let mut states = self
            .states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = states.entry(engine.to_string()).or_default();
        action(state)
    }

    /// Remaining suspension time, if the engine is suspended.
    pub fn suspension(&self, engine: &str) -> Option<(Duration, Option<String>)> {
        self.with_state(engine, |state| {
            // An engine that keeps answering nothing is rested, not failed.
            if let Some(until) = state.quiet_until {
                let now = Instant::now();
                if until > now {
                    return Some((until - now, Some("resting".to_string())));
                }
                state.quiet_until = None;
            }
            state.suspended_until.and_then(|until| {
                let now = Instant::now();
                if until > now {
                    Some((until - now, state.suspension_reason.clone()))
                } else {
                    state.suspended_until = None;
                    state.suspension_reason = None;
                    None
                }
            })
        })
    }

    /// Consult the circuit breaker before starting an engine.
    pub fn circuit_admission(&self, engine: &str, settings: &Search) -> CircuitAdmission {
        if !settings.circuit.enabled {
            return CircuitAdmission::Allow;
        }
        self.with_state(engine, |state| {
            state.circuit.admission(&settings.circuit, Instant::now())
        })
    }

    /// Record a successful request.
    pub fn record_success(
        &self,
        engine: &str,
        results: usize,
        elapsed: Duration,
        settings: &Search,
    ) {
        self.with_state(engine, |state| {
            observe_circuit(state, false, true, settings);
            state.consecutive_failures = 0;
            state.suspension_streak = 0;
            if results == 0 {
                state.empty_streak += 1;
                if settings.empty_result_limit > 0
                    && state.empty_streak >= settings.empty_result_limit
                {
                    state.quiet_until = Some(
                        Instant::now() + Duration::from_secs(settings.empty_result_cooldown.max(1)),
                    );
                    state.empty_streak = 0;
                }
            } else {
                state.empty_streak = 0;
                state.quiet_until = None;
            }
            state.suspended_until = None;
            state.suspension_reason = None;
            state.stats.requests += 1;
            state.stats.results += results as u64;
            state.stats.total_time += elapsed.as_secs_f64();
        });
    }

    /// Record a failure and return the suspension time in seconds (0 = none).
    pub fn record_failure(&self, engine: &str, kind: FailureKind, settings: &Search) -> u64 {
        self.with_state(engine, |state| {
            observe_circuit(state, true, feeds_circuit(kind), settings);
            state.stats.errors += 1;
            if kind == FailureKind::Timeout {
                state.stats.timeouts += 1;
            }
            if kind == FailureKind::Http {
                state.stats.http_errors += 1;
            }
            state.consecutive_failures += 1;

            let suspension = match kind.suspension_key() {
                Some(_) if !kind.starts_suspension(state.consecutive_failures) => 0,
                Some(key) => {
                    let configured = settings.suspended_times.get(key).copied().unwrap_or(3_600);
                    // The configured window overrides the first step and stays
                    // the floor afterwards, so a previously long window never
                    // shrinks on the second repeat.
                    let seconds = if state.suspension_streak == 0 {
                        configured
                    } else {
                        SUSPENSION_BACKOFF_SECONDS[(state.suspension_streak as usize)
                            .min(SUSPENSION_BACKOFF_SECONDS.len() - 1)]
                        .max(configured)
                    };
                    if seconds > 0 {
                        state.suspension_streak = state.suspension_streak.saturating_add(1);
                    }
                    seconds
                }
                None => {
                    // Repeated soft failures degrade into a short suspension,
                    // exactly like upstream's ban_time_on_fail.
                    if state.consecutive_failures >= 2 {
                        (state.consecutive_failures * settings.ban_time_on_fail)
                            .min(settings.max_ban_time_on_fail)
                    } else {
                        0
                    }
                }
            };
            if suspension > 0 {
                state.suspended_until = Some(Instant::now() + Duration::from_secs(suspension));
                state.suspension_reason = Some(kind.error_type().to_string());
            }
            suspension
        })
    }

    /// Reset the counters (used by tests and by `/stats` reset).
    pub fn reset(&self) {
        self.states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    /// Snapshot every configured engine, including the ones that never ran
    /// and any that failed to initialise.
    pub fn snapshot_configured(
        &self,
        configured: &[String],
        failed: &[(String, String)],
    ) -> Vec<EngineSnapshot> {
        let mut snapshots = self.snapshot();
        for name in configured {
            if !snapshots.iter().any(|snapshot| &snapshot.engine == name) {
                snapshots.push(EngineSnapshot::idle(name));
            }
        }
        for (name, reason) in failed {
            if !snapshots.iter().any(|snapshot| &snapshot.engine == name) {
                snapshots.push(EngineSnapshot::unavailable(name, reason));
            }
        }
        snapshots.sort_by(|a, b| a.engine.cmp(&b.engine));
        snapshots
    }

    /// Snapshot of every engine that has been used.
    pub fn snapshot(&self) -> Vec<EngineSnapshot> {
        let now = Instant::now();
        let states = self
            .states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut snapshots: Vec<EngineSnapshot> = states
            .iter()
            .map(|(engine, state)| {
                let (suspended, suspended_for, suspension_reason) = match state.suspended_until {
                    Some(until) if until > now => (
                        true,
                        (until - now).as_secs_f64(),
                        state.suspension_reason.clone(),
                    ),
                    _ => (false, 0.0, None),
                };
                let (resting, resting_for) = match state.quiet_until {
                    Some(until) if until > now => (true, (until - now).as_secs_f64()),
                    _ => (false, 0.0),
                };
                EngineSnapshot {
                    engine: engine.clone(),
                    stats: state.stats.clone(),
                    consecutive_failures: state.consecutive_failures,
                    suspended,
                    suspended_for,
                    suspension_reason,
                    resting,
                    resting_for,
                    circuit: state.circuit.report_state(now),
                    circuit_open_for: state.circuit.remaining_open(now).as_secs_f64(),
                    circuit_failure_ratio: state.circuit.failure_ratio(),
                    circuit_samples: state.circuit.outcomes.len() as u64,
                }
            })
            .collect();
        snapshots.sort_by(|a, b| a.engine.cmp(&b.engine));
        snapshots
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_denied_suspends_for_an_hour() {
        let states = EngineStates::new();
        let settings = Search::default();
        let seconds = states.record_failure("duckduckgo", FailureKind::AccessDenied, &settings);
        assert_eq!(seconds, 3_600);
        assert!(states.suspension("duckduckgo").is_some());
    }

    #[test]
    fn timeouts_do_not_rest_an_engine_by_default() {
        let states = EngineStates::new();
        let settings = Search::default();
        for _ in 0..3 {
            let seconds = states.record_failure("slow", FailureKind::Timeout, &settings);
            assert_eq!(seconds, 0);
            assert!(states.suspension("slow").is_none());
        }
    }

    #[test]
    fn a_configured_timeout_window_rests_the_engine_after_two_failures() {
        let states = EngineStates::new();
        let mut settings = Search::default();
        settings
            .suspended_times
            .insert("SearxEngineTimeout".into(), 60);

        let first = states.record_failure("slow", FailureKind::Timeout, &settings);
        assert_eq!(first, 0);
        assert!(states.suspension("slow").is_none());

        let second = states.record_failure("slow", FailureKind::Timeout, &settings);
        assert_eq!(second, 60);
        assert!(states.suspension("slow").is_some());
    }

    #[test]
    fn a_success_between_timeouts_clears_the_streak() {
        let states = EngineStates::new();
        let settings = Search::default();
        states.record_failure("slow", FailureKind::Timeout, &settings);
        states.record_success("slow", 3, Duration::from_millis(90), &settings);

        let again = states.record_failure("slow", FailureKind::Timeout, &settings);
        assert_eq!(again, 0);
        assert!(states.suspension("slow").is_none());
    }

    #[test]
    fn repeated_captchas_back_off_to_seven_days() {
        let states = EngineStates::new();
        let settings = Search::default();
        let ladder: Vec<u64> = (0..6)
            .map(|_| states.record_failure("eng", FailureKind::Captcha, &settings))
            .collect();
        assert_eq!(ladder, [3_600, 21_600, 86_400, 604_800, 604_800, 604_800]);
    }

    #[test]
    fn a_configured_window_overrides_the_first_step_only() {
        let states = EngineStates::new();
        let mut settings = Search::default();
        settings
            .suspended_times
            .insert("SearxEngineCaptcha".into(), 7_200);

        let first = states.record_failure("eng", FailureKind::Captcha, &settings);
        let second = states.record_failure("eng", FailureKind::Captcha, &settings);
        assert_eq!(first, 7_200);
        assert_eq!(second, 21_600);

        let mut settings = Search::default();
        settings
            .suspended_times
            .insert("SearxEngineCaptcha".into(), 86_400);
        let states = EngineStates::new();
        let ladder: Vec<u64> = (0..5)
            .map(|_| states.record_failure("eng", FailureKind::Captcha, &settings))
            .collect();
        assert_eq!(ladder, [86_400, 86_400, 86_400, 604_800, 604_800]);
    }

    #[test]
    fn a_success_resets_the_backoff_ladder() {
        let states = EngineStates::new();
        let settings = Search::default();
        states.record_failure("eng", FailureKind::Captcha, &settings);
        states.record_failure("eng", FailureKind::Captcha, &settings);
        states.record_success("eng", 1, Duration::from_millis(50), &settings);

        let again = states.record_failure("eng", FailureKind::Captcha, &settings);
        assert_eq!(again, 3_600);
    }

    #[test]
    fn too_many_requests_keeps_its_short_first_window_and_backs_off() {
        let states = EngineStates::new();
        let settings = Search::default();

        let first = states.record_failure("eng", FailureKind::TooManyRequests, &settings);
        let second = states.record_failure("eng", FailureKind::TooManyRequests, &settings);
        assert_eq!(first, 300);
        assert_eq!(second, 21_600);

        let fresh = EngineStates::new();
        fresh.record_failure("eng", FailureKind::Other, &settings);
        fresh.record_failure("eng", FailureKind::Other, &settings);
        let captcha = fresh.record_failure("eng", FailureKind::Captcha, &settings);
        assert_eq!(captcha, 3_600);
    }

    #[test]
    fn configured_engines_are_reported_before_their_first_request() {
        let states = EngineStates::new();
        let names = vec!["zeta".to_string(), "alpha".to_string()];
        let failed = vec![("kaput".to_string(), "missing api key".to_string())];
        let idle = states.snapshot_configured(&names, &failed);
        assert_eq!(
            idle.iter().map(|s| s.engine.as_str()).collect::<Vec<_>>(),
            ["alpha", "kaput", "zeta"]
        );
        assert!(idle.iter().all(|s| s.circuit == CircuitState::Closed));
        assert!(
            idle.iter()
                .all(|s| s.stats.requests == 0 && s.circuit_samples == 0)
        );
        assert!(idle[1].suspended);
        assert_eq!(
            idle[1].suspension_reason.as_deref(),
            Some("could not be initialised: missing api key")
        );

        let settings = crate::settings::Search::default();
        states.record_success("zeta", 3, Duration::from_millis(10), &settings);
        let mixed = states.snapshot_configured(&names, &failed);
        assert_eq!(mixed.len(), 3);
        assert_eq!(mixed[2].engine, "zeta");
        assert_eq!(mixed[2].stats.requests, 1);
    }

    #[test]
    fn snapshot_clears_expired_suspension_reason() {
        let states = EngineStates::new();
        let settings = Search::default();
        states.record_failure("eng", FailureKind::Captcha, &settings);
        states.with_state("eng", |state| {
            state.suspended_until = Some(Instant::now() - Duration::from_secs(1));
        });
        let snapshot = states.snapshot();
        assert!(!snapshot[0].suspended);
        assert!(snapshot[0].suspension_reason.is_none());
    }

    #[test]
    fn two_soft_failures_trigger_a_short_suspension() {
        let states = EngineStates::new();
        let settings = Search::default();
        assert_eq!(states.record_failure("x", FailureKind::Other, &settings), 0);
        let second = states.record_failure("x", FailureKind::Other, &settings);
        assert_eq!(second, 10);
        assert!(states.suspension("x").is_some());
    }

    #[test]
    fn success_clears_the_state() {
        let states = EngineStates::new();
        let settings = Search::default();
        states.record_failure("x", FailureKind::TooManyRequests, &settings);
        states.record_success("x", 3, Duration::from_millis(100), &Search::default());
        assert!(states.suspension("x").is_none());
        let snapshot = states.snapshot();
        assert_eq!(snapshot[0].stats.results, 3);
        assert_eq!(snapshot[0].consecutive_failures, 0);
    }

    fn circuit_search(circuit: CircuitSettings) -> Search {
        Search {
            circuit,
            ..Default::default()
        }
    }

    fn circuit(window: usize, minimum_samples: usize, ratio: f64) -> CircuitSettings {
        CircuitSettings {
            window,
            minimum_samples,
            failure_ratio: ratio,
            open_seconds: 30,
            max_open_seconds: 600,
            ..Default::default()
        }
    }

    fn expire_open_period(states: &EngineStates, engine: &str) {
        states.with_state(engine, |state| {
            state.circuit.open_until = Some(Instant::now() - Duration::from_secs(1));
            state.circuit.trial_until = None;
        });
    }

    fn circuit_of(states: &EngineStates, engine: &str) -> EngineSnapshot {
        states
            .snapshot()
            .into_iter()
            .find(|snapshot| snapshot.engine == engine)
            .expect("the engine is tracked")
    }

    #[test]
    fn circuit_opens_when_the_window_reaches_the_failure_ratio() {
        let states = EngineStates::new();
        let settings = circuit_search(circuit(4, 4, 0.5));

        states.record_failure("eng", FailureKind::Timeout, &settings);
        states.record_success("eng", 1, Duration::from_millis(20), &settings);
        states.record_failure("eng", FailureKind::Timeout, &settings);
        assert_eq!(
            states.circuit_admission("eng", &settings),
            CircuitAdmission::Allow
        );

        states.record_success("eng", 1, Duration::from_millis(20), &settings);
        match states.circuit_admission("eng", &settings) {
            CircuitAdmission::Skip { state, remaining } => {
                assert_eq!(state, CircuitState::Open);
                assert!(remaining > Duration::ZERO);
            }
            other => panic!("the circuit must be open at the threshold, got {other:?}"),
        }

        let snapshot = circuit_of(&states, "eng");
        assert_eq!(snapshot.circuit, CircuitState::Open);
        assert!(snapshot.circuit_open_for > 0.0);
        assert_eq!(snapshot.circuit_samples, 4);
        assert!((snapshot.circuit_failure_ratio - 0.5).abs() < 1e-9);
    }

    #[test]
    fn a_window_below_the_failure_ratio_stays_closed() {
        let states = EngineStates::new();
        let settings = circuit_search(circuit(4, 4, 0.5));
        states.record_failure("eng", FailureKind::Timeout, &settings);
        for _ in 0..3 {
            states.record_success("eng", 1, Duration::from_millis(20), &settings);
        }
        assert_eq!(
            states.circuit_admission("eng", &settings),
            CircuitAdmission::Allow
        );
        assert_eq!(circuit_of(&states, "eng").circuit, CircuitState::Closed);
    }

    #[test]
    fn an_open_circuit_allows_one_trial_after_the_open_period() {
        let states = EngineStates::new();
        let settings = circuit_search(circuit(2, 2, 1.0));
        states.record_failure("eng", FailureKind::Timeout, &settings);
        states.record_failure("eng", FailureKind::Timeout, &settings);

        assert!(matches!(
            states.circuit_admission("eng", &settings),
            CircuitAdmission::Skip {
                state: CircuitState::Open,
                ..
            }
        ));
        expire_open_period(&states, "eng");
        assert_eq!(
            states.circuit_admission("eng", &settings),
            CircuitAdmission::Trial
        );
        assert!(matches!(
            states.circuit_admission("eng", &settings),
            CircuitAdmission::Skip {
                state: CircuitState::HalfOpen,
                ..
            }
        ));
        assert_eq!(circuit_of(&states, "eng").circuit, CircuitState::HalfOpen);
    }

    #[test]
    fn a_successful_trial_closes_the_circuit() {
        let states = EngineStates::new();
        let settings = circuit_search(circuit(2, 2, 1.0));
        states.record_failure("eng", FailureKind::Timeout, &settings);
        states.record_failure("eng", FailureKind::Timeout, &settings);
        expire_open_period(&states, "eng");
        assert_eq!(
            states.circuit_admission("eng", &settings),
            CircuitAdmission::Trial
        );

        states.record_success("eng", 2, Duration::from_millis(30), &settings);

        assert_eq!(
            states.circuit_admission("eng", &settings),
            CircuitAdmission::Allow
        );
        let snapshot = circuit_of(&states, "eng");
        assert_eq!(snapshot.circuit, CircuitState::Closed);
        assert_eq!(snapshot.circuit_open_for, 0.0);
        assert_eq!(snapshot.circuit_samples, 0);
    }

    #[test]
    fn a_failed_trial_reopens_with_a_longer_bounded_period() {
        let states = EngineStates::new();
        let settings = circuit_search(circuit(2, 2, 1.0));
        states.record_failure("eng", FailureKind::Timeout, &settings);
        states.record_failure("eng", FailureKind::Timeout, &settings);
        let first = circuit_of(&states, "eng").circuit_open_for;
        assert!(first > 0.0 && first <= 30.0, "first period: {first}");

        expire_open_period(&states, "eng");
        assert_eq!(
            states.circuit_admission("eng", &settings),
            CircuitAdmission::Trial
        );
        states.record_failure("eng", FailureKind::Timeout, &settings);
        let second = circuit_of(&states, "eng").circuit_open_for;
        assert_eq!(circuit_of(&states, "eng").circuit, CircuitState::Open);
        assert!(second > 55.0 && second <= 60.0, "second period: {second}");

        let states = EngineStates::new();
        let settings = circuit_search(CircuitSettings {
            max_open_seconds: 45,
            ..circuit(2, 2, 1.0)
        });
        states.record_failure("eng", FailureKind::Timeout, &settings);
        states.record_failure("eng", FailureKind::Timeout, &settings);
        expire_open_period(&states, "eng");
        assert_eq!(
            states.circuit_admission("eng", &settings),
            CircuitAdmission::Trial
        );
        states.record_failure("eng", FailureKind::Timeout, &settings);
        let capped = circuit_of(&states, "eng").circuit_open_for;
        assert!(capped > 40.0 && capped <= 45.0, "capped period: {capped}");
    }

    #[test]
    fn a_disabled_circuit_never_opens() {
        let states = EngineStates::new();
        let settings = circuit_search(CircuitSettings {
            enabled: false,
            ..circuit(2, 2, 1.0)
        });
        for _ in 0..10 {
            states.record_failure("eng", FailureKind::Timeout, &settings);
            assert_eq!(
                states.circuit_admission("eng", &settings),
                CircuitAdmission::Allow
            );
        }
        let snapshot = circuit_of(&states, "eng");
        assert_eq!(snapshot.circuit, CircuitState::Closed);
        assert_eq!(snapshot.circuit_samples, 0);
    }

    #[test]
    fn hard_blocks_do_not_feed_the_circuit() {
        let states = EngineStates::new();
        let settings = circuit_search(circuit(2, 2, 1.0));

        states.record_failure("eng", FailureKind::AccessDenied, &settings);
        states.record_failure("eng", FailureKind::Captcha, &settings);
        states.record_failure("eng", FailureKind::TooManyRequests, &settings);

        assert_eq!(
            states.circuit_admission("eng", &settings),
            CircuitAdmission::Allow
        );
        assert_eq!(circuit_of(&states, "eng").circuit, CircuitState::Closed);
    }
}
