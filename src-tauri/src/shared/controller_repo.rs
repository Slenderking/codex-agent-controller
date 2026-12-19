use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::controller_store::RunRecord;

pub(crate) fn worktree_path(repo: &Path, id: &str) -> Option<PathBuf> {
    repo.parent()
        .map(|directory| directory.join(".codex-agent-worktrees").join(id))
}

pub(crate) fn preflight(path: &Path) -> Result<(PathBuf, String), String> {
    inspect(path, false)
}

pub(crate) fn inspect(path: &Path, existing: bool) -> Result<(PathBuf, String), String> {
    let root = path
        .canonicalize()
        .map_err(|_| "The selected directory is unavailable.")?;
    let repo = git2::Repository::open(&root).map_err(|_| "Select the root of a Git repository.")?;
    if repo.is_bare()
        || (!existing && repo.is_worktree())
        || repo
            .workdir()
            .and_then(|path| path.canonicalize().ok())
            .as_ref()
            != Some(&root)
    {
        return Err("Select the root of the primary Git worktree.".into());
    }
    let base = repo
        .head()
        .and_then(|head| head.peel_to_commit())
        .map_err(|_| "The repository needs a base commit.")?
        .id()
        .to_string();
    let mut options = git2::StatusOptions::new();
    options.include_untracked(true).include_ignored(false);
    if !existing && !repo
        .statuses(Some(&mut options))
        .map_err(|_| "Cannot inspect repository status.")?
        .is_empty()
    {
        return Err("Commit or stash local changes before starting an isolated run.".into());
    }
    Ok((root, base))
}

fn branch(run: &RunRecord) -> String {
    format!("controller/{}", run.id)
}

pub(crate) fn create(run: &RunRecord) -> Result<(), String> {
    if worktree_path(&run.repo, &run.id).as_ref() != Some(&run.worktree) {
        return Err("The run worktree path changed.".into());
    }
    let parent = run
        .worktree
        .parent()
        .ok_or("The worktree has no parent directory.")?;
    std::fs::create_dir_all(parent)
        .map_err(|_| "Cannot create the controller worktree directory.")?;
    if parent.canonicalize().ok().as_deref() != Some(parent) {
        return Err("The controller worktree directory is occupied or redirected.".into());
    }
    if run.worktree.exists() {
        validate(run)?;
        let repository = git2::Repository::open(&run.worktree)
            .map_err(|_| "Cannot open the interrupted worktree.")?;
        if repository
            .statuses(None)
            .map_err(|_| "Cannot inspect the interrupted worktree.")?
            .is_empty()
        {
            return Ok(());
        }
        return Err(
            "The interrupted worktree contains changes. Review it before continuing.".into(),
        );
    }
    // Use the linked worktree API before Codex starts. This avoids Git CLI
    // hooks, configured external filters, and repository-provided shell helpers.
    let repository =
        git2::Repository::open(&run.repo).map_err(|_| "The source repository is unavailable.")?;
    let base = run.base.parse().map_err(|_| "Invalid base commit.")?;
    let commit = repository
        .find_commit(base)
        .map_err(|_| "The base commit is unavailable.")?;
    let name = branch(run);
    let branch = match repository.find_branch(&name, git2::BranchType::Local) {
        Ok(existing) if existing.get().target() == Some(base) => existing,
        Ok(_) => return Err("The isolated branch changed. Review it before continuing.".into()),
        Err(error) if error.code() == git2::ErrorCode::NotFound => repository
            .branch(&name, &commit, false)
            .map_err(|_| "Cannot create an isolated branch.")?,
        Err(_) => return Err("Cannot inspect the isolated branch.".into()),
    };
    let mut options = git2::WorktreeAddOptions::new();
    options.reference(Some(branch.get()));
    let worktree = crate::utils::normalize_windows_namespace_path(&run.worktree.to_string_lossy());
    repository
        .worktree(&run.id, Path::new(&worktree), Some(&options))
        .map_err(|error| format!("Cannot create the linked worktree. ({:?})", error.code()))?;
    validate(run)
}

pub(crate) fn validate(run: &RunRecord) -> Result<(), String> {
    if run.spec.existing_thread_id.is_some() {
        let (root, _) = inspect(&run.repo, true)?;
        return if root == run.repo && root == run.worktree {
            Ok(())
        } else {
            Err("The original project checkout changed.".into())
        };
    }
    if worktree_path(&run.repo, &run.id).as_ref() != Some(&run.worktree) {
        return Err("The run worktree path changed.".into());
    }
    let root = run
        .worktree
        .parent()
        .ok_or("The worktree has no parent directory.")?
        .canonicalize()
        .map_err(|_| "The controller worktree directory is missing.")?;
    let cwd = run
        .worktree
        .canonicalize()
        .map_err(|_| "The run worktree is missing.")?;
    if root
        != run
            .worktree
            .parent()
            .ok_or("The worktree has no parent directory.")?
        || cwd != root.join(&run.id)
    {
        return Err("The run worktree path changed.".into());
    }
    let main =
        git2::Repository::open(&run.repo).map_err(|_| "The original repository is unavailable.")?;
    let registered = main
        .worktrees()
        .map_err(|_| "Cannot enumerate linked worktrees.")?;
    if !registered
        .iter()
        .filter_map(|entry| entry.ok().flatten())
        .any(|name| {
            main.find_worktree(name)
                .ok()
                .is_some_and(|tree| tree.path().canonicalize().ok().as_ref() == Some(&cwd))
        })
    {
        return Err("The run worktree is no longer linked to the original repository.".into());
    }
    let repo =
        git2::Repository::open(&cwd).map_err(|_| "The run worktree is not a Git repository.")?;
    let head = repo.head().map_err(|_| "Cannot read the run branch.")?;
    if head.shorthand().ok() != Some(branch(run).as_str())
        || head.target().map(|oid| oid.to_string()).as_deref() != Some(run.base.as_str())
    {
        return Err(
            "The run branch or base commit changed. Review the worktree before continuing.".into(),
        );
    }
    Ok(())
}

pub(crate) async fn fingerprint(run: &RunRecord) -> Result<String, String> {
    let run = run.clone();
    tokio::task::spawn_blocking(move || fingerprint_sync(&run))
        .await
        .map_err(|_| "The fingerprint worker stopped.")?
}

fn fingerprint_sync(run: &RunRecord) -> Result<String, String> {
    validate(run)?;
    let repository = git2::Repository::open(&run.worktree)
        .map_err(|_| "The worktree repository is unavailable.")?;
    let index = repository
        .index()
        .map_err(|_| "The worktree index is unavailable.")?;
    let mut paths: Vec<u8> = index
        .iter()
        .flat_map(|entry| entry.path.into_iter().chain([0]))
        .collect();
    let mut options = git2::StatusOptions::new();
    options.include_untracked(true).recurse_untracked_dirs(true);
    let statuses = repository
        .statuses(Some(&mut options))
        .map_err(|_| "Cannot inspect worktree files.")?;
    for status in statuses.iter() {
        if status.status().contains(git2::Status::WT_NEW) {
            paths.extend_from_slice(status.path_bytes());
            paths.push(0);
        }
    }
    hash_tree(run, &paths)
}

fn hash_tree(run: &RunRecord, paths: &[u8]) -> Result<String, String> {
    let cwd = run
        .worktree
        .canonicalize()
        .map_err(|_| "The run worktree is missing.")?;
    let mut sha = Sha256::new();
    let (_, head) = inspect(&run.worktree, true)?;
    sha.update(head.as_bytes());
    let mut paths: Vec<_> = paths
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .collect();
    paths.sort_unstable();
    paths.dedup();
    let mut buffer = [0; 32 * 1024];
    for path in paths {
        let relative =
            Path::new(std::str::from_utf8(path).map_err(|_| "A tracked name is not UTF-8.")?);
        if relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
        {
            return Err("Git returned an unsafe path.".into());
        }
        sha.update(path);
        sha.update([0]);
        let mut file = cwd.clone();
        for component in relative.components() {
            file.push(component.as_os_str());
        }
        match file.canonicalize() {
            Ok(actual) if actual == file => {
                let metadata = std::fs::symlink_metadata(&actual)
                    .map_err(|_| "Cannot inspect a worktree file.")?;
                if !metadata.is_file() || metadata.file_type().is_symlink() {
                    return Err("Verification requires regular files in the worktree.".into());
                }
                sha.update([1]);
                sha.update(metadata.len().to_le_bytes());
                let mut file =
                    std::fs::File::open(&actual).map_err(|_| "Cannot open a worktree file.")?;
                loop {
                    let size = file
                        .read(&mut buffer)
                        .map_err(|_| "Cannot read a worktree file.")?;
                    if size == 0 {
                        break;
                    }
                    sha.update(&buffer[..size]);
                }
            }
            Ok(_) => return Err("A worktree file is redirected through a link.".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => sha.update([0]),
            Err(_) => return Err("Cannot resolve a worktree file.".into()),
        }
    }
    Ok(format!("{:x}", sha.finalize()))
}
