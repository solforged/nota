//! Append-only JSONL logs for names, saved items, flash cards, and FSRS review events.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use jiff::{Timestamp, civil::Date};
use serde::{Deserialize, Serialize};

use crate::fsrs::ReviewEvent;

pub const LINE_MAX: usize = 200;
pub const QUOTE_MAX: usize = 500;
pub const DECK_MAX: usize = 64;
pub const CARD_MAX: usize = 2000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub ts: Timestamp,
    pub host: String,
    pub by: By,
    #[serde(flatten)]
    pub body: Body,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum By {
    You,
    Agent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum KindKey {
    Name,
    Save,
    Card,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Body {
    Name(Name),
    Save(Save),
    Card(Card),
}

impl Body {
    fn kind_key(&self) -> KindKey {
        match self {
            Body::Name(_) => KindKey::Name,
            Body::Save(_) => KindKey::Save,
            Body::Card(_) => KindKey::Card,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Name {
    pub is: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub see: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gone: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Save {
    pub what: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    pub state: State,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Open,
    Later { until: Date },
    Done,
    Dropped,
}

impl State {
    pub fn is_waiting(&self, today: Date) -> bool {
        match self {
            State::Open => true,
            State::Later { until } => *until <= today,
            State::Done | State::Dropped => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    pub prompt: String,
    pub answer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deck: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub suspended: bool,
}

/// Text normalized to a single line and bounded in UTF-8 bytes.
pub fn one_line(field: &str, text: &str, max: usize) -> Result<String> {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        bail!("{field} is empty");
    }
    if line.len() > max {
        bail!(
            "{field} is {} bytes; the limit is {max}. Shorten it.",
            line.len()
        );
    }
    Ok(line)
}

/// Card text preserving internal newlines, trimmed and bounded in UTF-8 bytes.
pub fn multiline(field: &str, text: &str, max: usize) -> Result<String> {
    let normalized = text.replace("\r\n", "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        bail!("{field} is empty");
    }
    if trimmed.len() > max {
        bail!(
            "{field} is {} bytes; the limit is {max}. Shorten it.",
            trimmed.len()
        );
    }
    Ok(trimmed.to_string())
}

pub struct Store {
    dir: PathBuf,
    host: String,
}

/// The latest version of every entry, oldest first.
#[derive(Default)]
pub struct Entries(Vec<Entry>);

impl Entries {
    pub fn names(&self) -> impl Iterator<Item = (&Entry, &Name)> {
        self.0.iter().filter_map(|e| match &e.body {
            Body::Name(name) if !name.gone => Some((e, name)),
            _ => None,
        })
    }

    pub fn saves(&self) -> impl Iterator<Item = (&Entry, &Save)> {
        self.0.iter().filter_map(|e| match &e.body {
            Body::Save(save) => Some((e, save)),
            _ => None,
        })
    }

    pub fn cards(&self) -> impl Iterator<Item = (&Entry, &Card)> {
        self.0.iter().filter_map(|e| match &e.body {
            Body::Card(card) => Some((e, card)),
            _ => None,
        })
    }

    pub fn active_cards(&self) -> impl Iterator<Item = (&Entry, &Card)> {
        self.cards().filter(|(_, card)| !card.suspended)
    }

    /// Saved items waiting on this day, oldest first.
    pub fn waiting(&self, today: Date) -> Vec<(&Entry, &Save)> {
        self.saves()
            .filter(|(_, save)| save.state.is_waiting(today))
            .collect()
    }

    /// Finds an active name by any of its spellings.
    pub fn name(&self, spelling: &str) -> Option<(&Entry, &Name)> {
        self.names().find(|(entry, name)| {
            std::iter::once(&entry.id)
                .chain(&name.also)
                .any(|known| known.eq_ignore_ascii_case(spelling))
        })
    }

    pub fn save(&self, id: &str) -> Option<(&Entry, &Save)> {
        self.saves().find(|(e, _)| e.id == id)
    }

    pub fn card(&self, id: &str) -> Option<(&Entry, &Card)> {
        self.cards().find(|(e, _)| e.id == id)
    }
}

fn sorted_jsonl_files(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for file in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = file?.path();
        if path.extension().is_some_and(|ext| ext == "jsonl") {
            paths.push(path);
        }
    }
    paths.sort_unstable();
    Ok(paths)
}

fn append_line(dir: &Path, host: &str, ts: Timestamp, json: &str) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(format!("{host}-{}.jsonl", ts.strftime("%Y-%m")));
    let line = format!("{json}\n");
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    file.write_all(line.as_bytes())
        .with_context(|| format!("writing {}", path.display()))
}

impl Store {
    pub fn new(dir: PathBuf, host: String) -> Self {
        Store { dir, host }
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn load(&self) -> Result<Entries> {
        let log = self.dir.join("log");
        let mut latest: HashMap<(KindKey, String), Entry> = HashMap::new();
        for path in sorted_jsonl_files(&log)? {
            let text =
                fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            for (index, line) in text
                .lines()
                .enumerate()
                .filter(|(_, line)| !line.is_empty())
            {
                // One damaged line, such as a half-copied one, must not hide the others.
                let entry: Entry = match serde_json::from_str(line) {
                    Ok(entry) => entry,
                    Err(err) => {
                        eprintln!("nota: skipped {}:{}: {err}", path.display(), index + 1);
                        continue;
                    }
                };
                let key = (entry.body.kind_key(), entry.id.clone());
                let is_newer = latest
                    .get(&key)
                    .is_none_or(|old| (old.ts, &old.host) <= (entry.ts, &entry.host));
                if is_newer {
                    latest.insert(key, entry);
                }
            }
        }
        let mut entries: Vec<Entry> = latest.into_values().collect();
        entries.sort_by(|a, b| (a.ts, &a.id).cmp(&(b.ts, &b.id)));
        Ok(Entries(entries))
    }

    /// Adds one line to this host's monthly entity log.
    pub fn append(&self, id: String, by: By, body: Body) -> Result<()> {
        let ts = Timestamp::now();
        let entry = Entry {
            id,
            ts,
            host: self.host.clone(),
            by,
            body,
        };
        let json = serde_json::to_string(&entry)?;
        append_line(&self.dir.join("log"), &self.host, ts, &json)
    }

    pub fn load_reviews(&self) -> Result<Vec<ReviewEvent>> {
        let reviews_dir = self.dir.join("reviews");
        let mut events = Vec::new();
        for path in sorted_jsonl_files(&reviews_dir)? {
            let text =
                fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            for (index, line) in text
                .lines()
                .enumerate()
                .filter(|(_, line)| !line.is_empty())
            {
                match serde_json::from_str::<ReviewEvent>(line) {
                    Ok(event) => events.push(event),
                    Err(err) => {
                        eprintln!("nota: skipped {}:{}: {err}", path.display(), index + 1);
                    }
                }
            }
        }
        Ok(events)
    }

    /// Adds one line to this host's monthly FSRS review log.
    pub fn append_review(&self, event: &ReviewEvent) -> Result<()> {
        let json = serde_json::to_string(event)?;
        append_line(&self.dir.join("reviews"), &self.host, event.ts(), &json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsrs::Rating;

    fn store_with(name: &str, files: &[(&str, &str)]) -> Store {
        let dir = std::env::temp_dir().join(format!("nota-store-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("log")).unwrap();
        for (file, text) in files {
            fs::write(dir.join("log").join(file), text).unwrap();
        }
        Store::new(dir, "hyperion".into())
    }

    #[test]
    fn the_latest_line_wins_across_machines_and_ties_go_to_the_later_host() {
        let line = |ts: &str, host: &str, is: &str| {
            format!(
                r#"{{"id":"Tern","ts":"{ts}","host":"{host}","by":"agent","kind":"name","is":"{is}"}}"#
            ) + "\n"
        };
        let newer = line("2026-12-22T05:00:01Z", "aster", "newer");
        let tied = line("2026-12-22T05:00:01Z", "sigil", "tied, later host");
        let older = line("2026-12-22T05:00:00Z", "zeta", "older");
        let store = store_with(
            "latest",
            &[("a.jsonl", &(tied + &older)), ("b.jsonl", &newer)],
        );
        assert_eq!(
            store.load().unwrap().name("tern").unwrap().1.is,
            "tied, later host"
        );
    }

    #[test]
    fn a_damaged_line_does_not_hide_the_rest() {
        let good = r#"{"id":"s-0001","ts":"2026-12-22T05:01:00Z","host":"h","by":"you","kind":"save","what":"obshchina","state":{"later":{"until":"2027-01-04"}}}"#;
        let store = store_with(
            "damaged",
            &[("a.jsonl", &format!("{{\"id\":\"s-\n{good}\n"))],
        );
        let entries = store.load().unwrap();
        let (_, save) = entries.save("s-0001").unwrap();
        assert!(!save.state.is_waiting("2027-01-03".parse().unwrap()));
        assert!(save.state.is_waiting("2027-01-04".parse().unwrap()));
    }

    #[test]
    fn cards_and_reviews_round_trip() {
        let store = store_with("cards", &[]);
        let card = Card {
            prompt: "What is FSRS?".into(),
            answer: "Free Spaced Repetition Scheduler".into(),
            deck: Some("memory".into()),
            notes: Some("Uses stability and difficulty.".into()),
            from: None,
            suspended: false,
        };
        store
            .append("c-7k2m".into(), By::You, Body::Card(card.clone()))
            .unwrap();
        assert_eq!(store.load().unwrap().card("c-7k2m").unwrap().1, &card);

        let event = ReviewEvent::Review {
            card_id: "c-7k2m".into(),
            ts: Timestamp::now(),
            rating: Rating::Good,
            elapsed_ms: Some(1500),
            host: "hyperion".into(),
        };
        store.append_review(&event).unwrap();
        assert_eq!(store.load_reviews().unwrap(), vec![event]);
    }
}
