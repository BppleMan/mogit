use clap::Parser;
use mgit::cli::Cli;
use mgit::core::workspace::Workspace;

fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    let cli = Cli::parse();
    let cwd = cli.cwd.map_or_else(std::env::current_dir, Ok)?;
    println!("{}", cwd.display());
    Workspace::run(cli.command, cwd)?;

    Ok(())
}
