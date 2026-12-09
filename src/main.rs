use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use pollster::FutureExt as _;
use tracing_subscriber::EnvFilter;

mod bump;
mod changelog;
mod commit;
mod init;
mod marker;
mod prompt;
mod seal;
mod vcs;
mod workspace;

#[derive(Parser)]
#[command(
    version,
    about = "Seal workspace versions and changelogs from jj history"
)]
struct Opts {
    #[arg(short = 'R', long, default_value = ".", global = true)]
    repository: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Init(init::Opts),
    Seal(seal::Opts),
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    let opts = Opts::parse();
    async {
        let mut vcs = vcs::Vcs::load(&opts.repository).await?;
        match opts.command {
            Command::Init(o) => init::run(&mut vcs, o).await,
            Command::Seal(o) => seal::run(&mut vcs, o).await,
        }
    }
    .block_on()
}
