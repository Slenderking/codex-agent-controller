use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::project_catalog::{self, AssetKind, ProjectAsset, ProjectSource};

const MAX_SNAPSHOTS: usize = 12;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocatedAsset {
    pub(crate) source: ProjectSource,
    pub(crate) asset: ProjectAsset,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectGroup {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) snapshots: Vec<LocatedAsset>,
    pub(crate) histories: Vec<LocatedAsset>,
}

fn project_words(name: &str) -> Vec<String> {
    let tail = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let stem = tail
        .rsplit_once('.')
        .filter(|(_, suffix)| matches!(*suffix, "zip" | "md" | "txt" | "json" | "jsonl"))
        .map_or(tail, |(stem, _)| stem);
    let mut words: Vec<_> = stem
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    while words.len() > 1 {
        let last = words.last().unwrap();
        let number = last.strip_prefix('v').unwrap_or(last);
        if matches!(
            last.as_str(),
            "backup"
                | "backups"
                | "archive"
                | "source"
                | "snapshot"
                | "copy"
                | "conversation"
                | "conversations"
                | "transcript"
                | "history"
                | "export"
                | "rollout"
        ) || (!number.is_empty() && number.bytes().all(|c| c.is_ascii_digit()))
        {
            words.pop();
        } else {
            break;
        }
    }
    words
}

pub(super) fn project_key(name: &str) -> String {
    project_words(name).join("-")
}

fn generic_history(name: &str) -> bool {
    let key = project_key(name);
    matches!(
        key.as_str(),
        "conversations" | "conversation" | "chatgpt" | "transcript" | "rollout" | "history"
    )
}

pub(crate) fn group_assets(assets: Vec<LocatedAsset>) -> Vec<ProjectGroup> {
    let mut groups = BTreeMap::<String, ProjectGroup>::new();
    let mut histories = Vec::new();
    for located in assets {
        if located.asset.kind == AssetKind::Conversation {
            histories.push(located);
            continue;
        }
        let key = project_key(&located.asset.name);
        if key.is_empty() {
            continue;
        }
        let group = groups.entry(key.clone()).or_insert_with(|| ProjectGroup {
            id: key.clone(),
            name: key.replace('-', " "),
            snapshots: Vec::new(),
            histories: Vec::new(),
        });
        group.snapshots.push(located);
    }
    for history in histories {
        let lower_name = history.asset.name.to_ascii_lowercase();
        if generic_history(&history.asset.name)
            && (lower_name.ends_with(".zip") || lower_name.ends_with(".json"))
        {
            for group in groups.values_mut() {
                group.histories.push(history.clone());
            }
        } else {
            let key = if lower_name.starts_with("rollout-") && lower_name.ends_with(".jsonl") {
                if history.source.kind == project_catalog::SourceKind::Local {
                    local_rollout_project(&history).unwrap_or_default()
                } else {
                    history
                        .asset
                        .reference
                        .rsplit('/')
                        .skip(1)
                        .map(project_key)
                        .find(|key| groups.contains_key(key))
                        .unwrap_or_default()
                }
            } else {
                project_key(&history.asset.name)
            };
            if let Some(group) = groups.get_mut(&key) {
                group.histories.push(history);
            }
        }
    }
    groups
        .into_values()
        .map(|mut group| {
            group.snapshots.sort_by(|a, b| {
                b.asset
                    .modified
                    .cmp(&a.asset.modified)
                    .then_with(|| a.asset.reference.cmp(&b.asset.reference))
            });
            group.histories.sort_by_key(|item| item.asset.modified);
            group
        })
        .collect()
}

fn local_rollout_project(history: &LocatedAsset) -> Option<String> {
    let path = project_catalog::safe_local(&history.source, &history.asset.reference).ok()?;
    let file = std::fs::File::open(path).ok()?;
    let mut reader = BufReader::new(file.take(16_384));
    let mut first = String::new();
    reader.read_line(&mut first).ok()?;
    let meta = serde_json::from_str::<serde_json::Value>(&first).ok()?;
    super::recovery_history::rollout_project(&meta)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotReport {
    pub(crate) repository: PathBuf,
    pub(crate) revision: String,
    pub(crate) files: usize,
    pub(crate) retained: usize,
    pub(crate) replaced_versions: usize,
    pub(crate) origins: Vec<String>,
}

pub(super) struct SnapshotStaging {
    pub(super) root: PathBuf,
    pub(super) output: PathBuf,
    keep: bool,
}

impl SnapshotStaging {
    fn new(parent: &Path) -> Result<Self, String> {
        let root = project_catalog::reserve_snapshot(parent)?;
        let output = root.join("project");
        let staging = Self {
            root,
            output,
            keep: false,
        };
        std::fs::create_dir(&staging.output).map_err(|_| "Cannot create the recovered project.")?;
        Ok(staging)
    }
}

impl Drop for SnapshotStaging {
    fn drop(&mut self) {
        if !self.keep && self.root.canonicalize().ok().as_deref() == Some(&self.root) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

#[derive(Clone, Debug)]
struct FileVersion {
    path: PathBuf,
    digest: [u8; 32],
    bytes: u64,
}

fn manifest(root: &Path) -> Result<BTreeMap<String, FileVersion>, String> {
    let mut pending = vec![root.to_path_buf()];
    let mut versions = BTreeMap::new();
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).map_err(|_| "Cannot read a staged source.")? {
            let entry = entry.map_err(|_| "Cannot inspect a staged source entry.")?;
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|_| "Cannot inspect the staged source entry type.")?;
            if kind.is_dir() {
                pending.push(path);
                continue;
            }
            if !kind.is_file() || versions.len() >= 25_000 {
                return Err(
                    "The snapshot has too many files or contains an unsupported file type.".into(),
                );
            }
            let relative = path
                .strip_prefix(root)
                .map_err(|_| "A staged file escaped its source.")?;
            let key = relative
                .iter()
                .map(|part| part.to_string_lossy().to_lowercase())
                .collect::<Vec<_>>()
                .join("/");
            let mut reader = BufReader::new(
                std::fs::File::open(&path).map_err(|_| "Cannot open a staged file.")?,
            );
            let mut hash = Sha256::new();
            let bytes =
                std::io::copy(&mut reader, &mut hash).map_err(|_| "Cannot hash a staged file.")?;
            if versions
                .insert(
                    key,
                    FileVersion {
                        path: relative.into(),
                        digest: hash.finalize().into(),
                        bytes,
                    },
                )
                .is_some()
            {
                return Err("The source contains file names that collide on Windows.".into());
            }
        }
    }
    Ok(versions)
}

fn export_commit(source: &LocatedAsset, output: &Path) -> Result<(), String> {
    let path = project_catalog::safe_local(&source.source, &source.asset.reference)?;
    let repository =
        git2::Repository::open(path).map_err(|_| "Cannot open the local Git source.")?;
    let sha = source
        .asset
        .revision
        .as_deref()
        .ok_or("The local project has no approved Git revision.")?;
    let id = sha.parse().map_err(|_| "Invalid local Git revision.")?;
    let commit = repository
        .find_commit(id)
        .map_err(|_| "The approved local Git commit is unavailable.")?;
    let tree = commit
        .tree()
        .map_err(|_| "Cannot read the local Git tree.")?;
    let mut bytes = 0u64;
    let mut entries = 0usize;
    export_tree(
        &repository,
        &tree,
        Path::new(""),
        output,
        &mut bytes,
        &mut entries,
    )
}

fn export_tree(
    repository: &git2::Repository,
    tree: &git2::Tree<'_>,
    relative: &Path,
    output: &Path,
    bytes: &mut u64,
    entries: &mut usize,
) -> Result<(), String> {
    for entry in tree.iter() {
        *entries += 1;
        let name = entry
            .name()
            .map_err(|_| "The Git source has an invalid filename.")?;
        let path = relative.join(name);
        if *entries > 25_000 || path.components().count() > 64 {
            return Err("The Git snapshot exceeds the recovery limits.".into());
        }
        if !project_catalog::archive_path(&path) {
            return Err(
                "The Git snapshot contains a credential-related or unsupported path.".into(),
            );
        }
        match entry.kind() {
            Some(git2::ObjectType::Tree) => {
                let tree = repository.find_tree(entry.id()).map_err(|_| "Cannot open a Git subtree.")?;
                export_tree(repository, &tree, &path, output, bytes, entries)?;
            }
            Some(git2::ObjectType::Blob) if matches!(entry.filemode(), 0o100644 | 0o100755) => {
                let blob = repository.find_blob(entry.id()).map_err(|_| "Cannot open a committed file.")?;
                *bytes = bytes.saturating_add(blob.size() as u64);
                if *bytes > project_catalog::EXPANDED_BYTES { return Err("The Git snapshot exceeds the expanded size limit.".into()); }
                let target = output.join(&path);
                std::fs::create_dir_all(target.parent().ok_or("Missing staged directory.")?)
                    .map_err(|_| "Cannot create a staged directory.")?;
                let mut file = std::fs::OpenOptions::new().create_new(true).write(true).open(target)
                    .map_err(|_| "The Git snapshot contains colliding files.")?;
                file.write_all(blob.content()).map_err(|_| "Cannot stage a committed file.")?;
            }
            _ => return Err("The Git snapshot contains a symbolic link or a submodule. Review a complete source backup.".into()),
        }
    }
    Ok(())
}

fn same_project(
    current: &BTreeMap<String, (FileVersion, i64)>,
    incoming: &BTreeMap<String, FileVersion>,
) -> bool {
    let matching = incoming.iter().filter(|(path, version)| {
        current
            .get(*path)
            .is_some_and(|(file, _)| file.digest == version.digest)
    });
    matching
        .filter(|(path, _)| {
            path.contains('/') || !matches!(path.as_str(), "readme.md" | "license" | ".gitignore")
        })
        .take(2)
        .count()
        >= 2
        || (incoming.len() == current.len()
            && !incoming.is_empty()
            && incoming.iter().all(|(path, version)| {
                current
                    .get(path)
                    .is_some_and(|(file, _)| file.digest == version.digest)
            }))
}

fn merge_snapshot(
    root: &Path,
    output: &Path,
    versions: &mut BTreeMap<String, (FileVersion, i64)>,
    modified: i64,
    report: &mut SnapshotReport,
) -> Result<(), String> {
    let incoming = manifest(root)?;
    if incoming.is_empty() {
        return Err("The source snapshot contains no files.".into());
    }
    let ongoing = !versions.is_empty();
    if ongoing && !same_project(versions, &incoming) {
        return Err("Backups share a project name but have insufficient matching file content. Review the sources.".into());
    }
    let expected_bytes = versions.values().map(|(file, _)| file.bytes).sum::<u64>()
        + incoming
            .iter()
            .filter(|(key, _)| !versions.contains_key(*key))
            .map(|(_, file)| file.bytes)
            .sum::<u64>();
    let expected_files = versions.len()
        + incoming
            .keys()
            .filter(|key| !versions.contains_key(*key))
            .count();
    if expected_bytes > project_catalog::EXPANDED_BYTES || expected_files > 25_000 {
        return Err("The combined project exceeds the recovery size limit.".into());
    }
    for (key, file) in &incoming {
        if let Some((latest, latest_time)) = versions.get(key) {
            if file.digest != latest.digest
                && (modified == 0 || *latest_time == 0 || modified == *latest_time)
            {
                return Err("Different versions of a file have the same or unknown timestamp. Review the source versions.".into());
            }
        }
    }
    for (key, file) in incoming {
        if let Some((latest, _)) = versions.get(&key) {
            report.replaced_versions += usize::from(file.digest != latest.digest);
            continue;
        }
        let target = output.join(&file.path);
        std::fs::create_dir_all(target.parent().ok_or("Missing recovery directory.")?)
            .map_err(|_| "The backups disagree about a file and directory path.")?;
        let mut to = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&target)
            .map_err(|_| "The sources have conflicting Windows paths.")?;
        let mut from = std::fs::File::open(root.join(&file.path))
            .map_err(|_| "Cannot read the staged file.")?;
        std::io::copy(&mut from, &mut to).map_err(|_| "Cannot preserve a recovered file.")?;
        versions.insert(key, (file, modified));
        if ongoing {
            report.retained += 1;
        }
    }
    Ok(())
}

pub(crate) async fn reconstruct(
    group: &ProjectGroup,
    parent: &Path,
    public_archives: &HashSet<String>,
) -> Result<SnapshotReport, String> {
    if group.snapshots.is_empty() || group.snapshots.len() > MAX_SNAPSHOTS {
        return Err("Review a group with one to twelve source snapshots.".into());
    }
    let staging = SnapshotStaging::new(parent)?;
    let mut report = SnapshotReport {
        repository: staging.output.clone(),
        revision: String::new(),
        files: 0,
        retained: 0,
        replaced_versions: 0,
        origins: Vec::new(),
    };
    let mut versions = BTreeMap::new();
    for item in &group.snapshots {
        let incoming = staging.root.join("incoming");
        let asset = item.asset.clone();
        let source = item.clone();
        let origin = format!(
            "{} · {}",
            asset.name,
            asset.revision.as_deref().unwrap_or("backup copy")
        );
        let data = if asset.kind == AssetKind::Repository {
            None
        } else {
            Some(if public_archives.contains(&asset.reference) {
                public_archive(&item).await?
            } else {
                project_catalog::retrieve(&item.source, &asset, project_catalog::ARCHIVE_BYTES)
                    .await?
            })
        };
        let output = staging.output.clone();
        (versions, report) = tokio::task::spawn_blocking(move || {
            std::fs::create_dir(&incoming)
                .map_err(|_| "Cannot reserve incoming snapshot storage.")?;
            let path = if let Some(bytes) = data {
                project_catalog::unpack_archive(&incoming, bytes)?
            } else {
                export_commit(&source, &incoming)?;
                incoming.clone()
            };
            merge_snapshot(&path, &output, &mut versions, asset.modified, &mut report)?;
            std::fs::remove_dir_all(&incoming)
                .map_err(|_| "Cannot release temporary recovery storage.")?;
            report.origins.push(origin);
            Ok::<_, String>((versions, report))
        })
        .await
        .map_err(|_| "Snapshot reconciliation stopped.")??;
    }
    let mut staging = staging;
    let output = staging.output.clone();
    report.revision = tokio::task::spawn_blocking(move || {
        project_catalog::initialize_snapshot(&output)?;
        super::controller_repo::preflight(&output).map(|(_, revision)| revision)
    })
    .await
    .map_err(|_| "The recovery baseline could not be created.")??;
    report.files = versions.len();
    staging.keep = true;
    Ok(report)
}

async fn public_archive(item: &LocatedAsset) -> Result<Vec<u8>, String> {
    let (owner, repository) = item
        .asset
        .name
        .split_once('/')
        .ok_or("Invalid public GitHub repository.")?;
    let revision = item
        .asset
        .revision
        .as_deref()
        .filter(|value| value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("The connected GitHub app did not confirm an immutable revision.")?;
    if !owner.eq_ignore_ascii_case(&item.source.location)
        || !project_catalog::slug(owner)
        || !project_catalog::slug(repository)
    {
        return Err("The repository is outside the approved GitHub owner.".into());
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(90))
        .build()
        .map_err(|_| "Cannot prepare the GitHub archive download.")?;
    let mut response = client
        .get(format!(
            "https://codeload.github.com/{owner}/{repository}/zip/{revision}"
        ))
        .send()
        .await
        .map_err(|_| "Cannot download the public GitHub archive.")?
        .error_for_status()
        .map_err(|_| "The public GitHub archive is unavailable.")?;
    if !response.status().is_success() {
        return Err("GitHub redirected the archive download.".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Cannot read the public GitHub archive.")?
    {
        if bytes.len().saturating_add(chunk.len()) as u64 > project_catalog::ARCHIVE_BYTES {
            return Err("The public GitHub archive exceeds the download limit.".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::super::project_catalog::SourceKind;
    use super::*;

    fn asset(kind: AssetKind, name: &str, modified: i64) -> LocatedAsset {
        LocatedAsset {
            source: ProjectSource {
                kind: SourceKind::Drive,
                location: "test:Backups".into(),
                account: None,
            },
            asset: ProjectAsset {
                kind,
                name: name.into(),
                reference: name.into(),
                modified,
                revision: None,
            },
        }
    }

    #[test]
    fn groups_dated_backups_and_keeps_unrelated_history_out() {
        let groups = group_assets(vec![
            asset(AssetKind::Archive, "Atlas-2026-11-22-backup.zip", 11),
            asset(AssetKind::Archive, "example/atlas", 40),
            asset(AssetKind::Conversation, "Atlas-transcript.jsonl", 20),
            asset(AssetKind::Conversation, "different-conversation.md", 21),
            asset(AssetKind::Conversation, "conversations.json", 22),
        ]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].id, "atlas");
        assert_eq!(groups[0].snapshots[0].asset.modified, 40);
        assert_eq!(groups[0].histories.len(), 2);
    }

    #[tokio::test]
    async fn reconstructs_two_archives_without_touching_originals_and_rejects_timestamp_ties() {
        let base =
            std::env::temp_dir().join(format!("controller-overlay-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let root = base.canonicalize().unwrap();
        let mut originals = Vec::new();
        let mut snapshots = Vec::new();
        for (version, unique) in [("new", false), ("old", true)] {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let options = zip::write::SimpleFileOptions::default();
            for name in ["project.txt", "src/shared.txt", "src/other.txt"] {
                writer.start_file(name, options).unwrap();
                writer.write_all(name.as_bytes()).unwrap();
            }
            writer.start_file("src/version.txt", options).unwrap();
            writer.write_all(version.as_bytes()).unwrap();
            if unique {
                writer.start_file("src/unique.txt", options).unwrap();
                writer.write_all(b"keep").unwrap();
            }
            let bytes = writer.finish().unwrap().into_inner();
            let path = root.join(format!("project-{version}.zip"));
            std::fs::write(&path, &bytes).unwrap();
            let mut snapshot = asset(AssetKind::Archive, &format!("project-{version}.zip"), 20);
            snapshot.source.kind = SourceKind::Local;
            snapshot.source.location = root.to_string_lossy().into_owned();
            snapshot.asset.reference = path.to_string_lossy().into_owned();
            snapshots.push(snapshot);
            originals.push((path, bytes));
        }
        let mut group = ProjectGroup {
            id: "project".into(),
            name: "project".into(),
            snapshots,
            histories: Vec::new(),
        };
        assert!(reconstruct(&group, &root, &HashSet::new())
            .await
            .unwrap_err()
            .contains("same or unknown timestamp"));
        assert!(std::fs::read_dir(root.join(".codex-recovered-projects"))
            .unwrap()
            .next()
            .is_none());
        group.snapshots[1].asset.modified = 10;
        let report = reconstruct(&group, &root, &HashSet::new()).await.unwrap();
        assert_eq!(report.retained, 1);
        assert_eq!(report.replaced_versions, 1);
        assert_eq!(
            std::fs::read_to_string(report.repository.join("src/version.txt")).unwrap(),
            "new"
        );
        assert_eq!(
            std::fs::read_to_string(report.repository.join("src/unique.txt")).unwrap(),
            "keep"
        );
        for (path, original) in originals {
            assert_eq!(std::fs::read(path).unwrap(), original);
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
