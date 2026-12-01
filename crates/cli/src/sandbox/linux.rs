//! Linux: a seccomp filter that makes every socket other than a Unix socket
//! fail with `EACCES`, and blocks `io_uring`, which could open sockets
//! without the `socket` call. A filter needs no privileges and works where
//! unprivileged user namespaces are disabled (Ubuntu 24.04 with `AppArmor`).

use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;

use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

pub fn apply(_: &Path) -> Result<(), String> {
    filter().map_err(|reason| format!("cannot apply the seccomp filter: {reason}"))
}

fn filter() -> Result<(), Box<dyn Error>> {
    let af_unix = u64::try_from(libc::AF_UNIX)?;
    let not_unix = SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, af_unix)?;
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    rules.insert(libc::SYS_socket, vec![SeccompRule::new(vec![not_unix])?]);
    // An empty rule list matches every call.
    rules.insert(libc::SYS_io_uring_setup, Vec::new());
    let arch = TargetArch::try_from(std::env::consts::ARCH)?;
    let action = SeccompAction::Errno(u32::try_from(libc::EACCES)?);
    let filter = SeccompFilter::new(rules, SeccompAction::Allow, action, arch)?;
    let program: BpfProgram = filter.try_into()?;
    Ok(seccompiler::apply_filter(&program)?)
}
