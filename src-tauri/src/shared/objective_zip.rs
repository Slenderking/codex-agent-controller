use std::{fs::File, io::Read, path::Path};

use serde::Deserialize;

use super::controller_store::{ModelFallback, ObjectiveModelSettings, RunSpec};

const MAX_ZIP_BYTES: u64 = 50 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 32 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    objective: String,
    #[serde(alias = "acceptanceCriteria")]
    criteria: String,
    verification_command: Vec<String>,
    token_budget: u64,
    model_settings: Option<ObjectiveModelSettings>,
}

pub(crate) fn read(path: &Path) -> Result<Option<RunSpec>, String> {
    let file = File::open(path).map_err(|_| "The objective ZIP could not be opened.")?;
    let meta = file.metadata().map_err(|_| "The objective ZIP could not be read.")?;
    if !meta.is_file() || meta.len() > MAX_ZIP_BYTES {
        return Err("Choose a ZIP file of at most 50 MiB.".into());
    }
    let mut archive = zip::ZipArchive::new(file).map_err(|_| "Choose a valid ZIP file.")?;
    if archive.len() > 10_000 {
        return Err("The objective ZIP has too many entries.".into());
    }
    let mut manifest = None;
    let mut markdown_entries = Vec::new();
    for index in 0..archive.len() {
        let entry = archive.by_index_raw(index).map_err(|_| "An objective ZIP entry could not be read.")?;
        let Ok(name) = entry.name() else { continue };
        let markdown = name.eq_ignore_ascii_case("objective.md");
        if !markdown && !name.eq_ignore_ascii_case("objective.json") {
            if name.to_ascii_lowercase().ends_with(".md")
                && entry.is_file() && entry.enclosed_name().is_some() && entry.size() <= MAX_MANIFEST_BYTES
                && markdown_entries.len() < 21
            {
                markdown_entries.push(index);
            }
            continue;
        }
        if manifest.is_some() {
            return Err("Keep exactly one objective.json or objective.md at the root of the ZIP.".into());
        }
        if !entry.is_file() || entry.size() > MAX_MANIFEST_BYTES {
            return Err("The objective manifest must be a regular file of at most 32 KiB.".into());
        }
        drop(entry);
        let content = read_entry(archive.by_index(index).map_err(|_| "The objective manifest could not be read.")?)?;
        let content = content.trim_start_matches('\u{feff}');
        manifest = Some(if markdown { parse_markdown(content)? } else { parse_json(content)? });
    }
    if manifest.is_none() && markdown_entries.len() <= 20 {
        for index in markdown_entries {
            let Ok(entry) = archive.by_index(index) else { continue };
            let Ok(content) = read_entry(entry) else { continue };
            let Some(sections) = manifest_sections(&content)? else { continue };
            if manifest.is_some() {
                return Err("Several Markdown files define an objective. Add one objective.json at the root to choose it.".into());
            }
            manifest = Some(parse_sections(sections)?);
        }
    }
    let Some(manifest) = manifest else { return Ok(None) };
    let spec = RunSpec {
        objective: manifest.objective,
        criteria: manifest.criteria,
        verification_command: manifest.verification_command,
        token_budget: manifest.token_budget,
        model_settings: manifest.model_settings,
        attachment_folder: None,
        existing_thread_id: None,
    };
    spec.validate()?;
    Ok(Some(spec))
}

fn read_entry(entry: impl Read) -> Result<String, String> {
    let mut content = String::new();
    entry.take(MAX_MANIFEST_BYTES + 1).read_to_string(&mut content)
        .map_err(|_| "The objective manifest must be UTF-8 text.")?;
    if content.len() as u64 > MAX_MANIFEST_BYTES {
        return Err("The objective manifest exceeds 32 KiB.".into());
    }
    Ok(content)
}

fn parse_json(content: &str) -> Result<Manifest, String> {
    serde_json::from_str(content).map_err(|error| format!("Invalid objective manifest. {error}"))
}

fn parse_markdown(content: &str) -> Result<Manifest, String> {
    if let Some(sections) = manifest_sections(content)? {
        return parse_sections(sections);
    }
    let fence = "```";
    let mut lines = content.lines();
    if !lines.by_ref().any(|line| line.trim() == "```json") {
        return Err("Use Objective, Acceptance criteria, Verification command and Token budget headings, or a fenced JSON manifest.".into());
    }
    let mut json = String::new();
    loop {
        let line = lines.next().ok_or("Close the JSON code block in objective.md.")?;
        if line.trim() == fence {
            break;
        }
        json.push_str(line);
        json.push('\n');
    }
    if lines.any(|line| line.trim() == "```json") {
        return Err("Use one fenced JSON objective manifest in objective.md.".into());
    }
    parse_json(&json)
}

const SECTIONS: [&str; 7] = [
    "objective", "acceptance criteria", "verification command", "token budget",
    "preferred model", "reasoning effort", "model fallback",
];

fn manifest_sections(content: &str) -> Result<Option<[String; 7]>, String> {
    let mut sections: [String; 7] = Default::default();
    let mut seen = [false; 7];
    let mut current = None;
    let mut duplicate = false;
    let mut fenced = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if !fenced && trimmed.starts_with('#') {
            let heading = trimmed.trim_start_matches('#').trim().trim_end_matches(':');
            current = SECTIONS.iter().position(|name| heading.eq_ignore_ascii_case(name));
            if let Some(index) = current {
                duplicate |= seen[index];
                seen[index] = true;
            }
        } else if let Some(index) = current {
            sections[index].push_str(line);
            sections[index].push('\n');
        }
    }
    if !seen[..4].iter().all(|present| *present) {
        return Ok(None);
    }
    if duplicate {
        return Err("An objective Markdown file repeats a setup heading.".into());
    }
    Ok(Some(sections))
}

fn parse_sections(sections: [String; 7]) -> Result<Manifest, String> {
    let [objective, criteria, command, budget, model, effort, fallback] = sections.map(|value| value.trim().to_owned());
    let verification_command = if command.starts_with('[') {
        serde_json::from_str(&command).map_err(|_| "Use a JSON string array for the verification command.")?
    } else {
        command.lines().map(str::to_owned).collect()
    };
    let token_budget = budget.replace(',', "").parse().map_err(|_| "Enter a whole number under Token budget.")?;
    let fallback = match fallback.as_str() {
        "" | "eligibleAlternative" => ModelFallback::EligibleAlternative,
        "requireSelection" => ModelFallback::RequireSelection,
        _ => return Err("Model fallback must be eligibleAlternative or requireSelection.".into()),
    };
    let model_settings = (!model.is_empty() || !effort.is_empty() || fallback == ModelFallback::RequireSelection)
        .then_some(ObjectiveModelSettings {
            model: (!model.is_empty()).then_some(model),
            reasoning_effort: (!effort.is_empty()).then_some(effort),
            fallback,
        });
    Ok(Manifest { objective, criteria, verification_command, token_budget, model_settings })
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use super::*;

    fn archive(entries: &[(&str, &str)]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("objective-{}.zip", uuid::Uuid::new_v4()));
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        for (name, data) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(data.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        path
    }

    #[test]
    fn reads_markdown_setup_from_handoff_archive() {
        let path = archive(&[
            ("project/README.md", "# Prototype"),
            ("project/Handoff.md", "# Next phase\n## Objective\nVerify phase two\n\
                ## Acceptance criteria\n- A test passes\n## Verification command\n```json\n\
                [\"test.exe\",\"arg with spaces\"]\n```\n## Token budget\n1,000,000,000,000\n\
                ## Preferred model\nproject-model\n## Reasoning effort\nxhigh\n## Model fallback\nrequireSelection"),
        ]);
        let result = read(&path);
        std::fs::remove_file(path).unwrap();
        let spec = result.unwrap().unwrap();
        assert_eq!(spec.objective, "Verify phase two");
        assert_eq!(spec.verification_command, ["test.exe", "arg with spaces"]);
        assert_eq!(spec.token_budget, 1_000_000_000_000);
        assert_eq!(spec.model_settings.unwrap().fallback, ModelFallback::RequireSelection);
        assert!(spec.existing_thread_id.is_none());
    }

    #[test]
    fn rejects_manifest_overrides_and_ambiguous_setup() {
        let path = archive(&[("objective.json",
            r#"{"objective":"Run tests","criteria":"Pass","verificationCommand":["test.exe"],"tokenBudget":1000,"existingThreadId":"another-thread"}"#)]);
        let result = read(&path);
        std::fs::remove_file(path).unwrap();
        assert!(result.unwrap_err().contains("unknown field"));
        let path = archive(&[("objective.json",
            r#"{"objective":"Run tests","criteria":"Pass","verificationCommand":["test.exe"],"tokenBudget":1000}"#),
            ("objective.md", "# Another goal")]);
        let result = read(&path);
        std::fs::remove_file(path).unwrap();
        assert!(result.unwrap_err().contains("exactly one"));
    }

    #[test]
    fn leaves_ordinary_archives_as_attachments() {
        let path = archive(&[("README.md", "# Prototype\n## Objective\nDiscuss tests")]);
        let result = read(&path);
        std::fs::remove_file(path).unwrap();
        assert!(result.unwrap().is_none());
    }
}
