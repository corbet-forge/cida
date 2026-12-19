//! `cida push|main-push ...`

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("push") => cida::push::push_main(&args[1..]),
        Some("main-push") => cida::push::main_push_main(&args[1..]),
        _ => {
            eprintln!(
                "usage: cida <command> ...\n  push <lane> <topic> [REV]                      put commits into the push queue (queue/<lane>/<topic>)\n  main-push <rev> <lane> <topic> [--wait SECONDS]  the same for scripts; --wait blocks until the commit is in main (0 landed, 1 rejected, 2 not in time)"
            );
            2
        }
    };
    std::process::exit(code);
}
