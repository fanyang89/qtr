use anyhow::Result;
use clap::Parser;
use qtr::{
    config::{Cli, Command},
    disk, fault_cli, host, kernel, network, run_cli, skill, storage, vm, web,
};

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::BlockWorker { name, mode } => qtr::fault::block::worker::run(&name, mode),
        Command::Disk(args) => disk::run(args),
        Command::Host(args) => host::run(args),
        Command::Storage(args) => storage::run(args),
        Command::Net(args) => network::run(args),
        Command::Vm(args) => vm::run(args),
        Command::Run(args) => run_cli::run(args),
        Command::Fault(args) => fault_cli::run(args),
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
