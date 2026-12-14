use anyhow::Result;
use clap::Parser;
use qtr::{
    config::{Cli, Command},
    disk, host, kernel, network, skill, storage, vm, web,
};

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Disk(args) => disk::run(args),
        Command::Host(args) => host::run(args),
        Command::Storage(args) => storage::run(args),
        Command::Net(args) => network::run(args),
        Command::Vm(args) => vm::run(args),
        Command::Skill { command } => skill::run(command),
        Command::Kernel { command } => match kernel::run(command) {
            Ok(code) => std::process::exit(code),
            Err(error) => {
                eprintln!("Kernel run failed: {error:#}");
                std::process::exit(128);
            }
        },
        Command::Web(args) => web::run(args),
    }
}
