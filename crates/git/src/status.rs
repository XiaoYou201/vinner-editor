use crate::error::GitError;

/// Branch and upstream tracking status parsed from `git status --porcelain=v2 --branch`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BranchInfo {
    /// Current HEAD commit OID, or `None` on an unborn branch (`(initial)`).
    pub oid: Option<String>,
    /// Current branch name, or `None` when HEAD is detached.
    pub head: Option<String>,
    /// True if HEAD is detached (`# branch.head (detached)`).
    pub detached: bool,
    /// Configured upstream tracking ref (e.g. `origin/main`), if any.
    pub upstream: Option<String>,
    /// Commits ahead of upstream (0 if no upstream).
    pub ahead: u32,
    /// Commits behind upstream (0 if no upstream).
    pub behind: u32,
}

/// Kind of change for a file in either the index (staged) or worktree (unstaged).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileChangeKind {
    Modified,
    TypeChanged,
    Added,
    Deleted,
    Renamed,
    Copied,
}

/// Unmerged conflict classification from `git status --porcelain=v2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConflictKind {
    /// `DD`: both deleted.
    BothDeleted,
    /// `AU`: added by us.
    AddedByUs,
    /// `UD`: deleted by them.
    DeletedByThem,
    /// `UA`: added by them.
    AddedByThem,
    /// `DU`: deleted by us.
    DeletedByUs,
    /// `AA`: both added.
    BothAdded,
    /// `UU`: both modified.
    BothModified,
}

/// Structural kind of a [`StatusEntry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    /// Ordinary changed tracked entry (`1 ...`).
    Ordinary,
    /// Renamed or copied entry (`2 ...`), including original path and similarity score.
    RenamedOrCopied {
        orig_path: String,
        score: u8,
        is_copy: bool,
    },
    /// Unmerged / conflicted entry (`u ...`).
    Unmerged(ConflictKind),
    /// Untracked file (`? ...`).
    Untracked,
}

/// Single file entry from `git status --porcelain=v2 -z --branch --untracked-files=all`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    /// Repo-relative path (forward slashes as reported by git).
    pub path: String,
    /// Original repo-relative path if renamed or copied.
    pub orig_path: Option<String>,
    /// Staged change (index vs HEAD), if any.
    pub staged: Option<FileChangeKind>,
    /// Unstaged change (worktree vs index), if any.
    pub unstaged: Option<FileChangeKind>,
    /// Detailed record kind.
    pub kind: EntryKind,
    /// Raw two-byte `XY` status code (or `*b"??"` for untracked).
    pub xy: [u8; 2],
    /// Submodule state (`Some("S...")`) if this entry is a submodule, else `None`.
    pub submodule: Option<String>,
}

impl StatusEntry {
    /// Returns `true` if the file has staged changes in the index.
    pub fn is_staged(&self) -> bool {
        self.staged.is_some()
    }

    /// Returns `true` if the file has unstaged changes in the worktree (including untracked).
    pub fn is_unstaged(&self) -> bool {
        self.unstaged.is_some() || self.is_untracked()
    }

    /// Returns `true` if the file is untracked.
    pub fn is_untracked(&self) -> bool {
        matches!(self.kind, EntryKind::Untracked)
    }

    /// Returns `true` if the file has merge conflicts.
    pub fn is_conflicted(&self) -> bool {
        matches!(self.kind, EntryKind::Unmerged(_))
    }
}

/// Parsed repository status including branch tracking info and all changed/untracked files.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RepoStatus {
    pub branch: BranchInfo,
    pub entries: Vec<StatusEntry>,
}

impl RepoStatus {
    /// Returns `true` if there are no staged, unstaged, conflicted, or untracked entries.
    pub fn is_clean(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates entries with staged changes.
    pub fn staged_entries(&self) -> impl Iterator<Item = &StatusEntry> {
        self.entries.iter().filter(|e| e.is_staged())
    }

    /// Iterates entries with unstaged changes (including untracked files).
    pub fn unstaged_entries(&self) -> impl Iterator<Item = &StatusEntry> {
        self.entries.iter().filter(|e| e.is_unstaged())
    }

    /// Iterates entries with merge conflicts.
    pub fn conflicted_entries(&self) -> impl Iterator<Item = &StatusEntry> {
        self.entries.iter().filter(|e| e.is_conflicted())
    }

    /// Iterates untracked files.
    pub fn untracked_entries(&self) -> impl Iterator<Item = &StatusEntry> {
        self.entries.iter().filter(|e| e.is_untracked())
    }
}

/// Parses raw bytes from `git status --porcelain=v2 -z --branch --untracked-files=all`.
pub fn parse_status_porcelain_v2_z(bytes: &[u8]) -> Result<RepoStatus, GitError> {
    let mut status = RepoStatus::default();
    if bytes.is_empty() {
        return Ok(status);
    }

    // With `-z`, every record ends with a NUL byte; strip trailing NUL if present so we
    // don't see an empty trailing slice.
    let trimmed = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    if trimmed.is_empty() {
        return Ok(status);
    }

    let mut records = trimmed.split(|&b| b == 0);

    while let Some(rec) = records.next() {
        if rec.is_empty() {
            continue;
        }
        match rec[0] {
            b'#' => parse_branch_header(rec, &mut status.branch)?,
            b'1' => status.entries.push(parse_ordinary_entry(rec)?),
            b'2' => {
                let orig_bytes = records.next().ok_or_else(|| GitError::ParseError {
                    context: "status porcelain v2".into(),
                    message: "missing origPath NUL record after rename/copy entry".into(),
                })?;
                status
                    .entries
                    .push(parse_rename_copy_entry(rec, orig_bytes)?);
            }
            b'u' => status.entries.push(parse_unmerged_entry(rec)?),
            b'?' => {
                let path_bytes = rec.strip_prefix(b"? ").ok_or_else(|| GitError::ParseError {
                    context: "status porcelain v2".into(),
                    message: format!(
                        "malformed untracked entry: {:?}",
                        String::from_utf8_lossy(rec)
                    ),
                })?;
                status.entries.push(StatusEntry {
                    path: String::from_utf8_lossy(path_bytes).into_owned(),
                    orig_path: None,
                    staged: None,
                    unstaged: None,
                    kind: EntryKind::Untracked,
                    xy: *b"??",
                    submodule: None,
                });
            }
            b'!' => {
                // Ignored file (not normally emitted unless --ignored is used); skip.
            }
            other => {
                return Err(GitError::ParseError {
                    context: "status porcelain v2".into(),
                    message: format!("unexpected record tag byte 0x{other:02x}"),
                });
            }
        }
    }

    Ok(status)
}

fn parse_branch_header(rec: &[u8], branch: &mut BranchInfo) -> Result<(), GitError> {
    let line = String::from_utf8_lossy(rec);
    if let Some(oid) = line.strip_prefix("# branch.oid ") {
        if oid == "(initial)" {
            branch.oid = None;
        } else {
            branch.oid = Some(oid.to_string());
        }
    } else if let Some(head) = line.strip_prefix("# branch.head ") {
        if head == "(detached)" {
            branch.head = None;
            branch.detached = true;
        } else {
            branch.head = Some(head.to_string());
            branch.detached = false;
        }
    } else if let Some(upstream) = line.strip_prefix("# branch.upstream ") {
        branch.upstream = Some(upstream.to_string());
    } else if let Some(ab) = line.strip_prefix("# branch.ab ") {
        let mut parts = ab.split_whitespace();
        let ahead_str = parts.next().ok_or_else(|| GitError::ParseError {
            context: "status branch.ab".into(),
            message: format!("missing ahead count in `{line}`"),
        })?;
        let behind_str = parts.next().ok_or_else(|| GitError::ParseError {
            context: "status branch.ab".into(),
            message: format!("missing behind count in `{line}`"),
        })?;
        branch.ahead = ahead_str
            .strip_prefix('+')
            .unwrap_or(ahead_str)
            .parse::<u32>()
            .map_err(|e| GitError::ParseError {
                context: "status branch.ab".into(),
                message: format!("invalid ahead count `{ahead_str}`: {e}"),
            })?;
        branch.behind = behind_str
            .strip_prefix('-')
            .unwrap_or(behind_str)
            .parse::<u32>()
            .map_err(|e| GitError::ParseError {
                context: "status branch.ab".into(),
                message: format!("invalid behind count `{behind_str}`: {e}"),
            })?;
    }
    // Ignore unknown `# ...` headers (e.g. `# stash`) for forward compatibility.
    Ok(())
}

fn parse_ordinary_entry(rec: &[u8]) -> Result<StatusEntry, GitError> {
    // 1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>
    let fields: Vec<&[u8]> = rec.splitn(9, |&b| b == b' ').collect();
    if fields.len() != 9 {
        return Err(GitError::ParseError {
            context: "status ordinary".into(),
            message: format!(
                "expected 9 fields, got {} in {:?}",
                fields.len(),
                String::from_utf8_lossy(rec)
            ),
        });
    }

    let xy = parse_xy(fields[1])?;
    let submodule = parse_submodule(fields[2]);
    let path = String::from_utf8_lossy(fields[8]).into_owned();

    Ok(StatusEntry {
        path,
        orig_path: None,
        staged: parse_change_char(xy[0])?,
        unstaged: parse_change_char(xy[1])?,
        kind: EntryKind::Ordinary,
        xy,
        submodule,
    })
}

fn parse_rename_copy_entry(rec: &[u8], orig_bytes: &[u8]) -> Result<StatusEntry, GitError> {
    // 2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>\0<origPath>
    let fields: Vec<&[u8]> = rec.splitn(10, |&b| b == b' ').collect();
    if fields.len() != 10 {
        return Err(GitError::ParseError {
            context: "status rename/copy".into(),
            message: format!(
                "expected 10 fields, got {} in {:?}",
                fields.len(),
                String::from_utf8_lossy(rec)
            ),
        });
    }

    let xy = parse_xy(fields[1])?;
    let submodule = parse_submodule(fields[2]);
    let x_score = String::from_utf8_lossy(fields[8]);
    let (is_copy, score) = if let Some(s) = x_score.strip_prefix('R') {
        (false, parse_score(s)?)
    } else if let Some(s) = x_score.strip_prefix('C') {
        (true, parse_score(s)?)
    } else {
        return Err(GitError::ParseError {
            context: "status rename/copy".into(),
            message: format!("invalid rename/copy score field `{x_score}`"),
        });
    };

    let path = String::from_utf8_lossy(fields[9]).into_owned();
    let orig_path = String::from_utf8_lossy(orig_bytes).into_owned();

    Ok(StatusEntry {
        path,
        orig_path: Some(orig_path.clone()),
        staged: parse_change_char(xy[0])?,
        unstaged: parse_change_char(xy[1])?,
        kind: EntryKind::RenamedOrCopied {
            orig_path,
            score,
            is_copy,
        },
        xy,
        submodule,
    })
}

fn parse_unmerged_entry(rec: &[u8]) -> Result<StatusEntry, GitError> {
    // u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>
    let fields: Vec<&[u8]> = rec.splitn(11, |&b| b == b' ').collect();
    if fields.len() != 11 {
        return Err(GitError::ParseError {
            context: "status unmerged".into(),
            message: format!(
                "expected 11 fields, got {} in {:?}",
                fields.len(),
                String::from_utf8_lossy(rec)
            ),
        });
    }

    let xy = parse_xy(fields[1])?;
    let conflict = match &xy {
        b"DD" => ConflictKind::BothDeleted,
        b"AU" => ConflictKind::AddedByUs,
        b"UD" => ConflictKind::DeletedByThem,
        b"UA" => ConflictKind::AddedByThem,
        b"DU" => ConflictKind::DeletedByUs,
        b"AA" => ConflictKind::BothAdded,
        b"UU" => ConflictKind::BothModified,
        _ => {
            return Err(GitError::ParseError {
                context: "status unmerged".into(),
                message: format!("unknown unmerged XY code `{}`", String::from_utf8_lossy(&xy)),
            });
        }
    };
    let submodule = parse_submodule(fields[2]);
    let path = String::from_utf8_lossy(fields[10]).into_owned();

    Ok(StatusEntry {
        path,
        orig_path: None,
        staged: None,
        unstaged: None,
        kind: EntryKind::Unmerged(conflict),
        xy,
        submodule,
    })
}

fn parse_xy(bytes: &[u8]) -> Result<[u8; 2], GitError> {
    if bytes.len() != 2 {
        return Err(GitError::ParseError {
            context: "status XY".into(),
            message: format!(
                "expected 2-byte XY, got {:?}",
                String::from_utf8_lossy(bytes)
            ),
        });
    }
    Ok([bytes[0], bytes[1]])
}

fn parse_change_char(c: u8) -> Result<Option<FileChangeKind>, GitError> {
    match c {
        b'.' => Ok(None),
        b'M' => Ok(Some(FileChangeKind::Modified)),
        b'T' => Ok(Some(FileChangeKind::TypeChanged)),
        b'A' => Ok(Some(FileChangeKind::Added)),
        b'D' => Ok(Some(FileChangeKind::Deleted)),
        b'R' => Ok(Some(FileChangeKind::Renamed)),
        b'C' => Ok(Some(FileChangeKind::Copied)),
        other => Err(GitError::ParseError {
            context: "status change code".into(),
            message: format!("unknown status code '{}'", other as char),
        }),
    }
}

fn parse_submodule(bytes: &[u8]) -> Option<String> {
    if bytes.starts_with(b"S") {
        Some(String::from_utf8_lossy(bytes).into_owned())
    } else {
        None
    }
}

fn parse_score(s: &str) -> Result<u8, GitError> {
    s.parse::<u8>().map_err(|e| GitError::ParseError {
        context: "status score".into(),
        message: format!("invalid score `{s}`: {e}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_copied_and_all_conflict_kinds_and_submodule() {
        let input = concat!(
            "# branch.oid 0123456789abcdef0123456789abcdef01234567\0",
            "# branch.head main\0",
            "# branch.upstream origin/main\0",
            "# branch.ab +3 -2\0",
            "1 .M S.M. 160000 160000 160000 1111 2222 sub mod\0",
            "2 C. N... 100644 100644 100644 1111 2222 C095 copy dest.txt\0orig src.txt\0",
            "u DD N... 100644 100644 100644 000000 1 2 3 dd.txt\0",
            "u AU N... 100644 100644 100644 100644 1 2 3 au.txt\0",
            "u UD N... 100644 100644 100644 100644 1 2 3 ud.txt\0",
            "u UA N... 100644 100644 100644 100644 1 2 3 ua.txt\0",
            "u DU N... 100644 100644 100644 100644 1 2 3 du.txt\0",
            "u AA N... 100644 100644 100644 100644 1 2 3 aa.txt\0",
            "u UU N... 100644 100644 100644 100644 1 2 3 uu.txt\0",
            "? new file.txt\0",
        );

        let st = parse_status_porcelain_v2_z(input.as_bytes()).unwrap();
        assert_eq!(st.branch.ahead, 3);
        assert_eq!(st.branch.behind, 2);
        assert_eq!(st.branch.upstream.as_deref(), Some("origin/main"));

        assert_eq!(st.entries.len(), 10);
        assert_eq!(st.entries[0].path, "sub mod");
        assert_eq!(st.entries[0].submodule.as_deref(), Some("S.M."));

        assert_eq!(st.entries[1].path, "copy dest.txt");
        assert_eq!(st.entries[1].orig_path.as_deref(), Some("orig src.txt"));
        assert_eq!(st.entries[1].staged, Some(FileChangeKind::Copied));
        assert_eq!(
            st.entries[1].kind,
            EntryKind::RenamedOrCopied {
                orig_path: "orig src.txt".into(),
                score: 95,
                is_copy: true,
            }
        );

        let conflicts: Vec<ConflictKind> = st.entries[2..9]
            .iter()
            .map(|e| match e.kind {
                EntryKind::Unmerged(c) => c,
                ref other => panic!("expected unmerged, got {other:?}"),
            })
            .collect();
        assert_eq!(
            conflicts,
            vec![
                ConflictKind::BothDeleted,
                ConflictKind::AddedByUs,
                ConflictKind::DeletedByThem,
                ConflictKind::AddedByThem,
                ConflictKind::DeletedByUs,
                ConflictKind::BothAdded,
                ConflictKind::BothModified,
            ]
        );
        assert!(st.entries[9].is_untracked());
        assert_eq!(st.entries[9].path, "new file.txt");
    }
}
