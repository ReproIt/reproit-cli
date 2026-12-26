//! The `reproit` command. `main.rs` only parses and calls [`cli::run`], and the modules are
//! public so that the tests in `tests/` can reach the pure parts.

mod ado;
pub mod answers;
pub mod app;
pub mod appenv;
pub mod behavior;
pub mod caveat;
pub mod check;
pub mod cli;
pub mod commands;
pub mod config;
pub mod create;
pub mod hash_seed;
pub mod init;
pub mod key;
pub mod markdown;
pub mod mcp;
pub mod mongo_srv;
pub mod output;
mod portclash;
pub mod project;
pub mod record;
pub mod replay;
pub mod report;
pub mod request;
pub mod servers;
pub mod show;
pub mod startup;
pub mod system;
pub mod tail;
pub mod tally;
pub mod timezone;
pub mod trace;
pub mod upstream;
pub mod urls;
pub mod values;
pub mod verdict;
