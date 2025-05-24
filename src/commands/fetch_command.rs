use clap_derive::Args;
use std::option::Option;

#[derive(Debug, Clone, Args)]
pub struct FetchArgument {}

// impl Command for FetchArgument {
//     fn run(self, workspace: Workspace) -> color_eyre::Result<()> {
//         let current_branch = active_branch(config.module_path(&config.modules[0]))?;
//         let branches = list_branches_with_config(config)?;
//         config.need_fetch_branches = multi_select_branch(
//             "选择需要 fetch 的分支",
//             std::mem::take(&mut config.need_fetch_branches),
//             branches,
//         )?;
//
//         config.save()?;
//
//         let batch_branches = config
//             .need_fetch_branches
//             .iter()
//             .filter(|b| b != &&current_branch)
//             .collect::<Vec<_>>();
//         for module in &config.modules {
//             print_section(module.as_path().to_str().unwrap(), 5, Some(40));
//             let cwd = config.module_path(module);
//             if config.need_fetch_branches.contains(&current_branch) {
//                 pull(&cwd)?;
//             }
//             fetch_branches(batch_branches.to_vec(), Option::<&str>::None, &cwd)?;
//         }
//         Ok(())
//     }
// }
