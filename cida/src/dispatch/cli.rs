//! CLI handler for `cida run`: the single dispatcher loop.

use crate::admit::{expand_equals, state_dir_from, Settings};
use crate::dispatch::config::ExecutorConfig;
use crate::dispatch::{DispatchOptions, Dispatcher};
use crate::ledger::default_ledger_dir;
use std::path::PathBuf;

const USAGE: &str = "\
usage: cida run --executors <path.toml> [options]
  --executors <path>      TOML executor table (kind -> command template, timeout, outcome mapping)
  --ledger-dir <dir>      durable ledger directory (default: $CIDA_LEDGER_DIR or ~/.local/state/cida/ledger)
  --state-dir <dir>       admit/dispatch state directory (default: $CIDA_ADMIT_STATE or ~/.local/state/cida/admit)
  --config <path>         optional admit JSON settings file
  --proc-root <dir>       override /proc root (for tests)
  --cgroup-root <dir>     override /sys/fs/cgroup root (for tests)
  --systemd-run <path>    override systemd-run binary (default: systemd-run)
  --systemctl <path>      override systemctl binary (default: systemctl)
  --no-systemd            run executors directly without systemd transient scopes (tests only)
  --tick-ms <ms>          override periodic loop interval in milliseconds (default: from TOML / 1000)
  --until-idle            exit cleanly once no active jobs and no dispatchable ready items remain
  --max-ticks <n>         stop cleanly after at most <n> dispatch ticks
  --json                  print summary counters as JSON on exit";

pub fn run_main(args: &[String]) -> i32 {
    let expanded = expand_equals(args);
    if expanded
        .first()
        .is_some_and(|a| a == "--help" || a == "-h" || a == "help")
    {
        println!("{USAGE}");
        return 0;
    }

    let mut executors_path: Option<PathBuf> = None;
    let mut ledger_dir: Option<PathBuf> = None;
    let mut state_dir_flag: Option<PathBuf> = None;
    let mut admit_config_path: Option<PathBuf> = None;
    let mut proc_root: Option<PathBuf> = None;
    let mut cgroup_root: Option<PathBuf> = None;
    let mut systemd_run: Option<String> = None;
    let mut systemctl: Option<String> = None;
    let mut use_systemd = true;
    let mut tick_override_ms: Option<u64> = None;
    let mut until_idle = false;
    let mut max_ticks: Option<u64> = None;
    let mut json = false;
    let mut test_stall_ready = false;

    let mut i = 0usize;
    while i < expanded.len() {
        let flag = expanded[i].as_str();
        let next = |idx: &mut usize, name: &str| -> Result<String, i32> {
            *idx += 1;
            match expanded.get(*idx) {
                Some(v) => Ok(v.clone()),
                None => {
                    eprintln!("cida run: {name} requires a value\n{USAGE}");
                    Err(2)
                }
            }
        };
        match flag {
            "--executors" => match next(&mut i, "--executors") {
                Ok(v) => executors_path = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--ledger-dir" => match next(&mut i, "--ledger-dir") {
                Ok(v) => ledger_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--state-dir" => match next(&mut i, "--state-dir") {
                Ok(v) => state_dir_flag = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--config" => match next(&mut i, "--config") {
                Ok(v) => admit_config_path = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--proc-root" => match next(&mut i, "--proc-root") {
                Ok(v) => proc_root = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--cgroup-root" => match next(&mut i, "--cgroup-root") {
                Ok(v) => cgroup_root = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--systemd-run" => match next(&mut i, "--systemd-run") {
                Ok(v) => systemd_run = Some(v),
                Err(c) => return c,
            },
            "--systemctl" => match next(&mut i, "--systemctl") {
                Ok(v) => systemctl = Some(v),
                Err(c) => return c,
            },
            "--no-systemd" => use_systemd = false,
            "--tick-ms" => match next(&mut i, "--tick-ms") {
                Ok(v) => match v.parse::<u64>() {
                    Ok(n) if n >= 10 => tick_override_ms = Some(n),
                    _ => {
                        eprintln!("cida run: --tick-ms must be an integer >= 10");
                        return 2;
                    }
                },
                Err(c) => return c,
            },
            "--until-idle" => until_idle = true,
            "--max-ticks" => match next(&mut i, "--max-ticks") {
                Ok(v) => match v.parse::<u64>() {
                    Ok(n) if n >= 1 => max_ticks = Some(n),
                    _ => {
                        eprintln!("cida run: --max-ticks must be a positive integer");
                        return 2;
                    }
                },
                Err(c) => return c,
            },
            "--json" => json = true,
            "--test-stall-ready" => test_stall_ready = true,
            other => {
                eprintln!("cida run: unknown argument '{other}'\n{USAGE}");
                return 2;
            }
        }
        i += 1;
    }

    let executors_path = executors_path.or_else(|| {
        std::env::var("CIDA_EXECUTORS")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    });
    let Some(executors_path) = executors_path else {
        eprintln!("cida run: --executors <path.toml> (or CIDA_EXECUTORS) is required\n{USAGE}");
        return 2;
    };

    let config = match ExecutorConfig::load(&executors_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cida run: {e}");
            return 2;
        }
    };

    let mut admit_settings = match Settings::load_with_env(admit_config_path.as_deref()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cida run: {e}");
            return 2;
        }
    };

    let state_dir = state_dir_from(state_dir_flag.as_ref());
    let ledger_dir = ledger_dir.unwrap_or_else(default_ledger_dir);
    // The dispatcher stands in the order of the seats like every other caller of the machine.
    if let Err(e) =
        crate::admit::use_seats_in(&mut admit_settings, &state_dir, proc_root.as_deref())
    {
        crate::admit::seats_refusal(&e);
        return 3;
    }
    let proc_root = proc_root.unwrap_or_else(|| PathBuf::from("/proc"));
    let cgroup_root = cgroup_root.unwrap_or_else(|| PathBuf::from("/sys/fs/cgroup"));
    let current_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("cida"));

    let opts = DispatchOptions {
        config,
        ledger_dir,
        state_dir,
        proc_root,
        cgroup_root,
        systemd_run: systemd_run.unwrap_or_else(|| "systemd-run".to_string()),
        systemctl: systemctl.unwrap_or_else(|| "systemctl".to_string()),
        current_exe,
        use_systemd,
        admit_settings,
        until_idle,
        max_ticks,
        tick_override_ms,
        holder_prefix: format!("cida-run-{}", std::process::id()),
        test_stall_ready,
    };

    // Jobs run as the same account: without this they could read this process's environment,
    // which holds the forge token, from /proc.
    if let Err(e) =
        rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
    {
        eprintln!("cida run: cannot close this process to its jobs: {e}");
        return 1;
    }
    // An environment keeps what a process was started with, and jobs can read it.
    if std::env::var_os(super::FORGE_TOKEN).is_some() {
        eprintln!(
            "cida run: {} is set; give the dispatcher {} (a command that prints the token) instead",
            super::FORGE_TOKEN,
            super::FORGE_TOKEN_CMD
        );
        return 2;
    }
    let mut dispatcher = Dispatcher::new(opts);
    // A stop on purpose, or a terminal that is gone: nothing new starts, running jobs are waited
    // for and then left to the next dispatcher. Who was started to outlive its terminal (nohup)
    // still does.
    let hup = (!hup_ignored()).then_some(signal_hook::consts::SIGHUP);
    let stops = [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT];
    for signal in stops.into_iter().chain(hup) {
        if let Err(e) = signal_hook::flag::register(signal, dispatcher.stop_handle()) {
            eprintln!("cida run: cannot handle signal {signal}: {e}");
            return 1;
        }
    }
    match dispatcher.run() {
        Ok(stats) => {
            if json {
                let doc = serde_json::json!({
                    "ticks": stats.ticks,
                    "started": stats.started,
                    "completed": stats.completed,
                    "timed_out": stats.timed_out,
                    "faults": stats.faults,
                });
                println!("{doc}");
            }
            0
        }
        Err(e) => {
            eprintln!("cida run: {e}");
            1
        }
    }
}

/// Whether this process was started with SIGHUP ignored: bit 1 of the mask in its status.
fn hup_ignored() -> bool {
    std::fs::read_to_string("/proc/self/status").is_ok_and(|status| {
        status
            .lines()
            .find_map(|line| line.strip_prefix("SigIgn:"))
            .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
            .is_some_and(|mask| mask & 1 != 0)
    })
}
