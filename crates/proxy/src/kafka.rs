//! The Kafka proxy. Placeholder until the proxy lands: it closes every connection.

use std::sync::Arc;

use tokio::net::TcpStream;

use crate::{Hub, Mode, Stats, WireProxy};

pub struct KafkaProxy {
    pub mode: Mode,
}

impl WireProxy for KafkaProxy {
    async fn handle(
        self: Arc<Self>,
        client: TcpStream,
        _hub: Arc<dyn Hub>,
        _stats: Arc<Stats>,
    ) -> std::io::Result<()> {
        drop(client);
        Ok(())
    }
}
