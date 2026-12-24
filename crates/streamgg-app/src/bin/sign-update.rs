//! Release tool: signs an update package for the updater of installed apps.
//!
//!   STREAMGG_SIGNING_KEY=<base64 key file> STREAMGG_SIGNING_KEY_PASSWORD=<password> \
//!     cargo run -p streamgg-app --features signer --bin sign-update -- <version> <package>
//!
//! Writes `<package>.sig` next to the package. The key never reaches the command line or a log.

use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [version, package] = args.as_slice() else {
        eprintln!("usage: sign-update <version> <package>");
        return ExitCode::from(2);
    };
    let Ok(key) = std::env::var("STREAMGG_SIGNING_KEY") else {
        eprintln!("STREAMGG_SIGNING_KEY is not set");
        return ExitCode::from(2);
    };
    let password = std::env::var("STREAMGG_SIGNING_KEY_PASSWORD").unwrap_or_default();
    let path = std::path::Path::new(package);
    let file = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(package);
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) => {
            eprintln!("cannot read {package}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let signed =
        streamgg_app::release_signing::sign(&data, file, version, &key, &password, timestamp);
    match signed.map(|signature| std::fs::write(format!("{package}.sig"), signature)) {
        Ok(Ok(())) => {
            println!("signed {file} for {version}");
            ExitCode::SUCCESS
        }
        Ok(Err(error)) => {
            eprintln!("cannot write the signature: {error}");
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("not signed: {error}");
            ExitCode::FAILURE
        }
    }
}
