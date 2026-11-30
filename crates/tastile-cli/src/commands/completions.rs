//! Shell completion generation.

use std::process::ExitCode;

use anyhow::Result;
use clap::CommandFactory;
use clap_complete::{Generator, Shell};

use crate::cli::Cli;

pub fn run(shell: Shell) -> Result<ExitCode> {
    let mut cmd = Cli::command();
    // Mirror `clap_complete::generate`: it sets the bin name, builds the
    // command, then delegates to the shell generator.
    cmd.set_bin_name("tastile");
    cmd.build();
    // `generate` unwraps the io result and panics on EPIPE, so `tastile
    // completions bash | head` surfaced a broken-pipe panic. `try_generate`
    // returns the error instead; exit quietly like `outln!` does (cli#39).
    match shell.try_generate(&cmd, &mut std::io::stdout()) {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(ExitCode::SUCCESS),
        Err(e) => Err(e.into()),
    }
}
