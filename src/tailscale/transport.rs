use super::auth::{self, Identity};
use anyhow::{Result, ensure};
use std::{
    net::{IpAddr, SocketAddr},
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UnixStream},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct LocalApi {
    socket: std::path::PathBuf,
    http: reqwest::Client,
}
impl LocalApi {
    pub fn new(socket: &Path) -> Result<Self> {
        Ok(Self {
            socket: socket.into(),
            http: reqwest::Client::builder()
                .unix_socket(socket)
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }
    pub async fn get(&self, path: &str) -> Result<serde_json::Value> {
        let result = async {
            let response = self
                .http
                .get(format!("http://local-tailscaled.sock{path}"))
                .send()
                .await?;
            ensure!(response.status().is_success(), "LocalAPI request refused");
            Ok(response.json().await?)
        }
        .await;
        result.map_err(|_: anyhow::Error| anyhow::anyhow!("Tailscale LocalAPI failed"))
    }
    pub async fn whois(&self, ip: IpAddr) -> Result<Identity> {
        auth::decode(
            &self
                .get(&format!(
                    "/localapi/v0/whois?addr={}",
                    ip.to_string().replace(':', "%3A")
                ))
                .await?,
        )
    }
    pub async fn dial(&self, ip: IpAddr, port: u16) -> Result<UnixStream> {
        ensure!(port != 0, "Invalid tailnet port");
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut stream = UnixStream::connect(&self.socket).await?;
            stream.write_all(format!("POST /localapi/v0/dial HTTP/1.1\r\nHost: local-tailscaled.sock\r\nConnection: upgrade\r\nUpgrade: ts-dial\r\nDial-Host: {ip}\r\nDial-Port: {port}\r\nDial-Network: tcp\r\nContent-Length: 0\r\n\r\n").as_bytes()).await?;
            let head = read_head(&mut stream).await?;
            ensure!((head.starts_with("HTTP/1.1 101 ") || head.starts_with("HTTP/1.0 101 ")) && head.lines().any(|l| l.eq_ignore_ascii_case("upgrade: ts-dial")), "Tailnet upgrade refused");
            Ok(stream)
        }).await.map_err(|_| anyhow::anyhow!("Tailnet dial timed out"))?
    }
}
// Read exactly the header, preserving all upgraded bytes (including coalesced packets).
pub async fn read_head<S: tokio::io::AsyncRead + Unpin>(s: &mut S) -> Result<String> {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        ensure!(bytes.len() < 8192, "HTTP header too large");
        bytes.push(s.read_u8().await?);
    }
    Ok(String::from_utf8(bytes)?)
}
#[derive(Clone)]
pub struct PinnedService {
    api: LocalApi,
    ip: IpAddr,
    id: String,
    expected: String,
    pub authority: String,
    port: u16,
}
impl PinnedService {
    pub async fn new(api: LocalApi, url: &str, expected: &str) -> Result<Self> {
        let u = reqwest::Url::parse(url)
            .map_err(|_| anyhow::anyhow!("Invalid Mattermost service URL"))?;
        ensure!(
            u.scheme() == "https" && u.username().is_empty() && u.password().is_none(),
            "TSNET service auth requires HTTPS without credentials"
        );
        let host = u
            .host_str()
            .ok_or_else(|| anyhow::anyhow!("Missing service host"))?;
        let port = u.port_or_known_default().unwrap_or(443);
        let ip = auth::resolve_peer(&api.get("/localapi/v0/status").await?, host)?;
        let identity = api.whois(ip).await?;
        auth::verify(&identity, expected, None)?;
        Ok(Self {
            api,
            ip,
            id: identity.id,
            expected: expected.into(),
            authority: format!("{host}:{port}"),
            port,
        })
    }
    pub async fn dial(&self) -> Result<UnixStream> {
        auth::verify(
            &self.api.whois(self.ip).await?,
            &self.expected,
            Some(&self.id),
        )?;
        let stream = self.api.dial(self.ip, self.port).await?;
        auth::verify(
            &self.api.whois(self.ip).await?,
            &self.expected,
            Some(&self.id),
        )?;
        Ok(stream)
    }
}
pub struct Proxy {
    pub address: SocketAddr,
    stop: CancellationToken,
    task: JoinHandle<()>,
}
impl Proxy {
    pub async fn start(pin: PinnedService) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    Some(_) = connections.join_next(), if !connections.is_empty() => {},
                    accepted = listener.accept() => {
                        let Ok((mut client,_)) = accepted else { break };
                        let pin = pin.clone();
                        connections.spawn(async move {
                            let established = tokio::time::timeout(Duration::from_secs(25), async {
                                let head = read_head(&mut client).await?;
                                ensure!(head.lines().next() == Some(&format!("CONNECT {} HTTP/1.1",pin.authority)), "Unexpected proxy destination");
                                pin.dial().await
                            }).await;
                            match established {
                                Ok(Ok(mut upstream)) => {
                                    if client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await.is_ok() { let _ = tokio::io::copy_bidirectional(&mut client,&mut upstream).await; }
                                }
                                _ => {
                                    tracing::warn!("[tsnet] Mattermost connection denied: verification or dial failed");
                                    let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await;
                                }
                            }
                        });
                    }
                }
            }
            connections.shutdown().await;
        });
        Ok(Self {
            address,
            stop,
            task,
        })
    }
    pub async fn close(&mut self) {
        self.stop.cancel();
        let _ = (&mut self.task).await;
    }
}
impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.cancel();
        self.task.abort();
    }
}
/// WSS uses the very same CONNECT proxy as REST, retaining TLS name verification.
pub async fn connect_proxy(address: SocketAddr, url: &str) -> Result<TcpStream> {
    let u = reqwest::Url::parse(url)?;
    let authority = format!(
        "{}:{}",
        u.host_str()
            .ok_or_else(|| anyhow::anyhow!("Missing host"))?,
        u.port_or_known_default().unwrap_or(443)
    );
    let mut stream = TcpStream::connect(address).await?;
    stream
        .write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes())
        .await?;
    ensure!(
        read_head(&mut stream).await?.starts_with("HTTP/1.1 200 "),
        "Service proxy refused WSS"
    );
    Ok(stream)
}
