use std::fs::File;
use std::io::{BufReader, BufWriter, Cursor, Seek, Write};
use std::path::PathBuf;

use clap::Args;

use onelib::reader::OneReader;
use onelib::schema::Schema;
use onelib::types::{FieldType, Provenance};
use onelib::writer::OneWriter;

/// Convert between ASCII and binary ONEcode formats.
#[derive(Debug, Args)]
pub struct ViewArgs {
    /// Input file.
    #[arg(required = true)]
    pub file: PathBuf,

    /// Write binary output.
    #[arg(short = 'b', long)]
    pub binary: bool,

    /// Output file (default: stdout for ASCII).
    #[arg(short = 'o', long)]
    pub output: Option<PathBuf>,

    /// Write only the header (always ASCII).
    #[arg(short = 'H', long = "header-only")]
    pub header_only: bool,

    /// Write a schema file derived from the input and exit.
    #[arg(short = 's', long = "write-schema")]
    pub write_schema: bool,

    /// External schema file.
    #[arg(short = 'S', long = "schema")]
    pub schema: Option<PathBuf>,
}

pub fn run(args: &ViewArgs, _use_colour: bool) -> Result<(), Box<dyn std::error::Error>> {
    let ext_schema = match &args.schema {
        Some(path) => {
            let text = std::fs::read_to_string(path)?;
            Some(Schema::from_text(&text).map_err(|e| format!("{path:?}: {e}"))?)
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
            .map_err(|e| format!("failed to write schema: {e}"))?;
        write_bytes(&args.output, buf.as_bytes())?;
        return Ok(());
    }

    let is_binary = if args.header_only { false } else { args.binary };

    // Build provenance for our output.
    let prov = make_provenance(args);

    // Dispatch based on output target.
    if let Some(path) = &args.output {
        let file = File::create(path)?;
        let output = BufWriter::new(file);
        convert(&mut one, output, is_binary, args.header_only, prov)?;
    } else {
        // Stdout isn't seekable; buffer in memory, then flush.
        let cursor = Cursor::new(Vec::new());
        let cursor = convert(&mut one, cursor, is_binary, args.header_only, prov)?;
        std::io::stdout().write_all(cursor.get_ref())?;
    }

    Ok(())
}

fn convert<R, W>(
    reader: &mut OneReader<R>,
    output: W,
    is_binary: bool,
    header_only: bool,
    prov: Provenance,
) -> Result<W, Box<dyn std::error::Error>>
where
    R: std::io::Read + Seek,
    W: Write + Seek,
{
    let mut writer =
        OneWriter::from_reader_with_provenance(output, reader, is_binary, &[prov])?;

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

fn write_bytes(
    output: &Option<PathBuf>,
    data: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(path) = output {
        std::fs::write(path, data)?;
    } else {
        std::io::stdout().write_all(data)?;
    }
    Ok(())
}

fn make_provenance(args: &ViewArgs) -> Provenance {
    let command = format!(
        "onetools view{}{}{}",
        if args.binary { " -b" } else { "" },
        if args.header_only { " -H" } else { "" },
        args.output
            .as_ref()
            .map(|p| format!(" -o {}", p.display()))
            .unwrap_or_default(),
    );
    Provenance {
        program: "onetools".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        command,
        date: now_timestamp(),
    }
}

fn now_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let s = secs;
    let days = s / 86400;
    let time_of_day = s % 86400;
    let hours = time_of_day / 3600;
    let minutes = (time_of_day % 3600) / 60;
    let seconds = time_of_day % 60;

    let mut y = 1970i64;
    let mut remaining = days as i64;
    loop {
        let year_days = if is_leap(y) { 366 } else { 365 };
        if remaining < year_days {
            break;
        }
        remaining -= year_days;
        y += 1;
    }
    let month_days: &[i64] = if is_leap(y) {
        &[31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        &[31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    let mut m = 0;
    for &md in month_days {
        if remaining < md {
            break;
        }
        remaining -= md;
        m += 1;
    }

    format!(
        "{y:04}-{:02}-{:02}_{hours:02}:{minutes:02}:{seconds:02}",
        m + 1,
        remaining + 1,
    )
}

fn is_leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}
