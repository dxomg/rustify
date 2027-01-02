mod block_font;
mod cache;
mod config;
mod deezer_proxy;
mod file_log;
mod http_stream;
mod icons;
mod lyrics;
mod last_played;
mod mpris;
mod opus_webm;
mod pcm_prefetch;
mod player;
mod rich_presence;
mod settings_ui;
mod sources;
mod spotify;
mod theme;
mod tui;
mod updater;
mod visualizer;
#[cfg(target_os = "windows")]
mod windows_media;
mod yt_proxy;

use clap::{Parser, Subcommand};
use thiserror::Error;

use config::Config;
use spotify::{Spotify, SpotifyError};

#[derive(Debug, Error)]
enum AppError {
    #[error(transparent)]
    Config(#[from] config::ConfigError),
    #[error(transparent)]
    Spotify(#[from] SpotifyError),
}

#[derive(Parser)]
#[command(
    name = "rustify",
    version,
    about = "TUI Spotify client that plays matched tracks from Deezer / YouTube Music"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Sign in to Spotify with OAuth PKCE (opens a browser)
    Login {
        /// Sign in with an existing Spotify access token
        #[arg(long)]
        token: Option<String>,
        /// Override the Spotify client ID used for OAuth
        #[arg(long)]
        client_id: Option<String>,
    },
    /// Forget stored Spotify credentials
    Logout,
    /// Show the currently signed-in Spotify username
    Whoami,
    /// Show the config file path and current settings
    Config,
}

#[tokio::main]
async fn main() {
    file_log::init();
    // `opus-decoder` can panic on unusual CELT packets in debug builds. We catch
    // and skip those packets, so suppress their stderr panic output to avoid
    // corrupting the TUI's alternate screen.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let file = info.location().map(|l| l.file()).unwrap_or("");
        if file.contains("opus-decoder") {
            log::warn!("ignored opus-decoder panic: {info}");
            return;
        }
        default_hook(info);
    }));
    if let Err(err) = run().await {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), AppError> {
    let cli = Cli::parse();
    let mut cfg = Config::load()?;

    match cli.command {
        Some(Commands::Login { token, client_id }) => {
            if let Some(id) = client_id {
                cfg.spotify_client_id = Some(id);
                cfg.save()?;
            }
            let name = Spotify::login(&cfg, token).await?;
            println!("Logged in as {name}");
        }
        Some(Commands::Logout) => {
            Spotify::logout().await?;
            println!("Logged out (removed stored Spotify credentials)");
        }
        Some(Commands::Whoami) => {
            let spotify = Spotify::connect(&cfg).await?;
            println!("{}", spotify.username());
        }
        Some(Commands::Config) => {
            println!("config file: {}", Config::path()?.display());
            println!("{}", serde_json::to_string_pretty(&cfg).unwrap());
        }
        None => {
            cache::init(&cfg)?;
            http_stream::set_headroom_mb(cfg.stream_headroom_mb);
            let spotify = match Spotify::connect(&cfg).await {
                Ok(s) => s,
                Err(SpotifyError::NotLoggedIn) => {
                    println!("Not logged in. Run `rustify login` to sign in with Spotify first.");
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            };
            let http = reqwest::Client::builder()
                .user_agent("rustify/0.1")
                .build()
                .expect("failed to build HTTP client");
            if let Err(err) = tui::run(cfg, spotify, http).await {
                eprintln!("TUI error: {err}");
            }
        }
    }
    Ok(())
}
