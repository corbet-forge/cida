//! cida: what an agent or a person runs at the two ends of a change.
//!
//! * [`push`]: `cida push` and `cida main-push` put commits into the push queue of a repository and optionally wait for the landing.
//! * [`wait`]: `fleet-wait` (`cida wait`) blocks until a fact of the fleet is true and prints one line.
//! * [`admit`]: `cida admit` is the memory gate before starting a worker: allow or refuse, with the reason and the numbers.
//! * [`ledger`]: `cida ledger` is the durable work-item ledger where every terminal outcome atomically creates its successor.
//! * [`dispatch`]: `cida run` is the single self-regulating dispatcher loop driven by the memory admission rule and TOML executors.
//! * [`import_scripts`]: `cida import-scripts` imports work in flight from the stopgap scripts into the durable ledger.
//! * [`order`]: the runner dispatcher's job order: a class for every waiting job, landing checks first, and the fair order within a class.

pub mod admit;
pub mod config;
pub mod dispatch;
pub mod import_scripts;
pub mod ledger;
pub mod order;
pub mod push;
pub mod wait;
