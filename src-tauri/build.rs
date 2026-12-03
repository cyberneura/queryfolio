use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    emit_app_version();
    emit_build_time();
    tauri_build::build()
}

/// Embeds the time of the build as `QUERYFOLIO_BUILT_AT` (seconds since 1970, UTC) for the About
/// dialog (CYBERNEURA-DEV-1461). It is a number, not a formatted string, so that the dialog can show
/// it in the time zone of the machine it runs on: releases are built by GitHub Actions in UTC.
fn emit_build_time() {
    /// 9999-12-31 23:59:59 UTC. A later time does not fit the four-digit year the dialog shows,
    /// and far later ones make the page's `Date` / `Intl` throw.
    const LATEST_SHOWABLE: u64 = 253_402_300_799;
    // The convention of reproducible builds: when it is set, it stands for the time of the build.
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    let built_at = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        // A value the dialog cannot show is ignored, as an unparsable one is: the clock is used instead.
        .filter(|&value| value <= LATEST_SHOWABLE)
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_secs())
        });
    println!("cargo:rustc-env=QUERYFOLIO_BUILT_AT={built_at}");
    // tauri-build and emit_app_version only emit rerun-if-changed for config files, so a build that
    // only changed the sources would keep an old time. Watching a path that never exists runs this
    // script on every release build. Development builds leave it out so that they are not
    // recompiled every time; their time can be old.
    if std::env::var("PROFILE").is_ok_and(|profile| profile == "release") {
        println!("cargo:rerun-if-changed=rerun-on-every-release-build");
    }
}

/// Reads the number that `--version` prints from `tauri.conf.json` and embeds it as
/// `QUERYFOLIO_VERSION`.
///
/// **The Cargo.toml version cannot be used.** The release version is determined by `version`
/// in `src-tauri/tauri.conf.json` (`.github/workflows/release.yml` reads it to create the tag
/// and the Release), and Cargo.toml does not follow it. Printing `CARGO_PKG_VERSION` would make
/// `--version` answer 0.1.0 even when the distributed build is 0.1.4.
///
/// If it cannot be read, **the build fails** (so a wrong number is never embedded silently).
fn emit_app_version() {
    println!("cargo:rerun-if-changed=tauri.conf.json");

    let text = std::fs::read_to_string("tauri.conf.json")
        .expect("src-tauri/tauri.conf.json should be readable");
    let conf: serde_json::Value =
        serde_json::from_str(&text).expect("src-tauri/tauri.conf.json should be valid JSON");
    let version = conf
        .get("version")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .expect("src-tauri/tauri.conf.json should have a non-empty string \"version\"");

    println!("cargo:rustc-env=QUERYFOLIO_VERSION={version}");
}
