//! Searches past local sessions, digests of sessions kept elsewhere, and plain Markdown notes.
//! Nothing is copied, summarized, or indexed.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::iter;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use memchr::{memchr, memchr_iter, memrchr};
use regex::bytes::{Regex, RegexBuilder};
use serde_json::Value;

use crate::store::{DigestEntry, sorted_jsonl_files};

/// First line of `nota find` output. Earlier searches are not evidence, so it also marks
/// tool output to leave out.
pub const FIND_HEADER: &str = "nota find:";

/// Marker embedded in automated wiki-compiler prompts so `nota digest` skips
/// the compiler's own sessions and never feeds them back into itself.
pub const COMPILE_MARKER: &str = "<!-- nota-compile -->";

const SNIPPET: usize = 240;
const PER_SESSION: usize = 2;
/// Enough of a session's ID to be unique: the whole timestamp of a UUIDv7.
const ID_PREFIX: usize = 13;

pub fn short_id(id: &str) -> &str {
    id.get(..ID_PREFIX).unwrap_or(id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Omp,
    Pi,
    Claude,
    Antigravity,
    /// Plain Markdown notes inside the vault, one line at a time.
    Note,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Format::Omp => "omp",
            Format::Pi => "pi",
            Format::Claude => "claude",
            Format::Antigravity => "antigravity",
            Format::Note => "note",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    You,
    Agent,
    Call,
    Output,
    Note,
}

impl Who {
    pub fn label(self) -> &'static str {
        match self {
            Who::You => "you",
            Who::Agent => "agent",
            Who::Call => "tool call",
            Who::Output => "tool output",
            Who::Note => "note",
        }
    }

    fn is_said(self) -> bool {
        matches!(self, Who::You | Who::Agent | Who::Note)
    }
}

pub struct Message {
    pub at: Option<Timestamp>,
    pub parts: Vec<(Who, String)>,
}

pub struct Hit {
    pub pointer: String,
    pub project: String,
    pub at: Option<Timestamp>,
    pub who: Who,
    pub snippet: String,
}

pub struct Found {
    /// The best hits, at most two from each session or file.
    pub hits: Vec<Hit>,
    pub total: usize,
    pub sessions: usize,
    /// How many of the words each hit has.
    pub words: usize,
}

/// Where past sessions and Markdown notes are kept.
pub struct Places {
    pub home: PathBuf,
    pub vault: PathBuf,
}

pub struct Source {
    pub format: Format,
    pub path: PathBuf,
    /// The session's ID, or the note's path.
    pub id: String,
}

pub struct ExtractedSession {
    pub id: String,
    pub harness: &'static str,
    pub project: String,
    pub total_lines: usize,
    pub last_ts: Option<Timestamp>,
    /// What the user and the agent said, each with its line in the transcript.
    pub turns: Vec<(usize, Who, String)>,
    pub is_compiler_session: bool,
}

fn children(dir: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
}

fn is_jsonl(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "jsonl")
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn vault_notes(dir: &Path, is_root: bool, out: &mut Vec<PathBuf>) {
    for path in children(dir) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        if is_root && matches!(name.as_ref(), "data" | "vocabulary" | "spool" | "notes") {
            continue;
        }
        if path.is_dir() {
            vault_notes(&path, false, out);
        } else if path.extension().is_some_and(|ext| ext == "md") {
            out.push(path);
        }
    }
}

impl Places {
    /// Subagents' own transcripts are left out; what they reported is in their parent's.
    fn sessions(&self) -> Vec<Source> {
        let mut out = Vec::new();
        for (dir, format) in [
            (".omp/agent/sessions", Format::Omp),
            (".pi/agent/sessions", Format::Pi),
        ] {
            for path in
                children(&self.home.join(dir)).flat_map(|dir| children(&dir).collect::<Vec<_>>())
            {
                if is_jsonl(&path) {
                    let name = stem(&path);
                    let id = name.rsplit('_').next().unwrap_or(&name).to_string();
                    out.push(Source { format, path, id });
                }
            }
        }
        for path in children(&self.home.join(".claude/projects"))
            .flat_map(|dir| children(&dir).collect::<Vec<_>>())
        {
            if is_jsonl(&path) {
                out.push(Source {
                    format: Format::Claude,
                    id: stem(&path),
                    path,
                });
            }
        }
        for dir in children(&self.home.join(".gemini/antigravity-cli/brain")) {
            let path = dir.join(".system_generated/logs/transcript.jsonl");
            if path.exists() {
                let id = dir
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                out.push(Source {
                    format: Format::Antigravity,
                    path,
                    id,
                });
            }
        }
        out
    }

    fn notes(&self) -> Vec<Source> {
        let mut notes = Vec::new();
        vault_notes(&self.vault, true, &mut notes);
        notes
            .into_iter()
            .map(|path| Source {
                format: Format::Note,
                id: path.display().to_string(),
                path,
            })
            .collect()
    }

    pub fn session_sources(&self) -> Vec<Source> {
        let mut sources = self.sessions();
        sources.sort_unstable_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));
        sources
    }

    /// Extracts conversational user/assistant turns written strictly after `after_line`
    /// (1-indexed), skipping tool dumps, thinking blocks, `nota find:` echoes, and
    /// compiler self-sessions carrying `COMPILE_MARKER`.
    pub fn extract_session_since(
        &self,
        source: &Source,
        after_line: usize,
    ) -> Result<ExtractedSession> {
        let bytes =
            fs::read(&source.path).with_context(|| format!("reading {}", source.path.display()))?;
        let raw_lines: Vec<&[u8]> = bytes
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .collect();
        let total_lines = raw_lines.len();
        let project = project_of(source.format, &bytes);

        let is_compiler_session = bytes
            .windows(COMPILE_MARKER.len())
            .any(|window| window == COMPILE_MARKER.as_bytes());
        if is_compiler_session || total_lines <= after_line {
            return Ok(ExtractedSession {
                id: source.id.clone(),
                harness: source.format.label(),
                project,
                total_lines,
                last_ts: None,
                turns: Vec::new(),
                is_compiler_session,
            });
        }

        let mut turns = Vec::new();
        let mut last_ts: Option<Timestamp> = None;
        for (index, line) in raw_lines.iter().enumerate().skip(after_line) {
            let Some(msg) = message(source.format, line) else {
                continue;
            };
            if let Some(at) = msg.at {
                last_ts = Some(last_ts.map_or(at, |prev| prev.max(at)));
            }
            for (who, text) in msg.parts {
                if !matches!(who, Who::You | Who::Agent) {
                    continue;
                }
                if text.starts_with(FIND_HEADER) {
                    continue;
                }
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    turns.push((index + 1, who, trimmed.to_string()));
                }
            }
        }

        Ok(ExtractedSession {
            id: source.id.clone(),
            harness: source.format.label(),
            project,
            total_lines,
            last_ts,
            turns,
            is_compiler_session: false,
        })
    }

    fn digest_files(&self) -> Result<Vec<PathBuf>> {
        sorted_jsonl_files(&self.vault.join("data/digest"))
    }

    /// Searches everything except the session asking, whose own words would match.
    pub fn find(&self, words: &[String], asking: Option<&str>, limit: usize) -> Result<Found> {
        let sessions = self.sessions();
        let notes = self.notes();
        let mut sources: Vec<&Source> = sessions
            .iter()
            .filter(|source| asking.is_none_or(|id| source.id != id))
            .chain(&notes)
            .collect();
        // Hits that sort the same stay in this order, so a search is deterministic.
        sources.sort_unstable_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));

        // A session whose whole transcript is here needs no digest.
        let skip: HashSet<&str> = sessions
            .iter()
            .map(|source| source.id.as_str())
            .chain(asking)
            .collect();
        let digests = self
            .digest_files()?
            .iter()
            .map(|path| fs::read(path).with_context(|| format!("reading {}", path.display())))
            .collect::<Result<Vec<_>>>()?;

        let mut hits = Vec::new();
        let mut need = words.len();
        while need > 0 {
            let finder = Finder::new(words, need)?;
            hits = scan(&sources, &finder);
            hits.extend(
                digests
                    .iter()
                    .flat_map(|text| scan_digest(text, &finder, &skip)),
            );
            if !hits.is_empty() {
                break;
            }
            need -= 1;
        }

        // What was said beats what a tool printed; then newest first.
        hits.sort_by(|a, b| b.who.is_said().cmp(&a.who.is_said()).then(b.at.cmp(&a.at)));
        // Forked and resumed sessions repeat entries.
        let mut seen = HashSet::new();
        hits.retain(|hit| seen.insert((hit.at, hit.snippet.clone())));

        let total = hits.len();
        let session = |hit: &Hit| {
            hit.pointer
                .rsplit_once(':')
                .map(|(id, _)| id.to_string())
                .unwrap_or_default()
        };
        let mut shown: HashMap<String, usize> = HashMap::new();
        for hit in &hits {
            shown.entry(session(hit)).or_default();
        }
        let sessions = shown.len();
        hits.retain(|hit| {
            let count = shown.entry(session(hit)).or_default();
            *count += 1;
            *count <= PER_SESSION
        });
        hits.truncate(limit);
        Ok(Found {
            hits,
            total,
            sessions,
            words: need,
        })
    }

    /// The message a pointer names, with `around` messages on each side.
    pub fn open(&self, id: &str, line: usize, around: usize) -> Result<Vec<(usize, Message)>> {
        let mut matching = self.sessions();
        matching.retain(|source| source.id.starts_with(id));
        let source = match matching.as_slice() {
            [source] => source,
            [] => bail!("no session {id} here"),
            _ => bail!(
                "{} sessions start with {id}; use more of the ID",
                matching.len()
            ),
        };
        let text =
            fs::read(&source.path).with_context(|| format!("reading {}", source.path.display()))?;
        let lines: Vec<&[u8]> = text.split(|&b| b == b'\n').collect();
        let at = |index: usize| message(source.format, lines[index]).map(|m| (index + 1, m));

        // A saved item points at the last line written, which may not be a message.
        let here = line.min(lines.len());
        let mut messages: Vec<_> = (0..here).rev().filter_map(at).take(around + 1).collect();
        messages.reverse();
        messages.extend((here..lines.len()).filter_map(at).take(around));
        if messages.is_empty() {
            bail!("nothing was said by line {line} of {id}");
        }
        Ok(messages)
    }

    /// The digested turn a pointer names, with `around` turns on each side from its chunk.
    pub fn open_digest(
        &self,
        id: &str,
        line: usize,
        turn: usize,
        around: usize,
    ) -> Result<Vec<(usize, Message)>> {
        let mut found: Option<DigestEntry> = None;
        for path in self.digest_files()? {
            let text = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let entry = line
                .checked_sub(1)
                .and_then(|index| text.split(|&b| b == b'\n').nth(index))
                .and_then(|line| serde_json::from_slice::<DigestEntry>(line).ok())
                .filter(|entry| entry.session_id.starts_with(id));
            if let Some(entry) = entry
                && found.replace(entry).is_some()
            {
                bail!("more than one digest matches {id}:{line}; use more of the ID");
            }
        }
        let entry = found.with_context(|| format!("no digest of session {id} at line {line}"))?;
        if turn == 0 || turn > entry.turns.len() {
            bail!("{id}:{line} has {} turns", entry.turns.len());
        }
        let first = turn.saturating_sub(around).max(1);
        Ok(entry
            .turns
            .into_iter()
            .enumerate()
            .skip(first - 1)
            .take(turn.saturating_add(around) - first + 1)
            .map(|(index, said)| {
                let message = Message {
                    at: Some(entry.ts),
                    parts: vec![(speaker(&said.who), said.text)],
                };
                (index + 1, message)
            })
            .collect())
    }
}

/// Finds text that has at least `need` of the words, in any order.
struct Finder {
    /// Longest first, because fewer lines have them.
    words: Vec<Regex>,
    need: usize,
    /// Any of the longest words, enough that a line without one lacks too many.
    lead: Regex,
}

impl Finder {
    fn new(words: &[String], need: usize) -> Result<Self> {
        let mut words: Vec<String> = words.iter().map(|word| regex::escape(word)).collect();
        words.sort_by_key(|word| Reverse(word.len()));
        let build = |pattern: &str| {
            RegexBuilder::new(pattern)
                .case_insensitive(true)
                .unicode(false)
                .build()
        };
        Ok(Finder {
            lead: build(&words[..=words.len() - need].join("|"))?,
            words: words
                .iter()
                .map(|word| build(word))
                .collect::<Result<_, _>>()?,
            need,
        })
    }

    fn matches(&self, text: &[u8]) -> bool {
        let mut spare = self.words.len() - self.need;
        for word in &self.words {
            if !word.is_match(text) {
                if spare == 0 {
                    return false;
                }
                spare -= 1;
            }
        }
        true
    }

    fn lines<'a>(&'a self, text: &'a [u8]) -> impl Iterator<Item = (usize, &'a [u8])> {
        let (mut start, mut number) = (0, 0);
        iter::from_fn(move || {
            if start > text.len() {
                return None;
            }
            let found = self.lead.find_at(text, start)?;
            let skipped = &text[start..found.start()];
            number += memchr_iter(b'\n', skipped).count() + 1;
            let from = memrchr(b'\n', skipped).map_or(start, |at| start + at + 1);
            let to = memchr(b'\n', &text[found.end()..]).map_or(text.len(), |at| found.end() + at);
            start = to + 1;
            Some((number, &text[from..to]))
        })
        .filter(|(_, line)| self.matches(line))
    }

    fn places(&self, text: &[u8]) -> Vec<(usize, usize)> {
        let mut places = Vec::new();
        for (index, word) in self.words.iter().enumerate() {
            let mut from = 0;
            while let Some(found) = word.find_at(text, from) {
                places.push((found.start(), index));
                from = found.start() + 1;
            }
        }
        places.sort_unstable();
        places
    }
}

/// Who a digest says was speaking; digests hold nothing but the two sides of a chat.
fn speaker(label: &str) -> Who {
    if label == Who::You.label() {
        Who::You
    } else {
        Who::Agent
    }
}

fn scan_digest(text: &[u8], finder: &Finder, skip: &HashSet<&str>) -> Vec<Hit> {
    let mut hits = Vec::new();
    for (number, line) in finder.lines(text) {
        let Ok(entry) = serde_json::from_slice::<DigestEntry>(line) else {
            continue;
        };
        if skip.contains(entry.session_id.as_str()) {
            continue;
        }
        let topic = if entry.project.is_empty() {
            &entry.harness
        } else {
            &entry.project
        };
        for (index, turn) in entry.turns.iter().enumerate() {
            if finder.matches(turn.text.as_bytes()) {
                hits.push(Hit {
                    pointer: format!("{}:{number}.{}", short_id(&entry.session_id), index + 1),
                    project: format!("{topic}@{}", entry.host),
                    at: Some(entry.ts),
                    who: speaker(&turn.who),
                    snippet: snippet(finder, &turn.text),
                });
            }
        }
    }
    hits
}

fn scan(sources: &[&Source], finder: &Finder) -> Vec<Hit> {
    let next = AtomicUsize::new(0);
    let hits = Mutex::new(Vec::new());
    let workers = thread::available_parallelism().map_or(4, usize::from);
    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(source) = sources.get(index) else {
                        break;
                    };
                    let found = scan_source(source, finder);
                    if !found.is_empty() {
                        hits.lock().unwrap().push((index, found));
                    }
                }
            });
        }
    });
    let mut hits = hits.into_inner().unwrap();
    hits.sort_unstable_by_key(|(index, _)| *index);
    hits.into_iter().flat_map(|(_, found)| found).collect()
}

fn scan_source(source: &Source, finder: &Finder) -> Vec<Hit> {
    let Ok(text) = fs::read(&source.path) else {
        return Vec::new();
    };
    let mut hits = Vec::new();
    let mut project = None;
    for (number, line) in finder.lines(&text) {
        let Some(message) = message(source.format, line) else {
            continue;
        };
        for (who, part) in message.parts {
            if part.starts_with(FIND_HEADER) || !finder.matches(part.as_bytes()) {
                continue;
            }
            let id = match source.format {
                Format::Note => source.id.as_str(),
                _ => short_id(&source.id),
            };
            hits.push(Hit {
                pointer: format!("{id}:{number}"),
                project: project
                    .get_or_insert_with(|| project_of(source.format, &text))
                    .clone(),
                at: message.at.or_else(|| {
                    fs::metadata(&source.path)
                        .ok()?
                        .modified()
                        .ok()?
                        .try_into()
                        .ok()
                }),
                who,
                snippet: snippet(finder, &part),
            });
        }
    }
    hits
}

fn project_of(format: Format, text: &[u8]) -> String {
    const KEY: &[u8] = b"\"cwd\":\"";
    match format {
        Format::Note => "wiki".into(),
        Format::Antigravity => "antigravity".into(),
        Format::Omp | Format::Pi | Format::Claude => text
            .windows(KEY.len())
            .position(|window| window == KEY)
            .map(|at| &text[at + KEY.len()..])
            .and_then(|rest| rest.split(|&b| b == b'"').next())
            .map(|cwd| {
                String::from_utf8_lossy(cwd)
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .to_string()
            })
            .unwrap_or_default(),
    }
}

fn snippet(finder: &Finder, text: &str) -> String {
    let places = finder.places(text.as_bytes());
    let words_from = |index: usize| {
        let end = places[index].0 + SNIPPET * 2 / 3;
        let near = places[index..].iter().take_while(|(at, _)| *at < end);
        near.map(|(_, word)| word).collect::<HashSet<_>>().len()
    };
    let best = (0..places.len().min(500))
        .rev()
        .max_by_key(|&index| words_from(index))
        .map_or(0, |index| places[index].0);
    let start = text.floor_char_boundary(best.saturating_sub(SNIPPET / 3));
    let end = text.ceil_char_boundary((start + SNIPPET).min(text.len()));
    let line = text[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let (before, after) = (
        if start > 0 { "…" } else { "" },
        if end < text.len() { "…" } else { "" },
    );
    format!("{before}{line}{after}")
}

fn message(format: Format, line: &[u8]) -> Option<Message> {
    if format == Format::Note {
        let text = String::from_utf8_lossy(line).trim().to_string();
        return (!text.is_empty()).then(|| Message {
            at: None,
            parts: vec![(Who::Note, text)],
        });
    }
    let entry: Value = serde_json::from_slice(line).ok()?;
    let time = |key: &str| entry[key].as_str().and_then(|text| text.parse().ok());
    let (at, parts) = match format {
        Format::Omp | Format::Pi => {
            let said = &entry["message"];
            let who = match said["role"].as_str()? {
                "user" => Who::You,
                "assistant" => Who::Agent,
                "toolResult" => Who::Output,
                _ => return None,
            };
            (time("timestamp"), blocks(who, &said["content"]))
        }
        Format::Claude => {
            let who = match entry["type"].as_str()? {
                "user" if entry["isMeta"] != true => Who::You,
                "assistant" => Who::Agent,
                _ => return None,
            };
            (time("timestamp"), blocks(who, &entry["message"]["content"]))
        }
        Format::Antigravity => {
            let who = match entry["type"].as_str()? {
                "USER_INPUT" => Who::You,
                "PLANNER_RESPONSE" => Who::Agent,
                "GENERIC" => Who::Output,
                _ => return None,
            };
            let mut parts = blocks(who, &entry["content"]);
            parts.extend(
                entry["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|call| tool_call(call, "args")),
            );
            (time("created_at"), parts)
        }
        Format::Note => unreachable!("handled above"),
    };
    (!parts.is_empty()).then_some(Message { at, parts })
}

fn blocks(who: Who, content: &Value) -> Vec<(Who, String)> {
    if let Some(text) = content.as_str() {
        return vec![(who, text.to_string())];
    }
    let block = |block: &Value| match block["type"].as_str()? {
        "text" => Some((who, block["text"].as_str()?.to_string())),
        "toolCall" => Some(tool_call(block, "arguments")),
        "tool_use" => Some(tool_call(block, "input")),
        "tool_result" => {
            let texts: Vec<_> = blocks(Who::Output, &block["content"])
                .into_iter()
                .map(|(_, text)| text)
                .collect();
            (!texts.is_empty()).then(|| (Who::Output, texts.join("\n")))
        }
        _ => None,
    };
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(block)
        .collect()
}

fn tool_call(call: &Value, arguments: &str) -> (Who, String) {
    fn strings(value: &Value, out: &mut String) {
        match value {
            Value::String(text) => {
                out.push('\n');
                out.push_str(text);
            }
            Value::Array(items) => items.iter().for_each(|item| strings(item, out)),
            Value::Object(fields) => fields.values().for_each(|field| strings(field, out)),
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
    let mut text = call["name"].as_str().unwrap_or_default().to_string();
    strings(&call[arguments], &mut text);
    (Who::Call, text)
}

/// The active harness and model type, such as `omp/deepseek-v4.1-flash`.
/// Falls back to the newest local session transcript when the current process
/// has no live session (for example the periodic `nota render` timer or
/// `omp --no-session`).
pub fn current_generator(places: &Places) -> Option<String> {
    let session_file = env::var_os("PI_SESSION_FILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let active = if session_file.is_some()
        || env::var_os("PI_SESSION_ID").is_some_and(|value| !value.is_empty())
        || env::var_os("OMPCODE").is_some()
    {
        // Pi and omp name their sessions with the same variables.
        let is_pi = match &session_file {
            Some(path) => path.starts_with(places.home.join(".pi")),
            None => env::var_os("PI_CODING_AGENT").is_some(),
        };
        Some(if is_pi { Format::Pi } else { Format::Omp })
    } else if env::var_os("CLAUDECODE").is_some() {
        Some(Format::Claude)
    } else {
        None
    };

    if let Some(harness) = active {
        if let Some(model) = session_file.and_then(|path| session_model(&path, harness)) {
            return Some(format!("{}/{}", harness.label(), model));
        }
        if let Some((_, model)) = newest_session_model(places, Some(harness)) {
            return Some(format!("{}/{}", harness.label(), model));
        }
    }
    let (harness, model) = newest_session_model(places, None)?;
    Some(format!("{}/{}", harness.label(), model))
}

fn newest_session_model(places: &Places, only: Option<Format>) -> Option<(Format, String)> {
    let mut sources: Vec<(SystemTime, Source)> = places
        .sessions()
        .into_iter()
        .filter(|source| only.is_none_or(|format| source.format == format))
        .filter_map(|source| {
            let modified = fs::metadata(&source.path).ok()?.modified().ok()?;
            Some((modified, source))
        })
        .collect();
    sources.sort_by_key(|(modified, _)| Reverse(*modified));
    for (_, source) in sources {
        if let Some(model) = session_model(&source.path, source.format) {
            return Some((source.format, model));
        }
    }
    None
}

fn session_model(path: &Path, format: Format) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut changed = None;
    let mut assistant = None;
    for line in text.lines() {
        match format {
            Format::Omp | Format::Pi => {
                let key = if format == Format::Pi {
                    "modelId"
                } else {
                    "model"
                };
                if line.contains("model_change") {
                    if let Ok(value) = serde_json::from_str::<Value>(line)
                        && value["type"] == "model_change"
                        && let Some(model) = value[key].as_str().and_then(model_type)
                    {
                        changed = Some(model);
                    }
                } else if changed.is_none()
                    && line.contains("assistant")
                    && let Ok(value) = serde_json::from_str::<Value>(line)
                    && value["message"]["role"] == "assistant"
                    && let Some(model) = value["message"]["model"].as_str().and_then(model_type)
                {
                    assistant = Some(model);
                }
            }
            Format::Claude => {
                if assistant.is_none()
                    && line.contains("assistant")
                    && let Ok(value) = serde_json::from_str::<Value>(line)
                    && value["message"]["role"] == "assistant"
                    && let Some(model) = value["message"]["model"].as_str().and_then(model_type)
                {
                    assistant = Some(model);
                }
            }
            Format::Antigravity => {
                if line.contains("PLANNER_RESPONSE")
                    && let Ok(value) = serde_json::from_str::<Value>(line)
                    && let Some(model) = value["model"].as_str().and_then(model_type)
                {
                    assistant = Some(model);
                }
            }
            Format::Note => {}
        }
    }
    changed.or(assistant)
}

fn model_type(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let model = raw.rsplit('/').next().unwrap_or(raw).trim();
    (!model.is_empty()).then(|| model.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(name: &str, sessions: &[(&str, &str)]) -> Places {
        let home = std::env::temp_dir().join(format!("nota-record-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        for (path, text) in sessions {
            let path = home.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        Places {
            vault: home.join("wiki"),
            home,
        }
    }

    fn words(text: &str) -> Vec<String> {
        text.split(' ').map(String::from).collect()
    }

    const OMP: &str = ".omp/agent/sessions/-src-pinax/2026-12-22T02-13-04-480Z_01a29b86-1160-77ad-af85-42108798920e.jsonl";
    const OMP_TEXT: &str = r#"{"type":"session","id":"01a29b86-1160","cwd":"/Users/x/src/pinax"}
{"type":"message","timestamp":"2026-12-22T02:20:00Z","message":{"role":"user","content":[{"type":"text","text":"Keep the siglum on the holder"}]}}
{"type":"message","timestamp":"2026-12-22T02:21:00Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"siglum holder secret"},{"type":"toolCall","name":"bash","arguments":{"command":"rg siglum"}}]}}
{"type":"message","timestamp":"2026-12-22T02:22:00Z","message":{"role":"toolResult","content":[{"type":"text","text":"siglum: Option<String> // holder"}]}}
{"type":"message","timestamp":"2026-12-22T02:23:00Z","message":{"role":"toolResult","content":[{"type":"text","text":"nota find: siglum holder"}]}}
"#;

    #[test]
    fn what_was_said_comes_before_tool_output_and_thinking_stays_private() {
        let found = places("said", &[(OMP, OMP_TEXT)])
            .find(&words("SIGLUM holder"), None, 10)
            .unwrap();
        let hits: Vec<_> = found
            .hits
            .iter()
            .map(|hit| (hit.pointer.as_str(), hit.who, hit.project.as_str()))
            .collect();
        assert_eq!(
            hits,
            [
                ("01a29b86-1160:2", Who::You, "pinax"),
                ("01a29b86-1160:4", Who::Output, "pinax")
            ]
        );
    }

    #[test]
    fn claude_antigravity_and_notes_are_searched_while_data_is_skipped() {
        let claude = r#"{"type":"user","cwd":"/x/clio","timestamp":"2026-12-20T00:00:00Z","message":{"content":"zebra one"}}
{"type":"user","timestamp":"2026-12-20T00:00:01Z","message":{"content":[{"type":"tool_result","content":[{"type":"text","text":"zebra two"}]}]}}"#;
        let agy = r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-19T00:00:00Z","tool_calls":[{"name":"run","args":{"CommandLine":"zebra three"}}]}"#;
        let found = places(
            "others",
            &[
                (
                    ".claude/projects/-x/7c42cbd8-2338-438b-a803-dfa58cf80ffb.jsonl",
                    claude,
                ),
                (
                    ".gemini/antigravity-cli/brain/92c95616-0e68-445b-ba4c-f41714e8f392/.system_generated/logs/transcript.jsonl",
                    agy,
                ),
                ("wiki/daily/2026-12-19.md", "# 2026-12-19\n\nA zebra note"),
                ("wiki/notes/a.md", "# A\n\nzebra indexed separately"),
                ("wiki/data/ignore.md", "zebra data"),
                ("wiki/.obsidian/ignore.md", "zebra hidden"),
            ],
        )
        .find(&words("zebra"), None, 10)
        .unwrap();
        let mut who: Vec<_> = found.hits.iter().map(|hit| hit.who.label()).collect();
        who.sort_unstable();
        assert_eq!(who, ["note", "tool call", "tool output", "you"]);
    }

    #[test]
    fn a_snippet_can_cut_anywhere_in_greek() {
        let text = "ὑπόμνημα ".repeat(60) + "zebra" + &" ὑπόμνημα".repeat(60);
        let cut = snippet(&Finder::new(&words("zebra"), 1).unwrap(), &text);
        assert!(cut.contains("zebra") && cut.starts_with('…') && cut.ends_with('…'));
    }
}
