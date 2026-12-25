//! Child test processes. `run_op` and jobs read the env once per process, so their tests run in a
//! new one.

use std::process::Output;

/// Runs one `child_*` test in a new process and returns how it ended.
pub async fn child_output(test: &str, addr: &str, envs: &[(&str, &str)]) -> Output {
    let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", test, "--nocapture"]);
    cmd.env("REPROIT_TEST_CHILD", "1").env("REPROIT_CONTROL", addr);
    cmd.envs(envs.iter().copied()).output().await.unwrap()
}

/// [`child_output`] for a child test that must pass.
pub async fn child(test: &str, addr: &str, envs: &[(&str, &str)]) {
    let out = child_output(test, addr, envs).await;
    let lossy = |bytes| String::from_utf8_lossy(bytes).into_owned();
    assert!(out.status.success(), "{}{}", lossy(&out.stdout), lossy(&out.stderr));
}

pub fn in_child() -> bool {
    std::env::var_os("REPROIT_TEST_CHILD").is_some()
}
