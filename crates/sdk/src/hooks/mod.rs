//! One file per source of input from outside the process. Each public
//! function has the same shape: it builds the call, then `mode::effect` runs
//! the record path or the replay path.

pub mod crypto;
pub mod env;
pub mod http;
pub mod log;
pub mod rand;
pub mod redis;
pub mod sqlx;
pub mod sqlx_mysql;
pub mod sqlx_postgres;
pub mod task;
pub mod time;
