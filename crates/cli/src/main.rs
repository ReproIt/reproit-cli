//! The `reproit` binary.

fn main() {
    let args: Vec<String> = std::env::args().collect();
    #[cfg(target_os = "linux")]
    if let Some(code) = reproit_cli::app::exec_tied(&args) {
        std::process::exit(code);
    }
    let code = match reproit_cli::cli::parse(&args) {
        Ok(invocation) => reproit_cli::cli::run(invocation),
        Err(err) => {
            // Help and version print to stdout and succeed. Usage errors exit 2.
            let code = if err.use_stderr() { 2 } else { 0 };
            let _ = err.print();
            code
        }
    };
    std::process::exit(code);
}
