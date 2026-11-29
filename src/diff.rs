//! Git-backed views of a file: its current diff against HEAD (or the default branch) and the
//! full file with changed lines marked.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use tokio::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "DiffKind"))]
pub enum Kind {
    /// `diff --git`, `index`, `---`, `+++` and similar header lines.
    Meta,
    /// `@@ -a,b +c,d @@`
    Hunk,
    Add,
    Del,
    Ctx,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DiffLine {
    pub kind: Kind,
    /// Line text without the diff prefix (`+`, `-`, ` `); full text for Meta/Hunk.
    pub text: String,
    pub old: Option<usize>,
    pub new: Option<usize>,
}

impl DiffLine {
    /// Prefix used when quoting this line in a comment.
    pub fn sign(&self) -> &'static str {
        match self.kind {
            Kind::Add => "+",
            Kind::Del => "-",
            Kind::Ctx => " ",
            Kind::Meta | Kind::Hunk => "",
        }
    }
}

/// What the working-tree file is compared against.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Base {
    /// The last commit: uncommitted changes.
    #[default]
    Head,
    /// Where this branch left the remote's default branch (`origin/HEAD`, else `origin/main` or
    /// `origin/master`): everything the branch changes, as a pull request would show it.
    Default,
}

impl Base {
    pub fn is_head(&self) -> bool {
        *self == Base::Head
    }

    pub fn toggle(self) -> Self {
        match self {
            Base::Head => Base::Default,
            Base::Default => Base::Head,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "FileStatus"))]
pub enum Status {
    /// Tracked with changes against the base.
    Modified,
    /// Not tracked by git; every line counts as added.
    Untracked,
    /// Tracked and identical to the base.
    Clean,
    /// Not inside a git work tree.
    NoRepo,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct FileDiff {
    pub path: PathBuf,
    /// Path relative to the working directory when possible.
    pub rel: String,
    pub status: Status,
    pub diff: Vec<DiffLine>,
    /// Entire current file; lines added relative to HEAD have `Kind::Add`.
    pub full: Vec<DiffLine>,
    pub added: usize,
    pub removed: usize,
    /// Set when the file could not be read (binary, missing, permission, oversized).
    pub error: Option<String>,
    /// Branch compared against (`origin/main`) when the base is the default branch; `None`
    /// means HEAD, including when no default branch could be found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub base: Option<String>,
}

const MAX_FULL_LINES: usize = 50_000;
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

async fn git(cwd: &Path, args: &[&str]) -> Option<(bool, String)> {
    let out = Command::new("git").arg("-C").arg(cwd).args(args).output().await.ok()?;
    Some((out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// The remote default branch (`origin/main`) and the commit where HEAD left it.
async fn default_base(dir: &Path) -> Option<(String, String)> {
    let symbolic = git(dir, &["rev-parse", "--abbrev-ref", "origin/HEAD"])
        .await
        .filter(|(ok, s)| *ok && !s.trim().is_empty() && s.trim() != "origin/HEAD")
        .map(|(_, s)| s.trim().to_owned());
    let mut branch = None;
    for candidate in symbolic.into_iter().chain(["origin/main".to_owned(), "origin/master".to_owned()]) {
        if git(dir, &["rev-parse", "--verify", "--quiet", &format!("{candidate}^{{commit}}")])
            .await
            .is_some_and(|(ok, _)| ok)
        {
            branch = Some(candidate);
            break;
        }
    }
    let branch = branch?;
    let fork = git(dir, &["merge-base", "HEAD", &branch])
        .await
        .filter(|(ok, _)| *ok)
        .map_or_else(|| branch.clone(), |(_, s)| s.trim().to_owned());
    Some((branch, fork))
}

/// Loads the diff and full views of `path` against HEAD.
///
/// @param cwd working directory (used for git and relative display paths).
/// @param path file to show; need not be tracked.
/// @returns both views; never fails, problems are reported in `error`.
pub async fn load(cwd: &Path, path: &Path) -> FileDiff {
    load_against(cwd, path, Base::Head).await
}

/// Like [`load`], comparing against `base`. Without a default branch it falls back to HEAD and
/// leaves `FileDiff::base` unset.
pub async fn load_against(cwd: &Path, path: &Path, base: Base) -> FileDiff {
    let rel = path.strip_prefix(cwd).unwrap_or(path).to_string_lossy().into_owned();
    let dir = match path.parent() {
        Some(p) if tokio::fs::metadata(p).await.is_ok_and(|m| m.is_dir()) => p,
        _ => cwd,
    };
    let p = path.to_string_lossy();
    let in_repo = git(dir, &["rev-parse", "--is-inside-work-tree"])
        .await
        .is_some_and(|(ok, s)| ok && s.trim() == "true");
    let (label, rev) = match base {
        Base::Default if in_repo => default_base(dir).await.map_or((None, "HEAD".to_owned()), |(b, r)| (Some(b), r)),
        _ => (None, "HEAD".to_owned()),
    };
    let (status, diff_text) = if !in_repo {
        (Status::NoRepo, String::new())
    } else if !git(dir, &["ls-files", "--error-unmatch", "--", &p]).await.is_some_and(|(ok, _)| ok) {
        (Status::Untracked, String::new())
    } else {
        let args = ["diff", "--no-color", "--no-ext-diff", &rev, "--", &p];
        let text = match git(dir, &args).await {
            Some((true, t)) => t,
            // No HEAD yet (fresh repository): compare against the index.
            _ => git(dir, &["diff", "--no-color", "--no-ext-diff", "--", &p])
                .await
                .map(|(_, t)| t)
                .unwrap_or_default(),
        };
        (if text.trim().is_empty() { Status::Clean } else { Status::Modified }, text)
    };

    let (content, error) = match tokio::fs::metadata(path).await {
        Ok(m) if m.len() > MAX_FILE_BYTES => (
            String::new(),
            Some(format!(
                "file too large ({:.1} MiB; limit {} MiB)",
                m.len() as f64 / (1024.0 * 1024.0),
                MAX_FILE_BYTES / (1024 * 1024)
            )),
        ),
        Ok(_) => match tokio::fs::read(path).await {
            Ok(b) if b[..b.len().min(8000)].contains(&0) => (String::new(), Some("binary file".to_owned())),
            Ok(b) => (String::from_utf8_lossy(&b).into_owned(), None),
            Err(e) => (String::new(), Some(e.to_string())),
        },
        Err(e) => (String::new(), Some(e.to_string())),
    };

    let mut diff = parse_unified(&diff_text);
    if status == Status::Untracked {
        diff = content
            .lines()
            .enumerate()
            .map(|(i, l)| DiffLine { kind: Kind::Add, text: l.to_owned(), old: None, new: Some(i + 1) })
            .collect();
        if !diff.is_empty() {
            diff.insert(0, DiffLine {
                kind: Kind::Hunk,
                text: format!("@@ -0,0 +1,{} @@ (untracked)", diff.len()),
                old: None,
                new: None,
            });
        }
    }
    let added_lines: HashSet<usize> = diff.iter().filter(|d| d.kind == Kind::Add).filter_map(|d| d.new).collect();
    let added = diff.iter().filter(|d| d.kind == Kind::Add).count();
    let removed = diff.iter().filter(|d| d.kind == Kind::Del).count();
    let full = content
        .lines()
        .take(MAX_FULL_LINES)
        .enumerate()
        .map(|(i, l)| DiffLine {
            kind: if added_lines.contains(&(i + 1)) { Kind::Add } else { Kind::Ctx },
            text: l.to_owned(),
            old: None,
            new: Some(i + 1),
        })
        .collect();
    FileDiff { path: path.to_owned(), rel, status, diff, full, added, removed, error, base: label }
}

/// Parses `git diff` output into typed lines with old/new line numbers.
pub fn parse_unified(text: &str) -> Vec<DiffLine> {
    let mut out = Vec::new();
    let (mut old, mut new) = (0usize, 0usize);
    let mut in_hunk = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("@@") {
            // @@ -a,b +c,d @@ context
            let mut nums = rest.split_whitespace();
            old = nums.next().and_then(|s| s.trim_start_matches('-').split(',').next()?.parse().ok()).unwrap_or(1);
            new = nums.next().and_then(|s| s.trim_start_matches('+').split(',').next()?.parse().ok()).unwrap_or(1);
            in_hunk = true;
            out.push(DiffLine { kind: Kind::Hunk, text: line.to_owned(), old: None, new: None });
            continue;
        }
        if !in_hunk || line.starts_with("diff --git") {
            in_hunk = false;
            out.push(DiffLine { kind: Kind::Meta, text: line.to_owned(), old: None, new: None });
            continue;
        }
        let (kind, body) = match line.chars().next() {
            Some('+') => (Kind::Add, &line[1..]),
            Some('-') => (Kind::Del, &line[1..]),
            Some(' ') => (Kind::Ctx, &line[1..]),
            Some('\\') => {
                out.push(DiffLine { kind: Kind::Meta, text: line.to_owned(), old: None, new: None });
                continue;
            }
            _ => (Kind::Ctx, line),
        };
        let (o, n) = match kind {
            Kind::Add => {
                new += 1;
                (None, Some(new - 1))
            }
            Kind::Del => {
                old += 1;
                (Some(old - 1), None)
            }
            _ => {
                old += 1;
                new += 1;
                (Some(old - 1), Some(new - 1))
            }
        };
        out.push(DiffLine { kind, text: body.to_owned(), old: o, new: n });
    }
    out
}

/// Files with uncommitted changes (`git status --porcelain`), as (status, path) pairs.
pub async fn changed_files(cwd: &Path) -> Vec<(String, String)> {
    let Some((true, text)) = git(cwd, &["status", "--porcelain=v1", "--untracked-files=all"]).await else {
        return Vec::new();
    };
    // Porcelain paths are relative to the repository root.
    let root = git(cwd, &["rev-parse", "--show-toplevel"]).await.map(|(_, s)| PathBuf::from(s.trim()));
    text.lines()
        .filter(|l| l.len() > 3)
        .map(|l| {
            let path = l[3..].rsplit(" -> ").next().unwrap_or(&l[3..]).trim_matches('"');
            let abs = root.as_ref().map_or_else(|| PathBuf::from(path), |r| r.join(path));
            let shown = abs.strip_prefix(cwd).map_or_else(|_| abs.to_string_lossy().into_owned(), |p| p.to_string_lossy().into_owned());
            (l[..2].trim().to_owned(), shown)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, SeekFrom, Write};

    use super::*;

    #[test]
    fn parses_hunks_with_line_numbers() {
        let d = parse_unified(
            "diff --git a/x b/x\nindex 1..2 100644\n--- a/x\n+++ b/x\n@@ -2,3 +2,4 @@ fn\n ctx\n-old\n+new\n+more\n ctx2\n",
        );
        let kinds: Vec<Kind> = d.iter().map(|l| l.kind).collect();
        assert_eq!(kinds[..5], [Kind::Meta, Kind::Meta, Kind::Meta, Kind::Meta, Kind::Hunk]);
        let body: Vec<_> = d[5..].iter().map(|l| (l.kind, l.old, l.new, l.text.as_str())).collect();
        assert_eq!(body, vec![
            (Kind::Ctx, Some(2), Some(2), "ctx"),
            (Kind::Del, Some(3), None, "old"),
            (Kind::Add, None, Some(3), "new"),
            (Kind::Add, None, Some(4), "more"),
            (Kind::Ctx, Some(4), Some(5), "ctx2"),
        ]);
    }

    #[tokio::test]
    async fn async_load_against_diffs_tracked_files_without_head_source_and_caps_huge_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for args in [
            vec!["init"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
        ] {
            let out = std::process::Command::new("git").arg("-C").arg(root).args(args).output().unwrap();
            assert!(out.status.success());
        }
        let tracked = root.join("hello.txt");
        std::fs::write(&tracked, "line1\nline2\n").unwrap();
        assert!(std::process::Command::new("git").arg("-C").arg(root).args(["add", "hello.txt"]).output().unwrap().status.success());
        assert!(std::process::Command::new("git").arg("-C").arg(root).args(["commit", "-m", "init"]).output().unwrap().status.success());

        // Modify the tracked file.
        std::fs::write(&tracked, "line1\nchanged\nadded\n").unwrap();
        let fd = load_against(root, &tracked, Base::Head).await;
        assert_eq!(fd.status, Status::Modified);
        assert_eq!(fd.rel, "hello.txt");
        assert_eq!(fd.added, 2);
        assert_eq!(fd.removed, 1);
        assert!(fd.error.is_none());
        let json = serde_json::to_value(&fd).unwrap();
        assert!(json.get("head_source").is_none(), "head_source should be dropped: {json}");

        // changed_files reports the modification asynchronously.
        let changed = changed_files(root).await;
        assert_eq!(changed, vec![("M".to_owned(), "hello.txt".to_owned())]);

        // Huge file (> 10 MiB) is rejected via metadata size cap before reading.
        let huge = root.join("huge.txt");
        let mut f = std::fs::File::create(&huge).unwrap();
        f.seek(SeekFrom::Start(MAX_FILE_BYTES)).unwrap();
        f.write_all(b"tail\n").unwrap();
        drop(f);
        let fd_huge = load_against(root, &huge, Base::Head).await;
        assert_eq!(fd_huge.status, Status::Untracked);
        assert!(fd_huge.error.as_deref().is_some_and(|e| e.contains("too large")), "{:?}", fd_huge.error);
        assert!(fd_huge.full.is_empty());
    }
}
