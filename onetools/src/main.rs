mod cli;
mod colour;
mod cmd;
mod error;
mod logging;
mod provenance;
mod seqio;

use clap::Parser;
use tracing::error;

use cli::{Cli, Command};

fn main() {
    let cli = Cli::parse();

    let use_colour = cli.colour.use_colour();

    if let Err(e) = logging::init_logging(cli.verbose, use_colour)
        && !cli.verbose.is_silent()
    {
        eprintln!("Warning: failed to initialise logging: {e}");
    }

    let result = match &cli.command {
        Command::Check(args) => cmd::check::run(args, use_colour),
        Command::Convert(args) => cmd::convert::run(args, use_colour),
        Command::Extract(args) => cmd::extract::run(args, use_colour),
        Command::Pack(args) => cmd::pack::run(args, use_colour),
        Command::Stat(args) => cmd::stat::run(args, use_colour),
        Command::View(args) => cmd::view::run(args, use_colour),
    };

    if let Err(e) = result {
        error!("{e:#}");
        std::process::exit(1);
    }
}
