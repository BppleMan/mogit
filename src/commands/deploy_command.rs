use crate::commands::{Command, CommonArgs};
use crate::config::Config;
use crate::git_wrapper::{checkout, merge, pull, push};
use crate::print::print_section;
use clap_derive::Args;

#[derive(Debug, Clone, Args)]
pub struct DeployCommand {
    #[clap(flatten)]
    pub common_args: CommonArgs,
}

impl Command for DeployCommand {
    fn run(self, config: &Config) -> color_eyre::Result<()> {
        let args = self.common_args;
        for module in &config.modules {
            print_section(module.as_path().to_str().unwrap(), 5, None);
            let cwd = config.config_path.join(module);
            checkout(&args.to, &cwd)?;
            pull(&cwd)?;
            merge(&args.from, &cwd)?;
            push(&cwd)?;
            checkout(&args.to, &cwd)?;
        }
        Ok(())
    }
}
