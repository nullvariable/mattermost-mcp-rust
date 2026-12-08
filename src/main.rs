use mattermost_mcp::{client::Client, config::Config, server::Server};
use rmcp::{ServiceExt, model::ServerNotification};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter("mattermost_mcp=info,rmcp=warn")
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    if let Err(error) = run().await {
        eprintln!("mattermost-mcp: {error}");
        std::process::exit(1);
    }
}
async fn run() -> anyhow::Result<()> {
    let env: std::collections::HashMap<String, String> = std::env::vars().collect();
    let config = Config::from_map(env.clone())?;
    let env = Config::load_environment(env);
    let tsnet =
        mattermost_mcp::tailscale::auth::Config::parse(&env, &config.state_dir, &config.channel)?;
    std::fs::create_dir_all(&config.state_dir)?;
    std::fs::create_dir_all(&config.dedup_dir)?;
    if let Some(tsnet) = tsnet {
        return mattermost_mcp::tailscale::runtime::run(config, tsnet).await;
    }
    let client = Client::new(config)?;
    let server = Server::new(client.clone());
    let service = server.clone().serve(rmcp::transport::stdio()).await?;
    let peer = service.peer().clone();
    let stop = CancellationToken::new();
    let (tx, mut rx) = tokio::sync::mpsc::channel(512);
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move {
        client.run(tx, worker_stop).await;
    });
    let inbound_server = server.clone();
    let inbound = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            if let Some(n) = inbound_server.inbound(event).await
                && peer
                    .send_notification(ServerNotification::CustomNotification(n))
                    .await
                    .is_err()
            {
                break;
            }
        }
    });
    tokio::select! { result = service.waiting() => { result?; }, _ = tokio::signal::ctrl_c() => {} }
    stop.cancel();
    worker.await?;
    inbound.abort();
    server.stop_typing().await;
    Ok(())
}
