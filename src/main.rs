#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! sigmaos-service-failure-recovery — failed-unit triage tool.

use service_failure_recovery as lib;
use std::process::ExitCode;

fn usage() -> ! {
    eprintln!("usage: sigmaos-service-failure-recovery <cmd> [args]");
    eprintln!("  failed                  list failed units");
    eprintln!("  health <unit>           show failure health");
    eprintln!("  triage                  triage all failed units + actions");
    eprintln!("  plan <unit>             recommended recovery action");
    std::process::exit(2);
}

fn fmt_action(a: lib::RecoveryAction) -> &'static str {
    match a {
        lib::RecoveryAction::Restart => "restart",
        lib::RecoveryAction::ResetAndStart => "reset-failed + start",
        lib::RecoveryAction::ResetOnly => "reset-failed",
        lib::RecoveryAction::Escalate => "ESCALATE",
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        usage();
    }
    match args[1].as_str() {
        "failed" => {
            let units = lib::failed_units();
            if units.is_empty() {
                println!("no failed units");
            } else {
                for u in units {
                    println!(
                        "{} {} {} {} — {}",
                        u.unit, u.load_state, u.active_state, u.sub_state, u.description
                    );
                }
            }
            ExitCode::SUCCESS
        }
        "health" if args.len() == 3 => match lib::unit_health(&args[2]) {
            Some(h) => {
                println!("unit: {}", h.unit);
                println!("  result: {}", h.result);
                println!("  exec_main_status: {}", h.exec_main_status);
                println!("  restart: {} ({}us)", h.restart, h.restart_usec);
                println!(
                    "  start_limit: {}/{}us",
                    h.start_limit_burst, h.start_limit_interval_usec
                );
                println!("  n_restarts: {}", h.n_restarts);
                println!("  state: {}", h.active_state);
                println!("  failed: {}", h.failed);
                println!("  failure_kind: {:?}", h.failure_kind());
                println!("  action: {}", fmt_action(h.recovery_action()));
                ExitCode::SUCCESS
            }
            None => {
                eprintln!("error: cannot query {}", args[2]);
                ExitCode::FAILURE
            }
        },
        "triage" => {
            let t = lib::triage();
            if t.is_empty() {
                println!("no failed units");
                return ExitCode::SUCCESS;
            }
            for (fu, health, action) in &t {
                let kind = health
                    .as_ref()
                    .map(|h| format!("{:?}", h.failure_kind()))
                    .unwrap_or_else(|| "unknown".into());
                println!("{} [{}] -> {}", fu.unit, kind, fmt_action(*action));
            }
            let summary = lib::summarize(&t);
            println!("---");
            for (a, n) in summary {
                println!("{}: {}", fmt_action(a), n);
            }
            ExitCode::SUCCESS
        }
        "plan" if args.len() == 3 => match lib::unit_health(&args[2]) {
            Some(h) => {
                println!("{}", fmt_action(h.recovery_action()));
                ExitCode::SUCCESS
            }
            None => {
                eprintln!("error: cannot query {}", args[2]);
                ExitCode::FAILURE
            }
        },
        _ => usage(),
    }
}
