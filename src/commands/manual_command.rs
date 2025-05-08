use crate::commands::Command;
use crate::config::{Config, ConfigProtocol};
use crate::print::print_section;
use clap_derive::Args;
use color_eyre::eyre::eyre;

#[derive(Debug, Clone, Args)]
pub struct ManualCommand {
    pub args: Vec<String>,
}

impl ManualCommand {
    pub fn new(args: Vec<String>) -> Self {
        Self { args }
    }
}

impl Command for ManualCommand {
    fn run(self, config: &mut Config) -> color_eyre::Result<()> {
        if self.args.is_empty() {
            return Err(eyre!("No arguments provided for git command"));
        }
        let args_string = self.args.join(" ");
        for module in &config.modules {
            let cwd = config.module_path(module);
            print_section(module.as_path().to_str().unwrap(), 5, Some(40));
            println!("Running [{}] ......", args_string);
            let mut child = std::process::Command::new("zsh");
            child.arg("-c").arg(self.args.join(" ")).current_dir(cwd);
            child.spawn()?.wait()?;
        }
        Ok(())
    }
}
