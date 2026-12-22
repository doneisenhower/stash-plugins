//! Settings, from flags or the environment.

use std::net::SocketAddr;
use std::time::Duration;

use clap::{Args, ValueEnum};
use serde::Serialize;

#[derive(Args, Debug, Clone, Serialize)]
pub struct Config {
    /// Postgres connection URL.
    #[arg(long, env = "DATABASE_URL", global = true, hide_env_values = true)]
    #[serde(skip)]
    pub database_url: Option<String>,

    /// Stash base URL, e.g. http://stash.media.svc.cluster.local (no /graphql).
    #[arg(long, env = "STASH_URL", global = true)]
    pub stash_url: Option<String>,

    /// Stash URL as the browser sees it, for thumbnails on the /debug page.
    /// Defaults to STASH_URL.
    #[arg(long, env = "STASH_PUBLIC_URL", global = true)]
    pub stash_public_url: Option<String>,

    /// Stash API key. Optional: Stash may have no login.
    #[arg(long, env = "STASH_API_KEY", global = true, hide_env_values = true)]
    #[serde(skip)]
    pub stash_api_key: Option<String>,

    /// Workflow tags to leave out of item vectors, comma-separated. A trailing `*`
    /// matches a prefix, e.g. `qbt:*`.
    #[arg(long, env = "EXCLUDED_TAGS", global = true, value_delimiter = ',')]
    pub excluded_tags: Vec<String>,

    /// Addresses for the HTTP API, comma-separated.
    #[arg(
        long,
        env = "RECS_LISTEN",
        global = true,
        value_delimiter = ',',
        default_value = "0.0.0.0:8000"
    )]
    pub listen: Vec<SocketAddr>,

    /// Enable /debug routes. Never expose them through an Ingress.
    #[arg(long, env = "RECS_DEBUG", global = true, default_value_t = false)]
    pub debug: bool,

    /// Log output format.
    #[arg(long, env = "LOG_FORMAT", global = true, value_enum, default_value_t = LogFormat::Pretty)]
    pub log_format: LogFormat,

    /// Seconds between metadata and activity syncs.
    #[arg(long, env = "RECS_SYNC_INTERVAL", global = true, default_value_t = 600)]
    pub sync_interval_secs: u64,

    /// Seconds between full syncs.
    #[arg(
        long,
        env = "RECS_FULL_SYNC_INTERVAL",
        global = true,
        default_value_t = 86_400
    )]
    pub full_sync_interval_secs: u64,

    /// Scenes per GraphQL page during sync.
    #[arg(long, env = "RECS_PAGE_SIZE", global = true, default_value_t = 500)]
    pub page_size: u32,
}

#[derive(ValueEnum, Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Pretty,
    Json,
}

impl Config {
    pub fn database_url(&self) -> anyhow::Result<&str> {
        self.database_url
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("DATABASE_URL is not set"))
    }

    pub fn stash_url(&self) -> anyhow::Result<&str> {
        self.stash_url
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("STASH_URL is not set"))
    }

    pub fn sync_interval(&self) -> Duration {
        Duration::from_secs(self.sync_interval_secs)
    }

    pub fn full_sync_interval(&self) -> Duration {
        Duration::from_secs(self.full_sync_interval_secs)
    }
}
