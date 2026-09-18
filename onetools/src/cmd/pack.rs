use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::PathBuf;

use clap::Args;
use tracing::info;

use onelib::reader::OneReader;
use onelib::schema::Schema;

use crate::error::OnetoolsError;
use crate::provenance::make_provenance;

/// Write a binary ONEcode file from any ONEcode input.
///
/// Accepts both ASCII and binary ONEcode input. Always writes binary
/// output. Idempotent: packing an already-binary file produces an
/// equivalent binary file.
#[derive(Debug, Args)]
pub struct PackArgs {
    /// Input file (ASCII or binary ONEcode).
    #[arg(required = true)]
    pub file: PathBuf,

    /// Output file (required).
    ///
    /// Always written as binary ONEcode. Packing an already-binary file
    /// produces an equivalent file (idempotent) — useful for
    /// re-packing after a schema change.
    #[arg(short = 'o', long, required = true)]
    pub output: PathBuf,

    /// External schema file.
    #[arg(short = 'S', long = "schema")]
    pub schema: Option<PathBuf>,

    #[command(flatten)]
    pub codec: crate::cli::CodecArgs,
}

pub fn run(args: &PackArgs, _use_colour: bool) -> Result<(), OnetoolsError> {
    let ext_schema = match &args.schema {
        Some(path) => {
            let text = std::fs::read_to_string(path)?;
            Some(Schema::from_text(&text).map_err(OnetoolsError::Format)?)
        }
        None => None,
    };

    let file = File::open(&args.file)?;
    let reader = BufReader::new(file);
    let mut one = OneReader::open(reader, ext_schema.as_ref(), None)?;

    let prov = make_provenance(format!(
        "onetools pack -o {}",
        args.output.display(),
    ));

    let output = File::create(&args.output)?;
    let output = BufWriter::new(output);
    super::view::transcode(
        &mut one,
        output,
        true,
        false,
        prov,
        args.codec.to_options(),
    )?;

    info!(
        "packed {} to {}",
        args.file.display(),
        args.output.display(),
    );

    Ok(())
}
