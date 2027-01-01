//! Pure supervision state machine for `smooth-panel`.
//!
//! Directly modeled on `SmooAI/smooth`'s `desktop/src/supervisor.ts`:
//! - Exponential backoff on crash (`1s, 2s, 4s, 8s, 16s, 32s, 60s, 60s`), capped
//! - Consecutive failure streak resets after `stable_after_ms` of healthy uptime
//! - Hung panel detection: `hung_after_failures` consecutive missed IPC probes
//!   triggers kill + respawn just like a crash
//! - Clean exit when stopping deliberately (`Stopping`) or when the X11 display
//!   server shuts down at logout (`DisplayGone`)

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorPolicy {
    pub base_ms: u64,
    pub max_ms: u64,
    pub max_attempts: u32,
    pub stable_after_ms: u64,
    pub hung_after_failures: u32,
}

impl Default for SupervisorPolicy {
    fn default() -> Self {
        Self {
            base_ms: 1_000,
            max_ms: 60_000,
            max_attempts: 8,
            stable_after_ms: 60_000,
            hung_after_failures: 2,
        }
    }
}

/// Delay before respawn attempt `attempt` (1-based): `base * 2^(n-1)`, capped at `max_ms`.
#[must_use]
pub fn backoff_ms(attempt: u32, policy: SupervisorPolicy) -> u64 {
    let n = attempt.max(1);
    let shift = (n - 1).min(30);
    let mult = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
    policy.base_ms.saturating_mul(mult).min(policy.max_ms)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonPhase {
    Idle,
    Starting,
    Running,
    Restarting,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitReason {
    Exited,
    Hung,
    StartTimeout,
    DisplayGone,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastExit {
    pub code: Option<i32>,
    pub signal: Option<String>,
    pub at_ms: u64,
    pub reason: ExitReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorState {
    pub phase: DaemonPhase,
    pub pid: Option<u32>,
    pub started_at_ms: Option<u64>,
    pub restarts: u32,
    pub attempt: u32,
    pub health_failures: u32,
    pub last_exit: Option<LastExit>,
    pub next_retry_at_ms: Option<u64>,
}

impl Default for SupervisorState {
    fn default() -> Self {
        Self {
            phase: DaemonPhase::Idle,
            pid: None,
            started_at_ms: None,
            restarts: 0,
            attempt: 0,
            health_failures: 0,
            last_exit: None,
            next_retry_at_ms: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorEvent {
    Spawned {
        pid: u32,
        at_ms: u64,
    },
    Healthy {
        at_ms: u64,
    },
    Unhealthy {
        at_ms: u64,
    },
    StartTimeout {
        at_ms: u64,
    },
    Exited {
        code: Option<i32>,
        signal: Option<String>,
        at_ms: u64,
        display_alive: bool,
    },
    Retry {
        at_ms: u64,
    },
    Stopping,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorAction {
    Respawn { delay_ms: u64 },
    Kill,
    ExitClean,
    GiveUp,
    Log(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
    pub state: SupervisorState,
    pub actions: Vec<SupervisorAction>,
}

/// Pure state transition function: `(state, event, policy) -> (next_state, actions)`.
#[must_use]
pub fn reduce(
    state: SupervisorState,
    event: SupervisorEvent,
    policy: SupervisorPolicy,
) -> Transition {
    match event {
        SupervisorEvent::Spawned { pid, at_ms } => {
            let mut next = state.clone();
            next.phase = DaemonPhase::Starting;
            next.pid = Some(pid);
            next.started_at_ms = Some(at_ms);
            next.health_failures = 0;
            next.next_retry_at_ms = None;
            let suffix = if next.attempt > 0 {
                format!(" (attempt {}/{})", next.attempt, policy.max_attempts)
            } else {
                String::new()
            };
            Transition {
                state: next,
                actions: vec![SupervisorAction::Log(format!("spawned panel pid {pid}{suffix}"))],
            }
        }
        SupervisorEvent::Healthy { at_ms } => {
            let mut next = state.clone();
            let mut actions = Vec::new();
            if next.phase == DaemonPhase::Starting {
                actions.push(SupervisorAction::Log("panel is healthy".to_string()));
            }
            next.phase = DaemonPhase::Running;
            next.health_failures = 0;
            if let Some(started) = next.started_at_ms {
                if at_ms.saturating_sub(started) >= policy.stable_after_ms && next.attempt > 0 {
                    next.attempt = 0;
                    actions.push(SupervisorAction::Log(
                        "panel stayed healthy; reset crash streak".to_string(),
                    ));
                }
            }
            Transition { state: next, actions }
        }
        SupervisorEvent::Unhealthy { at_ms } => {
            if next_is_inactive(&state) {
                return Transition {
                    state,
                    actions: vec![],
                };
            }
            let mut next = state.clone();
            next.health_failures += 1;
            if next.health_failures >= policy.hung_after_failures {
                next.last_exit = Some(LastExit {
                    code: None,
                    signal: Some("SIGTERM".to_string()),
                    at_ms,
                    reason: ExitReason::Hung,
                });
                Transition {
                    state: next,
                    actions: vec![
                        SupervisorAction::Log(format!(
                            "panel missed {} consecutive health checks — killing hung process",
                            policy.hung_after_failures
                        )),
                        SupervisorAction::Kill,
                    ],
                }
            } else {
                let count = next.health_failures;
                Transition {
                    state: next,
                    actions: vec![SupervisorAction::Log(format!(
                        "panel health check failed ({count}/{})",
                        policy.hung_after_failures
                    ))],
                }
            }
        }
        SupervisorEvent::StartTimeout { at_ms } => {
            let mut next = state.clone();
            next.last_exit = Some(LastExit {
                code: None,
                signal: Some("SIGTERM".to_string()),
                at_ms,
                reason: ExitReason::StartTimeout,
            });
            Transition {
                state: next,
                actions: vec![
                    SupervisorAction::Log("panel did not become healthy in time — killing".into()),
                    SupervisorAction::Kill,
                ],
            }
        }
        SupervisorEvent::Exited {
            code,
            signal,
            at_ms,
            display_alive,
        } => {
            // Deliberate shutdown or clean exit 0 (e.g. user clicked Quit / `sp down`).
            if state.phase == DaemonPhase::Idle || (code == Some(0) && signal.is_none()) {
                let mut next = state;
                next.phase = DaemonPhase::Idle;
                next.pid = None;
                next.next_retry_at_ms = None;
                return Transition {
                    state: next,
                    actions: vec![
                        SupervisorAction::Log("panel exited cleanly (code 0); supervisor stopping".into()),
                        SupervisorAction::ExitClean,
                    ],
                };
            }

            // If the X11 display server disappeared (user logged out / Xorg ended),
            // do NOT thrash in a restart loop — exit cleanly so logout is instant!
            if !display_alive {
                let mut next = state;
                next.phase = DaemonPhase::Idle;
                next.pid = None;
                next.last_exit = Some(LastExit {
                    code,
                    signal,
                    at_ms,
                    reason: ExitReason::DisplayGone,
                });
                return Transition {
                    state: next,
                    actions: vec![
                        SupervisorAction::Log(
                            "X11 display server closed (session logout); exiting cleanly".into(),
                        ),
                        SupervisorAction::ExitClean,
                    ],
                };
            }

            let mut next = state.clone();
            next.pid = None;
            next.health_failures = 0;

            let was_stable = next
                .started_at_ms
                .is_some_and(|s| at_ms.saturating_sub(s) >= policy.stable_after_ms);
            if was_stable {
                next.attempt = 0;
            }

            let reason = match next.last_exit.as_ref().map(|e| &e.reason) {
                Some(ExitReason::Hung) => ExitReason::Hung,
                Some(ExitReason::StartTimeout) => ExitReason::StartTimeout,
                _ => ExitReason::Exited,
            };
            next.last_exit = Some(LastExit {
                code,
                signal: signal.clone(),
                at_ms,
                reason,
            });
            next.attempt += 1;

            let desc = match (code, signal.as_deref()) {
                (Some(c), _) => format!("code {c}"),
                (None, Some(s)) => format!("signal {s}"),
                (None, None) => "unknown status".to_string(),
            };

            if next.attempt > policy.max_attempts {
                next.phase = DaemonPhase::Stopped;
                next.next_retry_at_ms = None;
                return Transition {
                    state: next,
                    actions: vec![
                        SupervisorAction::Log(format!(
                            "panel exited ({desc}) after {} consecutive attempts — giving up; run `sp doctor`",
                            policy.max_attempts
                        )),
                        SupervisorAction::GiveUp,
                    ],
                };
            }

            let delay = backoff_ms(next.attempt, policy);
            let attempt = next.attempt;
            next.restarts += 1;
            next.phase = DaemonPhase::Restarting;
            next.next_retry_at_ms = Some(at_ms.saturating_add(delay));

            Transition {
                state: next,
                actions: vec![
                    SupervisorAction::Log(format!(
                        "panel exited ({desc}); respawning in {}ms (attempt {}/{})",
                        delay, attempt, policy.max_attempts
                    )),
                    SupervisorAction::Respawn { delay_ms: delay },
                ],
            }
        }
        SupervisorEvent::Retry { .. } => {
            let mut next = state;
            next.attempt = 0;
            next.health_failures = 0;
            next.phase = DaemonPhase::Restarting;
            next.next_retry_at_ms = None;
            Transition {
                state: next,
                actions: vec![
                    SupervisorAction::Log("manual retry requested".into()),
                    SupervisorAction::Respawn { delay_ms: 0 },
                ],
            }
        }
        SupervisorEvent::Stopping => {
            let mut next = state;
            next.phase = DaemonPhase::Idle;
            next.next_retry_at_ms = None;
            Transition {
                state: next,
                actions: vec![SupervisorAction::Log("supervisor stopping".into())],
            }
        }
    }
}

fn next_is_inactive(state: &SupervisorState) -> bool {
    matches!(
        state.phase,
        DaemonPhase::Idle | DaemonPhase::Stopped | DaemonPhase::Restarting
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        let p = SupervisorPolicy::default();
        assert_eq!(backoff_ms(1, p), 1_000);
        assert_eq!(backoff_ms(2, p), 2_000);
        assert_eq!(backoff_ms(3, p), 4_000);
        assert_eq!(backoff_ms(6, p), 32_000);
        assert_eq!(backoff_ms(7, p), 60_000);
        assert_eq!(backoff_ms(20, p), 60_000);
    }

    #[test]
    fn crash_triggers_backoff_and_eventually_gives_up() {
        let p = SupervisorPolicy {
            max_attempts: 2,
            ..SupervisorPolicy::default()
        };
        let mut s = SupervisorState::default();
        s = reduce(s, SupervisorEvent::Spawned { pid: 100, at_ms: 0 }, p).state;

        let t1 = reduce(
            s,
            SupervisorEvent::Exited {
                code: Some(1),
                signal: None,
                at_ms: 500,
                display_alive: true,
            },
            p,
        );
        assert_eq!(t1.state.phase, DaemonPhase::Restarting);
        assert!(t1.actions.contains(&SupervisorAction::Respawn { delay_ms: 1_000 }));

        let s = reduce(t1.state, SupervisorEvent::Spawned { pid: 101, at_ms: 1_500 }, p).state;
        let t2 = reduce(
            s,
            SupervisorEvent::Exited {
                code: Some(1),
                signal: None,
                at_ms: 2_000,
                display_alive: true,
            },
            p,
        );
        assert!(t2.actions.contains(&SupervisorAction::Respawn { delay_ms: 2_000 }));

        let s = reduce(t2.state, SupervisorEvent::Spawned { pid: 102, at_ms: 4_000 }, p).state;
        let t3 = reduce(
            s,
            SupervisorEvent::Exited {
                code: Some(1),
                signal: None,
                at_ms: 4_500,
                display_alive: true,
            },
            p,
        );
        assert_eq!(t3.state.phase, DaemonPhase::Stopped);
        assert!(t3.actions.contains(&SupervisorAction::GiveUp));
    }

    #[test]
    fn stable_uptime_resets_crash_streak() {
        let p = SupervisorPolicy::default();
        let mut s = SupervisorState {
            attempt: 5,
            ..SupervisorState::default()
        };
        s = reduce(s, SupervisorEvent::Spawned { pid: 10, at_ms: 1_000 }, p).state;
        s = reduce(s, SupervisorEvent::Healthy { at_ms: 70_000 }, p).state;
        assert_eq!(s.attempt, 0);
    }

    #[test]
    fn two_missed_health_checks_kill_hung_panel() {
        let p = SupervisorPolicy::default();
        let mut s = reduce(
            SupervisorState::default(),
            SupervisorEvent::Spawned { pid: 42, at_ms: 0 },
            p,
        )
        .state;
        s = reduce(s, SupervisorEvent::Healthy { at_ms: 500 }, p).state;
        let t1 = reduce(s, SupervisorEvent::Unhealthy { at_ms: 15_000 }, p);
        assert!(!t1.actions.contains(&SupervisorAction::Kill));
        let t2 = reduce(t1.state, SupervisorEvent::Unhealthy { at_ms: 30_000 }, p);
        assert!(t2.actions.contains(&SupervisorAction::Kill));
    }

    #[test]
    fn display_gone_exits_cleanly_without_respawn() {
        let p = SupervisorPolicy::default();
        let s = reduce(
            SupervisorState::default(),
            SupervisorEvent::Spawned { pid: 42, at_ms: 0 },
            p,
        )
        .state;
        let t = reduce(
            s,
            SupervisorEvent::Exited {
                code: Some(1),
                signal: None,
                at_ms: 5_000,
                display_alive: false,
            },
            p,
        );
        assert_eq!(t.state.phase, DaemonPhase::Idle);
        assert!(t.actions.contains(&SupervisorAction::ExitClean));
    }
}
