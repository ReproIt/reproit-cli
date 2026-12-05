//! The MySQL protocol server that replay uses, with no code of one driver.
//! A driver such as `sqlx` builds its rows only from the wire protocol, and
//! replay has no database. So a driver adapter records columns (`Column`)
//! and values (`value`), and in replay it connects to `serve` at the
//! `Endpoint` of a `Listener`, which answers with the recorded rows.

pub mod column;
pub mod listener;
mod protocol;
pub mod server;
pub mod value;

pub use column::{Column, ColumnType};
pub use listener::{Endpoint, Listener};
pub use server::{Reply, serve};
