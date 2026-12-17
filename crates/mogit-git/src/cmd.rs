use std::ffi::{OsStr, OsString};

/// Typed argv builder for `git` invocations.
///
/// Prevents shell interpolation and runtime placeholder substitution bugs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitCmd {
    args: Vec<OsString>,
    pathspecs_started: bool,
}

impl GitCmd {
    pub fn new(subcommand: impl AsRef<OsStr>) -> Self {
        Self {
            args: vec![subcommand.as_ref().to_os_string()],
            pathspecs_started: false,
        }
    }

    pub fn empty() -> Self {
        Self::default()
    }

    pub fn flag(mut self, flag: impl AsRef<OsStr>) -> Self {
        debug_assert!(
            !self.pathspecs_started,
            "cannot append flag after pathspecs (`--`)"
        );
        self.args.push(flag.as_ref().to_os_string());
        self
    }

    pub fn flag_if(self, condition: bool, flag: impl AsRef<OsStr>) -> Self {
        if condition { self.flag(flag) } else { self }
    }

    pub fn end_of_options(self) -> Self {
        self.flag("--end-of-options")
    }

    pub fn arg(mut self, value: impl AsRef<OsStr>) -> Self {
        debug_assert!(
            !self.pathspecs_started,
            "cannot append positional arg after pathspecs (`--`)"
        );
        self.args.push(value.as_ref().to_os_string());
        self
    }

    pub fn args<I, S>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        debug_assert!(
            !self.pathspecs_started,
            "cannot append positional args after pathspecs (`--`)"
        );
        for v in values {
            self.args.push(v.as_ref().to_os_string());
        }
        self
    }

    pub fn option(mut self, flag: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        debug_assert!(
            !self.pathspecs_started,
            "cannot append option after pathspecs (`--`)"
        );
        self.args.push(flag.as_ref().to_os_string());
        self.args.push(value.as_ref().to_os_string());
        self
    }

    pub fn option_if<V: AsRef<OsStr>>(self, flag: impl AsRef<OsStr>, value: Option<V>) -> Self {
        match value {
            Some(v) => self.option(flag, v),
            None => self,
        }
    }

    pub fn pathspec(mut self, path: impl AsRef<OsStr>) -> Self {
        if !self.pathspecs_started {
            self.args.push(OsString::from("--"));
            self.pathspecs_started = true;
        }
        self.args.push(path.as_ref().to_os_string());
        self
    }

    pub fn pathspecs<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut iter = paths.into_iter().peekable();
        if iter.peek().is_some() && !self.pathspecs_started {
            self.args.push(OsString::from("--"));
            self.pathspecs_started = true;
        }
        for path in iter {
            self.args.push(path.as_ref().to_os_string());
        }
        self
    }

    /// Appends pathspecs prefixed with `:(literal)` so glob/magic characters like `[id]` are
    /// matched literally without exporting `GIT_LITERAL_PATHSPECS=1` to Git hooks.
    pub fn literal_pathspecs_magic<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut iter = paths.into_iter().peekable();
        if iter.peek().is_some() && !self.pathspecs_started {
            self.args.push(OsString::from("--"));
            self.pathspecs_started = true;
        }
        for path in iter {
            let mut lit = OsString::from(":(literal)");
            lit.push(path.as_ref());
            self.args.push(lit);
        }
        self
    }

    pub fn as_args(&self) -> &[OsString] {
        &self.args
    }

    pub fn into_args(self) -> Vec<OsString> {
        self.args
    }
}

#[cfg(test)]
mod tests {
    use super::GitCmd;

    #[test]
    fn builds_flags_options_and_pathspecs() {
        let cmd = GitCmd::new("add")
            .flag_if(false, "--force")
            .flag_if(true, "-v")
            .option_if("-m", Some("hello"))
            .pathspecs(["src/main.rs", "docs/中文 文件.md"]);

        let rendered: Vec<String> = cmd
            .into_args()
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rendered,
            vec![
                "add",
                "-v",
                "-m",
                "hello",
                "--",
                "src/main.rs",
                "docs/中文 文件.md"
            ]
        );
    }

    #[test]
    fn empty_pathspecs_does_not_insert_separator() {
        let empty: [&str; 0] = [];
        let cmd = GitCmd::new("status").flag("--short").pathspecs(empty);
        let rendered: Vec<String> = cmd
            .into_args()
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(rendered, vec!["status", "--short"]);
    }

    #[test]
    fn literal_pathspecs_magic_prefixes_each_path_without_global_flag() {
        let cmd = GitCmd::new("commit")
            .flag("--only")
            .literal_pathspecs_magic(["pages/[id].tsx", "a.txt"]);
        let rendered: Vec<String> = cmd
            .into_args()
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rendered,
            vec![
                "commit",
                "--only",
                "--",
                ":(literal)pages/[id].tsx",
                ":(literal)a.txt"
            ]
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "cannot append flag after pathspecs")]
    fn appending_flag_after_pathspec_panics_in_debug() {
        let _ = GitCmd::new("add").pathspec("src/lib.rs").flag("-v");
    }
}
