use crate::error::GitError;

/// Options for [`crate::GitRepo::commit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CommitOptions {
    /// Amend the previous commit (`git commit --amend`).
    pub amend: bool,
    /// Allow creating a commit with no file changes (`git commit --allow-empty`).
    pub allow_empty: bool,
}

/// Output of a successful [`crate::GitRepo::commit`], preserving hook output verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitResult {
    /// Full OID of the new `HEAD` commit.
    pub oid: String,
    /// Verbatim stdout from `git commit` (including hook output).
    pub stdout: String,
    /// Verbatim stderr from `git commit` (including hook output).
    pub stderr: String,
}

/// Whether a branch reference is local (`refs/heads/*`) or remote-tracking (`refs/remotes/*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BranchKind {
    Local,
    Remote,
}

/// Branch entry parsed from `git for-each-ref`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchEntry {
    /// Short branch name (e.g. `main` or `origin/main`).
    pub name: String,
    /// Full reference name (e.g. `refs/heads/main` or `refs/remotes/origin/main`).
    pub full_ref: String,
    /// Local or remote-tracking branch.
    pub kind: BranchKind,
    /// `true` if this is the currently checked-out local branch.
    pub is_current: bool,
    /// Full commit OID at the branch tip.
    pub oid: String,
    /// Configured short upstream branch name (e.g. `origin/main`), if any.
    pub upstream: Option<String>,
    /// Commit subject at the branch tip.
    pub subject: String,
}

/// Output of a completed `fetch`, `pull`, or `push` operation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyncOutput {
    /// Verbatim stdout.
    pub stdout: String,
    /// Verbatim stderr (including progress lines and remote hook messages).
    pub stderr: String,
}

/// Options for [`crate::GitRepo::fetch`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FetchOptions {
    /// Remote name (uses default remote when `None`).
    pub remote: Option<String>,
    /// Prune deleted remote-tracking branches (`--prune`).
    pub prune: bool,
    /// Fetch all remotes (`--all`).
    pub all: bool,
}

/// Options for [`crate::GitRepo::push`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PushOptions {
    /// Remote name (uses configured remote when `None`).
    pub remote: Option<String>,
    /// Optional refspec (e.g. `"main"` or `"HEAD:refs/heads/feature"`).
    pub refspec: Option<String>,
    /// Set upstream tracking reference (`-u` / `--set-upstream`).
    pub set_upstream: bool,
    /// Force push safely (`--force-with-lease`).
    pub force_with_lease: bool,
}

pub(crate) const FOR_EACH_REF_FORMAT: &str =
    "%(refname)%00%(refname:short)%00%(HEAD)%00%(objectname)%00%(upstream:short)%00%(symref)%00%(contents:subject)";

/// Parses output from `git for-each-ref --format=<FOR_EACH_REF_FORMAT> refs/heads refs/remotes`.
pub fn parse_branches_for_each_ref(bytes: &[u8]) -> Result<Vec<BranchEntry>, GitError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }

    let text = String::from_utf8_lossy(bytes);
    let mut branches = Vec::new();

    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\0').collect();
        if fields.len() != 7 {
            return Err(GitError::ParseError {
                context: "for-each-ref".into(),
                message: format!("expected 7 NUL-delimited fields, got {}", fields.len()),
            });
        }

        let full_ref = fields[0];
        let name = fields[1];
        let head_marker = fields[2];
        let oid = fields[3];
        let upstream = fields[4];
        let symref = fields[5];
        let subject = fields[6];

        let kind = if full_ref.starts_with("refs/heads/") {
            BranchKind::Local
        } else if full_ref.starts_with("refs/remotes/") {
            // Skip symbolic remote HEAD pointers such as `refs/remotes/origin/HEAD`.
            if !symref.is_empty() {
                continue;
            }
            BranchKind::Remote
        } else {
            continue;
        };

        branches.push(BranchEntry {
            name: name.to_string(),
            full_ref: full_ref.to_string(),
            kind,
            is_current: head_marker == "*",
            oid: oid.to_string(),
            upstream: (!upstream.is_empty()).then(|| upstream.to_string()),
            subject: subject.to_string(),
        });
    }

    Ok(branches)
}

pub(crate) fn validate_ref_arg(label: &str, value: &str) -> Result<(), GitError> {
    if value.is_empty() || value.starts_with('-') || value.contains('\0') {
        return Err(GitError::InvalidArgument(format!(
            "invalid {label}: {value:?}"
        )));
    }
    Ok(())
}
