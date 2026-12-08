use anyhow::{Result, anyhow, bail};
use std::{collections::HashMap, path::PathBuf, time::Duration};

#[derive(Clone)]
pub struct Config {
    pub url: String,
    pub token: String,
    pub channel: String,
    pub state_dir: PathBuf,
    pub dedup_dir: PathBuf,
    pub ping_interval: Duration,
    pub system_events: String,
    pub inbound_prefix: String,
}
impl Config {
    pub fn from_env() -> Result<Self> {
        Self::from_map(std::env::vars().collect())
    }
    pub fn load_environment(mut env: HashMap<String, String>) -> HashMap<String, String> {
        let state_dir = Self::state_directory(&env);
        Self::load_dotenv(&mut env, &state_dir);
        env
    }
    fn state_directory(env: &HashMap<String, String>) -> PathBuf {
        env.get("MATTERMOST_STATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env.get("HOME").map(String::as_str).unwrap_or("."))
                    .join(".claude/channels/mattermost")
            })
    }
    fn load_dotenv(env: &mut HashMap<String, String>, state_dir: &std::path::Path) {
        if let Ok(body) = std::fs::read_to_string(state_dir.join(".env")) {
            for line in body.lines() {
                if let Some((key, value)) = line.split_once('=')
                    && !key.is_empty()
                    && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    env.entry(key.into()).or_insert_with(|| value.into());
                }
            }
        }
    }
    pub fn from_map(mut env: HashMap<String, String>) -> Result<Self> {
        let state_dir = Self::state_directory(&env);
        Self::load_dotenv(&mut env, &state_dir);
        let required = |key: &str| -> Result<String> {
            match env.get(key).filter(|s| !s.is_empty()) {
                Some(s) => Ok(s.clone()),
                None => bail!("Missing required config: {key}"),
            }
        };
        let channel = required("MATTERMOST_CHANNEL_ID")?;
        if !safe_id(&channel) {
            bail!(
                "MATTERMOST_CHANNEL_ID must contain only letters, numbers, hyphens or underscores"
            );
        }
        Ok(Self {
            url: required("MATTERMOST_URL")?.trim_end_matches('/').into(),
            token: required("MATTERMOST_BOT_TOKEN")?,
            dedup_dir: PathBuf::from(env.get("TMPDIR").map(String::as_str).unwrap_or("/tmp"))
                .join(format!("mm-channel-dedup-{channel}")),
            channel,
            state_dir,
            ping_interval: Duration::from_millis(
                env.get("MATTERMOST_PING_INTERVAL_MS")
                    .map(|s| s.parse())
                    .transpose()
                    .map_err(|_| {
                        anyhow!("MATTERMOST_PING_INTERVAL_MS must be a non-negative integer")
                    })?
                    .unwrap_or(30_000),
            ),
            system_events: env
                .get("MATTERMOST_ALLOW_SYSTEM_EVENTS")
                .cloned()
                .unwrap_or_default(),
            inbound_prefix: env
                .get("MATTERMOST_INBOUND_PREFIX")
                .cloned()
                .unwrap_or_default(),
        })
    }
    pub fn state_file(&self) -> PathBuf {
        self.state_dir
            .join(format!("last-seen-{}.json", self.channel))
    }
}
pub fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
