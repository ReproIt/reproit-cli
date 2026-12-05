//! The Postgres wire protocol, for each driver adapter of Postgres (design
//! "Driver adapters"). `value` is the one codec between the binary format
//! of a value and the JSON of a capture. `types` holds the recorded types
//! of one database. `server` serves recorded rows to a driver in replay.

pub mod server;
pub mod types;
pub mod value;
