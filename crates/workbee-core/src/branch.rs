//! Git branch name validation shared by ACP options, prompt directives, and publish targets.
//!
//! A branch name reaches `git` as a separate argument, never through a shell, but it is still
//! untrusted input: it must not read as an option, must stay a literal ref, and must never name a
//! protected branch the whole swarm shares. The same rules guard `_meta.workbee.branchName`, the
//! `<!-- workbee: {...} -->` directive, the broker's worktree branch, and `tools.publishPr`.

/// Rejection reason for a branch name handed to WorkBee.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchNameError {
    /// The name is empty or only whitespace.
    Empty,
    /// The name could be parsed as a command-line flag.
    LeadingDash,
    /// The name contains `..` and could escape its ref namespace.
    ParentTraversal,
    /// The name contains whitespace or control characters (including NUL).
    WhitespaceOrControl,
    /// The name violates safe git ref-format rules (disallowed characters, `.lock`, empty
    /// segment, trailing slash/dot, or excessive length).
    InvalidRefFormat,
    /// The name is `main`, `master`, or `HEAD` (including `refs/heads/...` spellings).
    Protected,
}

impl std::fmt::Display for BranchNameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "must not be empty"),
            Self::LeadingDash => write!(f, "must not start with '-'"),
            Self::ParentTraversal => write!(f, "must not contain '..'"),
            Self::WhitespaceOrControl => {
                write!(f, "must not contain whitespace or control characters")
            }
            Self::InvalidRefFormat => {
                write!(
                    f,
                    "must be a safe git branch ref (alphanumeric, '-', '_', '.', '/')"
                )
            }
            Self::Protected => write!(f, "must not be a protected branch (main, master, HEAD)"),
        }
    }
}

impl std::error::Error for BranchNameError {}

/// Short branch names every checkout shares; a session must never target them.
const PROTECTED_SHORT_NAMES: [&str; 2] = ["main", "master"];

/// Returns whether `branch` names a protected branch.
///
/// `HEAD` is matched case-insensitively (git refs are case-sensitive, but `head` reads as the
/// current commit), `main` and `master` exactly, and a fully qualified `refs/heads/<name>` is
/// judged by its short name.
pub fn is_protected_branch(branch: &str) -> bool {
    let trimmed = branch.trim();
    let short = trimmed.strip_prefix("refs/heads/").unwrap_or(trimmed);
    short.eq_ignore_ascii_case("HEAD") || PROTECTED_SHORT_NAMES.contains(&short)
}

/// Longest accepted explicit branch name.
pub const MAX_BRANCH_NAME_LEN: usize = 200;

/// Validates only the shape of a branch name, never the protected names.
///
/// Used where a protected name is legitimate, such as `tools.publishPr.baseBranch`.
pub fn validate_branch_syntax(branch: &str) -> Result<(), BranchNameError> {
    if branch.trim().is_empty() {
        return Err(BranchNameError::Empty);
    }
    if branch.starts_with('-') {
        return Err(BranchNameError::LeadingDash);
    }
    if branch.contains("..") {
        return Err(BranchNameError::ParentTraversal);
    }
    if branch
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(BranchNameError::WhitespaceOrControl);
    }
    if branch.len() > MAX_BRANCH_NAME_LEN
        || !branch
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/'))
        || branch.ends_with('/')
        || branch.ends_with('.')
        || branch.ends_with(".lock")
        || !branch.split('/').all(|component| {
            !component.is_empty() && !component.starts_with('-') && !component.starts_with('.')
        })
    {
        return Err(BranchNameError::InvalidRefFormat);
    }
    Ok(())
}

/// Validates a branch a session may check out or push to: shape plus protected names.
pub fn validate_branch_name(branch: &str) -> Result<(), BranchNameError> {
    validate_branch_syntax(branch)?;
    if is_protected_branch(branch) {
        return Err(BranchNameError::Protected);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_feature_branches_are_accepted() {
        for branch in [
            "feat/acp-branch",
            "fix/issue_12",
            "workbee/sess_01J",
            "release-1.2",
        ] {
            assert_eq!(validate_branch_name(branch), Ok(()), "{branch}");
        }
    }

    #[test]
    fn flag_like_and_malformed_names_are_rejected() {
        for (branch, expected) in [
            ("", BranchNameError::Empty),
            ("   ", BranchNameError::Empty),
            ("--upload-pack=evil", BranchNameError::LeadingDash),
            ("feat/../main", BranchNameError::ParentTraversal),
            ("feat branch", BranchNameError::WhitespaceOrControl),
            ("feat\tbranch", BranchNameError::WhitespaceOrControl),
            ("feat\0branch", BranchNameError::WhitespaceOrControl),
            ("feat\u{7}branch", BranchNameError::WhitespaceOrControl),
        ] {
            assert_eq!(validate_branch_name(branch), Err(expected), "{branch:?}");
        }
    }

    #[test]
    fn protected_branches_are_rejected_in_every_spelling() {
        for branch in [
            "main",
            "master",
            "HEAD",
            "head",
            "refs/heads/main",
            "refs/heads/master",
            "refs/heads/HEAD",
        ] {
            assert!(is_protected_branch(branch), "{branch}");
            assert_eq!(
                validate_branch_name(branch),
                Err(BranchNameError::Protected),
                "{branch}"
            );
            // The syntax-only check still accepts them for `baseBranch`.
            assert_eq!(validate_branch_syntax(branch), Ok(()), "{branch}");
        }
        // Exact matching: a differently-cased feature branch is not `main`.
        for branch in ["Main", "MASTER", "mainline", "feature/main"] {
            assert!(!is_protected_branch(branch), "{branch}");
            assert_eq!(validate_branch_name(branch), Ok(()), "{branch}");
        }
    }
}
