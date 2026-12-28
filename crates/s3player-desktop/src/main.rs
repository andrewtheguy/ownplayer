// A release build on Windows has no console window behind it.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::process::ExitCode;

fn main() -> ExitCode {
    match s3player_desktop::desktop::run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log::error!("s3player failed to start: {error:#}");
            eprintln!("s3player failed to start: {error:#}");
            ExitCode::FAILURE
        }
    }
}
