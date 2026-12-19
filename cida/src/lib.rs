//! cida: what an agent or a person runs at the two ends of a change.
//!
//! * [`push`]: `cida push` and `cida main-push` put commits into the push queue of a repository and optionally wait for the landing.
//! * [`wait`]: `fleet-wait` (`cida wait`) blocks until a fact of the fleet is true and prints one line.

pub mod config;
pub mod push;
pub mod wait;
