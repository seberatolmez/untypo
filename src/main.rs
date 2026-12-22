//! Entry point for the `untypo` shell wrapper binary.

use std::process::ExitCode;

fn main() -> ExitCode {
    untypo::cli::run()
}
