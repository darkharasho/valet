mod cli;

use valet::{auth, chrome, daemon, mcp, paths, spike};

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(name = "valet", about = "Headless browser daemon for AI agents")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    /// Print the raw daemon result as JSON.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Milestone 1: Google sign-in persistence spike.
    Spike {
        #[command(subcommand)]
        step: SpikeStep,
    },
    /// Run the daemon on the private Unix socket.
    Serve {
        /// How to show the browser (default: $VALET_DISPLAY, else private).
        #[arg(long, value_enum, env = "VALET_DISPLAY", default_value = "private")]
        display: Mode,
        /// Where wait_human shows the browser (default: the desktop; tests use headless).
        #[arg(long, value_enum, env = "VALET_HANDOFF_DISPLAY", hide = true)]
        handoff_display: Option<HandoffMode>,
    },
    #[command(flatten)]
    Remote(cli::Remote),
    /// Run an MCP server on stdio (token from $VALET_TOKEN).
    Mcp,
    /// Manage client tokens.
    Client {
        #[command(subcommand)]
        action: ClientAction,
    },
}

#[derive(Subcommand)]
enum ClientAction {
    /// Create a client and print its token (shown once).
    Add { name: String },
    /// List client names.
    List,
    /// Remove a client.
    Remove { name: String },
}

#[derive(Subcommand)]
enum SpikeStep {
    /// Open a visible window so you can sign in to Google once by hand.
    Signin {
        #[arg(long, default_value = "google-dev")]
        profile: String,
    },
    /// Restart the profile out of sight and check it's still signed in.
    Check {
        #[arg(long, default_value = "google-dev")]
        profile: String,
        /// Modes to test (default: both).
        #[arg(long, value_enum)]
        mode: Vec<Mode>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum HandoffMode {
    Headless,
}

#[derive(Clone, Copy, ValueEnum)]
enum Mode {
    Private,
    Headless,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let Cli { cmd, json } = Cli::parse();
    match cmd {
        Cmd::Remote(r) => std::process::exit(cli::run(r, json).await),
        Cmd::Serve { display, handoff_display } => {
            let display = match display {
                Mode::Private => chrome::Display::Private,
                Mode::Headless => chrome::Display::Headless,
            };
            let handoff = handoff_display.map(|HandoffMode::Headless| chrome::Display::Headless);
            daemon::serve_full(
                display,
                handoff,
                &paths::socket_path(),
                None,
                Vec::new(),
                std::sync::Arc::new(valet::notify::Notifier::from_env()),
            )
            .await
        }
        Cmd::Mcp => mcp::run_stdio(std::env::var("VALET_TOKEN").ok()).await,
        Cmd::Client { action } => {
            let path = auth::clients_path();
            let mut clients = auth::Clients::load(&path)?;
            match action {
                ClientAction::Add { name } => {
                    let token = clients.add(&name)?;
                    clients.save(&path)?;
                    println!("{token}");
                    eprintln!("Set VALET_TOKEN for this client. The token is not shown again.");
                }
                ClientAction::List => {
                    for n in clients.names() {
                        println!("{n}");
                    }
                }
                ClientAction::Remove { name } => {
                    clients.remove(&name)?;
                    clients.save(&path)?;
                }
            }
            Ok(())
        }
        Cmd::Spike { step: SpikeStep::Signin { profile } } => spike::signin(&profile).await,
        Cmd::Spike { step: SpikeStep::Check { profile, mode } } => {
            let modes: Vec<chrome::Display> = if mode.is_empty() {
                vec![chrome::Display::Private, chrome::Display::Headless]
            } else {
                mode.iter()
                    .map(|m| match m {
                        Mode::Private => chrome::Display::Private,
                        Mode::Headless => chrome::Display::Headless,
                    })
                    .collect()
            };
            let ok = spike::check(&profile, &modes).await?;
            std::process::exit(if ok { 0 } else { 1 });
        }
    }
}
