//! `vnrt-admin`: manages the encrypted credentials file of `vnrt-server`.

use clap::Parser as _;
use vnrt_server::admin::{Cli, run};

fn main() -> anyhow::Result<()> {
    run(
        Cli::parse(),
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    )
}
