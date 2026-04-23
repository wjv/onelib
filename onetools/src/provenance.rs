use time::OffsetDateTime;

use onelib::types::Provenance;

/// Build a UTC timestamp in ONEcode provenance format (`YYYY-MM-DD_HH:MM:SS`).
pub fn now_timestamp() -> String {
    let now = OffsetDateTime::now_utc();
    format!(
        "{:04}-{:02}-{:02}_{:02}:{:02}:{:02}",
        now.year(),
        now.month() as u8,
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
    )
}

/// Build a provenance record for an onetools subcommand invocation.
pub fn make_provenance(command: String) -> Provenance {
    Provenance {
        program: "onetools".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        command,
        date: now_timestamp(),
    }
}
