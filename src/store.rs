//! Append-only JSONL logs for names, saved items, flash cards, activity logs,
//! FSRS review events, scrubbed session digests, and compiler status.

use std::collections::{BTreeMap, HashMap};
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
pub const TAG_MAX: usize = 64;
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
    Log,
    Fact,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Body {
    Name(Name),
    Save(Save),
    Card(Card),
    Log(Log),
    Fact(Fact),
}

impl Body {
    fn kind_key(&self) -> KindKey {
        match self {
            Body::Name(_) => KindKey::Name,
            Body::Save(_) => KindKey::Save,
            Body::Card(_) => KindKey::Card,
            Body::Log(_) => KindKey::Log,
            Body::Fact(_) => KindKey::Fact,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Log {
    pub what: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub see: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<Date>,
}

/// Something an agent learned about the user, active until it is reviewed into `user.md` or retired.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fact {
    pub what: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gone: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestTurn {
    pub who: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestEntry {
    pub session_id: String,
    pub harness: String,
    pub host: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project: String,
    pub ts: Timestamp,
    pub up_to_line: usize,
    pub turns: Vec<DigestTurn>,
}

impl DigestEntry {
    pub fn watermark_key(&self) -> String {
        format!("{}:{}", self.host, self.session_id)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompilerStatus {
    pub host: String,
    pub last_run_at: Option<Timestamp>,
    pub last_ok_at: Option<Timestamp>,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub draft_count: usize,
    #[serde(default)]
    pub stale_count: usize,
    #[serde(default)]
    pub changed_since_verified: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_log_ts: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub compiled_digests: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompileManifest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_log_ts: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub digests: BTreeMap<String, usize>,
    #[serde(default)]
    pub log_count: usize,
    #[serde(default)]
    pub digest_count: usize,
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

pub fn atomic_write(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, content).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("renaming {} to {}", tmp.display(), path.display()))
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

    pub fn logs(&self) -> impl Iterator<Item = (&Entry, &Log)> {
        self.0.iter().filter_map(|e| match &e.body {
            Body::Log(log) => Some((e, log)),
            _ => None,
        })
    }

    pub fn facts(&self) -> impl Iterator<Item = (&Entry, &Fact)> {
        self.0.iter().filter_map(|e| match &e.body {
            Body::Fact(fact) => Some((e, fact)),
            _ => None,
        })
    }

    pub fn active_facts(&self) -> impl Iterator<Item = (&Entry, &Fact)> {
        self.facts().filter(|(_, fact)| !fact.gone)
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

    pub fn log(&self, id: &str) -> Option<(&Entry, &Log)> {
        self.logs().find(|(e, _)| e.id == id)
    }

    pub fn fact(&self, id: &str) -> Option<(&Entry, &Fact)> {
        self.facts().find(|(e, _)| e.id == id)
    }
}

pub fn sorted_jsonl_files(dir: &Path) -> Result<Vec<PathBuf>> {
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

/// Parses trailing `YYYY-MM` from `<host>-YYYY-MM.jsonl`.
fn parse_file_month(path: &Path) -> Option<(i16, i8)> {
    let stem = path.file_stem()?.to_str()?;
    let (prefix, month_str) = stem.rsplit_once('-')?;
    let (_, year_str) = prefix.rsplit_once('-')?;
    let year: i16 = year_str.parse().ok()?;
    let month: i8 = month_str.parse().ok()?;
    if !(1..=12).contains(&month) {
        return None;
    }
    Some((year, month))
}

fn month_end_date(year: i16, month: i8) -> Option<Date> {
    let first = Date::new(year, month, 1).ok()?;
    Some(first.last_of_month())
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

    pub fn load_digests(&self) -> Result<Vec<DigestEntry>> {
        let digest_dir = self.dir.join("digest");
        let mut entries = Vec::new();
        for path in sorted_jsonl_files(&digest_dir)? {
            let text =
                fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            for (index, line) in text
                .lines()
                .enumerate()
                .filter(|(_, line)| !line.is_empty())
            {
                match serde_json::from_str::<DigestEntry>(line) {
                    Ok(entry) => entries.push(entry),
                    Err(err) => {
                        eprintln!("nota: skipped {}:{}: {err}", path.display(), index + 1);
                    }
                }
            }
        }
        entries.sort_by(|a, b| {
            (a.ts, &a.host, &a.session_id, a.up_to_line).cmp(&(
                b.ts,
                &b.host,
                &b.session_id,
                b.up_to_line,
            ))
        });
        Ok(entries)
    }

    /// Appends a scrubbed session digest chunk to this host's active monthly file.
    /// Partitioning by `now` prevents reopening an older closed month that was pruned.
    pub fn append_digest(&self, entry: &DigestEntry, now: Timestamp) -> Result<()> {
        let json = serde_json::to_string(entry)?;
        append_line(&self.dir.join("digest"), &self.host, now, &json)
    }

    pub fn compiler_status_path(&self) -> PathBuf {
        self.dir.join("state").join("compiler-status.json")
    }

    pub fn load_compiler_status(&self) -> Result<Option<CompilerStatus>> {
        let path = self.compiler_status_path();
        if !path.exists() {
            return Ok(None);
        }
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let status =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        Ok(Some(status))
    }

    pub fn save_compiler_status(&self, status: &CompilerStatus) -> Result<()> {
        let mut json = serde_json::to_string_pretty(status)?;
        json.push('\n');
        atomic_write(&self.compiler_status_path(), json.as_bytes())
    }

    /// Removes closed past-month digest files older than `retention_days` once every
    /// entry inside the file has been watermarked in `status.compiled_digests`.
    pub fn prune_compiled_digests(
        &self,
        status: &CompilerStatus,
        today: Date,
        retention_days: i64,
    ) -> Result<Vec<PathBuf>> {
        let digest_dir = self.dir.join("digest");
        let mut removed = Vec::new();
        for path in sorted_jsonl_files(&digest_dir)? {
            let Some((year, month)) = parse_file_month(&path) else {
                continue;
            };
            // Never touch the current (or future) month while hosts may still append to it.
            if (year, month) >= (today.year(), today.month()) {
                continue;
            }
            let Some(end) = month_end_date(year, month) else {
                continue;
            };
            let age_days = i64::from(end.until(today).map(|s| s.get_days()).unwrap_or(0));
            if age_days < retention_days {
                continue;
            }
            let text =
                fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            let mut all_compiled = true;
            for line in text.lines().filter(|line| !line.is_empty()) {
                let Ok(entry) = serde_json::from_str::<DigestEntry>(line) else {
                    all_compiled = false;
                    break;
                };
                let compiled = status
                    .compiled_digests
                    .get(&entry.watermark_key())
                    .copied()
                    .unwrap_or(0);
                if entry.up_to_line > compiled {
                    all_compiled = false;
                    break;
                }
            }
            if all_compiled {
                fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
                removed.push(path);
            }
        }
        Ok(removed)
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
    fn cards_logs_and_reviews_round_trip() {
        let store = store_with("cards-logs", &[]);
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
        let log = Log {
            what: "Unified fleet on nix-config".into(),
            tags: vec!["fleet".into(), "nix".into()],
            see: Some("projects/nix-config.md".into()),
            from: None,
            day: Some("2026-12-29".parse().unwrap()),
        };
        store
            .append("l-2a3b".into(), By::Agent, Body::Log(log.clone()))
            .unwrap();

        let entries = store.load().unwrap();
        assert_eq!(entries.card("c-7k2m").unwrap().1, &card);
        assert_eq!(entries.log("l-2a3b").unwrap().1, &log);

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

    #[test]
    fn prune_only_removes_old_closed_months_that_are_fully_compiled() {
        let store = store_with("prune", &[]);
        let digest_dir = store.dir.join("digest");
        fs::create_dir_all(&digest_dir).unwrap();

        let entry_old_done = DigestEntry {
            session_id: "sess-1".into(),
            harness: "omp".into(),
            host: "hyperion".into(),
            project: "nota".into(),
            ts: "2026-10-15T12:00:00Z".parse().unwrap(),
            up_to_line: 10,
            turns: vec![DigestTurn {
                who: "you".into(),
                text: "hello".into(),
            }],
        };
        let entry_old_uncompiled = DigestEntry {
            session_id: "sess-2".into(),
            up_to_line: 20,
            ..entry_old_done.clone()
        };
        let entry_current = DigestEntry {
            session_id: "sess-1".into(),
            ts: "2026-12-10T12:00:00Z".parse().unwrap(),
            up_to_line: 10,
            ..entry_old_done.clone()
        };

        fs::write(
            digest_dir.join("hyperion-2026-10.jsonl"),
            format!("{}\n", serde_json::to_string(&entry_old_done).unwrap()),
        )
        .unwrap();
        fs::write(
            digest_dir.join("aster-2026-10.jsonl"),
            format!(
                "{}\n",
                serde_json::to_string(&entry_old_uncompiled).unwrap()
            ),
        )
        .unwrap();
        fs::write(
            digest_dir.join("hyperion-2026-12.jsonl"),
            format!("{}\n", serde_json::to_string(&entry_current).unwrap()),
        )
        .unwrap();

        let mut status = CompilerStatus::default();
        status.compiled_digests.insert("hyperion:sess-1".into(), 10);

        let removed = store
            .prune_compiled_digests(&status, "2026-12-29".parse().unwrap(), 30)
            .unwrap();
        assert_eq!(removed.len(), 1);
        assert!(!digest_dir.join("hyperion-2026-10.jsonl").exists());
        assert!(digest_dir.join("aster-2026-10.jsonl").exists());
        assert!(digest_dir.join("hyperion-2026-12.jsonl").exists());
    }
}
