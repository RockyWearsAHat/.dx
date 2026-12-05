//! The project's own conversations and notes as search corpus: what was asked, ruled, measured
//! and decided is found by the same `dx search` that finds documents and code.
//!
//! Claude Code keeps a directory's sessions as JSON lines and its memory notes as Markdown
//! under `~/.claude/projects/<key>`, the key being the directory's path with every character
//! that is not a letter or digit written as `-`. Each user or assistant turn that carries text
//! becomes one block, its id the line it sits on (`L12-L12`, readable with `dx_source
//! lines=`), its text starting with the role and the time. Tool calls and tool results are
//! left out. Nothing leaves the machine: the turns are parsed locally and cached per file in
//! the run cache, and a file that only grew (sessions are append-only) is parsed from where the
//! cache stopped.

use std::fs;
use std::path::{Path, PathBuf};

use doc_core::model::{Block, Document};
use serde::{Deserialize, Serialize};

use crate::workspace::Loaded;

/// Claude Code's folder for `directory`, when one exists.
fn project_dir(directory: &Path) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let canonical = fs::canonicalize(directory).ok()?;
    let key: String = canonical
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let dir = PathBuf::from(home)
        .join(".claude")
        .join("projects")
        .join(key);
    dir.is_dir().then_some(dir)
}

/// One file's turns as far as it has been read.
#[derive(Default, Serialize, Deserialize)]
struct Parsed {
    /// Bytes of the file read so far, and how many lines they held.
    offset: u64,
    lines: usize,
    /// (line, role, time, text) of each turn with text.
    turns: Vec<(usize, String, String, String)>,
}

/// The text a JSON line contributes: its role, time and text, when it is a turn with text.
fn turn(line: &str) -> Option<(String, String, String)> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let role = value.get("type")?.as_str()?;
    if role != "user" && role != "assistant" {
        return None;
    }
    let content = value.get("message")?.get("content")?;
    let text = match content {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter(|part| part.get("type").and_then(|t| t.as_str()) == Some("text"))
            .filter_map(|part| part.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let time = value
        .get("timestamp")
        .and_then(|t| t.as_str())
        .unwrap_or("");
    (!text.trim().is_empty()).then(|| (role.to_string(), time.to_string(), text))
}

/// The turns of one session file, read incrementally through the cache at `cache`.
fn parsed(file: &Path, cache: &Path) -> Parsed {
    let key = doc_core::digest::sha256_hex(file.to_string_lossy().as_bytes());
    let cached_at = cache.join(format!("{key}.json"));
    let length = fs::metadata(file).map_or(0, |m| m.len());
    let mut state: Parsed = fs::read(&cached_at)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .filter(|state: &Parsed| state.offset <= length)
        .unwrap_or_default();
    if state.offset == length {
        return state;
    }
    let Ok(bytes) = fs::read(file) else {
        return state;
    };
    // Only whole lines: a session being written ends mid-line until its next flush.
    let fresh = &bytes[state.offset as usize..];
    let whole = fresh
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |at| at + 1);
    for line in String::from_utf8_lossy(&fresh[..whole]).lines() {
        state.lines += 1;
        if let Some((role, time, text)) = turn(line) {
            state.turns.push((state.lines, role, time, text));
        }
    }
    state.offset += whole as u64;
    // Written aside and renamed into place: two searches answered at once may both bring
    // the same session's cache up to date, and a cache written over by both is torn.
    if fs::create_dir_all(cache).is_ok() {
        if let Ok(json) = serde_json::to_vec(&state) {
            let aside = cached_at.with_extension(format!(
                "json.{}.{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            if fs::write(&aside, json).is_ok() && fs::rename(&aside, &cached_at).is_err() {
                let _ = fs::remove_file(&aside);
            }
        }
    }
    state
}

/// The sessions and memory notes Claude Code keeps for `directory`, as search corpus.
pub fn corpus(directory: &Path) -> Vec<Loaded> {
    let Some(project) = project_dir(directory) else {
        return Vec::new();
    };
    let cache = doc_run::RunOptions::default().cache_root.join("chat");
    let mut sessions: Vec<PathBuf> = Vec::new();
    let mut notes: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(&project).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "jsonl") {
            sessions.push(path);
        } else if path.is_dir() && entry.file_name() == "memory" {
            notes.extend(
                fs::read_dir(&path)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path()),
            );
        } else if path.is_dir() {
            let agents = path.join("subagents");
            sessions.extend(
                fs::read_dir(agents)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path()),
            );
        }
    }
    let mut corpus = Vec::new();
    for note in notes
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
    {
        if let Ok(text) = fs::read_to_string(&note) {
            let relative = note.to_string_lossy().into_owned();
            let document = doc_core::search::source_document(&relative, &text);
            corpus.push(Loaded {
                path: note,
                relative,
                document,
            });
        }
    }
    for session in sessions
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
    {
        let state = parsed(&session, &cache);
        if state.turns.is_empty() {
            continue;
        }
        let relative = session.to_string_lossy().into_owned();
        let blocks = state
            .turns
            .into_iter()
            .map(|(line, role, time, text)| Block {
                id: format!("L{line}-L{line}"),
                kind: "paragraph".to_string(),
                text: format!("{role} {time}\n{text}"),
                ..Block::default()
            })
            .collect();
        let document = Document {
            title: format!(
                "chat {}",
                session.file_stem().unwrap_or_default().to_string_lossy()
            ),
            blocks,
            ..Document::default()
        };
        corpus.push(Loaded {
            path: session,
            relative,
            document,
        });
    }
    corpus
}
