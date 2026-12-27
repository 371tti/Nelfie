use std::{net::SocketAddr, sync::Arc};

use anyhow::Context;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use voicevox_engine_lite::Engine;

pub async fn serve(address: SocketAddr, engine: Arc<Engine>) -> anyhow::Result<()> {
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("failed to bind {address}"))?;
    tracing::info!(%address, "VOICEVOX ENGINE LITE HTTP server is listening");

    loop {
        let (stream, peer_addr) = listener.accept().await?;
        tracing::debug!(%peer_addr, "HTTP connection accepted");
        let engine = Arc::clone(&engine);
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                crate::routes::handle(Arc::clone(&engine), request, peer_addr)
            });
            if let Err(error) = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
            {
                tracing::debug!(%peer_addr, %error, "HTTP connection closed with a transport error");
            }
        });
    }
}
