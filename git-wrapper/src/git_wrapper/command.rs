use color_eyre::eyre::{Result, bail, eyre};

use super::{CommandArg, CommandArgs};
use std::path::Path;
use std::process::Command;

pub fn command_cwd(
    template: impl AsRef<str>,
    args: impl Into<CommandArgs>,
    cwd: impl AsRef<Path>,
) -> Result<Command> {
    command_builder(template, args, Some(cwd.as_ref()))
}

pub fn command(template: impl AsRef<str>, args: impl Into<CommandArgs>) -> Result<Command> {
    command_builder(template, args, None)
}

pub fn command_builder(
    template: impl AsRef<str>,
    args: impl Into<CommandArgs>,
    cwd: Option<&Path>,
) -> Result<Command> {
    let args = args.into();
    let argv = build_argv(template.as_ref(), &args)?;
    let Some(program) = argv.first() else {
        bail!("Command template is empty");
    };
    let mut command = Command::new(program);
    command.args(&argv[1..]);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    Ok(command)
}

pub(crate) fn build_argv(template: &str, args: &CommandArgs) -> Result<Vec<String>> {
    let tokens = parse_template_tokens(template)?;
    let mut argv = Vec::new();
    for token in tokens {
        match whole_placeholder(&token) {
            Some(name) => match param(args, name)? {
                CommandArg::One(value) => argv.push(value.clone()),
                CommandArg::Many(values) => argv.extend(values.clone()),
            },
            None => argv.push(replace_placeholders(&token, args)?),
        }
    }
    Ok(argv)
}

fn param<'a>(args: &'a CommandArgs, name: &str) -> Result<&'a CommandArg> {
    args.0
        .get(name)
        .ok_or_else(|| eyre!("Missing template parameter `${{{}}}`", name))
}

fn parse_template_tokens(template: &str) -> Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut token_started = false;
    let mut quote = Quote::None;
    let mut chars = template.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Quote::None => match ch {
                '\'' => {
                    quote = Quote::Single;
                    token_started = true;
                }
                '"' => {
                    quote = Quote::Double;
                    token_started = true;
                }
                '\\' => {
                    let next = chars
                        .next()
                        .ok_or_else(|| eyre!("Trailing escape in command template"))?;
                    token.push(next);
                    token_started = true;
                }
                ch if ch.is_whitespace() => {
                    if token_started {
                        tokens.push(std::mem::take(&mut token));
                        token_started = false;
                    }
                }
                _ => {
                    token.push(ch);
                    token_started = true;
                }
            },
            Quote::Single => match ch {
                '\'' => quote = Quote::None,
                _ => token.push(ch),
            },
            Quote::Double => match ch {
                '"' => quote = Quote::None,
                '\\' => {
                    let next = chars
                        .next()
                        .ok_or_else(|| eyre!("Trailing escape in command template"))?;
                    token.push(next);
                }
                _ => token.push(ch),
            },
        }
    }

    match quote {
        Quote::None => {
            if token_started {
                tokens.push(token);
            }
            Ok(tokens)
        }
        Quote::Single => bail!("Unclosed single quote in command template"),
        Quote::Double => bail!("Unclosed double quote in command template"),
    }
}

fn replace_placeholders(token: &str, args: &CommandArgs) -> Result<String> {
    let mut output = String::new();
    let mut rest = token;
    while let Some(start) = rest.find("${") {
        output.push_str(&rest[..start]);
        let after_start = &rest[start + 2..];
        let Some(end) = after_start.find('}') else {
            bail!("Unclosed placeholder in token `{}`", token);
        };
        let name = &after_start[..end];
        validate_placeholder_name(name)?;
        match param(args, name)? {
            CommandArg::One(value) => output.push_str(value),
            CommandArg::Many(_) => {
                bail!("`${{{}}}` list parameter must occupy the whole token", name)
            }
        }
        rest = &after_start[end + 1..];
    }
    output.push_str(rest);
    Ok(output)
}

fn whole_placeholder(token: &str) -> Option<&str> {
    token
        .strip_prefix("${")
        .and_then(|name| name.strip_suffix('}'))
        .filter(|name| validate_placeholder_name(name).is_ok())
}

fn validate_placeholder_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("Placeholder name cannot be empty");
    }
    if name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        Ok(())
    } else {
        bail!("Invalid placeholder name `{}`", name)
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum Quote {
    None,
    Single,
    Double,
}

#[cfg(test)]
mod tests {
    use super::{CommandArg, CommandArgs, build_argv};
    use crate::git_wrapper::command;
    use std::collections::HashMap;

    #[test]
    fn builds_argv_from_template() -> color_eyre::Result<()> {
        let argv = build_argv(
            "git merge ${from} --no-ff --no-commit --no-edit",
            &CommandArgs::from([("from", "feature/demo")]),
        )?;

        assert_eq!(
            argv,
            vec![
                "git",
                "merge",
                "feature/demo",
                "--no-ff",
                "--no-commit",
                "--no-edit"
            ]
        );
        Ok(())
    }

    #[test]
    fn builds_argv_from_heterogeneous_tuple_args() -> color_eyre::Result<()> {
        let name = String::from("origin");
        let url = "git@example.com:demo/repo.git";
        let argv = build_argv(
            "git remote add ${name} ${url}",
            &CommandArgs::from((("name", name), ("url", url))),
        )?;

        assert_eq!(
            argv,
            vec![
                "git",
                "remote",
                "add",
                "origin",
                "git@example.com:demo/repo.git"
            ]
        );
        Ok(())
    }

    #[test]
    fn keeps_replaced_value_as_single_arg() -> color_eyre::Result<()> {
        let argv = build_argv(
            "git commit -F ${message_file}",
            &CommandArgs::from([("message_file", "/tmp/message with spaces")]),
        )?;

        assert_eq!(
            argv,
            vec!["git", "commit", "-F", "/tmp/message with spaces"]
        );
        Ok(())
    }

    #[test]
    fn expands_list_when_placeholder_is_whole_token() -> color_eyre::Result<()> {
        let main = String::from("main:main");
        let dev = String::from("dev:dev");
        let argv = build_argv(
            "git fetch origin ${branches}",
            &CommandArgs::from([("branches", CommandArg::many([&main, &dev]))]),
        )?;

        assert_eq!(argv, vec!["git", "fetch", "origin", "main:main", "dev:dev"]);
        Ok(())
    }

    #[test]
    fn supports_quotes_and_escapes() -> color_eyre::Result<()> {
        let argv = build_argv(
            r#"git log "--pretty=format:%s %H" refs/heads/a\ b"#,
            &CommandArgs::empty(),
        )?;

        assert_eq!(
            argv,
            vec!["git", "log", "--pretty=format:%s %H", "refs/heads/a b"]
        );
        Ok(())
    }

    #[test]
    fn rejects_missing_parameter() {
        let err = build_argv("git checkout ${branch}", &CommandArgs::empty())
            .expect_err("missing parameter should fail");

        assert!(err.to_string().contains("Missing template parameter"));
    }

    #[test]
    fn rejects_unclosed_quote() {
        let err = build_argv(r#"git log "unterminated"#, &CommandArgs::empty())
            .expect_err("unclosed quote should fail");

        assert!(err.to_string().contains("Unclosed double quote"));
    }

    #[test]
    fn rejects_many_parameter_inside_token() {
        let err = build_argv(
            "git fetch origin refs/heads/${branches}",
            &CommandArgs::from([("branches", CommandArg::many(["main", "dev"]))]),
        )
        .expect_err("embedded list parameter should fail");

        assert!(err.to_string().contains("must occupy the whole token"));
    }

    #[test]
    fn builds_command_with_inherited_cwd() -> color_eyre::Result<()> {
        let command = command("git checkout ${branch}", [("branch", "main")])?;

        assert!(command.get_current_dir().is_none());
        assert_eq!(command.get_program(), "git");
        assert_eq!(
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().to_string())
                .collect::<Vec<_>>(),
            vec!["checkout", "main"]
        );
        Ok(())
    }

    #[test]
    fn builds_non_git_command() -> color_eyre::Result<()> {
        let command = command("echo ${message}", [("message", "hello world")])?;

        assert_eq!(command.get_program(), "echo");
        assert_eq!(
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().to_string())
                .collect::<Vec<_>>(),
            vec!["hello world"]
        );
        Ok(())
    }

    #[test]
    fn builds_from_hash_map_string_values() -> color_eyre::Result<()> {
        let command = command(
            "echo ${message}",
            HashMap::from([("message".to_string(), "from hashmap".to_string())]),
        )?;

        assert_eq!(
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().to_string())
                .collect::<Vec<_>>(),
            vec!["from hashmap"]
        );
        Ok(())
    }
}
