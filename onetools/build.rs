use std::process::Command;

fn main() {
    // Extract onelib's version from its Cargo.toml so we can show it
    // in the onetools --version and --help output.
    let output = Command::new("cargo")
        .args(["metadata", "--format-version=1", "--no-deps"])
        .output()
        .expect("failed to run cargo metadata");

    let metadata = String::from_utf8(output.stdout).unwrap();

    // Simple extraction: find "onelib" package version in the JSON.
    // We avoid a serde dependency by doing basic string matching.
    let version = metadata
        .split("\"name\":\"onelib\"")
        .nth(1)
        .and_then(|s| s.split("\"version\":\"").nth(1))
        .and_then(|s| s.split('"').next())
        .unwrap_or("unknown");

    println!("cargo:rustc-env=ONELIB_VERSION={version}");
    println!("cargo:rerun-if-changed=../onelib/Cargo.toml");
}
