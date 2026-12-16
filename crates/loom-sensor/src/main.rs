//! Static container entry point. Deliberately no CLI, filesystem or HTTP operations.
use std::io::{self, Read, Write};
use std::process::ExitCode;

fn main() -> ExitCode {
    if loom_sensor::lock_down().is_err() {
        return ExitCode::FAILURE;
    }
    let mut frame = Vec::new();
    if io::stdin()
        .take(loom_sensor::MAX_FRAME as u64 + 1)
        .read_to_end(&mut frame)
        .is_ok()
    {
        if let Ok(code) = loom_sensor::process(&frame) {
            if io::stdout().write_all(&[code]).is_ok() {
                return ExitCode::SUCCESS;
            }
        }
    }
    ExitCode::FAILURE
}
