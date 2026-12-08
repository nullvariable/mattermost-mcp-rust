use super::{auth::Config, transport::LocalApi};
use anyhow::{Result, ensure};
use std::{
    ffi::OsString,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

pub struct Node {
    pub api: LocalApi,
    shutdown: CancellationToken,
    pub dead: CancellationToken,
    monitor: tokio::task::JoinHandle<()>,
    state: PathBuf,
    socket: PathBuf,
    path: OsString,
    locked: bool,
}
fn command(binary: &str, state: &Path, path: &OsString) -> Command {
    let mut cmd = Command::new(binary);
    cmd.env_clear()
        .env("PATH", path)
        .env("HOME", state)
        .env("XDG_CACHE_HOME", state)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd
}
impl Node {
    pub async fn start(config: &Config) -> Result<Self> {
        Self::start_with_path(config, std::env::var_os("PATH").unwrap_or_default()).await
    }
    pub async fn start_with_path(config: &Config, path: OsString) -> Result<Self> {
        Self::start_cancellable(config, path, CancellationToken::new()).await
    }
    pub async fn start_cancellable(
        config: &Config,
        path: OsString,
        stop: CancellationToken,
    ) -> Result<Self> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&config.state_dir)?;
        let state = std::fs::canonicalize(&config.state_dir)?;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700))?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(state.join("owner.lock"))
            .map_err(|_| anyhow::anyhow!("Tailscale state is already owned; inspect owner.lock"))?;
        // Guard covers errors before the child exists too.
        struct Lock(Option<PathBuf>);
        impl Drop for Lock {
            fn drop(&mut self) {
                if let Some(path) = &self.0 {
                    let _ = std::fs::remove_dir(path);
                }
            }
        }
        let mut lock = Lock(Some(state.join("owner.lock")));
        let fresh = match std::fs::metadata(state.join("tailscaled.state")) {
            Ok(_) => false,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(e) => return Err(e.into()),
        };
        let socket = state.join("tailscaled.sock");
        let api = LocalApi::new(&socket)?;
        let mut child = command("tailscaled", &state, &path)
            .args([
                "--tun=userspace-networking".into(),
                format!("--state={}", state.join("tailscaled.state").display()),
                format!("--statedir={}", state.display()),
                format!("--socket={}", socket.display()),
                "--port=0".into(),
                "--no-logs-no-support".into(),
            ])
            .spawn()
            .map_err(|_| anyhow::anyhow!("Could not start child tailscaled"))?;
        lock.0 = None;
        let shutdown = CancellationToken::new();
        let dead = CancellationToken::new();
        let child_stop = shutdown.clone();
        let child_dead = dead.clone();
        let monitor = tokio::spawn(async move {
            tokio::select! {
                _ = child.wait() => { child_dead.cancel(); },
                _ = child_stop.cancelled() => {
                    if let Some(id) = child.id() {
                        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(id as i32), nix::sys::signal::Signal::SIGTERM);
                    }
                    if tokio::time::timeout(Duration::from_secs(3), child.wait()).await.is_err() { let _ = child.kill().await; }
                }
            }
        });
        let mut node = Self {
            api,
            shutdown,
            dead,
            monitor,
            state,
            socket,
            path,
            locked: true,
        };
        let startup = async {
            let mut ready = false;
            for _ in 0..100 {
                ensure!(
                    !node.dead.is_cancelled(),
                    "Child tailscaled exited during startup"
                );
                if node.api.get("/localapi/v0/status").await.is_ok() {
                    ready = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            ensure!(ready, "Child tailscaled LocalAPI did not become ready");
            if let Err(e) = node.cli(&["serve".into(), "reset".into()]).await {
                if !fresh {
                    return Err(e);
                }
                tracing::warn!(
                    "[tsnet] Serve reset failed with no prior state; proceeding to join"
                );
            }
            let dir = tempfile::Builder::new()
                .prefix("join-")
                .tempdir_in(&node.state)?;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
            let key = dir.path().join("authkey");
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&key)?;
            file.write_all(config.auth_key.as_bytes())?;
            drop(file);
            let mut args = vec![
                "up".into(),
                format!("--auth-key=file:{}", key.display()),
                format!("--hostname={}", config.hostname),
                "--accept-dns=false".into(),
                "--timeout=30s".into(),
            ];
            if let Some(url) = &config.control_url {
                args.push(format!("--login-server={url}"));
            }
            node.cli(&args).await?;
            drop(dir);
            Ok(())
        };
        let startup = tokio::select! { result = startup => result, _ = stop.cancelled() => Err(anyhow::anyhow!("Tailscale startup cancelled")), _ = node.dead.cancelled() => Err(anyhow::anyhow!("Child tailscaled exited during startup")) };
        if let Err(e) = startup {
            node.close().await;
            return Err(e);
        }
        Ok(node)
    }
    pub async fn cli(&self, args: &[String]) -> Result<()> {
        let mut child = command("tailscale", &self.state, &self.path)
            .arg(format!("--socket={}", self.socket.display()))
            .args(args)
            .spawn()
            .map_err(|_| anyhow::anyhow!("Could not start tailscale CLI"))?;
        match tokio::time::timeout(Duration::from_secs(35), child.wait()).await {
            Ok(Ok(status)) if status.success() => Ok(()),
            _ => {
                let _ = child.kill().await;
                anyhow::bail!(
                    "Tailscale command failed or timed out; check key, ACLs, HTTPS availability and binary version"
                )
            }
        }
    }
    pub async fn serve(&self, port: u16, local: u16) -> Result<()> {
        self.cli(&[
            "serve".into(),
            "--bg".into(),
            format!("--https={port}"),
            format!("http://127.0.0.1:{local}"),
        ])
        .await
    }
    pub async fn exited(&self) {
        self.dead.cancelled().await;
    }
    pub async fn close(&mut self) {
        if !self.locked {
            return;
        }
        self.shutdown.cancel();
        let _ = (&mut self.monitor).await;
        let _ = std::fs::remove_dir(self.state.join("owner.lock"));
        self.locked = false;
    }
}
impl Drop for Node {
    fn drop(&mut self) {
        if self.locked {
            // Cancellation/panic fallback: ask the monitor to terminate the child.
            self.shutdown.cancel();
            // Preserve lock on abnormal cancellation until supervisor verifies death.
        }
    }
}
