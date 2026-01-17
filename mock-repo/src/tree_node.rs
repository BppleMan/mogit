use crate::handler::fs_handler::FsHandler;
use color_eyre::eyre::WrapErr;
use std::borrow::Cow;
use std::fmt::{Debug, Formatter};
use std::path::{Path, PathBuf};

#[derive(Clone, PartialEq, Eq)]
pub enum TreeNode {
    Dir {
        path: PathBuf,
        children: Vec<TreeNode>,
    },
    File {
        path: PathBuf,
        content: Option<String>,
    },
}

impl TreeNode {
    pub fn create(&self) {
        match self {
            TreeNode::Dir { path, children: _ } => {
                std::fs::create_dir_all(path)
                    .wrap_err_with(|| format!("Failed to create directory: {}", path.display()))
                    .unwrap();
            }
            TreeNode::File { path, content } => {
                if let Some(content) = content {
                    std::fs::write(path, content)
                        .wrap_err_with(|| format!("Failed to write file: {}", path.display()))
                        .unwrap();
                } else {
                    std::fs::File::create(path)
                        .wrap_err_with(|| format!("Failed to create file: {}", path.display()))
                        .unwrap();
                }
            }
        }
    }
}

impl Debug for TreeNode {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut stack = vec![(self, 0)];
        while let Some((node, level)) = stack.pop() {
            match node {
                TreeNode::Dir { path, children } => {
                    if f.alternate() {
                        writeln!(f, "{:indent$}Dir({:?})", "", path, indent = level * 4)?;
                    } else {
                        writeln!(f, "{:indent$}D({})", "", path.display(), indent = level * 4)?;
                    }
                    stack.extend(children.iter().rev().map(|c| (c, level + 1)));
                }
                TreeNode::File { path, content } => {
                    if f.alternate() {
                        writeln!(
                            f,
                            "{:indent$}File({:?}): {:?}",
                            "",
                            path,
                            content.as_ref().map(|s| s.as_str()),
                            indent = level * 4
                        )?;
                    } else {
                        writeln!(f, "{:indent$}F({})", "", path.display(), indent = level * 4)?;
                    }
                }
            }
        }
        Ok(())
    }
}

impl FsHandler for TreeNode {
    type Appender = Self;
    fn path(&self) -> &Path {
        match self {
            Self::Dir { path, .. } => path,
            Self::File { path, .. } => path,
        }
    }

    fn name(&self) -> Cow<'_, str> {
        match self {
            Self::Dir { path, .. } => path.file_name().expect("No file name").to_string_lossy(),
            Self::File { path, .. } => path.file_name().expect("No file name").to_string_lossy(),
        }
    }

    fn file(mut self, name: impl AsRef<str>, content: Option<impl Into<String>>) -> Self {
        match &mut self {
            TreeNode::Dir { path, children } => {
                let node = Self::File {
                    path: path.join(name.as_ref()),
                    content: content.map(|s| s.into()),
                };
                node.create();
                children.push(node);
            }
            TreeNode::File { .. } => panic!("Cannot append file to a file"),
        }
        self
    }

    fn dir(mut self, name: impl AsRef<str>) -> Self {
        match &mut self {
            TreeNode::Dir { path, children } => {
                let node = Self::Dir {
                    path: path.join(name.as_ref()),
                    children: vec![],
                };
                node.create();
                children.push(node);
            }
            TreeNode::File { .. } => panic!("Cannot append dir to a file"),
        }
        self
    }

    fn dir_recursive<F>(mut self, name: impl AsRef<str>, appender: F) -> Self
    where
        F: FnOnce(Self::Appender) -> Self::Appender,
    {
        match &mut self {
            TreeNode::Dir { path, children } => {
                let mut node = Self::Dir {
                    path: path.join(name.as_ref()),
                    children: vec![],
                };
                node.create();
                node = appender(node);
                children.push(node);
            }
            TreeNode::File { .. } => panic!("Cannot append dir to a file"),
        }
        self
    }
}
