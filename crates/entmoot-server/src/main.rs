use std::io::IsTerminal;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use entmoot_net::tls::load_or_generate_self_signed;
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::Role;
use entmoot_server::config::ServerConfig;
use entmoot_server::db::Database;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "entmoot-server",
    about = "Self-hosted Entmoot server & zero-decode SFU"
)]
struct Cli {
    /// Path to server configuration TOML file.
    #[arg(long, default_value = "entmoot.toml", global = true)]
    config: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Start the Entmoot server on a single UDP QUIC port.
    Serve,
    /// Manage invite codes and invite URIs.
    Invite {
        #[command(subcommand)]
        action: InviteCommands,
    },
    /// Print the server's TOFU SHA-256 TLS certificate fingerprint.
    Fingerprint,
}

#[derive(Debug, Subcommand)]
enum InviteCommands {
    /// Create a new invite and print its `entmoot://` URI.
    Create {
        #[arg(long, value_enum, default_value_t = CliRole::Member)]
        role: CliRole,
        /// Maximum redemptions (0 = unlimited).
        #[arg(long, default_value_t = 1)]
        max_uses: u32,
        /// Optional expiration in hours (0 = never expires).
        #[arg(long, default_value_t = 0)]
        expires_hours: u64,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliRole {
    Member,
    Admin,
    Owner,
}

impl From<CliRole> for Role {
    fn from(value: CliRole) -> Self {
        match value {
            CliRole::Member => Role::Member,
            CliRole::Admin => Role::Admin,
            CliRole::Owner => Role::Owner,
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        // No color codes in journald or `docker logs`.
        .with_ansi(std::io::stdout().is_terminal())
        .init();

    let cli = Cli::parse();
    let config = ServerConfig::load_or_create(&cli.config)?;

    match cli.command {
        Commands::Serve => {
            let server = entmoot_server::start(config).await?;
            if let Some(uri) = server.bootstrap_invite_uri() {
                println!("\n=== Entmoot First-Run Owner Invite ===\n{uri}\n");
            }
            println!(
                "Listening on udp://{} (fingerprint: {})",
                server.local_addr(),
                server.fingerprint().to_colon_hex()
            );
            shutdown_signal().await?;
            server.shutdown().await;
        }
        Commands::Invite {
            action:
                InviteCommands::Create {
                    role,
                    max_uses,
                    expires_hours,
                },
        } => {
            let tls = load_or_generate_self_signed(
                &config.cert_path(),
                &config.key_path(),
                &config.extra_tls_sans,
            )?;
            let db = Database::open(&config.db_path()).await?;
            let invite = db
                .create_invite(role.into(), None, max_uses, expires_hours * 3600)
                .await?;
            let uri = InviteUri::new(
                config.public_host,
                config.bind_addr.port(),
                Some(tls.fingerprint),
                Some(invite.code),
            );
            println!("{uri}");
        }
        Commands::Fingerprint => {
            let tls = load_or_generate_self_signed(
                &config.cert_path(),
                &config.key_path(),
                &config.extra_tls_sans,
            )?;
            println!("base64url: {}", tls.fingerprint.to_base64_url());
            println!("sha256:    {}", tls.fingerprint.to_colon_hex());
        }
    }

    Ok(())
}

/// Waits for Ctrl-C, or on Unix also for SIGTERM, which `systemctl stop` and `docker stop` send.
async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = sigterm.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}
