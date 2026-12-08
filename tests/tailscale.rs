mod common;
use mattermost_mcp::tailscale::{
    auth::{self, Config},
    node::Node,
    transport::{LocalApi, PinnedService, Proxy, read_head},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UnixListener},
    task::JoinHandle,
};

fn env() -> HashMap<String, String> {
    [
        ("AUTHKEY", "tskey-auth-PLACEHOLDER"),
        ("LISTEN", ":8443"),
        ("ALLOW", "*"),
    ]
    .into_iter()
    .map(|(k, v)| (format!("MATTERMOST_TSNET_{k}"), v.into()))
    .collect()
}
fn parse(env: &HashMap<String, String>) -> anyhow::Result<Option<Config>> {
    Config::parse(env, Path::new("/state"), "abcdefgh1234")
}
fn raw() -> Value {
    json!({"Node":{"StableID":"node-fixture","Hostinfo":{"Hostname":"mm-device"},"Tags":[]},"UserProfile":{"LoginName":"agent@example.invalid"}})
}
#[test]
fn config_defaults_and_independent_halves() {
    assert!(parse(&HashMap::new()).unwrap().is_none());
    let c = parse(&env()).unwrap().unwrap();
    assert_eq!(c.port, Some(8443));
    assert_eq!(c.hostname, "mattermost-mcp-abcdefgh");
    assert_eq!(c.state_dir, Path::new("/state/tsnet"));
    let mut e = env();
    e.remove("MATTERMOST_TSNET_LISTEN");
    e.remove("MATTERMOST_TSNET_ALLOW");
    e.insert(
        "MATTERMOST_TSNET_EXPECT_MM_DEVICE".into(),
        " MM-DEVICE. ".into(),
    );
    assert!(parse(&e).unwrap().unwrap().port.is_none());
}
#[test]
fn config_rejects_empty_unknown_orphan_and_bad_values_without_echo() {
    for (key, value) in [
        ("AUTHKEY", ""),
        ("ALLOW", " "),
        ("HOSTNAME", ""),
        ("STATE_DIR", " "),
        ("EXPECT_MM_DEVICE", ""),
        ("CONTROL_URL", ""),
        ("TYPO", "tskey-auth-PLACEHOLDER"),
        ("AUTHKEY", "bad"),
        ("LISTEN", ":0"),
        ("LISTEN", ":65536"),
        ("LISTEN", ":+5"),
        ("LISTEN", "0.0.0.0:8443"),
        ("LISTEN", ":1.0"),
        ("ALLOW", "*,"),
        ("ALLOW", "tag:tag:x"),
        ("HOSTNAME", "a.b"),
        ("HOSTNAME", "-x"),
        ("EXPECT_MM_DEVICE", "x.."),
        ("CONTROL_URL", "file:///fixture"),
        ("CONTROL_URL", "https://user:pass@example.invalid"),
        ("CONTROL_URL", "https://example.invalid/#x"),
    ] {
        let mut e = env();
        e.insert(format!("MATTERMOST_TSNET_{key}"), value.into());
        let err = parse(&e)
            .err()
            .unwrap_or_else(|| panic!("accepted {key}={value}"));
        assert!(!err.to_string().contains("PLACEHOLDER"));
    }
    for key in ["AUTHKEY", "LISTEN", "ALLOW"] {
        let mut e = env();
        e.remove(&format!("MATTERMOST_TSNET_{key}"));
        assert!(parse(&e).is_err());
    }
    for key in ["AUTHKEY", "STATE_DIR"] {
        assert!(
            parse(&HashMap::from([(
                format!("MATTERMOST_TSNET_{key}"),
                "value".into()
            )]))
            .is_err()
        );
    }
    let mut e = env();
    e.insert("MATTERMOST_TSNET_LISTEN".into(), ":00008443".into());
    assert_eq!(parse(&e).unwrap().unwrap().port, Some(8443));
}
#[test]
fn allow_grammar_identity_schema_and_exact_matching() {
    let i = auth::decode(&raw()).unwrap();
    for r in [
        "*",
        "user:agent@example.invalid",
        "device:MM-DEVICE",
        "tag:other, device:mm-device",
    ] {
        assert!(auth::allowed(&i, &auth::parse_allow(r).unwrap()));
    }
    for r in [
        "user:Agent@example.invalid",
        "user:agent",
        "device:mm",
        "tag:agents",
    ] {
        assert!(!auth::allowed(&i, &auth::parse_allow(r).unwrap()));
    }
    for r in [
        "",
        "user:",
        "user:a b",
        "user:a:b",
        "device:",
        "device:x.",
        "tag:tag:x",
        "*,",
        "email:x",
    ] {
        assert!(auth::parse_allow(r).is_err());
    }
    let mut v = raw();
    v["Node"]["Tags"] = json!(["tag:agents"]);
    let i = auth::decode(&v).unwrap();
    assert!(!auth::allowed(
        &i,
        &auth::parse_allow("user:agent@example.invalid").unwrap()
    ));
    assert!(auth::allowed(&i, &auth::parse_allow("tag:agents").unwrap()));
    for bad in [json!({}), json!({"Node":{}})] {
        assert!(auth::decode(&bad).is_err());
    }
    for (key, value) in [
        ("StableID", json!("")),
        ("StableID", json!(1)),
        ("Hostinfo", json!({"Hostname":""})),
        ("Tags", json!(null)),
        ("Tags", json!([1])),
    ] {
        let mut v = raw();
        v["Node"][key] = value;
        assert!(auth::decode(&v).is_err());
    }
}
#[test]
fn service_netmap_resolution_and_pin_rules() {
    let p = json!({"DNSName":"mm-device.example.invalid.","TailscaleIPs":["100.64.0.10"]});
    let status = json!({"Peer":{"one":p}});
    for host in ["100.64.0.10", "mm-device", "MM-DEVICE.EXAMPLE.INVALID."] {
        assert_eq!(
            auth::resolve_peer(&status, host).unwrap().to_string(),
            "100.64.0.10"
        );
    }
    assert!(auth::resolve_peer(&status, "public.example.invalid").is_err());
    assert!(auth::resolve_peer(&json!({"Peer":{"one":p,"two":p}}), "mm-device").is_err());
    let i = auth::decode(&raw()).unwrap();
    assert!(auth::verify(&i, "MM-DEVICE.", Some("node-fixture")).is_ok());
    assert!(auth::verify(&i, "other", None).is_err());
    assert!(auth::verify(&i, "mm-device", Some("replacement")).is_err());
}
struct Fake {
    _dir: tempfile::TempDir,
    api: LocalApi,
    state: Arc<Mutex<Value>>,
    requests: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}
impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Fake {
    async fn new() -> Self {
        let dir = common::tempdir();
        let socket = dir.path().join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let state = Arc::new(Mutex::new(raw()));
        let requests = Arc::new(Mutex::new(vec![]));
        let st = state.clone();
        let rq = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let st = st.clone();
                let rq = rq.clone();
                tokio::spawn(async move {
                    let Ok(head) = read_head(&mut stream).await else {
                        return;
                    };
                    rq.lock().unwrap().push(head.clone());
                    let value = st.lock().unwrap().clone();
                    if head.contains("/dial ") {
                        if value.get("reject_dial").is_some() {
                            let _ = stream
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                                .await;
                            return;
                        }
                        if let Some(replacement) = value.get("replace_after_dial") {
                            *st.lock().unwrap() = replacement.clone();
                        }
                        let _=stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: ts-dial\r\n\r\n").await;
                        if let Some(port) = value["tcp_port"].as_u64() {
                            let mut tcp = TcpStream::connect(("127.0.0.1", port as u16))
                                .await
                                .unwrap();
                            let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
                        } else {
                            let (mut r, mut w) = stream.split();
                            let _ = tokio::io::copy(&mut r, &mut w).await;
                        }
                        return;
                    }
                    if value.get("timeout").is_some() {
                        tokio::time::sleep(Duration::from_secs(6)).await;
                        return;
                    }
                    let status = if value.get("error").is_some() {
                        404
                    } else {
                        200
                    };
                    let body = if head.contains("/status ") {
                        json!({"Peer":{"one":{"DNSName":"mm-device.example.invalid.","TailscaleIPs":["100.64.0.10"]}}}).to_string()
                    } else if value.get("bad_json").is_some() {
                        "bad".into()
                    } else {
                        value.to_string()
                    };
                    let _=stream.write_all(format!("HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await;
                });
            }
        });
        Self {
            api: LocalApi::new(&socket).unwrap(),
            _dir: dir,
            state,
            requests,
            task,
        }
    }
}
#[tokio::test]
async fn unix_localapi_whois_errors_timeout_and_upgrade() {
    let fake = Fake::new().await;
    let ip = "100.64.0.10".parse().unwrap();
    assert_eq!(fake.api.whois(ip).await.unwrap().device, "mm-device");
    fake.api
        .whois("fd7a:115c:a1e0::1".parse().unwrap())
        .await
        .unwrap();
    assert!(
        fake.requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("fd7a%3A115c%3Aa1e0%3A%3A1")
    );
    let mut stream = fake.api.dial(ip, 443).await.unwrap();
    stream.write_all(b"hello").await.unwrap();
    let mut b = [0; 5];
    stream.read_exact(&mut b).await.unwrap();
    assert_eq!(&b, b"hello");
    let requests = fake.requests.lock().unwrap().join("\n");
    assert!(requests.contains("Dial-Host: 100.64.0.10\r\nDial-Port: 443\r\nDial-Network: tcp"));
    for v in [
        json!({"error":true}),
        json!({"bad_json":true}),
        json!({}),
        json!({"Node":{"StableID":"fixture"}}),
    ] {
        *fake.state.lock().unwrap() = v;
        assert!(fake.api.whois(ip).await.is_err());
    }
    *fake.state.lock().unwrap() = json!({"reject_dial":true});
    assert!(fake.api.dial(ip, 443).await.is_err());
    *fake.state.lock().unwrap() = json!({"timeout":true});
    assert!(fake.api.whois(ip).await.is_err());
}
async fn tunnel(proxy: &Proxy, authority: &str) -> String {
    let mut s = TcpStream::connect(proxy.address).await.unwrap();
    s.write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    read_head(&mut s).await.unwrap()
}
#[tokio::test]
async fn service_startup_and_each_dial_fail_closed_before_bytes() {
    let f = Fake::new().await;
    for url in ["http://mm-device", "https://user:password@mm-device"] {
        assert!(
            PinnedService::new(f.api.clone(), url, "mm-device")
                .await
                .is_err()
        );
    }
    assert!(
        PinnedService::new(f.api.clone(), "https://mm-device", "wrong")
            .await
            .is_err()
    );
    let pin = PinnedService::new(f.api.clone(), "https://mm-device", "MM-DEVICE.")
        .await
        .unwrap();
    let mut proxy = Proxy::start(pin).await.unwrap();
    assert!(tunnel(&proxy, "other:443").await.contains("403"));
    assert!(tunnel(&proxy, "mm-device:443").await.contains("200"));
    let mut v = raw();
    v["Node"]["StableID"] = json!("replacement");
    *f.state.lock().unwrap() = v.clone();
    assert!(tunnel(&proxy, "mm-device:443").await.contains("403"));
    let mut after = raw();
    after["replace_after_dial"] = v;
    *f.state.lock().unwrap() = after;
    assert!(tunnel(&proxy, "mm-device:443").await.contains("403"));
    *f.state.lock().unwrap() = json!({"error":true});
    assert!(tunnel(&proxy, "mm-device:443").await.contains("403"));
    proxy.close().await;
    assert!(TcpStream::connect(proxy.address).await.is_err());
}
fn init() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}})
}
fn request(client: &reqwest::Client, url: &str) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header("x-forwarded-for", "100.64.0.10")
        .header("accept", "application/json, text/event-stream")
}
async fn http_fixture() -> (Fake, mattermost_mcp::tailscale::http::Listener) {
    let fake = Fake::new().await;
    let dir = common::tempdir();
    let c = mattermost_mcp::config::Config::from_map(HashMap::from([
        ("MATTERMOST_URL".into(), "http://127.0.0.1:1".into()),
        ("MATTERMOST_BOT_TOKEN".into(), "fixture-token".into()),
        ("MATTERMOST_CHANNEL_ID".into(), "fixture-channel".into()),
        (
            "MATTERMOST_STATE_DIR".into(),
            dir.path().display().to_string(),
        ),
    ]))
    .unwrap();
    let server =
        mattermost_mcp::server::Server::new(mattermost_mcp::client::Client::new(c).unwrap());
    let listener = mattermost_mcp::tailscale::http::Listener::start(
        fake.api.clone(),
        vec!["*".into()],
        server,
    )
    .await
    .unwrap();
    (fake, listener)
}
#[tokio::test]
async fn http_reauth_session_binding_routes_origin_body_and_delete() {
    let (fake, mut listener) = http_fixture().await;
    let c = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/mcp", listener.port);
    assert_eq!(
        c.post(&url).json(&init()).send().await.unwrap().status(),
        403
    );
    for source in ["mm-device", "100.64.0.1, 100.64.0.2", ""] {
        assert_eq!(
            c.post(&url)
                .header("x-forwarded-for", source)
                .json(&init())
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
    }
    assert_eq!(
        request(&c, &url)
            .header("origin", "null")
            .json(&init())
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        request(&c, &url.replace("/mcp", "/other"))
            .json(&init())
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        request(&c, &url)
            .body(vec![b'x'; 1024 * 1024 + 1])
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    let r = request(&c, &url).json(&init()).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let id = r.headers()["mcp-session-id"].to_str().unwrap().to_owned();
    assert!(r.text().await.unwrap().contains("instructions"));
    let list = json!({"jsonrpc":"2.0","id":2,"method":"tools/list"});
    // SDK requires initialized before ordinary requests.
    assert_eq!(
        request(&c, &url)
            .header("mcp-session-id", &id)
            .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .send()
            .await
            .unwrap()
            .status(),
        202
    );
    let r = request(&c, &url)
        .header("mcp-session-id", &id)
        .json(&list)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains("history"));
    fake.state.lock().unwrap()["Node"]["StableID"] = json!("replacement");
    assert_eq!(
        request(&c, &url)
            .header("mcp-session-id", &id)
            .json(&list)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    *fake.state.lock().unwrap() = json!({"error":true});
    assert_eq!(
        request(&c, &url)
            .header("mcp-session-id", &id)
            .json(&list)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    *fake.state.lock().unwrap() = raw();
    assert_eq!(
        c.delete(&url)
            .header("x-forwarded-for", "100.64.0.10")
            .header("mcp-session-id", &id)
            .send()
            .await
            .unwrap()
            .status(),
        202
    );
    assert_eq!(
        request(&c, &url)
            .header("mcp-session-id", &id)
            .json(&list)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    listener.close().await;
}
#[tokio::test]
async fn http_concurrent_session_cap_is_atomic() {
    let (_f, mut listener) = http_fixture().await;
    let c = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/mcp", listener.port);
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..132 {
        let c = c.clone();
        let u = url.clone();
        tasks.spawn(async move {
            let r = request(&c, &u).json(&init()).send().await.unwrap();
            let status = r.status();
            let _ = r.bytes().await;
            status
        });
    }
    let (mut ok, mut full) = (0, 0);
    while let Some(r) = tasks.join_next().await {
        match r.unwrap().as_u16() {
            200 => ok += 1,
            503 => full += 1,
            s => panic!("unexpected {s}"),
        }
    }
    assert_eq!((ok, full), (128, 4));
    listener.close().await;
}
struct Executables {
    _dir: tempfile::TempDir,
    config: Config,
    path: std::ffi::OsString,
}
impl Executables {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = common::tempdir();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        for (name, source) in [
            ("tailscaled", include_str!("fixtures/tailscaled.py")),
            ("tailscale", include_str!("fixtures/tailscale.py")),
        ] {
            let p = bin.join(name);
            std::fs::write(&p, source).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut config = parse(&env()).unwrap().unwrap();
        config.state_dir = dir.path().join("state");
        std::fs::create_dir(&config.state_dir).unwrap();
        Self {
            path: bin.into_os_string(),
            _dir: dir,
            config,
        }
    }
    fn mark(&self, name: &str) {
        std::fs::write(self.config.state_dir.join(name), "").unwrap();
    }
    fn commands(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(self.config.state_dir.join("commands.jsonl"))
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    }
    fn clean(&self) {
        assert!(!self.config.state_dir.join("owner.lock").exists());
        assert!(
            !std::fs::read_dir(&self.config.state_dir).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("join-"))
        );
    }
}
#[tokio::test]
async fn child_exact_flags_private_key_environment_lock_and_shutdown() {
    use std::os::unix::fs::PermissionsExt;
    let f = Executables::new();
    let mut node = Node::start_with_path(&f.config, f.path.clone())
        .await
        .unwrap();
    assert!(
        Node::start_with_path(&f.config, f.path.clone())
            .await
            .is_err()
    );
    node.serve(8443, 12345).await.unwrap();
    let state = std::fs::canonicalize(&f.config.state_dir).unwrap();
    let v: Value =
        serde_json::from_slice(&std::fs::read(state.join("daemon.json")).unwrap()).unwrap();
    assert_eq!(
        v["args"],
        json!([
            "--tun=userspace-networking",
            format!("--state={}", state.join("tailscaled.state").display()),
            format!("--statedir={}", state.display()),
            format!("--socket={}", state.join("tailscaled.sock").display()),
            "--port=0",
            "--no-logs-no-support"
        ])
    );
    // Python may add LC_CTYPE itself; daemon receives no Mattermost environment.
    assert!(
        v["env"].as_object().unwrap().keys().all(|k| [
            "HOME",
            "XDG_CACHE_HOME",
            "PATH",
            "LC_CTYPE"
        ]
        .contains(&k.as_str()))
    );
    assert_eq!(
        std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let commands = f.commands();
    assert_eq!(&commands[0][1..], ["serve", "reset"]);
    assert_eq!(commands[1][1], "up");
    assert!(commands[1].contains(&"--accept-dns=false".into()));
    assert!(commands[1].contains(&"--timeout=30s".into()));
    assert_eq!(
        &commands[2][1..],
        ["serve", "--bg", "--https=8443", "http://127.0.0.1:12345"]
    );
    let key = std::fs::read_to_string(state.join("key-path")).unwrap();
    assert!(!Path::new(&key).exists());
    assert!(!serde_json::to_string(&commands).unwrap().contains("tskey-"));
    node.close().await;
    f.clean();
    assert!(state.join("terminated").exists());
}
#[tokio::test]
async fn child_reset_matrix_and_failure_cleanup() {
    for existing in [false, true] {
        let f = Executables::new();
        f.mark("fail-reset");
        if existing {
            f.mark("tailscaled.state");
        }
        let result = Node::start_with_path(&f.config, f.path.clone()).await;
        if existing {
            assert!(result.is_err());
            assert_eq!(f.commands().len(), 1);
        } else {
            let mut n = result.unwrap();
            f.mark("fail-serve");
            assert!(n.serve(8443, 12345).await.is_err());
            assert_eq!(f.commands()[1][1], "up");
            n.close().await;
        }
        f.clean();
    }
    let f = Executables::new();
    f.mark("fail-all");
    assert!(
        Node::start_with_path(&f.config, f.path.clone())
            .await
            .is_err()
    );
    f.clean();
    assert!(f.config.state_dir.join("key-path").exists());
}
#[tokio::test]
async fn cli_timeout_kills_process_and_removes_key() {
    let f = Executables::new();
    let mut n = Node::start_with_path(&f.config, f.path.clone())
        .await
        .unwrap();
    f.mark("hang-cli");
    let start = std::time::Instant::now();
    assert!(n.serve(8443, 12345).await.is_err());
    assert!(start.elapsed() >= Duration::from_secs(34));
    assert!(start.elapsed() < Duration::from_secs(40));
    let pid = std::fs::read_to_string(f.config.state_dir.join("cli-pid")).unwrap();
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
    n.close().await;
    f.clean();
}
#[tokio::test]
async fn default_stdio_is_byte_identical_to_baseline() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    async fn run(binary: &Path, dir: &Path) -> Vec<String> {
        let mut child = tokio::process::Command::new(binary)
            .env_clear()
            .env("MATTERMOST_STATE_DIR", dir)
            .env("TMPDIR", dir)
            .env("MATTERMOST_URL", "http://127.0.0.1:1")
            .env("MATTERMOST_BOT_TOKEN", "fixture-token")
            .env("MATTERMOST_CHANNEL_ID", "fixture-channel")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut lines = vec![];
        for v in [
            init(),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        ] {
            input.write_all(format!("{v}\n").as_bytes()).await.unwrap();
            if v.get("id").is_some() {
                lines.push(
                    tokio::time::timeout(Duration::from_secs(5), output.next_line())
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap(),
                );
            }
        }
        child.kill().await.unwrap();
        lines
    }
    let dir = common::tempdir();
    let baseline = Path::new(env!("CARGO_MANIFEST_DIR")).join(".baseline-mattermost-mcp");
    // A persistent golden transcript makes this regression portable after the
    // local pre-change binary has been removed.
    let actual = run(Path::new(env!("CARGO_BIN_EXE_mattermost-mcp")), dir.path()).await;
    let golden: Vec<String> =
        serde_json::from_str(include_str!("fixtures/stdio-baseline.json")).unwrap();
    assert_eq!(actual, golden);
    if baseline.exists() {
        assert_eq!(actual, run(&baseline, dir.path()).await);
    }
    assert!(!dir.path().join("tsnet").exists());
}
#[tokio::test]
async fn verified_connect_carries_https_and_wss_with_tls_validation() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_rustls::rustls;
    let cert = rcgen::generate_simple_self_signed(vec!["mm-device".into()]).unwrap();
    let der = cert.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![der.clone()], key.into())
        .unwrap();
    let accept = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
                result=listener.accept()=> {let (stream,_)=result.unwrap();let accept=accept.clone();tasks.spawn(async move {
                    let Ok(mut tls)=accept.accept(stream).await else {return};
                    let head=read_head(&mut tls).await.unwrap();
                    assert!(head.contains("authorization: Bearer fixture-token") || head.contains("Authorization: Bearer fixture-token"));
                    tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\nConnection: close\r\n\r\nverified HTTPS").await.unwrap();
                });}
            }
        }
    });
    let f = Fake::new().await;
    f.state.lock().unwrap()["tcp_port"] = json!(port);
    let pin = PinnedService::new(f.api.clone(), "https://mm-device", "mm-device")
        .await
        .unwrap();
    let mut proxy = Proxy::start(pin).await.unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::https(format!("http://{}", proxy.address)).unwrap())
        .add_root_certificate(reqwest::Certificate::from_der(&der).unwrap())
        .build()
        .unwrap();
    let response = client
        .get("https://mm-device/")
        .bearer_auth("fixture-token")
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), "verified HTTPS");
    // A second TLS endpoint speaks WSS; LocalAPI routes it without ambient DNS.
    let tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![der.clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
        )
        .unwrap();
    let accept = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    f.state.lock().unwrap()["tcp_port"] = json!(listener.local_addr().unwrap().port());
    let ws_task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = accept.accept(tcp).await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tls).await.unwrap();
        let msg = ws.next().await.unwrap().unwrap();
        ws.send(msg).await.unwrap();
    });
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der).unwrap();
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let stream =
        mattermost_mcp::tailscale::transport::connect_proxy(proxy.address, "wss://mm-device/ws")
            .await
            .unwrap();
    let (mut ws, _) = tokio_tungstenite::client_async_tls_with_config(
        "wss://mm-device/ws",
        stream,
        None,
        Some(tokio_tungstenite::Connector::Rustls(Arc::new(config))),
    )
    .await
    .unwrap();
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        "verified WSS".into(),
    ))
    .await
    .unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap().to_text().unwrap(),
        "verified WSS"
    );
    ws_task.await.unwrap();
    // The default trust store refuses the fixture certificate before HTTP credentials.
    f.state.lock().unwrap()["tcp_port"] = json!(port);
    let untrusted = reqwest::Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::https(format!("http://{}", proxy.address)).unwrap())
        .build()
        .unwrap();
    assert!(
        untrusted
            .get("https://mm-device/")
            .bearer_auth("fixture-token")
            .send()
            .await
            .is_err()
    );
    assert!(
        f.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.contains("/whois?"))
            .count()
            >= 7
    );
    proxy.close().await;
    task.abort();
}
#[tokio::test]
async fn runtime_fans_notifications_to_stdio_and_http_and_cleans_on_child_death() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mm = common::Fake::new().await;
    let f = Executables::new();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mattermost-mcp"))
        .env_clear()
        .env("PATH", &f.path)
        .env("MATTERMOST_STATE_DIR", f._dir.path())
        .env("TMPDIR", f._dir.path())
        .env("MATTERMOST_URL", &mm.url)
        .env("MATTERMOST_BOT_TOKEN", "token-placeholder")
        .env("MATTERMOST_CHANNEL_ID", "channel-placeholder")
        .env("MATTERMOST_TSNET_AUTHKEY", "tskey-auth-PLACEHOLDER")
        .env("MATTERMOST_TSNET_LISTEN", ":8443")
        .env("MATTERMOST_TSNET_ALLOW", "*")
        .env("MATTERMOST_TSNET_HOSTNAME", "fixture-bridge")
        .env("MATTERMOST_TSNET_STATE_DIR", &f.config.state_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    input
        .write_all(format!("{}\n", init()).as_bytes())
        .await
        .unwrap();
    let line = tokio::time::timeout(Duration::from_secs(5), output.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(line.contains("instructions"));
    input
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    let commands = f.commands();
    let backend = commands.last().unwrap().last().unwrap();
    let url = format!("{backend}/mcp");
    let c = reqwest::Client::new();
    let r = request(&c, &url).json(&init()).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let id = r.headers()["mcp-session-id"].to_str().unwrap().to_owned();
    let _ = r.text().await.unwrap();
    request(&c, &url)
        .header("mcp-session-id", &id)
        .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .send()
        .await
        .unwrap();
    let mut sse = c
        .get(&url)
        .header("x-forwarded-for", "100.64.0.10")
        .header("mcp-session-id", &id)
        .header("accept", "text/event-stream")
        .send()
        .await
        .unwrap();
    assert_eq!(sse.status(), 200);
    common::wait(|| mm.state.backfills.load(std::sync::atomic::Ordering::SeqCst) > 0).await;
    // Exercise incoming custom permission requests on the remote SDK session.
    request(&c,&url).header("mcp-session-id",&id).json(&json!({"jsonrpc":"2.0","method":"notifications/claude/channel/permission_request","params":{"request_id":"abcde","tool_name":"fixture","description":"fixture description","input_preview":"fixture"}})).send().await.unwrap();
    common::wait(|| !mm.requests("/api/v4/posts").is_empty()).await;
    let event = common::post("tailnet-fixture-post", 1234);
    mm.send(&event);
    let notification = tokio::time::timeout(Duration::from_secs(5), output.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(notification.contains("notifications/claude/channel"));
    assert!(notification.contains("tailnet-fixture-post"));
    let event = tokio::time::timeout(Duration::from_secs(5), async {
        let mut text = String::new();
        while !text.contains("tailnet-fixture-post") {
            text.push_str(&String::from_utf8_lossy(
                &sse.chunk().await.unwrap().unwrap(),
            ));
        }
        text
    })
    .await
    .unwrap();
    assert!(event.contains("notifications/claude/channel"));
    // stdin EOF leaves remote sessions available.
    drop(input);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(child.try_wait().unwrap().is_none());
    let daemon: Value =
        serde_json::from_slice(&std::fs::read(f.config.state_dir.join("daemon.json")).unwrap())
            .unwrap();
    let pid = daemon["pid"].as_i64().unwrap() as i32;
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.code(), Some(1));
    f.clean();
    assert!(c.get(&url).send().await.is_err());
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .await
        .unwrap();
    assert!(err.contains("child tailscaled exited"));
    assert!(!err.contains("tskey-auth-PLACEHOLDER"));
}
#[tokio::test]
async fn cancellation_during_join_cleans_child_key_and_lock() {
    let f = Executables::new();
    // Allow reset, hang only up so cancellation exercises the temporary key.
    let cli = f._dir.path().join("bin/tailscale");
    let body = std::fs::read_to_string(&cli)
        .unwrap()
        .replace("if (state / 'hang-cli').exists():", "if args[1] == 'up':");
    std::fs::write(cli, body).unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let cancel = stop.clone();
    let state = f.config.state_dir.clone();
    let cancelling = tokio::spawn(async move {
        common::wait(|| state.join("cli-pid").exists()).await;
        cancel.cancel();
    });
    assert!(
        Node::start_cancellable(&f.config, f.path.clone(), stop)
            .await
            .is_err()
    );
    cancelling.await.unwrap();
    f.clean();
    assert!(f.config.state_dir.join("terminated").exists());
}
#[test]
fn dotenv_tsnet_values_use_existing_loader_and_process_precedence() {
    let d = common::tempdir();
    std::fs::write(d.path().join(".env"),"MATTERMOST_TSNET_AUTHKEY=tskey-auth-PLACEHOLDER\nMATTERMOST_TSNET_LISTEN=:8443\nMATTERMOST_TSNET_ALLOW=\n").unwrap();
    let mut values = HashMap::from([(
        "MATTERMOST_STATE_DIR".into(),
        d.path().display().to_string(),
    )]);
    let loaded = mattermost_mcp::config::Config::load_environment(values.clone());
    assert!(parse(&loaded).is_err());
    values.insert("MATTERMOST_TSNET_ALLOW".into(), "*".into());
    let loaded = mattermost_mcp::config::Config::load_environment(values);
    assert!(parse(&loaded).unwrap().is_some());
}
