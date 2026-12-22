//! recs: a personal recommendation service for Stash. See DESIGN.md.

mod api;
mod config;
mod cowatch;
mod db;
mod debug;
mod dev;
mod eval;
mod features;
mod inspect;
mod metrics;
mod queues;
mod ranker;
mod stash;
mod sync;
mod vr;

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use tracing::info;
use tracing_subscriber::EnvFilter;

use crate::config::{Config, LogFormat};
use crate::stash::Stash;

#[derive(Parser)]
#[command(version, about = "Personal recommendation service for Stash")]
struct Cli {
    #[command(flatten)]
    cfg: Config,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the HTTP API and the sync scheduler.
    Serve {
        /// Do not sync from Stash (for seeded synthetic data). STASH_URL becomes optional.
        #[arg(long)]
        no_sync: bool,
    },
    /// Run one sync job now and print its stats as JSON.
    Sync {
        #[arg(value_enum)]
        kind: sync::Kind,
        /// Do everything, then roll back. Shows what would change.
        #[arg(long)]
        dry_run: bool,
        /// Allow a full sync to delete more than 20% of the mirror.
        #[arg(long)]
        allow_mass_delete: bool,
    },
    /// Explain a ranking: every score term, per item.
    #[command(subcommand)]
    Explain(ExplainCmd),
    /// Show a scene's vector, engagement and nearest neighbours.
    Scene {
        id: i32,
        /// Neighbours to show.
        #[arg(short, long, default_value_t = 10)]
        k: usize,
        #[arg(long)]
        json: bool,
        /// Parameter override, key=value (repeatable).
        #[arg(long = "set")]
        set: Vec<String>,
    },
    /// Replay the recent past to measure how good the recommendations are.
    Eval {
        /// How many days back the cutoff is.
        #[arg(long, default_value_t = 30)]
        days: i64,
        /// "Top of the list": scenes that fit on a screen or two.
        #[arg(short, long, default_value_t = 10)]
        k: usize,
        /// How long each replayed list is.
        #[arg(long, default_value_t = 200)]
        list: usize,
        #[arg(long)]
        json: bool,
        /// Parameter override, key=value (repeatable). Shown next to the defaults.
        #[arg(long = "set")]
        set: Vec<String>,
    },
    /// Local development tools. Never run these against production.
    #[command(subcommand)]
    Dev(DevCmd),
}

#[derive(Subcommand)]
enum ExplainCmd {
    /// Related scenes for a seed scene, as the "Up next" tab would show them.
    Related {
        id: i32,
        #[arg(short, long, default_value_t = 20)]
        n: usize,
        #[arg(long)]
        json: bool,
        /// Leave VR scenes out, as on a phone or computer.
        #[arg(long)]
        hide_vr: bool,
        /// Parameter override, key=value (repeatable), e.g. --set mmr_lambda=0.5.
        #[arg(long = "set")]
        set: Vec<String>,
    },
    /// The For You page as it would be built now: taste, shelves and feed.
    Home {
        #[arg(short, long, default_value_t = 40)]
        n: usize,
        /// How many anchors and profile features to list.
        #[arg(short, long, default_value_t = 10)]
        k: usize,
        #[arg(long)]
        json: bool,
        /// Leave VR scenes out, as on a phone or computer.
        #[arg(long)]
        hide_vr: bool,
        /// Parameter override, key=value (repeatable), e.g. --set explore_share=0.
        #[arg(long = "set")]
        set: Vec<String>,
    },
}

#[derive(Subcommand)]
enum DevCmd {
    /// Fill the mirror with a synthetic library (no Stash needed).
    Seed {
        #[arg(long, default_value_t = 40_000)]
        scenes: usize,
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Replace an existing mirror.
        #[arg(long)]
        force: bool,
    },
    /// Drop and re-create the recs database schema.
    Reset,
}

fn init_logging(format: LogFormat) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    match format {
        LogFormat::Json => builder.json().init(),
        LogFormat::Pretty => builder.init(),
    }
}

fn stash(cfg: &Config) -> anyhow::Result<Stash> {
    Stash::new(cfg.stash_url()?, cfg.stash_api_key.clone())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let cfg = cli.cfg;
    init_logging(cfg.log_format);

    match cli.cmd {
        Cmd::Serve { no_sync } => {
            let pool = db::connect(cfg.database_url()?).await?;
            let stash = if no_sync && cfg.stash_url.is_none() {
                None
            } else {
                Some(stash(&cfg)?)
            };
            if let (false, Some(st)) = (no_sync, &stash) {
                tokio::spawn(sync::scheduler(pool.clone(), st.clone(), cfg.clone()));
            }
            let store = std::sync::Arc::new(features::Store::new(
                ranker::Params::default(),
                cfg.excluded_tags.clone(),
            ));
            if let Err(e) = store.refresh(&pool).await {
                tracing::warn!(error = %e, "initial snapshot build failed; will retry");
            }
            tokio::spawn(
                store
                    .clone()
                    .watch(pool.clone(), std::time::Duration::from_secs(15)),
            );
            tokio::spawn(metrics::engagement_loop(pool.clone()));
            let mut listeners = Vec::new();
            for addr in &cfg.listen {
                let l = tokio::net::TcpListener::bind(addr)
                    .await
                    .with_context(|| format!("binding {addr}"))?;
                listeners.push(l);
            }
            info!(listen = ?cfg.listen, debug = cfg.debug, sync = !no_sync, "serving");
            let app = api::router(api::AppState {
                pool,
                stash,
                cfg,
                store,
            });
            let (stop_tx, _) = tokio::sync::broadcast::channel::<()>(1);
            let mut servers = tokio::task::JoinSet::new();
            for l in listeners {
                let mut stop = stop_tx.subscribe();
                let app = app.clone();
                servers.spawn(async move {
                    axum::serve(l, app)
                        .with_graceful_shutdown(async move {
                            let _ = stop.recv().await;
                        })
                        .await
                });
            }
            shutdown().await;
            let _ = stop_tx.send(());
            while let Some(r) = servers.join_next().await {
                r??;
            }
        }
        Cmd::Sync {
            kind,
            dry_run,
            allow_mass_delete,
        } => {
            let pool = db::connect(cfg.database_url()?).await?;
            let opts = sync::Options {
                dry_run,
                allow_mass_delete,
            };
            let stats = sync::run(&pool, &stash(&cfg)?, &cfg, kind, opts).await?;
            println!("{}", serde_json::to_string_pretty(&stats)?);
        }
        Cmd::Explain(ExplainCmd::Related {
            id,
            n,
            json,
            hide_vr,
            set,
        }) => {
            let pool = db::connect(cfg.database_url()?).await?;
            let params = ranker::Params::default().with_overrides(&set)?;
            let snap = features::Snapshot::load(&pool, &params, &cfg.excluded_tags).await?;
            let activity =
                queues::load_activity(&pool, &params, time::OffsetDateTime::now_utc()).await?;
            let report = inspect::related(&snap, &params, &activity, id, n, hide_vr)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", inspect::print_related(&report));
            }
        }
        Cmd::Explain(ExplainCmd::Home {
            n,
            k,
            json,
            hide_vr,
            set,
        }) => {
            let pool = db::connect(cfg.database_url()?).await?;
            let params = ranker::Params::default().with_overrides(&set)?;
            let snap = features::Snapshot::load(&pool, &params, &cfg.excluded_tags).await?;
            let activity =
                queues::load_activity(&pool, &params, time::OffsetDateTime::now_utc()).await?;
            let report = inspect::home(&snap, &params, &activity, n, k, hide_vr);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", inspect::print_home(&report));
            }
        }
        Cmd::Scene { id, k, json, set } => {
            let pool = db::connect(cfg.database_url()?).await?;
            let params = ranker::Params::default().with_overrides(&set)?;
            let snap = features::Snapshot::load(&pool, &params, &cfg.excluded_tags).await?;
            let report = inspect::scene(&snap, id, k)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", inspect::print_scene(&report));
            }
        }
        Cmd::Eval {
            days,
            k,
            list,
            json,
            set,
        } => {
            let pool = db::connect(cfg.database_url()?).await?;
            let defaults = ranker::Params::default();
            let tuned = defaults.with_overrides(&set)?;
            let now = time::OffsetDateTime::now_utc();
            let cutoff = now - time::Duration::days(days);
            let snap = features::Snapshot::load(&pool, &defaults, &cfg.excluded_tags).await?;
            let today = queues::load_activity(&pool, &defaults, now).await?;
            let opts = eval::Options { k, list_len: list };
            let with_overrides = if set.is_empty() {
                None
            } else {
                // Overrides of feature-building parameters need their own snapshot.
                let tuned_snap =
                    features::Snapshot::load(&pool, &tuned, &cfg.excluded_tags).await?;
                Some(eval::replay(&tuned_snap, &today, &tuned, cutoff, opts))
            };
            let report = eval::Report {
                holdout_days: days,
                k,
                default: eval::replay(&snap, &today, &defaults, cutoff, opts),
                with_overrides,
                impressions: eval::impressions(&pool, cutoff).await?,
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", eval::print(&report));
            }
        }
        Cmd::Dev(cmd) => match cmd {
            DevCmd::Seed {
                scenes,
                seed,
                force,
            } => {
                let pool = db::connect(cfg.database_url()?).await?;
                let stats = dev::seed(&pool, scenes, seed, force).await?;
                println!("{}", serde_json::to_string_pretty(&stats)?);
            }
            DevCmd::Reset => {
                db::reset(cfg.database_url()?).await?;
                info!("database reset");
            }
        },
    }
    Ok(())
}

async fn shutdown() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("installing SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}
