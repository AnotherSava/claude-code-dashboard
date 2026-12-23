//! Git worktrees, read from the `.git` entries on disk.
//!
//! Two questions need them. `session_launcher` asks which repository a
//! directory belongs to, because Claude Code keys its trust prompt on a
//! repository's main checkout. The hook path asks whether a row's directory is
//! a worktree, because a session there is a worker of the session in the main
//! checkout, and the dashboard draws it under that row (`AgentSession::worker_of`).
//! No git process is run: both questions are asked on every event a session
//! sends, and the three files involved are small.

use std::path::{Path, PathBuf};

/// The git repository a directory sits in.
#[derive(Debug, PartialEq, Eq)]
pub struct Repository {
    /// The nearest directory at or above the one asked about holding a `.git`
    /// entry: the main checkout itself, or a worktree.
    pub root: PathBuf,
    /// The main checkout. Equal to `root` for a main checkout, and also for a
    /// `.git` file that cannot be followed to one (unreadable, a submodule's,
    /// a bare repository's worktree).
    pub main: PathBuf,
}

impl Repository {
    /// Whether `root` is a worktree of another checkout.
    fn is_worktree(&self) -> bool {
        self.root != self.main
    }
}

/// The repository `dir` sits in, or `None` outside any. The nearest `.git`
/// decides, so a repository nested inside a worktree is its own repository.
pub fn repository_of(dir: &Path) -> Option<Repository> {
    for root in dir.ancestors().filter(|a| !a.as_os_str().is_empty()) {
        let git = root.join(".git");
        if git.is_dir() {
            return Some(Repository { root: root.to_path_buf(), main: root.to_path_buf() });
        }
        if git.is_file() {
            let main = main_checkout(root, &git).unwrap_or_else(|| root.to_path_buf());
            return Some(Repository { root: root.to_path_buf(), main });
        }
    }
    None
}

/// The row a session in `cwd` works for: the id its repository's main
/// checkout derives, where `cwd` is inside a worktree and that id is not the
/// row's own (`own`). Derived rather than anchored, so a parent row anchored
/// under another id after a `cd` is not found; the main checkout's own session
/// derives the id from that directory, which is the ordinary case.
pub fn worker_of(cwd: &str, own: &str, projects_root: Option<&str>) -> Option<String> {
    let repo = repository_of(Path::new(cwd)).filter(Repository::is_worktree)?;
    let parent = crate::adapters::claude::derive_chat_id(Some(&repo.main.to_string_lossy()), projects_root);
    (parent != own).then_some(parent)
}

/// The main checkout a worktree's `.git` file leads to, through its
/// `gitdir:` line and that directory's `commondir`.
fn main_checkout(root: &Path, git_file: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(git_file).ok()?;
    let gitdir = root.join(text.trim().strip_prefix("gitdir:")?.trim());
    let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
    let common = lexical(&gitdir.join(common.trim()));
    (common.file_name()? == ".git").then(|| common.parent().map(Path::to_path_buf)).flatten()
}

/// `path` with `.` and `..` resolved by name, without touching the disk: a
/// canonical path on Windows carries a `\\?\` prefix no index key has.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// The worktrees git records for the main checkout at `dir`, existing ones
/// only: each `.git/worktrees/<name>/gitdir` names the worktree's `.git` file,
/// relative to that metadata directory when git was told to write it so.
pub fn worktrees_of(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir.join(".git").join("worktrees")) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|entry| {
            let text = std::fs::read_to_string(entry.path().join("gitdir")).ok()?;
            let worktree = lexical(&entry.path().join(text.trim())).parent()?.to_path_buf();
            worktree.is_dir().then_some(worktree)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temporary directory, removed when dropped.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("worktrees_{tag}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Writes the metadata `git worktree add` leaves: `<main>/.git/worktrees/<n>`
    /// holding `gitdir` and `commondir`, and the worktree's `.git` file.
    fn add_worktree(main: &Path, wt: &Path) {
        let meta = main.join(".git").join("worktrees").join(wt.file_name().unwrap());
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::create_dir_all(wt).unwrap();
        std::fs::write(meta.join("gitdir"), format!("{}\n", wt.join(".git").display())).unwrap();
        std::fs::write(meta.join("commondir"), "../..\n").unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", meta.display())).unwrap();
    }

    fn main_checkout_at(dir: &Path) {
        std::fs::create_dir_all(dir.join(".git")).unwrap();
    }

    #[test]
    fn a_worktree_works_for_its_main_checkouts_row() {
        let t = Scratch::new("worker");
        let main = t.0.join("web");
        main_checkout_at(&main);
        let wt = t.0.join("elsewhere").join("web-fix");
        add_worktree(&main, &wt);
        let sub = wt.join("src");
        std::fs::create_dir_all(&sub).unwrap();

        assert_eq!(worker_of(&wt.to_string_lossy(), "web-fix", None).as_deref(), Some("web"));
        assert_eq!(worker_of(&sub.to_string_lossy(), "web-fix", None).as_deref(), Some("web"), "a subfolder of the worktree");
        assert_eq!(worktrees_of(&main), vec![wt]);
    }

    #[test]
    fn a_main_checkout_and_a_plain_folder_work_for_no_row() {
        let t = Scratch::new("plain");
        let main = t.0.join("web");
        main_checkout_at(&main);
        let plain = t.0.join("notes");
        std::fs::create_dir_all(&plain).unwrap();

        assert_eq!(worker_of(&main.to_string_lossy(), "web", None), None);
        assert_eq!(worker_of(&plain.to_string_lossy(), "notes", None), None);
    }

    #[test]
    fn a_repository_nested_in_a_worktree_is_its_own() {
        let t = Scratch::new("nested");
        let main = t.0.join("web");
        main_checkout_at(&main);
        let wt = t.0.join("web-fix");
        add_worktree(&main, &wt);
        let nested = wt.join("vendor").join("lib");
        main_checkout_at(&nested);

        assert_eq!(worker_of(&nested.to_string_lossy(), "lib", None), None);
    }

    #[test]
    fn a_worktree_whose_id_is_its_main_checkouts_is_no_worker() {
        let t = Scratch::new("same_id");
        let main = t.0.join("a").join("web");
        main_checkout_at(&main);
        let wt = t.0.join("b").join("web");
        add_worktree(&main, &wt);

        assert_eq!(worker_of(&wt.to_string_lossy(), "web", None), None, "a row is never its own parent");
    }
}
