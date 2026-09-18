use std::fs::File;
use std::io::{BufReader, Cursor, Seek, Write};
use std::path::PathBuf;

use clap::Args;

use onelib::reader::OneReader;
use onelib::schema::Schema;
use onelib::types::FieldType;
use onelib::writer::OneWriter;

use crate::provenance::make_provenance;

/// Display a ONEcode file as human-readable ASCII.
///
/// Always writes to stdout. Use `pack` to create binary ONEcode files.
#[derive(Debug, Args)]
pub struct ViewArgs {
    /// Input file.
    #[arg(required = true)]
    pub file: PathBuf,

    /// Show only the header.
    ///
    /// Emits the prolog and schema, then exits without decoding any
    /// data lines.
    #[arg(short = 'H', long = "header-only")]
    pub header_only: bool,

    /// Write a schema file derived from the input and exit.
    #[arg(short = 's', long = "write-schema")]
    pub write_schema: bool,

    /// External schema file.
    #[arg(short = 'S', long = "schema")]
    pub schema: Option<PathBuf>,
}

pub fn run(args: &ViewArgs, _use_colour: bool) -> Result<(), crate::error::OnetoolsError> {
    let ext_schema = match &args.schema {
        Some(path) => {
            let text = std::fs::read_to_string(path)?;
            Some(Schema::from_text(&text).map_err(crate::error::OnetoolsError::Format)?)
        }
        None => None,
    };

    let file = File::open(&args.file)?;
    let reader = BufReader::new(file);
    let mut one = OneReader::open(reader, ext_schema.as_ref(), None)?;

    // -s: write schema and exit.
    if args.write_schema {
        let schema = one.schema();
        let mut buf = String::new();
        schema
            .write_to(&mut buf)
            .map_err(|e| crate::error::OnetoolsError::Format(
                format!("failed to write schema: {e}"),
            ))?;
        std::io::stdout().write_all(buf.as_bytes())?;
        return Ok(());
    }

    // Build provenance.
    let prov = make_provenance(format!(
        "onetools view{}",
        if args.header_only { " -H" } else { "" },
    ));

    // Buffer in a Cursor (stdout isn't seekable), then flush.
    let cursor = Cursor::new(Vec::new());
    let cursor = transcode(
        &mut one,
        cursor,
        false,
        args.header_only,
        prov,
        Default::default(),
    )?;
    std::io::stdout().write_all(cursor.get_ref())?;

    Ok(())
}

/// Copy all lines from a reader to a writer, preserving all fields.
///
/// Shared between `view` and `pack` — works at the ONEcode level,
/// schema-agnostic.
pub(crate) fn transcode<R, W>(
    reader: &mut OneReader<R>,
    output: W,
    is_binary: bool,
    header_only: bool,
    prov: onelib::types::Provenance,
    codec: onelib::writer::CodecOptions,
) -> Result<W, crate::error::OnetoolsError>
where
    R: std::io::Read + Seek,
    W: Write + Seek,
{
    let mut writer =
        OneWriter::from_reader_with_provenance(output, reader, is_binary, &[prov])?
            .with_codec_options(codec);

    if !header_only {
        while let Some(t) = reader.read_line()? {
            let li = reader.schema().info.get(&t).unwrap();

            for (i, ft) in li.field_types.iter().enumerate() {
                if !ft.is_list() {
                    match ft {
                        FieldType::Int => writer.set_int(i, reader.int_field(i)),
                        FieldType::Real => writer.set_real(i, reader.real_field(i)),
                        FieldType::Char => writer.set_char(i, reader.char_field(i)),
                        _ => {}
                    }
                }
            }

            let list_data = if li.list_field.is_some() {
                Some(reader.list_bytes())
            } else {
                None
            };
            writer.write_line(t, list_data)?;
        }
    }

    Ok(writer.close()?)
}

