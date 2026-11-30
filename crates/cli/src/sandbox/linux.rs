//! Linux: a seccomp filter that makes every socket other than a Unix socket
//! fail with `EACCES`, and blocks `io_uring`, which could open sockets
//! without the `socket` call. A filter needs no privileges and works where
//! unprivileged user namespaces are disabled (Ubuntu 24.04 with `AppArmor`).

use std::collections::BTreeMap;
use std::path::Path;

use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

pub fn apply(_: &Path) -> Result<(), String> {
    filter().map_err(|reason| format!("cannot apply the seccomp filter: {reason}"))
}

fn filter() -> Result<(), String> {
    let af_unix = u64::try_from(libc::AF_UNIX).map_err(|e| e.to_string())?;
    let not_unix = SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, af_unix)
        .map_err(|e| e.to_string())?;
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    let socket_rule = SeccompRule::new(vec![not_unix]).map_err(|e| e.to_string())?;
    rules.insert(libc::SYS_socket, vec![socket_rule]);
    // An empty rule list matches every call.
    rules.insert(libc::SYS_io_uring_setup, Vec::new());
    let arch = TargetArch::try_from(std::env::consts::ARCH).map_err(|e| e.to_string())?;
    let errno = u32::try_from(libc::EACCES).map_err(|e| e.to_string())?;
    let action = SeccompAction::Errno(errno);
    let filter =
        SeccompFilter::new(rules, SeccompAction::Allow, action, arch).map_err(|e| e.to_string())?;
    let program: BpfProgram = filter
        .try_into()
        .map_err(|e: seccompiler::BackendError| e.to_string())?;
    seccompiler::apply_filter(&program).map_err(|e| e.to_string())
}
