//! `fleet-wait`: the released name of `cida wait`.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--version") {
        println!("fleet-wait {}", env!("CARGO_PKG_VERSION"));
        std::process::exit(0);
    }
    std::process::exit(cida::wait::main_with(&args));
}
