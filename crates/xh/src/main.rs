pub mod protocol;
pub mod session;
pub mod store;
pub mod transport;

use clap::{CommandFactory, Parser};

#[derive(Parser)]
#[command(name = "xh", version, about = "X Harness")]
struct Cli {}

fn main() -> std::io::Result<()> {
    Cli::parse();
    Cli::command().print_help()
}
