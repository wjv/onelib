use std::path::PathBuf;

use clap::Args;

/// Validate a ONEcode file and print summary statistics.
#[derive(Debug, Args)]
pub struct StatArgs {
    /// Input file(s) to validate.
    #[arg(required = true)]
    pub files: Vec<PathBuf>,
}

pub fn run(_args: &StatArgs, _use_colour: bool) -> Result<(), Box<dyn std::error::Error>> {
    todo!("stat subcommand")
}
