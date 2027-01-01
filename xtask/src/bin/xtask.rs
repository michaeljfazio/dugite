//! Dugite xtask dispatcher.
//!
//! Usage (via cargo alias):
//!   cargo xtask download-upstream-fixtures [--area <name>]

use clap::{Parser, Subcommand};
use xtask::download_upstream_fixtures;

#[derive(Parser)]
#[command(name = "xtask", about = "Dugite workspace task runner")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Download the upstream conformance corpus fixtures.
    DownloadUpstreamFixtures(download_upstream_fixtures::Options),
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Commands::DownloadUpstreamFixtures(options) => download_upstream_fixtures::run(options),
    }
}
