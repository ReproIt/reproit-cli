//! Linux: a seccomp filter that makes every socket other than a Unix socket
//! fail with `EACCES`, and blocks `io_uring`, which could open sockets
//! without the `socket` call. A filter needs no privileges and works where
//! unprivileged user namespaces are disabled (Ubuntu 24.04 with `AppArmor`).
//!
//! The CLI starts itself as a helper (`reproit __sandbox`). The helper
//! applies the filter and then replaces itself with the app, so the app and
//! every process it starts keep the filter.

use std::collections::BTreeMap;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, ExitCode};

use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

/// `args`: the replay directory, the project root, `--`, then the app argv.
pub fn run_helper(args: &[String]) -> ExitCode {
    let Some(split) = args.iter().position(|arg| arg == "--") else {
        eprintln!("error: sandbox helper: missing --");
        return ExitCode::from(2);
    };
    let Some((program, rest)) = args[split + 1..].split_first() else {
        eprintln!("error: sandbox helper: no program");
        return ExitCode::from(2);
    };
    if let Err(reason) = apply_filter() {
        eprintln!("error: sandbox: cannot apply the seccomp filter: {reason}");
        return ExitCode::from(126);
    }
    let error = Command::new(program).args(rest).exec();
    eprintln!("error: sandbox: cannot start {program}: {error}");
    ExitCode::from(127)
}

fn apply_filter() -> Result<(), String> {
    let not_unix = SeccompCondition::new(
        0,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::Ne,
        u64::try_from(libc::AF_UNIX).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    rules.insert(
        libc::SYS_socket,
        vec![SeccompRule::new(vec![not_unix]).map_err(|e| e.to_string())?],
    );
    // An empty rule list matches every call.
    rules.insert(libc::SYS_io_uring_setup, Vec::new());
    let arch = TargetArch::try_from(std::env::consts::ARCH).map_err(|e| e.to_string())?;
    let errno = u32::try_from(libc::EACCES).map_err(|e| e.to_string())?;
    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow,
        SeccompAction::Errno(errno),
        arch,
    )
    .map_err(|e| e.to_string())?;
    let program: BpfProgram = filter
        .try_into()
        .map_err(|e: seccompiler::BackendError| e.to_string())?;
    seccompiler::apply_filter(&program).map_err(|e| e.to_string())
}
