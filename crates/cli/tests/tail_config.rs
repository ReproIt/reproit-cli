use reproit_cli::config::Config;

fn tail(text: &str) -> anyhow::Result<(u64, u64)> {
    Config::parse(text).map(|c| (c.trace.tail_capture_secs, c.trace.tail_buffer_mb))
}

#[test]
fn tail_capture_defaults_off_and_rejects_values_out_of_range() {
    assert_eq!(tail("").unwrap(), (0, 32));
    assert_eq!(tail("[trace]\ntail_capture_secs = 300").unwrap(), (300, 32));
    assert_eq!(tail("[trace]\ntail_buffer_mb = 1024").unwrap(), (0, 1024));
    for bad in [
        "[trace]\ntail_capture_secs = 301",
        "[trace]\ntail_buffer_mb = 0",
        "[trace]\ntail_buffer_mb = 1025",
    ] {
        assert!(tail(bad).is_err(), "{bad}");
    }
}
