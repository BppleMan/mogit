use mgit::commands::deploy_command::DeployArgument;
use mgit::core::command::Command;
use mgit::core::config::Config;
use mgit::core::config::config_v2::ConfigV2;
use mgit::core::workspace::Workspace;
use mock_repo::handler::fs_handler::FsHandler;
use mock_repo::handler::git_handler::GitHandler;
use mock_repo::repo_builder::RepoBuilder;
use std::path::PathBuf;

// fn main() -> color_eyre::Result<()> {
//     color_eyre::install()?;
//
//     let temp_dir = tempfile::Builder::new().prefix("mock-repo").tempdir()?;
//     let project_dir = temp_dir.path().join("mock-repo");
//     let config = ConfigV2 {
//         project_dir: project_dir.clone(),
//         modules: vec![PathBuf::from(".")],
//         main_branch: "main".to_string(),
//         prod_branch: "prod".to_string(),
//         need_fetch_branches: vec!["main".to_string()],
//         ..Default::default()
//     };
//     let bare_repo = RepoBuilder::new(temp_dir.path().join("mock-repo.git")).init_bare()?;
//     let repo_builder = RepoBuilder::new(&project_dir)
//         .init()?
//         .add_remote("origin", bare_repo.path().to_string_lossy())?
//         .file("README.md", Some("# Mock Repo".to_string()))
//         .add_all()?
//         .commit("Initial commit")?
//         .manual("push -u origin main".split(' '))?
//         .new_branch("feature")?
//         .dir_recursive("src", |src| {
//             src.file(
//                 "main.rs",
//                 Some("fn main() { println!(\"Hello, world!\"); }".to_string()),
//             )
//             .file(
//                 "lib.rs",
//                 Some("pub fn hello() { println!(\"Hello, world!\"); }".to_string()),
//             )
//         })
//         .add_all()?
//         .commit("Add src directory, with main.rs & lib.rs")?
//         .manual("push -u origin feature".split(' '))?;
//
//     let mut workspace = Workspace::try_from(Config::V2(config))?;
//     workspace.run(Command::Deploy(DeployArgument::default()))?;
//
//     Ok(())
// }

fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    let temp_dir = tempfile::Builder::new().prefix("mock-repo").tempdir()?;
    let project_dir = temp_dir.path().join("mock-repo");
    let config = ConfigV2 {
        project_dir: project_dir.clone(),
        modules: vec![PathBuf::from(".")],
        main_branch: "main".to_string(),
        prod_branch: "prod".to_string(),
        need_fetch_branches: vec!["main".to_string()],
        ..Default::default()
    };
    let bare_repo =
        RepoBuilder::new(temp_dir.path().join("mock-repo.git")).git(|git| git.init_bare())?;
    let _repo_builder = RepoBuilder::new(&project_dir)
        .git(|git| {
            git.init()?
                .add_remote("origin", bare_repo.path().to_string_lossy())
        })?
        .file("README.md", Some("# Mock Repo"))
        .git(|git| {
            git.add_all()?
                .commit("Initial commit")?
                .new_branch("feature")?
                .manual("push -u origin feature")?
                .checkout("main")
        })?
        .dir_recursive("src", |src| {
            src.file(
                "main.rs",
                Some("fn main() { println!(\"Hello, world!\"); }"),
            )
            .file(
                "lib.rs",
                Some("pub fn hello() { println!(\"Hello, world!\"); }"),
            )
        })
        .git(|git| {
            git.add_all()?
                .commit("Add src directory, with main.rs & lib.rs")?
                .manual("push -u origin main")?
                .checkout("main")
        })?
        .dir_recursive("src", |src| {
            src.file(
                "feature.rs",
                Some("fn feature() { println!(\"Feature!\"); }"),
            )
        })
        .git(|git| {
            git.add_all()?
                .commit("Add src/feature.rs")?
                .manual("push -u origin feature")?
                .checkout("main")?
                .merge("feature")?
                .checkout("feature")
        })?
        .file(
            "src/feature2.rs",
            Some("fn feature2() { println!(\"Feature2!\"); }"),
        )
        .git(|git| git.add_all()?.commit("Add src/feature2.rs"))?;

    let mut workspace = Workspace::try_from(Config::V2(config))?;
    workspace.run(Command::Deploy(DeployArgument::default()))?;

    Ok(())
}
