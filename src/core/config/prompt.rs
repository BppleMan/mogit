use color_eyre::Result;
use git_wrapper::{list_branches, normalize_branches};
use inquire::{MultiSelect, Select};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub fn detect_modules(cwd: impl AsRef<Path>) -> Result<Vec<PathBuf>> {
    let mut modules = std::fs::read_dir(&cwd)?
        .flatten()
        .flat_map(|m| m.path().strip_prefix(&cwd).map(|p| p.to_owned()))
        .filter(|p| p.is_dir())
        .map(|m| m.to_string_lossy().to_string())
        .collect::<Vec<_>>();
    modules.insert(0, PathBuf::from(".").to_string_lossy().to_string());
    let selected_modules =
        MultiSelect::new(&format!("选择模块 [{}]", cwd.as_ref().display()), modules)
            .with_vim_mode(true)
            .with_page_size(10)
            .prompt()?
            .into_iter()
            .map(|m| PathBuf::from(m.trim().to_string()))
            .collect::<Vec<_>>();
    Ok(selected_modules)
}

pub fn detect_branches(cwd: impl AsRef<Path>, modules: &[PathBuf]) -> Result<Vec<String>> {
    let branches_set = modules
        .iter()
        .map(|m| cwd.as_ref().join(m))
        .flat_map(list_branches)
        .map(|b| b.into_iter().collect::<HashSet<_>>())
        .collect::<Vec<_>>();
    let branches = normalize_branches(branches_set, []);
    Ok(branches)
}

pub fn detect_main(branches: &[String]) -> Result<String> {
    let main_branch = Select::new("选择主分支", branches.into())
        .with_vim_mode(true)
        .with_page_size(10)
        .prompt()?;
    Ok(main_branch)
}

pub fn detect_prod(branches: &[String]) -> Result<String> {
    let prod_branch = Select::new("选择生产分支", branches.into())
        .with_vim_mode(true)
        .with_page_size(10)
        .prompt()?;
    Ok(prod_branch)
}

pub fn detect_protected(branches: &[String]) -> Result<Vec<String>> {
    let protected_branches = MultiSelect::new("选择保护分支/业务分支", branches.into())
        .with_vim_mode(true)
        .with_page_size(10)
        .prompt()?;
    Ok(protected_branches)
}
