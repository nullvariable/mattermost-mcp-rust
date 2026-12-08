use anyhow::{Result, bail, ensure};
use serde_json::Value;
use std::{
    collections::HashMap,
    net::IpAddr,
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub struct Config {
    pub auth_key: String,
    pub port: Option<u16>,
    pub allow: Vec<String>,
    pub hostname: String,
    pub state_dir: PathBuf,
    pub expected_device: Option<String>,
    pub control_url: Option<String>,
}
pub fn hostname(s: &str) -> String {
    s.strip_suffix('.').unwrap_or(s).to_ascii_lowercase()
}
fn valid_host(s: &str) -> bool {
    s.len() <= 253
        && s.split('.').all(|p| {
            !p.is_empty()
                && p.len() <= 63
                && p.as_bytes()[0].is_ascii_alphanumeric()
                && p.as_bytes()[p.len() - 1].is_ascii_alphanumeric()
                && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}
pub fn parse_allow(s: &str) -> Result<Vec<String>> {
    s.split(',')
        .map(|r| {
            let r = r.trim();
            let valid = r == "*"
                || r.strip_prefix("user:").is_some_and(|s| {
                    !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c == ',' || c == ':')
                })
                || r.strip_prefix("tag:").is_some_and(|s| {
                    !s.is_empty()
                        && s.as_bytes()[0].is_ascii_alphanumeric()
                        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                })
                || r.strip_prefix("device:").is_some_and(valid_host);
            ensure!(valid, "Invalid MATTERMOST_TSNET_ALLOW rule");
            Ok(r.into())
        })
        .collect()
}
impl Config {
    pub fn parse(
        env: &HashMap<String, String>,
        state: &Path,
        channel: &str,
    ) -> Result<Option<Self>> {
        const PREFIX: &str = "MATTERMOST_TSNET_";
        let keys: Vec<_> = env.keys().filter(|k| k.starts_with(PREFIX)).collect();
        if keys.is_empty() {
            return Ok(None);
        }
        for k in keys {
            ensure!(
                [
                    "AUTHKEY",
                    "LISTEN",
                    "ALLOW",
                    "HOSTNAME",
                    "STATE_DIR",
                    "EXPECT_MM_DEVICE",
                    "CONTROL_URL"
                ]
                .contains(&&k[PREFIX.len()..]),
                "Unknown MATTERMOST_TSNET_ variable"
            );
            ensure!(!env[k].trim().is_empty(), "{k} must not be empty");
        }
        let get = |k: &str| {
            env.get(&format!("{PREFIX}{k}"))
                .map(|s| s.trim().to_owned())
        };
        let expected_device = get("EXPECT_MM_DEVICE");
        let listen = get("LISTEN");
        ensure!(
            listen.is_some() || expected_device.is_some(),
            "TSNET requires LISTEN or EXPECT_MM_DEVICE"
        );
        let auth_key = get("AUTHKEY").unwrap_or_default();
        ensure!(
            auth_key.starts_with("tskey-"),
            "MATTERMOST_TSNET_AUTHKEY is required (tskey-...)"
        );
        let port = if let Some(s) = listen {
            let digits = s.strip_prefix(':').unwrap_or("");
            ensure!(
                !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()),
                "Invalid MATTERMOST_TSNET_LISTEN"
            );
            // Leading zeroes have the same numeric semantics as the reference.
            let p = digits
                .trim_start_matches('0')
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0);
            ensure!(p.is_some(), "Invalid MATTERMOST_TSNET_LISTEN");
            ensure!(
                get("ALLOW").is_some(),
                "MATTERMOST_TSNET_ALLOW is required for LISTEN"
            );
            p
        } else {
            ensure!(
                get("ALLOW").is_none(),
                "MATTERMOST_TSNET_ALLOW requires LISTEN"
            );
            None
        };
        let hostname = get("HOSTNAME").unwrap_or_else(|| {
            format!(
                "mattermost-mcp-{}",
                channel.chars().take(8).collect::<String>()
            )
        });
        ensure!(
            valid_host(&hostname) && !hostname.contains('.'),
            "Invalid MATTERMOST_TSNET_HOSTNAME"
        );
        if let Some(ref expected) = expected_device {
            ensure!(
                valid_host(&self::hostname(expected)),
                "Invalid MATTERMOST_TSNET_EXPECT_MM_DEVICE"
            );
        }
        let control_url = get("CONTROL_URL");
        if let Some(ref s) = control_url {
            let u = reqwest::Url::parse(s)
                .map_err(|_| anyhow::anyhow!("Invalid MATTERMOST_TSNET_CONTROL_URL"))?;
            ensure!(
                ["http", "https"].contains(&u.scheme())
                    && u.host_str().is_some()
                    && u.username().is_empty()
                    && u.password().is_none()
                    && u.fragment().is_none(),
                "Invalid MATTERMOST_TSNET_CONTROL_URL"
            );
        }
        Ok(Some(Self {
            auth_key,
            port,
            allow: get("ALLOW")
                .map(|s| parse_allow(&s))
                .transpose()?
                .unwrap_or_default(),
            hostname,
            state_dir: get("STATE_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| state.join("tsnet")),
            expected_device,
            control_url,
        }))
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub id: String,
    pub device: String,
    pub login: Option<String>,
    pub tags: Vec<String>,
}
pub fn decode(raw: &Value) -> Result<Identity> {
    let n = &raw["Node"];
    let nonempty = |v: &Value| {
        v.as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("Unknown or malformed WhoIs identity"))
    };
    let id = nonempty(&n["StableID"])?;
    let device = hostname(&nonempty(&n["Hostinfo"]["Hostname"])?);
    let tags = match n.get("Tags") {
        None => vec![],
        Some(v) => serde_json::from_value::<Vec<String>>(v.clone())
            .map_err(|_| anyhow::anyhow!("Malformed WhoIs tags"))?,
    };
    Ok(Identity {
        id,
        device,
        tags,
        login: raw["UserProfile"]["LoginName"].as_str().map(str::to_owned),
    })
}
pub fn allowed(i: &Identity, rules: &[String]) -> bool {
    !i.id.is_empty()
        && !i.device.is_empty()
        && rules.iter().any(|r| {
            r == "*"
                || r.strip_prefix("user:")
                    .is_some_and(|s| i.tags.is_empty() && i.login.as_deref() == Some(s))
                || (r.starts_with("tag:") && i.tags.contains(r))
                || r.strip_prefix("device:")
                    .is_some_and(|s| hostname(s) == i.device)
        })
}
pub fn verify(i: &Identity, expected: &str, pinned: Option<&str>) -> Result<()> {
    ensure!(
        i.device == hostname(expected) && pinned.is_none_or(|id| id == i.id),
        "Mattermost tailnet device mismatch; connection refused"
    );
    Ok(())
}
pub fn resolve_peer(status: &Value, host: &str) -> Result<IpAddr> {
    let host = hostname(host.trim_matches(['[', ']']));
    let peers: Vec<_> = status["Peer"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .filter(|p| {
            let dns = hostname(p["DNSName"].as_str().unwrap_or(""));
            p["TailscaleIPs"]
                .as_array()
                .is_some_and(|ips| ips.iter().any(|ip| ip.as_str() == Some(&host)))
                || dns == host
                || (!host.contains('.') && dns.split('.').next() == Some(&host))
        })
        .collect();
    ensure!(
        peers.len() == 1,
        "Mattermost host must resolve to exactly one tailnet peer"
    );
    if let Ok(ip) = host.parse() {
        return Ok(ip);
    }
    if let Some(ip) = peers[0]["TailscaleIPs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str()?.parse().ok())
        .next()
    {
        return Ok(ip);
    }
    bail!("Mattermost peer has no tailnet address")
}
