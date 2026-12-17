use crate::error::GitError;
use crate::model::{DiffStat, MergePreview, NameStatusEntry, Oid, WorktreeStatus};
use crate::runner::GitOutput;
use std::collections::BTreeSet;
use std::path::Path;

pub(crate) enum MergeTreeRaw {
    Clean { tree_oid: Oid },
    Conflict { files: Vec<String> },
}

pub(crate) fn parse_git_version(stdout: &str) -> Result<(String, (u32, u32, u32)), GitError> {
    let trimmed = stdout.trim();
    let version_str = trimmed
        .strip_prefix("git version ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| GitError::ParseError {
            what: "git --version",
            detail: format!("unexpected version output: {trimmed:?}"),
        })?;

    let token = version_str
        .split_whitespace()
        .next()
        .ok_or_else(|| GitError::ParseError {
            what: "git --version",
            detail: format!("missing version token in: {trimmed:?}"),
        })?;

    let mut parts = token.split('.');
    let major = parse_leading_u32(parts.next().unwrap_or_default()).ok_or_else(|| {
        GitError::ParseError {
            what: "git --version",
            detail: format!("invalid major version in: {token:?}"),
        }
    })?;
    let minor = parse_leading_u32(parts.next().unwrap_or_default()).ok_or_else(|| {
        GitError::ParseError {
            what: "git --version",
            detail: format!("invalid minor version in: {token:?}"),
        }
    })?;
    let patch = match parts.next() {
        Some(raw) => parse_leading_u32(raw).ok_or_else(|| GitError::ParseError {
            what: "git --version",
            detail: format!("invalid patch version in: {token:?}"),
        })?,
        None => 0,
    };

    Ok((version_str.to_string(), (major, minor, patch)))
}

fn parse_leading_u32(raw: &str) -> Option<u32> {
    let digits: String = raw.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u32>().ok()
    }
}

pub(crate) fn parse_status_porcelain_v2_z(stdout: &str) -> Result<WorktreeStatus, GitError> {
    let mut status = WorktreeStatus::default();
    let mut staged = BTreeSet::new();
    let mut staged_deleted = BTreeSet::new();
    let mut unstaged = BTreeSet::new();
    let mut untracked = BTreeSet::new();
    let mut unmerged = BTreeSet::new();

    let mut iter = stdout.split('\0');
    while let Some(record) = iter.next() {
        if record.is_empty() {
            continue;
        }

        if let Some(oid_str) = record.strip_prefix("# branch.oid ") {
            if oid_str != "(initial)" {
                status.head_oid = Some(Oid::parse(oid_str)?);
            }
        } else if let Some(head_str) = record.strip_prefix("# branch.head ") {
            if head_str == "(detached)" {
                status.detached = true;
                status.branch = None;
            } else {
                status.detached = false;
                status.branch = Some(head_str.to_string());
            }
        } else if let Some(upstream_str) = record.strip_prefix("# branch.upstream ") {
            status.upstream = Some(upstream_str.to_string());
        } else if let Some(ab_str) = record.strip_prefix("# branch.ab ") {
            let mut parts = ab_str.split_whitespace();
            let ahead_raw = parts.next().ok_or_else(|| GitError::ParseError {
                what: "status branch.ab",
                detail: format!("missing ahead count in {record:?}"),
            })?;
            let behind_raw = parts.next().ok_or_else(|| GitError::ParseError {
                what: "status branch.ab",
                detail: format!("missing behind count in {record:?}"),
            })?;
            status.ahead = ahead_raw
                .strip_prefix('+')
                .unwrap_or(ahead_raw)
                .parse::<usize>()
                .map_err(|err| GitError::ParseError {
                    what: "status branch.ab",
                    detail: format!("invalid ahead count {ahead_raw:?}: {err}"),
                })?;
            status.behind = behind_raw
                .strip_prefix('-')
                .unwrap_or(behind_raw)
                .parse::<usize>()
                .map_err(|err| GitError::ParseError {
                    what: "status branch.ab",
                    detail: format!("invalid behind count {behind_raw:?}: {err}"),
                })?;
        } else if record.starts_with("1 ") {
            let parts: Vec<&str> = record.splitn(9, ' ').collect();
            if parts.len() != 9 {
                return Err(GitError::ParseError {
                    what: "status ordinary entry",
                    detail: format!("expected 9 fields, got {}: {record:?}", parts.len()),
                });
            }
            let xy = parts[1];
            let path = parts[8];
            if xy.starts_with('D') {
                staged_deleted.insert(path.to_string());
            }
            classify_xy(xy, path, &mut staged, &mut unstaged)?;
        } else if record.starts_with("2 ") {
            let parts: Vec<&str> = record.splitn(10, ' ').collect();
            if parts.len() != 10 {
                return Err(GitError::ParseError {
                    what: "status rename/copy entry",
                    detail: format!("expected 10 fields, got {}: {record:?}", parts.len()),
                });
            }
            // Consume the extra NUL-terminated original path so it is not parsed as a new record.
            let orig_path = iter.next().ok_or_else(|| GitError::ParseError {
                what: "status rename/copy entry",
                detail: format!("missing original path token after {record:?}"),
            })?;
            let xy = parts[1];
            let path = parts[9];
            if xy.contains('R') {
                status
                    .renamed_files
                    .push((path.to_string(), orig_path.to_string()));
            }
            classify_xy(xy, path, &mut staged, &mut unstaged)?;
        } else if record.starts_with("u ") {
            let parts: Vec<&str> = record.splitn(11, ' ').collect();
            if parts.len() != 11 {
                return Err(GitError::ParseError {
                    what: "status unmerged entry",
                    detail: format!("expected 11 fields, got {}: {record:?}", parts.len()),
                });
            }
            unmerged.insert(parts[10].to_string());
        } else if let Some(path) = record.strip_prefix("? ") {
            untracked.insert(path.to_string());
        } else if record.starts_with("! ") || record.starts_with("# ") {
            // Ignored entries or unknown branch headers are skipped gracefully.
        } else {
            return Err(GitError::ParseError {
                what: "status record",
                detail: format!("unrecognized porcelain v2 record: {record:?}"),
            });
        }
    }

    let mut dirty = BTreeSet::new();
    dirty.extend(staged.iter().cloned());
    dirty.extend(unstaged.iter().cloned());
    dirty.extend(untracked.iter().cloned());
    dirty.extend(unmerged.iter().cloned());

    status.staged_files = staged.into_iter().collect();
    status.staged_deleted_files = staged_deleted.into_iter().collect();
    status.unstaged_files = unstaged.into_iter().collect();
    status.untracked_files = untracked.into_iter().collect();
    status.unmerged_files = unmerged.into_iter().collect();
    status.dirty_files = dirty.into_iter().collect();

    Ok(status)
}

fn classify_xy(
    xy: &str,
    path: &str,
    staged: &mut BTreeSet<String>,
    unstaged: &mut BTreeSet<String>,
) -> Result<(), GitError> {
    let mut chars = xy.chars();
    let x = chars.next().ok_or_else(|| GitError::ParseError {
        what: "status XY",
        detail: format!("empty XY field for path {path:?}"),
    })?;
    let y = chars.next().ok_or_else(|| GitError::ParseError {
        what: "status XY",
        detail: format!("short XY field {xy:?} for path {path:?}"),
    })?;
    if x != '.' {
        staged.insert(path.to_string());
    }
    if y != '.' {
        unstaged.insert(path.to_string());
    }
    Ok(())
}

pub(crate) fn parse_rev_list_left_right_count(stdout: &str) -> Result<(usize, usize), GitError> {
    let mut parts = stdout.split_whitespace();
    let left_raw = parts.next().ok_or_else(|| GitError::ParseError {
        what: "rev-list --left-right --count",
        detail: format!("missing left count in {stdout:?}"),
    })?;
    let right_raw = parts.next().ok_or_else(|| GitError::ParseError {
        what: "rev-list --left-right --count",
        detail: format!("missing right count in {stdout:?}"),
    })?;

    let left = left_raw
        .parse::<usize>()
        .map_err(|err| GitError::ParseError {
            what: "rev-list --left-right --count",
            detail: format!("invalid left count {left_raw:?}: {err}"),
        })?;
    let right = right_raw
        .parse::<usize>()
        .map_err(|err| GitError::ParseError {
            what: "rev-list --left-right --count",
            detail: format!("invalid right count {right_raw:?}: {err}"),
        })?;

    Ok((left, right))
}

pub(crate) fn parse_merge_tree_raw(
    exit_code: Option<i32>,
    stdout: &str,
) -> Result<MergeTreeRaw, GitError> {
    let mut tokens = stdout.split('\0');
    let first = tokens.next().unwrap_or_default().trim();
    let tree_oid = Oid::parse(first)?;

    match exit_code {
        Some(0) => Ok(MergeTreeRaw::Clean { tree_oid }),
        Some(1) => {
            let mut files = BTreeSet::new();
            for token in tokens {
                if token.is_empty() {
                    break;
                }
                files.insert(token.to_string());
            }
            Ok(MergeTreeRaw::Conflict {
                files: files.into_iter().collect(),
            })
        }
        other => Err(GitError::ParseError {
            what: "merge-tree",
            detail: format!("unexpected exit code {other:?} for merge-tree output"),
        }),
    }
}

pub(crate) fn parse_merge_tree_preview(
    exit_code: Option<i32>,
    stdout: &str,
    target_tree_oid: &Oid,
) -> Result<MergePreview, GitError> {
    match parse_merge_tree_raw(exit_code, stdout)? {
        MergeTreeRaw::Clean { tree_oid } => {
            if &tree_oid == target_tree_oid {
                Ok(MergePreview::CleanNoTreeChange { tree_oid })
            } else {
                Ok(MergePreview::Clean { tree_oid })
            }
        }
        MergeTreeRaw::Conflict { files } => Ok(MergePreview::Conflict { files }),
    }
}

pub(crate) fn parse_diff_numstat_z(stdout: &str) -> Result<(DiffStat, Vec<String>), GitError> {
    let mut stat = DiffStat::default();
    let mut files = Vec::new();
    let mut iter = stdout.split('\0');

    while let Some(entry) = iter.next() {
        if entry.is_empty() {
            continue;
        }
        let mut parts = entry.splitn(3, '\t');
        let ins_raw = parts.next().ok_or_else(|| GitError::ParseError {
            what: "diff --numstat -z",
            detail: format!("missing insertions field in {entry:?}"),
        })?;
        let del_raw = parts.next().ok_or_else(|| GitError::ParseError {
            what: "diff --numstat -z",
            detail: format!("missing deletions field in {entry:?}"),
        })?;
        let path_part = parts.next().ok_or_else(|| GitError::ParseError {
            what: "diff --numstat -z",
            detail: format!("missing path field in {entry:?}"),
        })?;

        let path = if path_part.is_empty() {
            let _old_path = iter.next().ok_or_else(|| GitError::ParseError {
                what: "diff --numstat -z",
                detail: format!("missing rename old path after {entry:?}"),
            })?;
            let new_path = iter.next().ok_or_else(|| GitError::ParseError {
                what: "diff --numstat -z",
                detail: format!("missing rename new path after {entry:?}"),
            })?;
            new_path.to_string()
        } else {
            path_part.to_string()
        };

        stat.files += 1;
        if ins_raw != "-" {
            stat.insertions += ins_raw
                .parse::<usize>()
                .map_err(|err| GitError::ParseError {
                    what: "diff --numstat -z",
                    detail: format!("invalid insertion count {ins_raw:?}: {err}"),
                })?;
        }
        if del_raw != "-" {
            stat.deletions += del_raw
                .parse::<usize>()
                .map_err(|err| GitError::ParseError {
                    what: "diff --numstat -z",
                    detail: format!("invalid deletion count {del_raw:?}: {err}"),
                })?;
        }

        files.push(path);
    }

    Ok((stat, files))
}

pub(crate) fn parse_diff_name_status_z(stdout: &str) -> Result<Vec<NameStatusEntry>, GitError> {
    let mut entries = Vec::new();
    let mut iter = stdout.split('\0');

    while let Some(status) = iter.next() {
        if status.is_empty() {
            continue;
        }
        if status.starts_with('R') || status.starts_with('C') {
            let orig = iter.next().ok_or_else(|| GitError::ParseError {
                what: "diff --name-status -z",
                detail: format!("missing original path for status {status:?}"),
            })?;
            let new_path = iter.next().ok_or_else(|| GitError::ParseError {
                what: "diff --name-status -z",
                detail: format!("missing destination path for status {status:?}"),
            })?;
            entries.push(NameStatusEntry {
                status: status.to_string(),
                path: new_path.to_string(),
                orig_path: Some(orig.to_string()),
            });
        } else {
            let path = iter.next().ok_or_else(|| GitError::ParseError {
                what: "diff --name-status -z",
                detail: format!("missing path for status {status:?}"),
            })?;
            entries.push(NameStatusEntry {
                status: status.to_string(),
                path: path.to_string(),
                orig_path: None,
            });
        }
    }

    Ok(entries)
}

pub(crate) fn classify_remote_error(
    out: GitOutput,
    repo: &Path,
    remote: &str,
    branch: Option<&str>,
    is_push: bool,
) -> GitError {
    let GitOutput {
        command_display: cmd,
        exit_code,
        stdout,
        stderr,
        ..
    } = out;
    let lower = stderr.to_ascii_lowercase();

    if is_push
        && (lower.contains("non-fast-forward")
            || lower.contains("fetch first")
            || lower.contains("stale info")
            || (lower.contains("[rejected]")
                && (lower.contains("non-fast-forward")
                    || lower.contains("fetch first")
                    || lower.contains("already exists"))))
    {
        return GitError::NonFastForward {
            repo: repo.to_path_buf(),
            remote: remote.to_string(),
            branch: branch.unwrap_or_default().to_string(),
        };
    }

    if lower.contains("authentication failed")
        || lower.contains("could not read username")
        || lower.contains("could not read password")
        || lower.contains("terminal prompts disabled")
        || lower.contains("permission denied (publickey")
        || lower.contains("invalid username or password")
    {
        return GitError::AuthFailed { cmd, stderr };
    }

    if lower.contains("could not resolve host")
        || lower.contains("connection timed out")
        || lower.contains("connection refused")
        || lower.contains("network is unreachable")
        || lower.contains("failed to connect")
        || lower.contains("unable to access")
        || lower.contains("early eof")
        || lower.contains("the remote end hung up unexpectedly")
        || lower.contains("could not read from remote repository")
    {
        return GitError::NetworkError { cmd, stderr };
    }

    GitError::CommandFailed {
        cmd,
        exit_code,
        stdout,
        stderr,
    }
}

pub(crate) fn extract_branch_from_refspec(refspec: &str) -> String {
    let target = match refspec.split_once(':') {
        Some((_src, dst)) if !dst.is_empty() => dst,
        _ => refspec,
    };
    let trimmed = target.trim_start_matches('+');
    trimmed
        .strip_prefix("refs/heads/")
        .unwrap_or(trimmed)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_various_git_version_strings() {
        let (v1, t1) = parse_git_version("git version 2.39.5 (Apple Git-154)\n").expect("apple");
        assert_eq!(v1, "2.39.5 (Apple Git-154)");
        assert_eq!(t1, (2, 39, 5));

        let (v2, t2) = parse_git_version("git version 2.43.0.windows.1\n").expect("windows");
        assert_eq!(v2, "2.43.0.windows.1");
        assert_eq!(t2, (2, 43, 0));

        let (_, t3) = parse_git_version("git version 2.38.0-rc1").expect("rc");
        assert_eq!(t3, (2, 38, 0));
    }

    #[test]
    fn parses_status_porcelain_v2_z_with_utf8_spaces_and_renames() {
        let oid = "1111111111111111111111111111111111111111";
        let payload = format!(
            "# branch.oid {oid}\0\
             # branch.head feature/中文 分支\0\
             # branch.upstream origin/feature/中文 分支\0\
             # branch.ab +2 -1\0\
             1 M. N... 100644 100644 100644 {oid} {oid} docs/设计 文档.md\0\
             1 MM N... 100644 100644 100644 {oid} {oid} src/a b.rs\0\
             2 R. N... 100644 100644 100644 {oid} {oid} R100 new dir/新 名称.txt\0old dir/旧 名称.txt\0\
             u UU N... 100644 100644 100644 100644 {oid} {oid} {oid} conflict file.txt\0\
             ? untracked/新 文件.log\0"
        );

        let st = parse_status_porcelain_v2_z(&payload).expect("status parse");
        assert_eq!(st.head_oid, Some(Oid::parse(oid).expect("oid")));
        assert_eq!(st.branch.as_deref(), Some("feature/中文 分支"));
        assert!(!st.detached);
        assert_eq!(st.upstream.as_deref(), Some("origin/feature/中文 分支"));
        assert_eq!(st.ahead, 2);
        assert_eq!(st.behind, 1);
        assert_eq!(
            st.staged_files,
            vec!["docs/设计 文档.md", "new dir/新 名称.txt", "src/a b.rs"]
        );
        assert_eq!(st.unstaged_files, vec!["src/a b.rs"]);
        assert_eq!(st.unmerged_files, vec!["conflict file.txt"]);
        assert_eq!(st.untracked_files, vec!["untracked/新 文件.log"]);
        assert!(st.is_dirty());
        assert_eq!(st.dirty_files.len(), 5);
    }

    #[test]
    fn parses_diff_numstat_z_with_renames_and_binary_files() {
        let payload = "10\t2\tsrc/main.rs\0\
                       -\t-\tassets/logo 图标.png\0\
                       3\t1\t\0old/旧 文件.rs\0new/新 文件.rs\0";
        let (stat, files) = parse_diff_numstat_z(payload).expect("numstat parse");
        assert_eq!(
            stat,
            DiffStat {
                files: 3,
                insertions: 13,
                deletions: 3,
            }
        );
        assert_eq!(
            files,
            vec!["src/main.rs", "assets/logo 图标.png", "new/新 文件.rs"]
        );
    }

    #[test]
    fn parses_diff_name_status_z_with_renames_and_copies() {
        let payload = "M\0src/lib.rs\0R100\0old path.txt\0new path.txt\0C090\0a.rs\0b.rs\0";
        let entries = parse_diff_name_status_z(payload).expect("name-status parse");
        assert_eq!(
            entries,
            vec![
                NameStatusEntry {
                    status: "M".to_string(),
                    path: "src/lib.rs".to_string(),
                    orig_path: None,
                },
                NameStatusEntry {
                    status: "R100".to_string(),
                    path: "new path.txt".to_string(),
                    orig_path: Some("old path.txt".to_string()),
                },
                NameStatusEntry {
                    status: "C090".to_string(),
                    path: "b.rs".to_string(),
                    orig_path: Some("a.rs".to_string()),
                },
            ]
        );
    }

    #[test]
    fn parses_merge_tree_clean_no_change_and_conflict() {
        let t1 = Oid::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").expect("oid");
        let t2 = Oid::parse("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").expect("oid");

        let same = parse_merge_tree_preview(Some(0), &format!("{t1}\0"), &t1).expect("same");
        assert_eq!(
            same,
            MergePreview::CleanNoTreeChange {
                tree_oid: t1.clone()
            }
        );

        let clean = parse_merge_tree_preview(Some(0), &format!("{t2}\0"), &t1).expect("clean");
        assert_eq!(
            clean,
            MergePreview::Clean {
                tree_oid: t2.clone()
            }
        );

        let conflict_out = format!(
            "{t2}\0b.txt\0a.txt\0b.txt\0\0Auto-merging a.txt\nCONFLICT (content): Merge conflict in a.txt\0"
        );
        let conflict = parse_merge_tree_preview(Some(1), &conflict_out, &t1).expect("conflict");
        assert_eq!(
            conflict,
            MergePreview::Conflict {
                files: vec!["a.txt".to_string(), "b.txt".to_string()],
            }
        );
    }

    #[test]
    fn classifies_remote_errors_with_auth_precedence() {
        let repo = Path::new("/tmp/repo");
        let non_ff = classify_remote_error(
            GitOutput {
                command_display: "git push origin master".into(),
                exit_code: Some(1),
                stdout: String::new(),
                stderr: " ! [rejected] master -> master (non-fast-forward)\n".into(),
                stdout_bytes: Vec::new(),
                stderr_bytes: b" ! [rejected] master -> master (non-fast-forward)\n".to_vec(),
            },
            repo,
            "origin",
            Some("master"),
            true,
        );
        assert!(matches!(non_ff, GitError::NonFastForward { .. }));

        let auth = classify_remote_error(
            GitOutput {
                command_display: "git fetch origin".into(),
                exit_code: Some(128),
                stdout: String::new(),
                stderr: "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.\n".into(),
                stdout_bytes: Vec::new(),
                stderr_bytes: Vec::new(),
            },
            repo,
            "origin",
            None,
            false,
        );
        assert!(matches!(auth, GitError::AuthFailed { .. }));

        let net = classify_remote_error(
            GitOutput {
                command_display: "git fetch origin".into(),
                exit_code: Some(128),
                stdout: String::new(),
                stderr: "fatal: unable to access 'https://example.invalid/repo.git/': Could not resolve host: example.invalid\n".into(),
                stdout_bytes: Vec::new(),
                stderr_bytes: Vec::new(),
            },
            repo,
            "origin",
            None,
            false,
        );
        assert!(matches!(net, GitError::NetworkError { .. }));
    }
}
