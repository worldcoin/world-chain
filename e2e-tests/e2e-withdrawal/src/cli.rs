use crate::{
    cmd::Command,
    types::{StepError, StepOutcome},
};
use clap::Parser;

/// Command-line arguments for e2e-withdrawal.
#[derive(Debug, Parser)]
pub struct Cli {
    /// The command to run.
    #[command(subcommand)]
    command: Command,
}

impl Cli {
    /// Run the cli binary to completion.
    pub async fn run(&self) -> Result<StepOutcome, StepError> {
        self.command.run().await
    }
}
