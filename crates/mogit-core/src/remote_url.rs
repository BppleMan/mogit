use crate::report::{Issue, IssueCode, RepoAction};
use mogit_git::{GitRepo, GitRunner};
use std::fs;
use std::path::Path;

/// Redacts embedded `userinfo@` credentials inside URLs (e.g. `https://user:token@host/...`)
/// so secrets are never leaked in error messages, checkpoints, ledgers, or command logs.
pub fn redact_url_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_pos) = rest.find("://") {
        let after_scheme = scheme_pos + 3;
        out.push_str(&rest[..after_scheme]);
        let tail = &rest[after_scheme..];
        let auth_end = tail
            .find(['/', '?', '#', ' ', '\t', '\n', '\r', '\'', '"'])
            .unwrap_or(tail.len());
        let authority = &tail[..auth_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str("<redacted>@");
            out.push_str(&authority[at_pos + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &tail[auth_end..];
    }
    out.push_str(rest);
    out
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Produces a deterministic 128-bit credential-free fingerprint for `(remote, push_url)`.
/// Local filesystem remotes are canonicalized so equivalent paths (e.g. `/tmp` vs `/private/tmp`)
/// match, and URL remotes always pass through [`redact_url_credentials`] so rotating HTTPS PATs
/// never invalidates persisted checkpoints or `.mogit/pending_renames.json`.
pub fn compute_push_target_id(repo_path: &Path, remote: &str, push_url: &str) -> String {
    let canonical = if let Some(file_path) = push_url.strip_prefix("file://") {
        let p = Path::new(file_path);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            repo_path.join(p)
        };
        let norm = fs::canonicalize(&resolved).unwrap_or(resolved);
        format!("path:{}", norm.to_string_lossy())
    } else if !push_url.contains("://")
        && (push_url.starts_with('/') || push_url.starts_with('.') || !push_url.contains(':'))
    {
        let p = Path::new(push_url);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            repo_path.join(p)
        };
        let norm = fs::canonicalize(&resolved).unwrap_or(resolved);
        format!("path:{}", norm.to_string_lossy())
    } else {
        format!("url:{}", redact_url_credentials(push_url))
    };

    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for byte in remote
        .as_bytes()
        .iter()
        .copied()
        .chain(std::iter::once(0u8))
        .chain(canonical.as_bytes().iter().copied())
    {
        h1 ^= u64::from(byte);
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3);
        h2 ^= u64::from(byte);
    }
    let lo = splitmix64(h1 ^ h2.rotate_left(17));
    let hi = splitmix64(h2 ^ h1.rotate_right(23) ^ 0xa5a5_5a5a_f0f0_0f0f);
    format!("v1:{hi:016x}{lo:016x}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPushTarget {
    pub push_url: String,
    pub push_target_id: String,
    pub same_as_fetch: bool,
}

/// Resolves and validates a single unambiguous push destination for `remote` on `git_repo`,
/// rejecting multi-pushurl configurations and asymmetric `insteadOf`/`pushInsteadOf` rewrites
/// that redirect `ls-remote` away from the actual push destination.
pub fn resolve_single_push_target<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_path: &Path,
    remote: &str,
    operation_label: &str,
) -> Result<ResolvedPushTarget, (RepoAction, Issue)> {
    let push_urls = git_repo.remote_push_urls(remote).map_err(|err| {
        (
            RepoAction::Failed,
            Issue::error(
                IssueCode::CommandFailed,
                format!(
                    "failed to resolve push destination for remote `{remote}`: {}",
                    redact_url_credentials(&err.to_string())
                ),
            ),
        )
    })?;
    if push_urls.is_empty() {
        return Err((
            RepoAction::Failed,
            Issue::error(
                IssueCode::CommandFailed,
                format!("remote `{remote}` has no push destination configured"),
            ),
        ));
    }
    if push_urls.len() > 1 {
        return Err((
            RepoAction::Blocked,
            Issue::error(
                IssueCode::TargetDivergedFromRemote,
                format!(
                    "refusing {operation_label} on `{remote}`: {} push destinations configured; cannot safely verify across multiple push URLs",
                    push_urls.len()
                ),
            ),
        ));
    }
    let push_url = push_urls.into_iter().next().expect("checked len == 1");
    let fetch_urls = git_repo.remote_fetch_urls(remote).unwrap_or_default();
    let push_target_id = compute_push_target_id(repo_path, remote, &push_url);
    if let Ok(ls_resolved) = git_repo.ls_remote_resolved_url(&push_url)
        && !ls_resolved.is_empty()
        && compute_push_target_id(repo_path, remote, &ls_resolved) != push_target_id
    {
        return Err((
            RepoAction::Blocked,
            Issue::error(
                IssueCode::TargetDivergedFromRemote,
                format!(
                    "refusing {operation_label} on `{remote}`: URL rewrite rules (`insteadOf`/`pushInsteadOf`) redirect `ls-remote` away from the push destination"
                ),
            ),
        ));
    }
    let same_as_fetch = fetch_urls.len() == 1
        && compute_push_target_id(repo_path, remote, &fetch_urls[0]) == push_target_id;
    Ok(ResolvedPushTarget {
        push_url,
        push_target_id,
        same_as_fetch,
    })
}

#[cfg(test)]
mod tests {
    use super::{compute_push_target_id, redact_url_credentials};
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn redact_url_credentials_strips_embedded_userinfo() {
        assert_eq!(
            redact_url_credentials(
                "fatal: could not read from https://alice:s3cr3t@git.example.com/org/repo.git"
            ),
            "fatal: could not read from https://<redacted>@git.example.com/org/repo.git"
        );
        assert_eq!(
            redact_url_credentials("https://tok1@host/org/repo.git"),
            "https://<redacted>@host/org/repo.git"
        );
    }

    #[test]
    fn compute_push_target_id_is_invariant_under_https_pat_rotation_and_canonicalizes_paths() {
        let dir = TempDir::new().expect("tempdir");
        let bare = dir.path().join("remote.git");
        fs::create_dir_all(&bare).expect("mkdir");

        let id_rel = compute_push_target_id(dir.path(), "origin", "./remote.git");
        let id_abs = compute_push_target_id(dir.path(), "origin", &bare.to_string_lossy());
        assert!(id_rel.starts_with("v1:"));
        assert_eq!(id_rel.len(), 35);
        assert_eq!(id_rel, id_abs);

        let id_tok1 =
            compute_push_target_id(dir.path(), "origin", "https://tok1@host/org/repo.git");
        let id_tok2 =
            compute_push_target_id(dir.path(), "origin", "https://tok2@host/org/repo.git");
        let id_other =
            compute_push_target_id(dir.path(), "origin", "https://tok1@host/org/other.git");
        assert_eq!(id_tok1, id_tok2);
        assert_ne!(id_tok1, id_other);
        assert!(!id_tok1.contains("tok1") && !id_tok1.contains("host"));
    }
}
