use std::path::PathBuf;

use capsule_app::logging;
use capsule_library::lifecycle::Workspace;
use colored::*;
use eyre::{Result, eyre};
use humansize::{BINARY, format_size};
use jiff::Timestamp;

use crate::alerts::AlertReport;
use crate::db::LocalDb;
use crate::remote::RemoteConfig;
use crate::session::SessionStore;
use crate::utils::directories::{get_cache_dir, get_config_dir, get_data_dir};
use crate::utils::files::get_available_space;

/// What `capsule status` prints, and its `--json` document.
#[derive(Debug, serde::Serialize)]
pub(crate) struct StatusInfo {
    pub auth: AuthStatus,
    pub local: LocalEnvStatus,
    pub server: ServerStatus,
    pub sync: SyncStatus,
    pub alerts: AlertReport,
}

/// The local session's state: what `capsule auth status` prints, and its `--json` document.
#[derive(Debug, serde::Serialize)]
pub(crate) struct AuthStatus {
    /// Whether a session is persisted at all. This — not the access token's freshness — is
    /// what "logged in" means: an expired access token still refreshes silently on the next
    /// command, so treating it as logged-out would be wrong.
    pub signed_in: bool,
    /// Whether the persisted access token is still within its recorded lifetime.
    pub access_token_fresh: bool,
    /// Expiry of the persisted access token.
    pub token_expires_at: Option<Timestamp>,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct LocalEnvStatus {
    /// Configuration directory (holds the persisted session)
    pub config_dir: Option<PathBuf>,
    /// Data directory
    pub data_dir: Option<PathBuf>,
    /// Available disk space in data directory
    pub available_disk_space: Option<u64>,
    /// Directory for ephemeral cache files
    pub cache_dir: Option<PathBuf>,
    /// Directory with a folder of logs for each client, one file for each run
    pub log_dir: Option<PathBuf>,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct ServerStatus {
    pub api_endpoint: String,
    pub connection: ConnectionStatus,
    pub api_version: Option<String>,
    pub response_ms: Option<u64>,
    /// Why it is not connected.
    pub error: Option<String>,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct SyncStatus {
    /// How many verified assets the local store holds, deleted ones included.
    pub local_assets: u32,
    /// When a sync last ran to its end.
    pub last_completed: Option<Timestamp>,
}

/// Whether the server answered.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConnectionStatus {
    Connected,
    /// No answer in time.
    Disconnected,
    /// An answer, or a failure to ask, that is no health check's.
    Error,
}

impl StatusInfo {
    pub(crate) async fn collect(library: Option<&Workspace>) -> Result<Self> {
        let remote = RemoteConfig::from_env();
        let store = crate::session_store()?;
        let db = crate::db::init_sqlite()
            .await
            .map_err(|e| eyre!("Failed to open the local sync store: {e}"))?;
        let server = ServerStatus::check(&remote).await?;
        let answers = matches!(server.connection, ConnectionStatus::Connected);
        let now = Timestamp::now();
        let alerts = AlertReport::collect(&db, library, &remote, &store, answers, now).await;

        Ok(StatusInfo {
            auth: AuthStatus::check(&store, now)?,
            local: LocalEnvStatus::check().await?,
            server,
            sync: SyncStatus::check(&db).await?,
            alerts,
        })
    }

    pub(crate) fn display(&self) {
        println!("{}", "=== Capsule CLI Status ===".bright_blue().bold());
        println!();

        self.auth.display();
        println!();

        self.local.display();
        println!();

        self.server.display();
        println!();

        self.sync.display();
        println!();

        self.alerts.display();
    }
}

impl AuthStatus {
    /// Report on the session the CLI actually persisted.
    ///
    /// This used to read `CAPSULE_AUTH_TOKEN` from the environment and invent a 30-day
    /// expiry, so after a successful `capsule auth login` it still reported "Not logged in"
    /// — the status command contradicted the command that had just succeeded. It now reads
    /// `session.json`, the same store `auth login` writes and every networked command
    /// resumes from.
    ///
    /// `token_valid` is a *local* judgement: the access token's recorded expiry is after
    /// `now`. It deliberately does not call the server — a status command must work
    /// offline, and an expired access token is not the same as a dead session, because the
    /// refresh token may still be good.
    pub(crate) fn check(store: &SessionStore, now: Timestamp) -> Result<Self> {
        let Some(session) = store.load()? else {
            return Ok(AuthStatus {
                signed_in: false,
                access_token_fresh: false,
                token_expires_at: None,
            });
        };

        let expires_at = Timestamp::from_second(session.access_expires_at_unix).ok();

        Ok(AuthStatus {
            signed_in: true,
            access_token_fresh: expires_at.is_some_and(|t| t > now),
            token_expires_at: expires_at,
        })
    }

    pub(crate) fn display(&self) {
        println!("{}", "Authentication Status:".bright_yellow().bold());

        if !self.signed_in {
            println!("  {} {}", "Status:".dimmed(), "Not logged in".red());
            return;
        }

        println!("  {} {}", "Status:".dimmed(), "Logged in".green());
        if self.access_token_fresh {
            println!("  {} {}", "Access token:".dimmed(), "Valid".green());
        } else {
            // Not an error state: the next networked command refreshes it transparently.
            println!(
                "  {} {}",
                "Access token:".dimmed(),
                "Expired (refreshes on next use)".yellow()
            );
        }
        if let Some(expires) = &self.token_expires_at {
            println!("  {} {}", "Expires:".dimmed(), expires.to_string().dimmed());
        }
    }
}

impl LocalEnvStatus {
    pub(crate) async fn check() -> Result<Self> {
        let config_dir = get_config_dir();
        let data_dir = get_data_dir();
        let available_disk_space = data_dir.clone().and_then(|dir| get_available_space(&dir));
        let cache_dir = get_cache_dir();

        Ok(LocalEnvStatus {
            config_dir,
            data_dir,
            available_disk_space,
            cache_dir,
            log_dir: logging::root(),
        })
    }

    pub(crate) fn display(&self) {
        println!("{}", "Local Environment Status:".bright_yellow().bold());

        if let Some(config_dir) = &self.config_dir {
            println!(
                "  {} {}",
                "Config Directory:".dimmed(),
                config_dir.display().to_string().cyan()
            );
        } else {
            println!("  {} {}", "Config Directory:".dimmed(), "Not found".red());
        }

        if let Some(data_dir) = &self.data_dir {
            println!(
                "  {} {}",
                "Data Directory:".dimmed(),
                data_dir.display().to_string().dimmed()
            );
        }

        if let Some(cache_dir) = &self.cache_dir {
            println!(
                "  {} {}",
                "Cache Directory:".dimmed(),
                cache_dir.display().to_string().dimmed()
            );
        }

        if let Some(log_dir) = &self.log_dir {
            println!(
                "  {} {}",
                "Log Directory:".dimmed(),
                log_dir.display().to_string().dimmed()
            );
        }

        if let Some(space) = self.available_disk_space {
            println!(
                "  {} {}",
                "Available Space:".dimmed(),
                format_size(space, BINARY).cyan()
            );
        }
    }
}

/// How long to wait for the server before calling it unreachable. Short on purpose: this is
/// a status command, and a hung probe is worse than a fast "Disconnected".
const SERVER_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

impl ServerStatus {
    /// Probe the server's unauthenticated `/v1/version` through the SDK's generated client.
    ///
    /// This previously hardcoded `Disconnected` and "Backend not implemented" — a claim that
    /// stopped being true once the server shipped, and one a user could not tell apart from
    /// a genuine outage. The probe needs no session, so it reports honestly whether or not
    /// the user is logged in.
    pub(crate) async fn check(remote: &RemoteConfig) -> Result<Self> {
        // `sync_endpoint` is the bare server origin (see `RemoteConfig::from_env`), which is
        // exactly the base the generated operation paths hang off.
        let api_endpoint = remote.sync_endpoint.clone();

        // Over the SDK's one HTTP client rather than the generated `Client::new`, so the probe
        // carries the same protocol handshake every other request does; `/v1/version` is
        // exempt from the gate, and a probe that spoke differently from the calls it precedes
        // would tell the user nothing about them.
        let client = match capsule_sdk::net::trust::http_client_for(&api_endpoint)
            .map_err(|error| error.to_string())
            .and_then(|http| {
                capsule_sdk::rest::Client::with_client(http, &api_endpoint)
                    .map_err(|error| error.to_string())
            }) {
            Ok(client) => client,
            Err(error) => {
                return Ok(ServerStatus {
                    api_endpoint,
                    connection: ConnectionStatus::Error,
                    api_version: None,
                    response_ms: None,
                    error: Some(error),
                });
            }
        };

        let started = std::time::Instant::now();
        let probe = tokio::time::timeout(SERVER_PROBE_TIMEOUT, client.get_version()).await;
        let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        Ok(match probe {
            Ok(Ok(response)) => ServerStatus {
                api_endpoint,
                connection: ConnectionStatus::Connected,
                api_version: Some(response.into_inner().version),
                response_ms: Some(elapsed),
                error: None,
            },
            Ok(Err(error)) => ServerStatus {
                api_endpoint,
                connection: ConnectionStatus::Error,
                api_version: None,
                response_ms: Some(elapsed),
                error: Some(error.to_string()),
            },
            Err(_timed_out) => ServerStatus {
                api_endpoint,
                connection: ConnectionStatus::Disconnected,
                api_version: None,
                response_ms: None,
                error: Some(format!(
                    "no response within {}s",
                    SERVER_PROBE_TIMEOUT.as_secs()
                )),
            },
        })
    }

    pub(crate) fn display(&self) {
        println!("{}", "Server/API Status:".bright_yellow().bold());

        println!(
            "  {} {}",
            "API Endpoint:".dimmed(),
            self.api_endpoint.cyan()
        );

        let connection = match self.connection {
            ConnectionStatus::Connected => "Connected".green(),
            ConnectionStatus::Disconnected => "Disconnected".red(),
            ConnectionStatus::Error => "Error".red(),
        };
        println!("  {} {connection}", "Connection:".dimmed());
        if let Some(error) = &self.error {
            println!("  {} {}", "Reason:".dimmed(), error.red());
        }

        if let Some(version) = &self.api_version {
            println!("  {} {}", "API Version:".dimmed(), version.cyan());
        } else {
            println!("  {} {}", "API Version:".dimmed(), "Unknown".dimmed());
        }

        if let Some(time) = self.response_ms {
            println!(
                "  {} {}ms",
                "Response Time:".dimmed(),
                time.to_string().cyan()
            );
        }
    }
}

impl SyncStatus {
    /// Report what the local sync store actually holds.
    pub(crate) async fn check(db: &LocalDb) -> Result<Self> {
        // Tombstones included: a synced-then-deleted asset is still something the store
        // knows about, and hiding it would understate what a re-sync would reconcile.
        let rows = crate::remote::list(db, true).await?;
        Ok(SyncStatus {
            local_assets: u32::try_from(rows.len()).unwrap_or(u32::MAX),
            last_completed: crate::syncstore::last_completed_sync(db).await?,
        })
    }

    pub(crate) fn display(&self) {
        println!("{}", "Sync Status:".bright_yellow().bold());
        println!(
            "  {} {}",
            "Local Files:".dimmed(),
            self.local_assets.to_string().cyan()
        );
        let last = self
            .last_completed
            .map_or_else(|| "never".to_owned(), |at| at.to_string());
        println!("  {} {}", "Last Sync:".dimmed(), last.cyan());
    }
}

#[cfg(test)]
mod tests;
