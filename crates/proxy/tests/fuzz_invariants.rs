//! Seeded property runs over every parser of the proxies: no input panics, removing a tag changes
//! nothing else, and bytes that are cut or corrupt never become a complete capture.
//!
//! `dst` has the variables that pick the seeds. Each seed runs `sql`, `frames`, and `bodies`, and
//! one seed in `SESSION_SHARE` also runs whole connections over sockets.

mod common;
#[path = "../../record/tests/dst/mod.rs"]
mod dst;
mod mssql_wire;

#[path = "fuzz_invariants/bodies.rs"]
mod bodies;
#[path = "fuzz_invariants/fixed.rs"]
mod fixed;
#[path = "fuzz_invariants/frames.rs"]
mod frames;
#[path = "fuzz_invariants/sessions.rs"]
mod sessions;
#[path = "fuzz_invariants/sql.rs"]
mod sql;

/// Each connection keeps its port for a while after it closes. With this share 10,000 seeds use
/// some 6,000 ports, and more than 20,000 seeds in one run use up those of a Mac.
const SESSION_SHARE: usize = 8;

#[test]
fn removing_a_tag_changes_nothing_else() {
    dst::run(
        "-p reproit-proxy --test fuzz_invariants removing",
        &[
            13,   // A lone CR ends a `--` comment in Postgres only.
            119,  // `/*My */` is a comment, and only `/*M! */` runs.
            182,  // `--` and a no-break space is no comment in MySQL.
            353,  // `/*/` does not end the comment that it opens.
            870,  // `]]` in a `[name]` is a part of the name.
            2881, // A literal in `/*! */` holds the `*/`.
        ],
        sql::check,
    );
}

#[test]
fn a_cut_or_changed_frame_is_never_a_whole_frame() {
    dst::run(
        "-p reproit-proxy --test fuzz_invariants whole_frame",
        &[
            0,   // A second Transfer-Encoding header.
            4,   // An HTTP head over the limit that came in one read.
            14,  // A length with a `+`.
            16,  // A chunk size with a `+`.
            62,  // The reset bits again in packet 257 of a SQL Server message.
            220, // A NATS line at the limit, cut before its LF.
        ],
        frames::check,
    );
}

#[test]
fn a_cut_or_changed_body_is_never_a_whole_request() {
    dst::run(
        "-p reproit-proxy --test fuzz_invariants whole_request",
        &[
            0, // Missing or extra bytes in Postgres, SQL Server PLP, and Kafka requests.
            1, // A Kafka topic that is not UTF-8.
        ],
        bodies::check,
    );
}

#[test]
fn a_cut_connection_leaves_no_effect() {
    dst::run(
        "-p reproit-proxy --test fuzz_invariants connection",
        &[
            29,     // A chunk size with a `+` became an effect.
            1306,   // A Kafka topic that is not UTF-8 panicked in replay.
            34_620, // The test wanted rows for SQL that is only a comment.
            43_830, // The same, with a quote in the comment.
        ],
        |rng| {
            if rng.below(SESSION_SHARE) == 0 {
                sessions::check(rng);
            }
        },
    );
}
