use clap_derive::Args;

#[derive(Debug, Clone, Args)]
pub struct ManualArgument {
    pub args: Vec<String>,
}

impl ManualArgument {
    pub fn new(args: Vec<String>) -> Self {
        Self { args }
    }
}

// impl Command for ManualArgument {
//     fn run(self, config: &mut Config) -> color_eyre::Result<()> {
//         if self.args.is_empty() {
//             return Err(eyre!("No arguments provided for git command"));
//         }
//         let args_string = self.args.join(" ");
//         for module in &config.modules {
//             let cwd = config.module_path(module);
//             print_section(module.as_path().to_str().unwrap(), 5, Some(40));
//             println!("Running [{}] ......", args_string);
//             let mut child = std::process::Command::new("zsh");
//             child.arg("-c").arg(self.args.join(" ")).current_dir(cwd);
//             child.spawn()?.wait()?;
//         }
//         Ok(())
//     }
// }
