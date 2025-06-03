use clap::Parser;
use mgit::cli::Cli;
use mgit::core::config::Config;
use mgit::core::workspace::Workspace;
use mgit::util::search_project_dir;

fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    let cli = Cli::parse();
    let cwd = cli.cwd.map_or_else(std::env::current_dir, Ok)?;
    println!("{}", cwd.display());
    if cli.command.is_init() {
        let config = Config::init(&cwd)?;
        println!("Config file created at: {}", config.file_path().display());
        println!("{:#?}", config);
        return Ok(());
    }
    let config = Config::from_project_dir(search_project_dir(&cwd)?)?;
    let mut workspace: Workspace = config.try_into()?;
    println!("{:#?}", workspace);
    workspace.run(cli.command)?;

    Ok(())
}
