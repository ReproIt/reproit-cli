//! Placeholder: relays bytes unchanged in record mode and closes the connection in replay mode.
//! The real Mysql proxy replaces this file.

use std::sync::Arc;

use tokio::io::copy_bidirectional;
use tokio::net::TcpStream;

use crate::{Hub, Mode, Stats, WireProxy, connect_upstream};

pub struct MysqlProxy {
    pub mode: Mode,
}

impl WireProxy for MysqlProxy {
    async fn handle(
        self: Arc<Self>,
        mut client: TcpStream,
        _hub: Arc<dyn Hub>,
        stats: Arc<Stats>,
    ) -> std::io::Result<()> {
        match &self.mode {
            Mode::Record { upstream, .. } => {
                let mut server = connect_upstream(upstream, &stats).await?;
                copy_bidirectional(&mut client, &mut server).await.map(drop)
            }
            Mode::Replay => Ok(()),
        }
    }
}
