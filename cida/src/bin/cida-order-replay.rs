//! `cida-order-replay`: replay recorded queue snapshots through the old and the new job order.
//!
//! ```text
//! cida-order-replay [--infra-repo OWNER/NAME]... [--priority-org ORG]... [--promotion-age SECONDS] FILE
//! ```
//!
//! `FILE` is the JSONL described in [`cida::order::replay`]; `-` reads standard input.
//! A line that carries `slots` and `running` also gets the preemption turn of that cycle.

use cida::order::{replay, Policy};
use std::io::Read;

fn usage() -> i32 {
    eprintln!(
        "usage: cida-order-replay [--infra-repo OWNER/NAME]... [--priority-org ORG]... [--promotion-age SECONDS] FILE\n  FILE is a JSONL file of queue snapshots (`-` reads standard input)"
    );
    2
}

fn run(args: &[String]) -> i32 {
    let mut policy = Policy::default();
    let mut file = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--infra-repo" | "--priority-org" | "--promotion-age" => {
                let Some(value) = it.next() else {
                    return usage();
                };
                match arg.as_str() {
                    "--infra-repo" => {
                        policy.infra_repositories.insert(value.clone());
                    }
                    "--priority-org" => {
                        policy.priority_organisations.insert(value.clone());
                    }
                    _ => match value.parse::<u64>() {
                        Ok(age) => policy.promotion_age = Some(age),
                        Err(_) => return usage(),
                    },
                }
            }
            "--version" => {
                println!("cida-order-replay {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            _ if file.is_none() && (arg == "-" || !arg.starts_with("--")) => {
                file = Some(arg.clone());
            }
            _ => return usage(),
        }
    }
    let Some(file) = file else {
        return usage();
    };
    let input = if file == "-" {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).map(|_| text)
    } else {
        std::fs::read_to_string(&file)
    };
    let input = match input {
        Ok(text) => text,
        Err(e) => {
            eprintln!("cida-order-replay: cannot read {file}: {e}");
            return 1;
        }
    };
    match replay::run(&input, &policy) {
        Ok(report) => {
            print!("{report}");
            0
        }
        Err(e) => {
            eprintln!("cida-order-replay: {e}");
            1
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(run(&args));
}
