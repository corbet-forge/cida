//! `cida push|main-push|wait ...`

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("--version") => {
            println!("cida {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some("push") => cida::push::push_main(&args[1..]),
        Some("main-push") => cida::push::main_push_main(&args[1..]),
        Some("wait") => cida::wait::main_with(&args[1..]),
        Some("admit") => cida::admit::admit_main(&args[1..]),
        Some("guard") => cida::admit::guard_main(&args[1..]),
        Some("status") => cida::admit::status::status_main(&args[1..]),
        Some("ledger") => cida::ledger::cli::ledger_main(&args[1..]),
        Some("run") => cida::dispatch::cli::run_main(&args[1..]),
        _ => {
            eprintln!(
                "usage: cida <command> ...\n  push <lane> <topic> [REV]                      put commits into the push queue (queue/<lane>/<topic>)\n  main-push <rev> <lane> <topic> [--wait SECONDS]  the same for scripts; --wait blocks until the commit is in main (0 landed, 1 rejected, 2 not in time)\n  wait [--timeout SEC] <cmd> ...                 wait for a fact of the fleet (the program fleet-wait)\n  admit --class <name> [--peak-mib <n>] [--want <n>] [--json]  the memory gate before starting a worker (0 allow, 1 refuse, 2 usage; `admit record` stores a finished worker's peak)\n  admit run --class <name> [--peak-mib <n>] [--json] -- <cmd>  start a worker in a scope admit creates (0 ok, 3 refuse, 1 error)\n  admit list [--json]                              list live reservations\n  admit watch [--dry-run] [--once] [--log <file>]  stop only scopes that `admit run` itself started\n  guard [--dry-run] [--once] [--no-psi]            event-driven guard: PSI pressure, process ceilings, requeue-once marks\n  guard requeued [--json]                          list stopped work waiting for its single retry\n  guard clear <work-id>                            clear a blocked work's restart-prevention mark\n  status [--json]                                  one fast lock-free reading of workers, ledger, holds, CPU busy, memory and paging rates (also: guard status)\n  ledger <add-order|add-slice|show|list|why|reconcile|rules|...>  durable work-item ledger\n  run --executors <file.toml> [...]                run the self-regulating dispatcher loop\n  --version                                      print `cida <version>`"
            );
            2
        }
    };
    std::process::exit(code);
}
