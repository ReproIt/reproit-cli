use std::time::Duration;

use serde_json::json;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const SENDER: &str = "todo@example.test";

/// Sends through Mailpit's HTTP API. A non-2xx answer is an error.
#[derive(Clone)]
pub struct Mailer {
    http: reqwest::Client,
    base_url: String,
}

impl Mailer {
    pub fn new(base_url: String) -> Result<Self, reqwest::Error> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()?,
            base_url,
        })
    }

    pub async fn send_new_todo(&self, to: &str, title: &str) -> Result<(), reqwest::Error> {
        let body = json!({
            "From": { "Email": SENDER },
            "To": [{ "Email": to }],
            "Subject": "New todo",
            "Text": title,
        });
        self.http
            .post(format!("{}/api/v1/send", self.base_url))
            .json(&body)
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
}
