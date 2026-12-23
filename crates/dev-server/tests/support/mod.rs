//! A dev server for a test, on a port the system chooses.

use pledgepack_core::BuildEngine;
use pledgepack_core::config::PledgeConfig;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

/// Start the server and return the port it is bound to. Choosing a free port
/// first and starting the server later lets another program take the port in
/// between, and the test would talk to that one.
pub async fn serve(mut config: PledgeConfig) -> (u16, JoinHandle<()>) {
    config.dev_server.port = 0;
    let engine = BuildEngine::new(Arc::new(config.clone()));
    let (tx, rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(async move {
        let tell = |bound: &[std::net::SocketAddr]| {
            let _ = tx.send(bound[0].port());
        };
        if let Err(e) = pledgepack_dev_server::serve_and_tell(engine, &config, tell).await {
            eprintln!("the dev server stopped: {e:#}");
        }
    });
    let port = tokio::time::timeout(Duration::from_secs(60), rx)
        .await
        .expect("the dev server did not start in time")
        .expect("the dev server did not start");
    (port, handle)
}
