use std::collections::HashSet;
use std::io::{BufRead, BufReader, Cursor, Read};

use serde::de::{DeserializeSeed, Error, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::project_catalog::{self, HISTORY_BYTES};
use super::recovery_batch::{project_key, ProjectGroup};

const CHUNK_BYTES: usize = 24_000;
const MAX_CHUNKS: usize = 32;

pub(super) fn rollout_project(value: &Value) -> Option<String> {
    if value["type"] != "session_meta" {
        return None;
    }
    let payload = &value["payload"];
    let name = payload
        .pointer("/git/repository_url")
        .and_then(Value::as_str)
        .and_then(|url| url.rsplit(['/', ':']).next())
        .map(|part| part.trim_end_matches(".git"))
        .filter(|part| !part.is_empty())
        .or_else(|| payload["cwd"].as_str())?;
    let key = project_key(name);
    (!key.is_empty()).then_some(key)
}

#[derive(Default)]
struct History {
    chunks: Vec<String>,
    seen: HashSet<[u8; 32]>,
}

impl History {
    fn add(&mut self, role: &str, message: &str) -> Result<(), String> {
        if message.trim().is_empty()
            || !self
                .seen
                .insert(Sha256::digest(format!("{role}\0{message}")).into())
        {
            return Ok(());
        }
        let mut private_key = false;
        let cleaned = message
            .lines()
            .map(|line| {
                let lower = line.to_ascii_lowercase();
                if lower.contains("-----begin") && lower.contains("private key") {
                    private_key = true;
                }
                let redact = private_key
                    || lower.contains("authorization: bearer ")
                    || lower.contains("sk-proj-")
                    || lower.contains("ghp_")
                    || lower.contains("github_pat_");
                if lower.contains("-----end") && lower.contains("private key") {
                    private_key = false;
                }
                if redact {
                    "[credential material omitted]"
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let record = format!("\n{role}\n{cleaned}\n");
        let mut input = record.as_str();
        while !input.is_empty() {
            if self
                .chunks
                .last()
                .is_none_or(|chunk| chunk.len() > CHUNK_BYTES - 1024)
            {
                if self.chunks.len() >= MAX_CHUNKS {
                    return Err("The related conversation history is too large for one recovery pass. Review the project in smaller exports.".into());
                }
                self.chunks.push(String::new());
            }
            let chunk = self
                .chunks
                .last_mut()
                .expect("a history chunk is allocated");
            let mut end = (CHUNK_BYTES - chunk.len()).min(input.len());
            while !input.is_char_boundary(end) {
                end -= 1;
            }
            chunk.push_str(&input[..end]);
            input = &input[end..];
        }
        Ok(())
    }

    fn codex_record(&mut self, value: &Value) -> Result<(), String> {
        let item = value.get("payload").unwrap_or(value);
        if let Some(role @ ("user" | "assistant")) = item["role"].as_str() {
            if let Some(text) = item["content"].as_str() {
                self.add(role, text)?;
            }
            for content in item["content"].as_array().into_iter().flatten() {
                if let Some(text) = content["text"].as_str() {
                    self.add(role, text)?;
                }
            }
        } else if let Some(code) = item["exit_code"].as_i64().filter(|code| *code != 0) {
            self.add("recorded tool failure", &format!("Exit code {code}"))?;
        } else if item["type"] == "error" {
            if let Some(message) = item["message"].as_str() {
                self.add("recorded error", message)?;
            }
        }
        Ok(())
    }

    fn exported_chat(&mut self, value: &Value, project: &str, scoped: bool) -> Result<(), String> {
        let Some(mapping) = value["mapping"].as_object() else {
            return if scoped {
                self.codex_record(value)
            } else {
                Ok(())
            };
        };
        let title = value["title"].as_str().unwrap_or_default();
        let title_project = title
            .split([':', '—', '|'])
            .next()
            .unwrap_or_default()
            .trim();
        if !scoped && project_key(title_project) != project {
            return Ok(());
        }
        let mut entries = Vec::new();
        let mut node = value["current_node"].as_str();
        while let Some(id) = node {
            if entries.len() >= mapping.len() {
                return Err("The conversation export contains a parent cycle.".into());
            }
            let Some(entry) = mapping.get(id) else {
                break;
            };
            entries.push(&entry["message"]);
            node = entry["parent"].as_str();
        }
        let updated = value["update_time"]
            .as_f64()
            .and_then(|time| chrono::DateTime::from_timestamp(time as i64, 0));
        if let Some(updated) = updated {
            self.add(
                "conversation title",
                &format!("{title} · Updated {}", updated.to_rfc3339()),
            )?;
        } else {
            self.add("conversation title", title)?;
        }
        for message in entries.into_iter().rev() {
            if let Some(role @ ("user" | "assistant")) = message["author"]["role"].as_str() {
                for part in message["content"]["parts"].as_array().into_iter().flatten() {
                    if let Some(text) = part.as_str() {
                        self.add(role, text)?;
                    }
                }
            }
        }
        Ok(())
    }
}

struct Export<'a> {
    history: &'a mut History,
    project: &'a str,
}

impl<'de> DeserializeSeed<'de> for Export<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Export<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a list of exported conversations")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut entries: A) -> Result<(), A::Error> {
        while let Some(conversation) = entries.next_element::<Value>()? {
            self.history
                .exported_chat(&conversation, self.project, false)
                .map_err(A::Error::custom)?;
        }
        Ok(())
    }
}

fn read_history(
    history: &mut History,
    project: &str,
    title: &str,
    reader: impl Read,
) -> Result<(), String> {
    let scoped = project_key(title) == project;
    let mut reader = BufReader::new(reader.take(HISTORY_BYTES + 1));
    if title.ends_with(".jsonl") {
        let mut line = Vec::new();
        let mut related = scoped;
        while reader
            .read_until(b'\n', &mut line)
            .map_err(|_| "Cannot read the Codex transcript.")?
            > 0
        {
            if let Ok(value) = serde_json::from_slice::<Value>(&line) {
                if let Some(key) = rollout_project(&value) {
                    related = key == project;
                    if related {
                        if let Some(time) = value["timestamp"].as_str() {
                            history.add("Codex session time", time)?;
                        }
                    }
                } else if related {
                    history.codex_record(&value)?;
                }
            }
            line.clear();
        }
    } else if title.ends_with(".json") || title.ends_with(".zip") {
        loop {
            let slice = reader
                .fill_buf()
                .map_err(|_| "Cannot read the conversation export.")?;
            let space = slice
                .iter()
                .take_while(|byte| byte.is_ascii_whitespace())
                .count();
            let first = slice.get(space).copied();
            let empty = slice.is_empty();
            reader.consume(space);
            if let Some(first) = first {
                let mut parser = serde_json::Deserializer::from_reader(reader);
                if first == b'[' {
                    Export { history, project }
                        .deserialize(&mut parser)
                        .map_err(|error| error.to_string())?;
                } else {
                    let value = Value::deserialize(&mut parser)
                        .map_err(|_| "Invalid conversation JSON object.")?;
                    history.exported_chat(&value, project, scoped)?;
                }
                return parser
                    .end()
                    .map_err(|_| "Incomplete conversation export.".into());
            }
            if empty {
                break;
            }
        }
    } else if scoped {
        let mut line = String::new();
        while reader
            .read_line(&mut line)
            .map_err(|_| "The transcript must contain valid UTF-8.")?
            > 0
        {
            history.add("transcript", line.trim_end())?;
            line.clear();
        }
    }
    Ok(())
}

fn add_bytes(
    history: &mut History,
    project: &str,
    title: &str,
    bytes: Vec<u8>,
) -> Result<(), String> {
    let title = title.to_lowercase();
    if !title.ends_with(".zip") {
        return read_history(history, project, &title, Cursor::new(bytes));
    }
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| "Invalid conversation ZIP.")?;
    if archive.len() > 25_000 {
        return Err("The conversation ZIP contains too many entries.".into());
    }
    let mut manifest = None;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|_| "Cannot inspect the conversation ZIP.")?;
        if entry.is_file()
            && entry.enclosed_name().is_some_and(|path| {
                project_catalog::archive_path(&path)
                    && path
                        .file_name()
                        .is_some_and(|name| name == "conversations.json")
            })
            && manifest.replace(index).is_some()
        {
            return Err("The conversation ZIP contains multiple manifests.".into());
        }
    }
    let entry = archive
        .by_index(manifest.ok_or("The ZIP needs a conversations.json manifest.")?)
        .map_err(|_| "Cannot open the conversation manifest.")?;
    if entry.size() > HISTORY_BYTES {
        return Err("The conversation ZIP manifest exceeds the 64 MiB limit.".into());
    }
    read_history(history, project, &title, entry)
}

pub(crate) async fn collect(group: &ProjectGroup) -> Result<Vec<String>, String> {
    if group.histories.len() > 24 {
        return Err("Review the project with up to 24 relevant conversation backups.".into());
    }
    let mut history = History::default();
    for item in &group.histories {
        let bytes = project_catalog::retrieve(&item.source, &item.asset, HISTORY_BYTES).await?;
        let project = group.id.clone();
        let title = item.asset.name.clone();
        history = tokio::task::spawn_blocking(move || {
            add_bytes(&mut history, &project, &title, bytes)?;
            Ok::<_, String>(history)
        })
        .await
        .map_err(|_| "Conversation parsing stopped.")??;
    }
    Ok(history.chunks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_complete_related_branches_and_excludes_other_chats_and_tools() {
        let mut history = History::default();
        let export = br#"[
            {"title":"Unrelated","current_node":"0","mapping":{"0":{"message":{"author":{"role":"user"},"content":{"parts":["unrelated private text"]}}}}},
            {"title":"Atlas: continue","current_node":"1","mapping":{
                "0":{"message":{"author":{"role":"user"},"content":{"parts":["We should finish the editor"]}}},
                "alt":{"parent":"0","message":{"author":{"role":"user"},"content":{"parts":["abandoned branch"]}}},
                "1":{"parent":"0","message":{"author":{"role":"assistant"},"content":{"parts":["The search field is still broken."]}}}
            }}
        ]"#;
        add_bytes(&mut history, "atlas", "conversations.json", export.to_vec()).unwrap();
        let text = history.chunks.join("");
        assert!(
            text.contains("finish the editor") && text.contains("search field is still broken")
        );
        assert!(!text.contains("unrelated private") && !text.contains("abandoned branch"));
    }

    #[test]
    fn routes_a_standard_codex_rollout_by_its_recorded_working_directory() {
        let body = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"cwd\":\"C:/projects/atlas\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"role\":\"user\",\"content\":[{\"text\":\"Finish the import dialog.\"}]}}\n",
        );
        let mut history = History::default();
        let name = "rollout-2026-12-15.jsonl";
        add_bytes(
            &mut history,
            "another-project",
            name,
            body.as_bytes().to_vec(),
        )
        .unwrap();
        assert!(history.chunks.is_empty());
        add_bytes(&mut history, "atlas", name, body.as_bytes().to_vec()).unwrap();
        assert!(history
            .chunks
            .join("")
            .contains("Finish the import dialog."));
    }

    #[test]
    fn bounds_chunks_without_splitting_unicode_and_filters_known_credentials() {
        let mut history = History::default();
        let value = "é".repeat(CHUNK_BYTES);
        history.add("user", &value).unwrap();
        history.add("user", &value).unwrap();
        history
            .add(
                "user",
                "-----BEGIN PRIVATE KEY-----\nnever include this\n-----END PRIVATE KEY-----",
            )
            .unwrap();
        assert!(history
            .chunks
            .iter()
            .all(|chunk| chunk.len() <= CHUNK_BYTES));
        let text = history.chunks.join("");
        assert_eq!(text.matches('é').count(), CHUNK_BYTES);
        assert!(!text.contains("never include this"));
    }
}
