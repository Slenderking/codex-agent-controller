use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
const MAX_BATCH_BYTES: u64 = 100 * 1024 * 1024;

pub(crate) fn stage(root: &Path, sources: Vec<String>) -> Result<PathBuf, String> {
    if sources.is_empty() || sources.len() > 20 {
        return Err("Select between one and 20 files.".into());
    }
    let mut files = Vec::with_capacity(sources.len());
    let mut bytes_remaining = MAX_BATCH_BYTES;
    for source in &sources {
        let path = Path::new(source);
        let name = path.file_name().and_then(|name| name.to_str()).ok_or("Invalid attachment name.")?;
        if !path.is_absolute() || name.chars().any(char::is_control) {
            return Err("Attachments must be selected local files.".into());
        }
        let metadata = path.metadata().map_err(|error| format!("Cannot read {name}: {error}"))?;
        if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES || metadata.len() > bytes_remaining {
            return Err(format!("Cannot attach {name}. Select regular files up to 50 MB each and 100 MB total."));
        }
        bytes_remaining -= metadata.len();
        files.push((path, name, metadata.len()));
    }
    std::fs::create_dir_all(root).map_err(|error| error.to_string())?;
    let directory = root.join(uuid::Uuid::new_v4().simple().to_string());
    std::fs::create_dir(&directory).map_err(|error| error.to_string())?;
    let mut written = Vec::new();
    let result = (|| {
        for (index, (source, name, len)) in files.into_iter().enumerate() {
            let mut input = std::fs::File::open(source)?;
            let destination = directory.join(format!("{:02}-{name}", index + 1));
            let mut output = std::fs::OpenOptions::new().write(true).create_new(true).open(&destination)?;
            written.push(destination);
            if io::copy(&mut (&mut input).take(len + 1), &mut output)? != len {
                return Err(io::Error::other("A selected file changed size during attachment."));
            }
            output.flush()?;
        }
        Ok::<(), io::Error>(())
    })();
    if let Err(error) = result {
        for path in written { let _ = std::fs::remove_file(path); }
        let _ = std::fs::remove_dir(&directory);
        return Err(format!("Could not copy the selected files: {error}"));
    }
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_independent_copies_even_when_names_match() {
        let temp = std::env::temp_dir().join(format!("controller-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&temp).unwrap();
        let first = temp.join("first");
        let second = temp.join("second");
        for (parent, content) in [(&first, "one"), (&second, "two")] {
            std::fs::create_dir(parent).unwrap();
            std::fs::write(parent.join("notes.txt"), content).unwrap();
        }
        let directory = stage(&temp.join("attachments"), vec![
            first.join("notes.txt").to_string_lossy().into(),
            second.join("notes.txt").to_string_lossy().into(),
        ]).unwrap();
        std::fs::write(first.join("notes.txt"), "changed").unwrap();
        assert_eq!(std::fs::read_to_string(directory.join("01-notes.txt")).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(directory.join("02-notes.txt")).unwrap(), "two");
        for path in [first.join("notes.txt"), second.join("notes.txt"), directory.join("01-notes.txt"), directory.join("02-notes.txt")] {
            std::fs::remove_file(path).unwrap();
        }
        for path in [first, second, directory, temp.join("attachments"), temp] {
            std::fs::remove_dir(path).unwrap();
        }
    }
}
