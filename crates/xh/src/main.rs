pub mod protocol;

use clap::{CommandFactory, Parser};

#[derive(Parser)]
#[command(name = "xh", version, about = "X Harness")]
struct Cli {}

fn main() -> std::io::Result<()> {
    Cli::parse();
    Cli::command().print_help()
}
