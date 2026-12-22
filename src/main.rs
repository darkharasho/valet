mod cdp;
mod chrome;
mod spike;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(name = "valet", about = "Headless browser daemon for AI agents")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Milestone 1: Google sign-in persistence spike.
    Spike {
        #[command(subcommand)]
        step: SpikeStep,
    },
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
enum Mode {
    Private,
    Headless,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().cmd {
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
