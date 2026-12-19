//! `fleet-wait`: the released name of `cida wait`.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(cida::wait::main_with(&args));
}
