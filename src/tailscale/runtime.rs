use super::{
    auth,
    http::Listener,
    node::Node,
    transport::{PinnedService, Proxy},
};
use crate::{client::Client, config::Config, server::Server};
use anyhow::Result;
use rmcp::ServiceExt;
use tokio_util::sync::CancellationToken;

pub async fn run(config: Config, ts: auth::Config) -> Result<()> {
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let stop = CancellationToken::new();
    let signal_stop = stop.clone();
    let signal_task = tokio::spawn(async move {
        tokio::select! { _ = interrupt.recv() => {}, _ = terminate.recv() => {} }
        signal_stop.cancel();
    });
    // Abort the signal task on startup errors as well as normal shutdown.
    struct Signals(tokio::task::JoinHandle<()>);
    impl Drop for Signals {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _signals = Signals(signal_task);
    let mut node = Node::start_cancellable(
        &ts,
        std::env::var_os("PATH").unwrap_or_default(),
        stop.clone(),
    )
    .await?;
    let mut proxy = None;
    let mut listener = None;
    let mut tasks = tokio::task::JoinSet::new();
    let mut server_handle = None;
    let dead = node.dead.clone();
    let work = async {
        if let Some(expected) = &ts.expected_device {
            let pin = PinnedService::new(node.api.clone(), &config.url, expected)
                .await
                .map_err(|_| anyhow::anyhow!("Mattermost tailnet device verification failed"))?;
            proxy = Some(Proxy::start(pin).await?);
        }
        let client = Client::with_proxy(config, proxy.as_ref().map(|p| p.address))?;
        // Do not publish Serve until Mattermost startup succeeds.
        client.bot_id().await?;
        let (notifications, _) = tokio::sync::broadcast::channel(512);
        let server =
            Server::new(client.clone()).with_notifications(notifications.clone(), stop.clone());
        server_handle = Some(server.clone());
        if let Some(port) = ts.port {
            listener =
                Some(Listener::start(node.api.clone(), ts.allow.clone(), server.clone()).await?);
            node.serve(port, listener.as_ref().unwrap().port).await?;
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel(512);
        let cancel = stop.clone();
        tasks.spawn(async move {
            client.run(tx, cancel).await;
        });
        let inbound_server = server.clone();
        tasks.spawn(async move {
            while let Some(event) = rx.recv().await {
                if let Some(n) = inbound_server.inbound(event).await {
                    let _ = notifications.send(n);
                }
            }
        });
        let stdio = async move {
            let service = server.serve(rmcp::transport::stdio()).await?;
            service.waiting().await?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::pin!(stdio);
        tokio::select! {
            _ = node.exited() => anyhow::bail!("[tsnet] child tailscaled exited; terminating bridge"),
            result = &mut stdio => {
                if ts.port.is_none() { result?; }
                else { tokio::select! { _ = node.exited() => anyhow::bail!("[tsnet] child tailscaled exited; terminating bridge"), _ = stop.cancelled() => {} } }
            }
        }
        Ok(())
    };
    let result = tokio::select! { result = work => result, _ = stop.cancelled() => Ok(()), _ = dead.cancelled() => Err(anyhow::anyhow!("[tsnet] child tailscaled exited; terminating bridge")) };
    stop.cancel();
    if let Some(ref server) = server_handle {
        server.stop_typing().await;
    }
    if let Some(ref mut listener) = listener {
        listener.close().await;
    }
    if let Some(ref mut proxy) = proxy {
        proxy.close().await;
    }
    tasks.shutdown().await;
    node.close().await;
    result
}
