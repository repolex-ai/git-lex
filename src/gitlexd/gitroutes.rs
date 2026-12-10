//! What gitlexd reads straight from git for a store: the commits of its
//! default branch and the files at a commit. A viewer that draws a
//! repository over time needs these, and they are git's own facts, so they
//! are answered from the repository and not from the store.

use serde::Serialize;
use std::path::Path;

/// One commit on the line that leads to `head`.
#[derive(Debug, Serialize, PartialEq)]
pub struct CommitRow {
    pub id: String,
    /// Position in the oldest-first topological walk; the first commit is 1.
    pub ord: usize,
    /// The author's date, with the offset the commit recorded.
    pub when: String,
}

/// Every commit reachable from `head`, oldest first. Parents always come
/// before children, so `ord` orders events even where dates tie or lie.
pub fn commits(repo: &Path, head: &str) -> Result<Vec<CommitRow>, String> {
    let repo = git2::Repository::open(repo).map_err(|e| format!("cannot open the repository: {e}"))?;
    let head = git2::Oid::from_str(head).map_err(|e| format!("{head} is not a commit id: {e}"))?;
    let mut walk = repo.revwalk().map_err(|e| format!("cannot walk the commits: {e}"))?;
    walk.push(head).map_err(|e| format!("cannot start from {head}: {e}"))?;
    walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::REVERSE)
        .map_err(|e| format!("cannot order the commits: {e}"))?;
    let mut rows = Vec::new();
    for (idx, oid) in walk.enumerate() {
        let oid = oid.map_err(|e| format!("cannot read a commit: {e}"))?;
        let commit = repo.find_commit(oid).map_err(|e| format!("cannot read commit {oid}: {e}"))?;
        rows.push(CommitRow {
            id: oid.to_string(),
            ord: idx + 1,
            when: {
                let t = commit.author().when();
                crate::git2_nquads::git2_time_to_datetime(t.seconds(), t.offset_minutes())
            },
        });
    }
    Ok(rows)
}

/// One file at a commit, with where it sits in the repository's history.
#[derive(Debug, Serialize, PartialEq)]
pub struct PathRow {
    pub path: String,
    /// The ordinal of the first commit that touched this path. A renamed
    /// file is born at its new path in the commit that moved it.
    pub born: usize,
    /// How many commits touched this path.
    pub commits: usize,
}

/// Every file in the tree of `head`, in git's own order, each with the
/// commit it first appeared in and how many commits touched it. Renames are
/// not followed: a path's history is the history of that path.
pub fn paths(repo_dir: &Path, head: &str) -> Result<Vec<PathRow>, String> {
    let ords: std::collections::HashMap<String, usize> =
        commits(repo_dir, head)?.into_iter().map(|c| (c.id, c.ord)).collect();

    // One pass over the log: for each commit, the paths it touched.
    let out = std::process::Command::new("git")
        .current_dir(repo_dir)
        .args(["log", "--no-renames", "--format=%x00%H", "--name-only", "-z", head, "--"])
        .output()
        .map_err(|e| format!("git log did not start: {e}"))?;
    if !out.status.success() {
        return Err(format!("git log failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let mut touched: std::collections::HashMap<Vec<u8>, (usize, usize)> = std::collections::HashMap::new();
    // With -z the log is fields ended by `\0`: an empty field, the commit's
    // sha, then its paths, the first of them after a line end. So a field
    // is a sha by where it stands (after an empty one), never by how it
    // looks: a file may be named with forty hex digits.
    let (mut ord, mut after_empty, mut after_sha) = (None, true, false);
    for field in out.stdout.split(|b| *b == 0) {
        let field = if after_sha { field.strip_prefix(b"\n").unwrap_or(field) } else { field };
        if field.is_empty() || field == b"\n" {
            (after_empty, after_sha) = (true, false);
        } else if after_empty {
            ord = std::str::from_utf8(field).ok().and_then(|sha| ords.get(sha.trim())).copied();
            (after_empty, after_sha) = (false, true);
        } else {
            count(&mut touched, field, ord);
            after_sha = false;
        }
    }

    let repo = git2::Repository::open(repo_dir).map_err(|e| format!("cannot open the repository: {e}"))?;
    let oid = git2::Oid::from_str(head).map_err(|e| format!("{head} is not a commit id: {e}"))?;
    let tree = repo
        .find_commit(oid)
        .and_then(|c| c.tree())
        .map_err(|e| format!("cannot read the files at {head}: {e}"))?;
    let mut rows = Vec::new();
    tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
        if entry.kind() == Some(git2::ObjectType::Blob) {
            let mut full = dir.as_bytes().to_vec();
            full.extend_from_slice(entry.name_bytes());
            if let Ok(path) = String::from_utf8(full.clone()) {
                let (born, commits) = touched.get(&full).copied().unwrap_or((0, 0));
                rows.push(PathRow { path, born, commits });
            }
        }
        git2::TreeWalkResult::Ok
    })
    .map_err(|e| format!("cannot list the files at {head}: {e}"))?;
    Ok(rows)
}

fn count(touched: &mut std::collections::HashMap<Vec<u8>, (usize, usize)>, path: &[u8], ord: Option<usize>) {
    let Some(ord) = ord else { return };
    let e = touched.entry(path.to_vec()).or_insert((ord, 0));
    e.0 = e.0.min(ord);
    e.1 += 1;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_DATE", "2030-01-02T03:04:05+02:00")
            .env("GIT_COMMITTER_DATE", "2030-01-02T03:04:05+02:00")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn repo(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("glx-gitroutes-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Notes/deep")).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("a.md"), "a").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "one"]);
        std::fs::write(dir.join("Notes/deep/b c.md"), "b").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "two"]);
        dir
    }

    #[test]
    fn commits_come_oldest_first_with_ordinals_and_the_authors_date() {
        let dir = repo("commits");
        let head = git(&dir, &["rev-parse", "HEAD"]);
        let first = git(&dir, &["rev-parse", "HEAD~1"]);
        let rows = commits(&dir, &head).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].id.as_str(), rows[0].ord), (first.as_str(), 1));
        assert_eq!((rows[1].id.as_str(), rows[1].ord), (head.as_str(), 2));
        assert_eq!(rows[0].when, "2030-01-02T03:04:05+02:00");
        // Asked at an older commit, later ones are not there.
        assert_eq!(commits(&dir, &first).unwrap().len(), 1);
        assert!(commits(&dir, "not-a-sha").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paths_are_the_files_at_that_commit_with_their_place_in_history() {
        let dir = repo("paths");
        // A file named like a commit id, an empty commit and a merge are
        // all in the log.
        let hexname = "0123456789abcdef0123456789abcdef01234567";
        std::fs::write(dir.join(hexname), "x").unwrap();
        std::fs::write(dir.join("zz.md"), "z").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "hex"]);
        git(&dir, &["commit", "-q", "--allow-empty", "-m", "empty"]);
        git(&dir, &["rm", "-q", hexname, "zz.md"]);
        git(&dir, &["commit", "-q", "-m", "gone"]);
        // a.md is edited, then moved: the new path is born at the move.
        std::fs::write(dir.join("a.md"), "a2").unwrap();
        git(&dir, &["commit", "-q", "-am", "three"]);
        git(&dir, &["mv", "a.md", "moved.md"]);
        git(&dir, &["commit", "-q", "-m", "four"]);
        let head = git(&dir, &["rev-parse", "HEAD"]);
        let third = git(&dir, &["rev-parse", "HEAD~1"]);
        let with_hex = git(&dir, &["rev-parse", "HEAD~3"]);
        let row = |path: &str, born, commits| PathRow { path: path.to_string(), born, commits };
        assert_eq!(
            paths(&dir, &with_hex).unwrap(),
            vec![row(hexname, 3, 1), row("Notes/deep/b c.md", 2, 1), row("a.md", 1, 1), row("zz.md", 3, 1)]
        );
        assert_eq!(paths(&dir, &head).unwrap(), vec![row("Notes/deep/b c.md", 2, 1), row("moved.md", 7, 1)]);
        assert_eq!(paths(&dir, &third).unwrap(), vec![row("Notes/deep/b c.md", 2, 1), row("a.md", 1, 2)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
