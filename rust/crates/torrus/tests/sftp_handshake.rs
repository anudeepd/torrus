use std::collections::HashMap;

use russh_sftp::protocol::{StatusCode, Version};
use russh_sftp::server::Handler;

struct Mini;

impl Handler for Mini {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }
}

#[tokio::test]
async fn sftp_server_handshake_round_trip() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        russh_sftp::server::run(server_io, Mini).await;
    });
    let _session = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        russh_sftp::client::SftpSession::new(client_io),
    )
    .await
    .expect("handshake timed out")
    .expect("handshake failed");
}
