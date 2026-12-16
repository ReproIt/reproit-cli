//! Notice and cloud URLs: userinfo is refused on every channel, and plain http needs loopback.

use reproit_cli::config::Config;

/// Userinfo in front of a loopback name must not pass as loopback, in any channel.
#[test]
fn notice_urls_with_userinfo_are_refused_on_every_channel() {
    let bad = [
        "http://localhost:18306@10.0.0.1:18306/hook",
        "http://user@localhost/hook",
        "http://user:pw@127.0.0.1/hook",
        "http://127.0.0.1@10.0.0.1/hook",
        "https://user:pw@hooks.slack.com/s",
        "http://10.0.0.1/hook",
        "http://localhost.evil.example/hook",
        "not a url",
    ];
    let slack = Config::parse("[notify]\nslack_webhook_env = \"S\"").unwrap().notify;
    for url in bad {
        let env = |_: &str| Some(url.to_owned());
        assert!(slack.targets(env).is_err(), "slack accepted {url}");
        let linear =
            format!("[notify.linear]\napi_key_env = \"K\"\nteam_id = \"t\"\nurl = {url:?}");
        let jira = format!(
            "[notify.jira]\nurl = {url:?}\nproject = \"P\"\nemail = \"e\"\ntoken_env = \"T\""
        );
        let cloud = format!("[sink]\nkind = \"cloud\"\ncloud_url = {url:?}");
        for text in [linear, jira, cloud] {
            assert!(Config::parse(&text).is_err(), "accepted {url} in {text}");
        }
    }
    let good = |_: &str| Some("http://localhost:18306/hook".to_owned());
    assert_eq!(slack.targets(good).unwrap().len(), 1);
}
