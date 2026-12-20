//! The `canbus` command-line tool. See `canbus --help`.

use std::io::ErrorKind;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);

fn main() -> ExitCode {
    // The first Ctrl-C stops the command cleanly (a recording finishes its
    // file); a second one exits at once.
    let _ = ctrlc::set_handler(|| {
        if STOP.swap(true, Ordering::Relaxed) {
            std::process::exit(130);
        }
    });
    let mut out = std::io::stdout().lock();
    match canbus_cli::run(std::env::args_os(), &mut out, &STOP) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if let Some(e) = e.downcast_ref::<clap::Error>() {
                e.exit();
            }
            // `canbus dump | head`: the reader went away.
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::BrokenPipe)
            {
                return ExitCode::SUCCESS;
            }
            eprintln!("canbus: {e}");
            ExitCode::FAILURE
        }
    }
}
