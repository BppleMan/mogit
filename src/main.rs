use clap::Parser;
use mgit::cli::{Cli, SubCmd};
use mgit::commands::manual_command::ManualArgument;
use mgit::core::command::Command;
use mgit::core::config::Config;
use mgit::core::workspace::Workspace;
use mgit::search_project_dir;

fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    let cli = Cli::parse();
    let cwd = cli.cwd.map_or_else(std::env::current_dir, Ok)?;
    println!("{}", cwd.display());
    if cli.command.is_some() && cli.command.as_ref().unwrap().is_init() {
        let config = Config::init(&cwd)?;
        println!("Config file created at: {}", config.file_path().display());
        println!("{:#?}", config);
        return Ok(());
    }
    let config = Config::from_project_dir(search_project_dir(&cwd)?)?;
    let mut workspace: Workspace = config.try_into()?;
    println!("{:#?}", workspace);

    let command = match cli.command {
        None => Command::Manual(ManualArgument::new(cli.args)),
        Some(SubCmd::Deploy(args)) => Command::Deploy(args),
        Some(SubCmd::Squash(args)) => Command::Squash(args),
        Some(SubCmd::Fetch(args)) => Command::Fetch(args),
        Some(SubCmd::Init) => unreachable!(),
    };
    workspace.run(command)?;

    Ok(())
}
