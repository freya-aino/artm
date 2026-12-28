//! Which branch a folder is on, read from git's own files.
//!
//! For the sidebar's project row, which names the branch its folder is on the
//! way a prompt does. Read rather than asked of `git`: a project row is drawn
//! every frame and refreshed every few seconds, and a subprocess per project
//! per refresh is a cost for a fact that is one small file. The client and the
//! daemon share a machine — the paths the sidebar draws are already this
//! machine's — so the file is there to read.
//!
//! **Best effort, and silent when it cannot say.** A folder outside a
//! repository, a `HEAD` this does not recognise, a file it cannot read: all of
//! them are `None`, and a project row with nothing on its right is the honest
//! drawing of "not known".

use std::io::Read as _;
use std::path::{Path, PathBuf};

/// The most of `HEAD` or a `.git` file this reads. Both are one line; a file
/// bigger than this is not one git wrote.
const MOST: u64 = 512;

/// How many folders up from `dir` a repository is looked for.
const DEPTH: usize = 64;

/// The branch `dir` is on, or `@` and the first seven characters of the
/// commit when its `HEAD` is detached.
#[must_use]
pub fn branch_of(dir: &Path) -> Option<String> {
    let head = head_file(dir)?;
    parse_head(&read_small(&head)?)
}

/// The `HEAD` that governs `dir`: the first `.git` found walking up, followed
/// through a linked worktree's `gitdir:` pointer when it is a file.
fn head_file(dir: &Path) -> Option<PathBuf> {
    for at in dir.ancestors().take(DEPTH) {
        let dot = at.join(".git");
        let Ok(meta) = std::fs::metadata(&dot) else { continue };
        if meta.is_dir() {
            return Some(dot.join("HEAD"));
        }
        // A linked worktree: `.git` is a file saying where its git dir is,
        // relative to the file when it is not absolute.
        let text = read_small(&dot)?;
        let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
        let gitdir = Path::new(target);
        let gitdir = if gitdir.is_absolute() { gitdir.to_path_buf() } else { at.join(gitdir) };
        return Some(gitdir.join("HEAD"));
    }
    None
}

fn read_small(path: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path).ok()?.take(MOST).read_to_string(&mut text).ok()?;
    Some(text)
}

/// `ref: refs/heads/main` is `main`; a bare object id is `@` and its first
/// seven characters; anything else is not something this can name.
fn parse_head(text: &str) -> Option<String> {
    let line = text.lines().next()?.trim();
    if let Some(name) = line.strip_prefix("ref:") {
        let name = name.trim();
        let short = name.strip_prefix("refs/heads/").unwrap_or(name);
        return (!short.is_empty()).then(|| short.to_owned());
    }
    let hex = line.len() >= 7 && line.chars().all(|c| c.is_ascii_hexdigit());
    hex.then(|| format!("@{}", &line[..7]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("artm-gitref-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch dir");
        dir
    }

    #[test]
    fn a_head_names_its_branch_or_its_commit() {
        assert_eq!(parse_head("ref: refs/heads/main\n").as_deref(), Some("main"));
        assert_eq!(parse_head("ref: refs/heads/artm/fix-1").as_deref(), Some("artm/fix-1"));
        assert_eq!(parse_head("1a2b3c4d5e6f7a8b9c0d\n").as_deref(), Some("@1a2b3c4"));
        assert_eq!(parse_head("garbage"), None);
        assert_eq!(parse_head(""), None);
    }

    /// From anywhere inside the repository, and through a linked worktree's
    /// pointer file, which is how every agent's worktree is laid out.
    #[test]
    fn a_folder_inside_a_repository_or_a_worktree_finds_its_head() {
        let repo = scratch("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(repo.join("src/deep")).unwrap();
        assert_eq!(branch_of(&repo.join("src/deep")).as_deref(), Some("main"));

        let wt = scratch("wt");
        std::fs::create_dir_all(repo.join(".git/worktrees/fix")).unwrap();
        std::fs::write(repo.join(".git/worktrees/fix/HEAD"), "ref: refs/heads/artm/fix-1\n")
            .unwrap();
        let gitdir = repo.join(".git/worktrees/fix");
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        assert_eq!(branch_of(&wt).as_deref(), Some("artm/fix-1"));

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&wt);
    }

    #[test]
    fn a_folder_outside_any_repository_says_nothing() {
        let dir = scratch("none");
        // `/tmp` itself is not in a repository on any machine these run on,
        // and a walk that escaped the scratch dir would find no `.git` there.
        let found = branch_of(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(found.is_none() || std::path::Path::new("/.git").exists(), "{found:?}");
    }
}
