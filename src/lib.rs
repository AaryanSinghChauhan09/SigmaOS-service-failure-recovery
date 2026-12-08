#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-service-failure-recovery: failed-unit triage and recovery.
//!
//! - `systemctl --failed` table parsing → FailedUnit records.
//! - `systemctl show` backend → Result/ExecMainStatus/signal,
//!   Restart policy, StartLimit burst/interval, NRestarts.
//! - Failure classification: clean-exit vs signal vs timeout vs
//!   start-limit-hit vs dependency failure.
//! - Recovery decision: restart / reset-failed / leave-failed /
//!   escalate, honoring Restart= and StartLimit semantics.
//!
//! Env: SIGMAOS_SYSTEMCTL (default "systemctl").

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());

fn systemctl() -> String {
    std::env::var("SIGMAOS_SYSTEMCTL").unwrap_or_else(|_| "systemctl".into())
}

fn run(args: &[&str]) -> Option<String> {
    let out = Command::new(systemctl()).args(args).output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        None
    }
}

/// A unit reported by `systemctl --failed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedUnit {
    /// Unit name.
    pub unit: String,
    /// LoadState (loaded/failed/etc.).
    pub load_state: String,
    /// ActiveState.
    pub active_state: String,
    /// SubState.
    pub sub_state: String,
    /// Unit description (free text, may contain spaces).
    pub description: String,
}

/// Parse `systemctl --failed --no-legend --plain` output.
/// Format: `UNIT LOAD ACTIVE SUB DESCRIPTION...`
pub fn parse_failed_list(text: &str) -> Vec<FailedUnit> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_start_matches('●').trim();
        if line.is_empty() {
            continue;
        }
        let mut it = line.split_whitespace();
        let (Some(unit), Some(load), Some(active), Some(sub)) =
            (it.next(), it.next(), it.next(), it.next())
        else {
            continue;
        };
        let description: Vec<&str> = it.collect();
        out.push(FailedUnit {
            unit: unit.to_string(),
            load_state: load.to_string(),
            active_state: active.to_string(),
            sub_state: sub.to_string(),
            description: description.join(" "),
        });
    }
    out
}

/// Live failed-unit list.
pub fn failed_units() -> Vec<FailedUnit> {
    run(&["--failed", "--no-legend", "--plain"])
        .map(|t| parse_failed_list(&t))
        .unwrap_or_default()
}

/// systemd Result= values we classify.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// Clean exit, nonzero code.
    ExitCode,
    /// Killed by signal.
    Signal,
    /// Timeout (watchdog/runtime).
    Timeout,
    /// Start limit hit.
    StartLimit,
    /// Dependency failed.
    Dependency,
    /// Condition check failed.
    Condition,
    /// Resources (OOM etc.).
    Resources,
    /// Success / unknown.
    Other,
}

impl FailureKind {
    /// Map systemd Result= string.
    pub fn from_result(result: &str) -> Self {
        match result {
            "exit-code" | "exit-code-exec" => Self::ExitCode,
            "signal" | "core-dump" | "watchdog" => Self::Signal,
            "timeout" => Self::Timeout,
            "start-limit-hit" | "start-limit" => Self::StartLimit,
            "dependency" | "dependency-timeout" => Self::Dependency,
            "condition" | "resources" | "oom-kill" => Self::Resources,
            _ => Self::Other,
        }
    }
}

/// Recovery action recommendation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RecoveryAction {
    /// `systemctl restart <unit>`.
    Restart,
    /// `systemctl reset-failed <unit>` then start.
    ResetAndStart,
    /// `systemctl reset-failed <unit>` only (unit intentionally failed).
    ResetOnly,
    /// Leave as-is; needs human investigation.
    Escalate,
}

/// Props needed for a recovery decision.
#[derive(Debug, Clone)]
pub struct UnitHealth {
    pub unit: String,
    pub result: String,
    pub exec_main_status: i64,
    pub restart: String,
    pub restart_usec: u64,
    pub start_limit_burst: u32,
    pub start_limit_interval_usec: u64,
    pub n_restarts: u32,
    /// ActiveState.
    pub active_state: String,
    /// Whether currently failed.
    pub failed: bool,
}

impl UnitHealth {
    /// Parse `systemctl show` Key=Value output.
    pub fn from_show(unit: &str, text: &str) -> Self {
        let mut m: BTreeMap<String, String> = BTreeMap::new();
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                m.insert(k.to_string(), v.to_string());
            }
        }
        let get = |k: &str| m.get(k).cloned().unwrap_or_default();
        let parse_usec = |k: &str| -> u64 { get(k).parse::<u64>().unwrap_or(0) };
        Self {
            unit: unit.to_string(),
            result: get("Result"),
            exec_main_status: get("ExecMainStatus").parse().unwrap_or(0),
            restart: get("Restart"),
            restart_usec: parse_usec("RestartUSec"),
            start_limit_burst: get("StartLimitBurst").parse().unwrap_or(5),
            start_limit_interval_usec: parse_usec("StartLimitIntervalUSec"),
            n_restarts: get("NRestarts").parse().unwrap_or(0),
            active_state: get("ActiveState"),
            failed: get("ActiveState") == "failed" || get("SubState") == "failed",
        }
    }

    /// Failure kind classification.
    pub fn failure_kind(&self) -> FailureKind {
        if !self.failed {
            return FailureKind::Other;
        }
        FailureKind::from_result(&self.result)
    }

    /// Whether start-limit would block another restart now.
    /// Heuristic: NRestarts >= burst within the interval window.
    /// (systemd tracks timestamps internally; we approximate with count.)
    pub fn start_limit_exceeded(&self) -> bool {
        self.start_limit_burst > 0 && self.n_restarts >= self.start_limit_burst
    }

    /// Decide the recovery action for this unit.
    pub fn recovery_action(&self) -> RecoveryAction {
        if !self.failed {
            return RecoveryAction::ResetOnly; // nothing to do
        }
        match self.failure_kind() {
            FailureKind::StartLimit => {
                if self.start_limit_exceeded() {
                    RecoveryAction::Escalate
                } else {
                    RecoveryAction::ResetAndStart
                }
            }
            FailureKind::Dependency | FailureKind::Condition => RecoveryAction::Escalate,
            _ => {
                if self.restart == "no" {
                    // Unit doesn't auto-restart; manual restart still valid
                    // unless it keeps failing — escalate after repeated.
                    if self.n_restarts >= 3 {
                        RecoveryAction::Escalate
                    } else {
                        RecoveryAction::Restart
                    }
                } else if self.start_limit_exceeded() {
                    RecoveryAction::Escalate
                } else {
                    RecoveryAction::Restart
                }
            }
        }
    }
}

/// Fetch UnitHealth for a unit via `systemctl show`.
pub fn unit_health(unit: &str) -> Option<UnitHealth> {
    let text = run(&[
        "show",
        unit,
        "-p",
        "Result,ExecMainStatus,Restart,RestartUSec,StartLimitBurst,\
         StartLimitIntervalUSec,NRestarts,ActiveState,SubState",
    ])?;
    Some(UnitHealth::from_show(unit, &text))
}

/// Triage all failed units: fetch health + recommend action.
pub fn triage() -> Vec<(FailedUnit, Option<UnitHealth>, RecoveryAction)> {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    failed_units()
        .into_iter()
        .map(|fu| {
            let health = unit_health(&fu.unit);
            let action = health
                .as_ref()
                .map(|h| h.recovery_action())
                .unwrap_or(RecoveryAction::Escalate);
            (fu, health, action)
        })
        .collect()
}

/// Summarize actions for reporting.
pub fn summarize(
    triage: &[(FailedUnit, Option<UnitHealth>, RecoveryAction)],
) -> BTreeMap<RecoveryAction, usize> {
    let mut m = BTreeMap::new();
    for (_, _, a) in triage {
        *m.entry(*a).or_insert(0) += 1;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_failed_table() {
        let text = "● casper-md5check.service loaded failed failed Verify Live ISO checksums\n\
                    foo.service                    loaded failed failed Foo desc here\n";
        let units = parse_failed_list(text);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].unit, "casper-md5check.service");
        assert_eq!(units[0].description, "Verify Live ISO checksums");
        assert_eq!(units[1].unit, "foo.service");
        assert_eq!(units[1].description, "Foo desc here");
    }

    #[test]
    fn parse_show_props() {
        let text = "Restart=no\nRestartUSec=100ms\nResult=exit-code\nNRestarts=2\n\
                    StartLimitIntervalUSec=10s\nStartLimitBurst=5\n\
                    ActiveState=failed\nSubState=failed\nExecMainStatus=1\n";
        let h = UnitHealth::from_show("x.service", text);
        assert_eq!(h.result, "exit-code");
        assert_eq!(h.exec_main_status, 1);
        assert_eq!(h.restart, "no");
        assert_eq!(h.n_restarts, 2);
        assert!(h.failed);
        assert_eq!(h.failure_kind(), FailureKind::ExitCode);
    }

    #[test]
    fn recovery_restart_when_retryable() {
        let text = "Result=exit-code\nRestart=on-failure\nNRestarts=1\n\
                    StartLimitBurst=5\nStartLimitIntervalUSec=10000000\n\
                    ActiveState=failed\nSubState=failed\nExecMainStatus=1\n";
        let h = UnitHealth::from_show("x.service", text);
        assert_eq!(h.recovery_action(), RecoveryAction::Restart);
    }

    #[test]
    fn recovery_escalate_on_start_limit() {
        let text = "Result=start-limit-hit\nRestart=always\nNRestarts=5\n\
                    StartLimitBurst=5\nStartLimitIntervalUSec=10000000\n\
                    ActiveState=failed\nSubState=failed\nExecMainStatus=1\n";
        let h = UnitHealth::from_show("x.service", text);
        assert!(h.start_limit_exceeded());
        assert_eq!(h.recovery_action(), RecoveryAction::Escalate);
    }

    #[test]
    fn recovery_dependency_escalates() {
        let text = "Result=dependency\nRestart=on-failure\nNRestarts=0\n\
                    StartLimitBurst=5\nStartLimitIntervalUSec=10000000\n\
                    ActiveState=failed\nSubState=failed\n";
        let h = UnitHealth::from_show("x.service", text);
        assert_eq!(h.recovery_action(), RecoveryAction::Escalate);
    }

    #[test]
    fn not_failed_reset_only() {
        let text =
            "Result=success\nRestart=no\nNRestarts=0\nActiveState=active\nSubState=running\n";
        let h = UnitHealth::from_show("x.service", text);
        assert!(!h.failed);
        assert_eq!(h.recovery_action(), RecoveryAction::ResetOnly);
    }
}
