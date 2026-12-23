//! Startup: load the configuration, build the clients, start the app.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use crate::app::{Announce, App, AppSettings};
use crate::auth::{Authorizer, OsPairingCodeSource};
use crate::channel::{ChatPort, ChatSource, UserId};
use crate::config::{ChannelKind, Config, EnvFn};
use crate::discord::{DiscordAdapter, DiscordConfig};
use crate::error::ToleError;
use crate::laya::LayaGuard;
use crate::notify::{self, NotifyHub, Receiver, ReceiverConfig};
use crate::secret::Secret;
use crate::sessions::{SessionIndex, SystemClock};
use crate::telegram::{TelegramAdapter, TelegramConfig};
use crate::tole_client::{HttpToleClient, ToleApi, ToleClientConfig};

/// What `--check` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    /// Whether `tole serve` answered `GET /health`.
    pub tole_reachable: bool,
    /// The profile a chat session opens under, or `None` for tole's default.
    pub effective_profile: Option<String>,
    /// The mentionable handles with their resolved profile, sorted by handle
    /// (issue #41): `(handle, profile)`.
    pub mentions: Vec<(String, String)>,
    /// The configured escalation presets, sorted by name (issue #39).
    pub escalation_presets: Vec<String>,
}

impl CheckReport {
    /// The effective default profile as the doctor names it.
    pub fn effective_profile_name(&self) -> &str {
        self.effective_profile.as_deref().unwrap_or("tole-default")
    }

    /// `handle -> profile` lines for the doctor.
    pub fn mention_lines(&self) -> Vec<String> {
        self.mentions
            .iter()
            .map(|(h, p)| format!("{h} -> {p}"))
            .collect()
    }
}

/// The mentionable handles of the configuration: the `[gateway.mentions]`
/// entries (sorted by handle) and the profile each resolves to.
fn mention_list(cfg: &Config) -> Vec<(String, String)> {
    cfg.gateway
        .mentions
        .iter()
        .map(|(h, p)| (h.clone(), p.clone()))
        .collect()
}

/// Load and validate the configuration, resolve every credential, and probe
/// tole. With `check_only` it stops there; otherwise it runs the gateway until
/// the process is told to stop.
pub async fn run_gateway(
    config_path: &Path,
    check_only: bool,
    env: EnvFn<'_>,
) -> Result<CheckReport, String> {
    let cfg = Config::load(config_path).map_err(|e| e.to_string())?;
    cfg.validate().map_err(|e| e.to_string())?;
    let tole_auth = cfg.tole_auth(env).map_err(|e| e.to_string())?;
    let state_dir = cfg.state_dir(env).map_err(|e| e.to_string())?;
    // Off by default: nothing is read or bound unless `[notify] enabled`.
    let webhook_key = if cfg.notify.enabled {
        Some(cfg.webhook_key(env).map_err(|e| e.to_string())?)
    } else {
        None
    };

    let tole = HttpToleClient::new(ToleClientConfig {
        base_url: cfg.tole.url.clone(),
        auth: tole_auth,
        request_timeout: Duration::from_secs(cfg.tole.request_timeout_secs),
        prompt_timeout: Duration::from_secs(cfg.tole.prompt_timeout_secs),
    })
    .map_err(|e| e.to_string())?;

    let tole_reachable = tole.health().await.is_ok();
    if !tole_reachable {
        warn!(
            "tole serve is not reachable at {}; the gateway keeps running and will answer chats \
             with an error until it is",
            cfg.tole.url
        );
    }
    // A rejected token is fatal: nothing will ever work.
    if let Err(ToleError::Unauthorized) = tole.approvals(None).await {
        return Err("tole rejected the configured credentials".to_owned());
    }

    if check_only {
        // Validate the configured channel's credential resolution; the
        // adapter itself (and any platform login) is not built for --check.
        match cfg.channel {
            ChannelKind::Telegram => {
                cfg.bot_token(env).map_err(|e| e.to_string())?;
            }
            ChannelKind::Discord => {
                cfg.discord_token(env).map_err(|e| e.to_string())?;
            }
        }
        return Ok(CheckReport {
            tole_reachable,
            effective_profile: cfg.session_profile().map(str::to_owned),
            mentions: mention_list(&cfg),
            escalation_presets: cfg.escalation_presets.keys().cloned().collect(),
        });
    }

    match cfg.channel {
        ChannelKind::Telegram => {
            let bot_token = cfg.bot_token(env).map_err(|e| e.to_string())?;
            let adapter = TelegramAdapter::new(TelegramConfig {
                api_base: cfg.telegram.api_base.clone(),
                bot_token,
                poll_timeout: Duration::from_secs(cfg.telegram.poll_timeout_secs),
            })
            .map_err(|e| e.to_string())?;
            if let Err(e) = adapter.register_commands().await {
                warn!("could not register the bot commands: {e}");
            }
            boot(
                adapter,
                &cfg,
                tole,
                &state_dir,
                webhook_key,
                env,
                tole_reachable,
            )
            .await
        }
        ChannelKind::Discord => {
            let bot_token = cfg.discord_token(env).map_err(|e| e.to_string())?;
            let adapter = DiscordAdapter::new(DiscordConfig {
                api_base: cfg.discord.api_base.clone(),
                bot_token,
                gateway_url: None,
            })
            .map_err(|e| e.to_string())?;
            boot(
                adapter,
                &cfg,
                tole,
                &state_dir,
                webhook_key,
                env,
                tole_reachable,
            )
            .await
        }
    }
}

/// The shared startup tail: state, auth, the app, the webhook receiver and
/// the run loop. Generic over the channel adapter (the seam is
/// platform-neutral; one channel runs at a time).
async fn boot<A>(
    adapter: A,
    cfg: &Config,
    tole: HttpToleClient,
    state_dir: &Path,
    webhook_key: Option<Secret>,
    env: EnvFn<'_>,
    tole_reachable: bool,
) -> Result<CheckReport, String>
where
    A: ChatPort + ChatSource + Clone + Send + Sync + 'static,
{
    std::fs::create_dir_all(state_dir).map_err(|e| {
        format!(
            "cannot create the state directory {}: {e}",
            state_dir.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700));
    }
    let index = SessionIndex::open(state_dir.join("sessions.json")).map_err(|e| e.to_string())?;

    let settings = AppSettings::from_config(cfg);
    let pairing_mode = cfg.auth.allowed_user_ids.is_empty();
    let auth = Authorizer::new(
        cfg.auth.allowed_user_ids.iter().copied().map(UserId),
        settings.pairing_ttl,
        SystemClock,
        OsPairingCodeSource,
    );
    let ttl_minutes = settings.pairing_ttl.as_secs().div_ceil(60);
    // The one place a pairing code is shown: the operator's console.
    let announce: Announce = Arc::new(move |code| {
        eprintln!(
            "tole-gateway: pairing code {} (valid {ttl_minutes} min). Send it to the bot in a \
             private chat to pair.",
            code.reveal()
        );
    });

    info!(
        "gateway starting (profile: {}, rollover: {} h, allowlisted users: {})",
        settings
            .profile
            .as_deref()
            .or(settings.default_profile.as_deref())
            .unwrap_or("tole-default"),
        cfg.sessions.rollover_hours,
        cfg.auth.allowed_user_ids.len()
    );
    let mut app = App::new(
        tole,
        adapter.clone(),
        SystemClock,
        settings,
        auth,
        index,
        pairing_mode,
        announce,
    );
    if let Some(guard) = LayaGuard::from_env_lookup(env) {
        info!("laya prompt guard enabled");
        app = app.with_laya_guard(guard);
    }
    let stop = Arc::new(tokio::sync::Notify::new());
    let mut receiver_task = None;
    if let (Some(key), Some(addr)) = (webhook_key, cfg.notify_addr()) {
        let hub = Arc::new(NotifyHub::new(Duration::from_secs(
            cfg.notify.fallback_poll_secs,
        )));
        let listener = notify::bind(addr)
            .await
            .map_err(|e| format!("cannot bind the webhook receiver on {addr}: {e}"))?;
        let receiver = Receiver::new(
            ReceiverConfig {
                key,
                path: cfg.notify.path.clone(),
                destination: cfg.notify.destination.clone(),
                max_body_bytes: cfg.notify.max_body_bytes,
            },
            Arc::clone(&hub),
        );
        let wait = Arc::clone(&stop);
        receiver_task = Some(tokio::spawn(async move {
            let done = async move { wait.notified().await };
            if let Err(e) = receiver.serve(listener, done).await {
                warn!("the webhook receiver stopped: {e}");
            }
        }));
        app = app.with_notifications(hub);
    }
    let app = Arc::new(app);
    app.run(&adapter, shutdown_signal()).await;
    stop.notify_one();
    if let Some(t) = receiver_task {
        let _ = t.await;
    }
    Ok(CheckReport {
        tole_reachable,
        effective_profile: cfg.session_profile().map(str::to_owned),
        mentions: mention_list(cfg),
        escalation_presets: cfg.escalation_presets.keys().cloned().collect(),
    })
}

/// Completes on Ctrl-C or, on unix, SIGTERM.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                match term.as_mut() {
                    Some(t) => { t.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_report_names_the_effective_default_profile() {
        let explicit = CheckReport {
            tole_reachable: true,
            effective_profile: Some("someone".into()),
            mentions: vec![("bob".into(), "robert".into())],
            escalation_presets: vec!["reviewer".into()],
        };
        assert_eq!(explicit.effective_profile_name(), "someone");
        let own = CheckReport {
            tole_reachable: false,
            effective_profile: None,
            mentions: Vec::new(),
            escalation_presets: Vec::new(),
        };
        assert_eq!(own.effective_profile_name(), "tole-default");
        assert_eq!(explicit.mention_lines(), vec!["bob -> robert".to_string()]);
        assert!(own.mention_lines().is_empty());
    }
}
