//! `nota`: names, saved items, FSRS cards, activity logs, and OKF v0.3 wiki tooling
//! for one person and their agents.

mod digest;
mod fsrs;
mod index;
mod record;
mod store;
mod wiki;

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as _;
use std::io::{self, BufRead, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use jiff::{SignedDuration, Timestamp, ZonedDateTime, civil::Date, tz::TimeZone};
use serde_json::json;

use fsrs::{
    CardStage, FsrsConfig, Rating, ReviewEvent, count_reviewed_on_day, format_duration,
    last_active_review_ts, preview_intervals, replay_events, step,
};
use index::{SearchFilter, SearchHit, WikiIndex};
use record::{FIND_HEADER, Places, short_id};
use store::{
    Body, By, CARD_MAX, Card, DECK_MAX, Entries, Entry, Fact, LINE_MAX, Log, Name, QUOTE_MAX, Save,
    State, Store, TAG_MAX, multiline, one_line,
};
use wiki::{DocStatus, Severity, WakeMode};

const HITS: usize = 10;
const MIXED_NOTE_LIMIT: usize = 10;
const FILTERED_NOTE_LIMIT: usize = 20;
const COMPILER_STALE_HOURS: i64 = 48;
/// Bytes of learned facts shown at session start.
const FACTS_MAX: usize = 3_500;

/// Names, saved items, FSRS cards, activity logs, and OKF v0.3 wiki tooling.
/// Alone, it lists what is waiting.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Show what names mean, or define one with --is
    Name(NameArgs),
    /// Append a high-signal milestone to the activity log, or list recent log entries
    Log(LogArgs),
    /// List what agents learned about you, add a fact, or correct or retire one by its ID
    Fact(FactArgs),
    /// Save something for later, or change a saved item by its ID
    Save(SaveArgs),
    /// Manage FSRS flash cards
    Card(CardCmd),
    /// Review due flash cards with FSRS-4.5
    Review(ReviewArgs),
    /// Extract scrubbed conversational digests from local sessions into data/digest/
    Digest(DigestArgs),
    /// Deterministically render glossary.md, daily logs, and bounded root index.md
    Render,
    /// Validate OKF v0.3 frontmatter, strict relative links, tag/title/parent hygiene, and staleness
    Check(CheckArgs),
    /// Generate a collision-free UTC Denote timestamp ID (optionally with a slugged filename)
    Id(IdArgs),
    /// Search past sessions, flat wiki notes (BM25 + --under/--tag/--type/--status/--unmapped), logs, facts, saves, cards, and names
    Find(FindArgs),
    /// Inspect the wiki link graph, recursive Map tree, backlinks, neighborhoods, hubs, tags, and cross-domain bridges
    Graph(GraphCmd),
    /// Rebuild the host-local SQLite FTS5 and link-graph cache for notes/
    Reindex,
    /// Show a search result, wiki note (by path or Denote ID), saved item, log entry, card, or name in full
    Open {
        /// A pointer from `nota find`, a wiki note path or Denote ID, the ID of a saved item, log entry, fact, or card, or a name
        what: String,
        /// Messages to show before and after
        #[arg(short = 'C', long, default_value_t = 0)]
        context: usize,
    },
    /// Print what an agent is told as its session starts; for harnesses
    #[command(hide = true)]
    Rules {
        /// Leave out what only the main agent does
        #[arg(long)]
        subagent: bool,
        /// Wrap it the way this harness's hooks expect
        #[arg(long)]
        harness: Option<Harness>,
        /// Orientation detail level (auto selects thin inside git repos, rich outside/in vault)
        #[arg(long, value_enum, default_value_t = RulesMode::Auto)]
        mode: RulesMode,
    },
    /// Print waiting saves, due cards, compiler status, and pending drafts for the human
    #[command(hide = true)]
    Reminder,
    /// Pack uncompiled log entries and digests for the background compiler
    #[command(hide = true)]
    CompilePack(CompilePackArgs),
    /// Record compiler completion status, advance watermarks, and prune old digests
    #[command(hide = true)]
    CompileFinish(CompileFinishArgs),
}

#[derive(Clone, Copy, ValueEnum)]
enum Harness {
    Claude,
    Agy,
    /// Plain text, plus learned facts that are still waiting for review
    Hermes,
    /// Plain text, worded for the `memory` tool of Pi's extension instead of the shell
    Pi,
}

#[derive(Clone, Copy, ValueEnum)]
enum RulesMode {
    Auto,
    Thin,
    Rich,
}

impl From<RulesMode> for WakeMode {
    fn from(value: RulesMode) -> Self {
        match value {
            RulesMode::Auto => WakeMode::Auto,
            RulesMode::Thin => WakeMode::Thin,
            RulesMode::Rich => WakeMode::Rich,
        }
    }
}

impl Harness {
    fn wrap(self, text: &str) -> String {
        match self {
            Harness::Claude => json!({
                "hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}
            }),
            Harness::Agy => json!({"injectSteps": [{"systemMessage": {"systemMessage": text}}]}),
            Harness::Hermes | Harness::Pi => return text.to_string(),
        }
        .to_string()
    }
}

#[derive(Args)]
struct NameArgs {
    /// The names to look up, or the one to change; without any, all are listed
    names: Vec<String>,
    /// What it is, in one sentence of at most 200 bytes
    #[arg(long)]
    is: Option<String>,
    /// Another spelling; repeat for more
    #[arg(long)]
    also: Vec<String>,
    /// A path or URL with more
    #[arg(long)]
    see: Option<String>,
    /// Stop showing this name
    #[arg(long, conflicts_with_all = ["is", "also", "see"])]
    gone: bool,
}

#[derive(Args)]
struct LogArgs {
    /// One-line milestone, decision, finding, or personal thread (omit to list recent entries)
    what: Option<String>,
    /// Topic tag; repeat for more
    #[arg(long = "tag")]
    tags: Vec<String>,
    /// Related wiki path, file path, or URL
    #[arg(long)]
    see: Option<String>,
    /// Date to record under or filter by (YYYY-MM-DD)
    #[arg(long, value_name = "DATE")]
    date: Option<Date>,
    /// Maximum entries to show when listing
    #[arg(long, default_value_t = 20)]
    limit: usize,
}

#[derive(Args)]
struct FactArgs {
    /// The fact, in one sentence of at most 200 bytes, or the ID of one to change (omit to list)
    what: Option<String>,
    /// Correct the fact with this ID
    #[arg(long, requires = "what")]
    is: Option<String>,
    /// Retire the fact with this ID
    #[arg(long, requires = "what", conflicts_with = "is")]
    gone: bool,
    /// Where it came up: a file, URL, or pointer; a session fills this in itself
    #[arg(long, requires = "what")]
    from: Option<String>,
    /// Include retired facts when listing
    #[arg(long, conflicts_with = "what")]
    all: bool,
}

#[derive(Args)]
struct SaveArgs {
    /// The thing to save, or the ID of a saved item to change
    what: String,
    /// Your reason, in your words
    #[arg(long)]
    why: Option<String>,
    /// Where it came up: a file, URL, or pointer; a session fills this in itself
    #[arg(long)]
    from: Option<String>,
    /// Up to 500 bytes of the source, in case it disappears
    #[arg(long)]
    quote: Option<String>,
    #[command(flatten)]
    state: StateArgs,
}

#[derive(Args)]
#[group(multiple = false)]
struct StateArgs {
    /// Hide it until this date, such as 2027-01-04
    #[arg(long, value_name = "DATE")]
    later: Option<Date>,
    /// You followed it up
    #[arg(long)]
    done: bool,
    /// It isn't worth it
    #[arg(long)]
    drop: bool,
    /// Put it back on the list
    #[arg(long)]
    open: bool,
}

impl StateArgs {
    fn state(&self) -> Option<State> {
        match self {
            StateArgs {
                later: Some(until), ..
            } => Some(State::Later { until: *until }),
            StateArgs { done: true, .. } => Some(State::Done),
            StateArgs { drop: true, .. } => Some(State::Dropped),
            StateArgs { open: true, .. } => Some(State::Open),
            _ => None,
        }
    }
}

#[derive(Args)]
struct CardCmd {
    #[command(subcommand)]
    action: Option<CardAction>,
}

#[derive(Subcommand)]
enum CardAction {
    /// List flash cards
    List(CardListArgs),
    /// Add a new flash card
    Add(CardAddArgs),
    /// Edit, suspend, or resume an existing flash card
    Edit(CardEditArgs),
    /// Show FSRS card counts and per-deck breakdown
    Status {
        /// Restrict to one deck
        #[arg(long)]
        deck: Option<String>,
    },
}

#[derive(Args, Default)]
struct CardListArgs {
    /// Restrict to one deck
    #[arg(long)]
    deck: Option<String>,
    /// Show only cards currently due
    #[arg(long)]
    due: bool,
    /// Include suspended cards
    #[arg(long)]
    all: bool,
}

#[derive(Args)]
struct CardAddArgs {
    /// Front of the card (question or cue)
    #[arg(long)]
    prompt: String,
    /// Back of the card (answer)
    #[arg(long)]
    answer: String,
    /// Optional deck name
    #[arg(long)]
    deck: Option<String>,
    /// Optional extra notes shown after revealing the answer
    #[arg(long)]
    notes: Option<String>,
    /// Source pointer, file, or URL
    #[arg(long)]
    from: Option<String>,
    /// Promote a saved item (s-xxxx) into a card and mark it done
    #[arg(long, conflicts_with = "from")]
    promote: Option<String>,
}

#[derive(Args)]
struct CardEditArgs {
    /// Card ID (c-xxxx)
    id: String,
    #[arg(long)]
    prompt: Option<String>,
    #[arg(long)]
    answer: Option<String>,
    #[arg(long, conflicts_with = "clear_deck")]
    deck: Option<String>,
    #[arg(long)]
    clear_deck: bool,
    #[arg(long, conflicts_with = "clear_notes")]
    notes: Option<String>,
    #[arg(long)]
    clear_notes: bool,
    #[arg(long)]
    from: Option<String>,
    #[arg(long, conflicts_with = "resume")]
    suspend: bool,
    #[arg(long)]
    resume: bool,
}

#[derive(Args)]
struct ReviewArgs {
    /// Restrict interactive review to one deck
    #[arg(long, conflicts_with_all = ["card", "undo"])]
    deck: Option<String>,
    /// Maximum cards to review in this session
    #[arg(long, conflicts_with_all = ["card", "undo"])]
    limit: Option<usize>,
    /// Rate one specific card non-interactively (requires --rate)
    #[arg(long, requires = "rate", conflicts_with = "undo")]
    card: Option<String>,
    /// Rating for --card: again (1), hard (2), good (3), or easy (4)
    #[arg(long, requires = "card", conflicts_with = "undo")]
    rate: Option<Rating>,
    /// Undo the latest active review for a card
    #[arg(long)]
    undo: Option<String>,
}

#[derive(Args)]
struct DigestArgs {
    /// Host-local watermark state file (defaults to $XDG_STATE_HOME/nota/digest-state.json)
    #[arg(long)]
    state: Option<PathBuf>,
    /// Skip session files modified more recently than this many seconds
    #[arg(long, default_value_t = 120)]
    min_age_secs: i64,
    /// Ignore untracked sessions older than this many days
    #[arg(long, default_value_t = 14)]
    lookback_days: i64,
    /// Read part of one chat as JSON from stdin instead, for harnesses without transcript files
    #[arg(long, conflicts_with_all = ["state", "min_age_secs", "lookback_days"])]
    stdin: bool,
}

#[derive(Args)]
struct CheckArgs {
    /// Treat warnings (stale pages, changed since verified, missing superseded_by, tag/title hygiene) as errors
    #[arg(long)]
    strict: bool,
}

#[derive(Args)]
struct IdArgs {
    /// Optional short slug to produce a full filename (`YYYYMMDDTHHMMSS--<slug>.md`)
    #[arg(long)]
    slug: Option<String>,
}

#[derive(Args)]
struct FindArgs {
    /// Words to look for; optional when filtering wiki notes with --notes/--under/--tag/--type/--status/--unmapped
    words: Vec<String>,
    /// Restrict results to wiki notes in notes/ (skip sessions, logs, saves, cards, and names)
    #[arg(long)]
    notes: bool,
    /// Filter wiki notes to those reachable under a Domain or Cluster Map (ID, path, or title)
    #[arg(long = "under", value_name = "MAP")]
    under: Option<String>,
    /// Filter wiki notes by YAML tag (repeatable; all must match)
    #[arg(long = "tag", value_name = "TAG")]
    tags: Vec<String>,
    /// Filter wiki notes by YAML type (e.g. map, claim, debate, reference, project)
    #[arg(long = "type", value_name = "TYPE")]
    doc_type: Option<String>,
    /// Filter wiki notes by status (draft, stable, deprecated)
    #[arg(long, value_name = "STATUS")]
    status: Option<String>,
    /// Show only unmapped wiki notes (unreachable from any map, project, or investigation)
    #[arg(long)]
    unmapped: bool,
    /// Maximum number of wiki note matches to display (defaults to 10 mixed, 20 wiki-filtered)
    #[arg(long, value_name = "N", conflicts_with = "all")]
    limit: Option<usize>,
    /// Show all matching wiki notes without truncation
    #[arg(long)]
    all: bool,
}

#[derive(Args)]
struct GraphCmd {
    #[command(subcommand)]
    action: GraphAction,
}

#[derive(Subcommand)]
enum GraphAction {
    /// Print the indented recursive Map tree with transitive counts
    Maps {
        /// Optional root Map to display subtree under (ID, path, or title)
        #[arg(long, value_name = "MAP")]
        under: Option<String>,
    },
    /// Show incoming links to a note
    Backlinks {
        /// Target note (path, Denote ID, slug, or title)
        note: String,
    },
    /// Show incoming and outgoing neighborhood of a note (1-hop or 2-hop)
    Neighbors {
        /// Target note (path, Denote ID, slug, or title)
        note: String,
        /// Neighborhood depth (1 or 2)
        #[arg(long, default_value_t = 1)]
        depth: usize,
    },
    /// List top notes by incoming backlink count
    Hubs {
        /// Restrict to notes under a Domain or Cluster Map
        #[arg(long, value_name = "MAP")]
        under: Option<String>,
        /// Restrict to notes carrying this tag
        #[arg(long, value_name = "TAG")]
        tag: Option<String>,
        /// Restrict to notes of this YAML type
        #[arg(long = "type", value_name = "TYPE")]
        doc_type: Option<String>,
        /// Maximum hubs to list
        #[arg(long, default_value_t = 15)]
        limit: usize,
    },
    /// Show tag frequency table across notes/
    Tags {
        /// Restrict to notes under a Domain or Cluster Map
        #[arg(long, value_name = "MAP")]
        under: Option<String>,
        /// Maximum tags to list
        #[arg(long, default_value_t = 30, conflicts_with = "all")]
        limit: usize,
        /// Show all tags
        #[arg(long)]
        all: bool,
    },
    /// List notes whose links bridge two or more distinct top-level Domains
    Bridges {
        /// Maximum bridge notes to list
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

#[derive(Args)]
struct CompilePackArgs {
    /// Maximum bytes of packed Markdown payload
    #[arg(long, default_value_t = 120_000)]
    max_bytes: usize,
    /// Write watermark manifest JSON to this path
    #[arg(long)]
    manifest_out: Option<PathBuf>,
}

#[derive(Args)]
struct CompileFinishArgs {
    /// Mark compile run as succeeded and advance watermarks
    #[arg(long, conflicts_with = "fail", required_unless_present = "fail")]
    ok: bool,
    /// Mark compile run as failed with this error message (watermarks stay unchanged)
    #[arg(long, conflicts_with = "ok", required_unless_present = "ok")]
    fail: Option<String>,
    /// Watermark manifest produced by `nota compile-pack`
    #[arg(long)]
    manifest: Option<PathBuf>,
}

struct Session {
    id: String,
    pointer: String,
}

fn session() -> Option<Session> {
    pi_session().or_else(|| {
        // Hermes keeps no transcript file to point into, so its ID has to do.
        let id = env::var("HERMES_SESSION_ID")
            .ok()
            .filter(|id| !id.is_empty())?;
        Some(Session {
            pointer: id.clone(),
            id,
        })
    })
}

/// The session omp or Pi is running this command from; both set these variables.
fn pi_session() -> Option<Session> {
    let id = env::var("PI_SESSION_ID").ok()?;
    let lines = std::fs::read(env::var("PI_SESSION_FILE").ok()?)
        .ok()?
        .iter()
        .filter(|&&b| b == b'\n')
        .count();
    let pointer = format!("{}:{lines}", short_id(&id));
    Some(Session { id, pointer })
}

fn by() -> By {
    let is_agent = ["PI_SESSION_ID", "CLAUDECODE", "AGENT", "HERMES_SESSION_ID"]
        .iter()
        .any(|key| env::var_os(key).is_some());
    if is_agent { By::Agent } else { By::You }
}

fn is_disabled() -> bool {
    ["NOTA_DISABLE", "MEMO_DISABLE"]
        .iter()
        .any(|key| env::var(key).is_ok_and(|value| value == "1"))
}

fn non_empty_env(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn default_digest_state_path(home: &Path) -> PathBuf {
    non_empty_env("XDG_STATE_HOME")
        .unwrap_or_else(|| home.join(".local/state"))
        .join("nota/digest-state.json")
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if is_disabled() {
        if matches!(cli.command, Some(Command::Rules { .. } | Command::Reminder)) {
            return Ok(());
        }
        bail!("memory is off in this session");
    }

    let home = env::home_dir().context("no home directory")?;
    let vault = non_empty_env("NOTA_DIR")
        .or_else(|| non_empty_env("MEMORY_DIR"))
        .unwrap_or_else(|| home.join("wiki"));
    let host = gethostname::gethostname()
        .to_string_lossy()
        .split('.')
        .next()
        .unwrap_or("unknown")
        .to_string();
    let store = Store::new(vault.join("data"), host);
    let places = Places {
        home: home.clone(),
        vault: vault.clone(),
    };

    let output = match cli.command {
        None => overview(&store)?,
        Some(Command::Name(args)) => name(&store, args)?,
        Some(Command::Log(args)) => log_cmd(&store, args)?,
        Some(Command::Fact(args)) => fact(&store, args)?,
        Some(Command::Save(args)) => save(&store, args)?,
        Some(Command::Card(cmd)) => card(&store, cmd)?,
        Some(Command::Review(args)) => review(&store, args)?,
        Some(Command::Digest(DigestArgs { stdin: true, .. })) => {
            let json = io::read_to_string(io::stdin()).context("reading stdin")?;
            let turns = digest::digest_chunk(&store, &json, Timestamp::now())?;
            format!("digested {turns} turns\n")
        }
        Some(Command::Digest(args)) => {
            let state_path = args
                .state
                .unwrap_or_else(|| default_digest_state_path(&home));
            let summary = digest::extract_digests(
                &store,
                &places,
                &state_path,
                args.min_age_secs,
                args.lookback_days,
                Timestamp::now(),
            )?;
            format!(
                "exported {} sessions ({} turns, {} active skipped)\n",
                summary.sessions_exported, summary.turns_exported, summary.skipped_active
            )
        }
        Some(Command::Render) => {
            let entries = store.load()?;
            let generator = record::current_generator(&places);
            let report = wiki::render_vault(&vault, &entries, generator.as_deref())?;
            format!(
                "rendered {} updated, {} unchanged\n",
                report.written.len(),
                report.unchanged
            )
        }
        Some(Command::Check(args)) => check_cmd(&vault, args.strict, today())?,
        Some(Command::Id(args)) => format!(
            "{}\n",
            wiki::next_denote_id(&vault, Timestamp::now(), args.slug.as_deref())?
        ),
        Some(Command::Find(args)) => find(&store, &places, &home, &vault, args)?,
        Some(Command::Graph(cmd)) => graph_cmd(&home, &vault, cmd)?,
        Some(Command::Reindex) => {
            let stats = WikiIndex::rebuild(&home, &vault)?;
            let note_noun = if stats.notes == 1 { "note" } else { "notes" };
            let link_noun = if stats.links == 1 { "link" } else { "links" };
            format!(
                "reindexed {} {note_noun}, {} {link_noun} in {} ms ({})\n",
                stats.notes,
                stats.links,
                stats.elapsed_ms,
                stats.db_path.display()
            )
        }
        Some(Command::Open { what, context }) => {
            open(&store, &places, &home, &vault, &what, context)?
        }
        Some(Command::Rules {
            subagent,
            harness,
            mode,
        }) => {
            let cwd = env::current_dir().unwrap_or_else(|_| home.clone());
            let entries = store.load()?;
            let calls = match harness {
                Some(Harness::Pi) => &MEMORY_TOOL,
                _ => &SHELL,
            };
            let mut rules = rules(&entries, &vault, subagent, mode.into(), &cwd, calls);
            // Other agents get a fact only once it has been reviewed into user.md.
            if matches!(harness, Some(Harness::Hermes)) && !subagent {
                rules.push_str(&learned_facts(&entries));
            }
            match harness {
                Some(harness) => harness.wrap(&rules),
                None => rules,
            }
        }
        Some(Command::Reminder) => {
            reminder(&store, &vault, today(), Timestamp::now())?.unwrap_or_default()
        }
        Some(Command::CompilePack(args)) => {
            let entries = store.load()?;
            let (packed, _) = digest::compile_pack(
                &store,
                &entries,
                args.max_bytes,
                args.manifest_out.as_deref(),
            )?;
            packed
        }
        Some(Command::CompileFinish(args)) => {
            let (status, pruned) = digest::compile_finish(
                &store,
                &vault,
                args.ok,
                args.fail,
                args.manifest.as_deref(),
                today(),
                Timestamp::now(),
            )?;
            if status.ok {
                format!(
                    "compile ok ({} draft, {} stale, {} changed since verified, {} digests pruned)\n",
                    status.draft_count,
                    status.stale_count,
                    status.changed_since_verified,
                    pruned.len()
                )
            } else {
                format!(
                    "compile failed: {}\n",
                    status.error.as_deref().unwrap_or("unknown error")
                )
            }
        }
    };
    match io::stdout().write_all(output.as_bytes()) {
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
        written => Ok(written?),
    }
}

fn today() -> Date {
    ZonedDateTime::now().date()
}

fn day(at: Timestamp) -> Date {
    at.to_zoned_datetime(TimeZone::system()).date()
}

fn deck_matches(card: &Card, filter: Option<&str>) -> bool {
    match filter {
        None => true,
        Some(want) => card
            .deck
            .as_deref()
            .is_some_and(|d| d.eq_ignore_ascii_case(want)),
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

fn due_count(entries: &Entries, stages: &BTreeMap<String, CardStage>, now: Timestamp) -> usize {
    entries
        .active_cards()
        .filter(|(entry, _)| {
            stages
                .get(&entry.id)
                .copied()
                .unwrap_or(CardStage::New)
                .is_due(now)
        })
        .count()
}

fn reminder(store: &Store, vault: &Path, today: Date, now: Timestamp) -> Result<Option<String>> {
    let entries = store.load()?;
    let reviews = store.load_reviews()?;
    let stages = replay_events(&reviews, &FsrsConfig::default());
    let waiting = entries.waiting(today);
    let due = due_count(&entries, &stages, now);

    let mut out = String::new();
    if !waiting.is_empty() {
        let turn = today.day_of_year() as usize % waiting.len();
        let (_, save) = waiting[turn];
        let others = match waiting.len() - 1 {
            0 => String::new(),
            n => format!(" ({n} more waiting)"),
        };
        let _ = writeln!(
            out,
            "You saved: {}{others}\nTo clear it, tell the agent it's done, to drop it, or to ask again later.",
            save.what
        );
    }
    if due > 0 {
        let noun = if due == 1 { "card" } else { "cards" };
        let _ = writeln!(out, "{due} {noun} due (`nota review`).");
    }

    if let Some(status) = store.load_compiler_status()? {
        if !status.ok {
            let when = status
                .last_run_at
                .map(|ts| day(ts).to_string())
                .unwrap_or_else(|| "unknown".into());
            let reason = status.error.as_deref().unwrap_or("unknown error");
            let _ = writeln!(
                out,
                "Wiki compiler failed on {} ({when}): {reason}",
                status.host
            );
        } else if let Some(last_ok) = status.last_ok_at {
            let age = now.duration_since(last_ok);
            if age > SignedDuration::from_hours(COMPILER_STALE_HOURS) {
                let days = age.as_hours() / 24;
                let _ = writeln!(
                    out,
                    "Wiki compiler on {} hasn't succeeded in {days} days.",
                    status.host
                );
            }
        }
    }

    if vault.exists()
        && let Ok(report) = wiki::check_vault(vault, today)
    {
        let mut bits = Vec::new();
        if report.draft_pages > 0 {
            let noun = if report.draft_pages == 1 {
                "draft page"
            } else {
                "draft pages"
            };
            bits.push(format!("{} {noun}", report.draft_pages));
        }
        if report.changed_since_verified > 0 {
            bits.push(format!(
                "{} changed since verified",
                report.changed_since_verified
            ));
        }
        if report.stale_pages > 0 {
            bits.push(format!("{} stale", report.stale_pages));
        }
        if report.unmapped_notes > 0 {
            bits.push(format!("{} unmapped", report.unmapped_notes));
        }
        if report.oversized_maps > 0 {
            let noun = if report.oversized_maps == 1 {
                "oversized map"
            } else {
                "oversized maps"
            };
            bits.push(format!("{} {noun}", report.oversized_maps));
        }
        if !bits.is_empty() {
            let _ = writeln!(out, "Wiki: {} (`nota check` / `/tend`).", bits.join(", "));
        }
    }

    Ok((!out.is_empty()).then_some(out))
}

fn overview(store: &Store) -> Result<String> {
    let entries = store.load()?;
    let reviews = store.load_reviews()?;
    let stages = replay_events(&reviews, &FsrsConfig::default());
    let now = Timestamp::now();

    let mut out = String::new();
    let waiting = entries.waiting(today());
    for (entry, save) in waiting.iter().rev() {
        let _ = writeln!(out, "{}  {}  {}", entry.id, day(entry.ts), save.what);
        if let Some(why) = &save.why {
            let _ = writeln!(out, "        {why}");
        }
    }
    let due = due_count(&entries, &stages, now);
    let cards = entries.active_cards().count();
    let logs = entries.logs().count();
    let log_suffix = if logs > 0 {
        format!(", {logs} logs")
    } else {
        String::new()
    };
    let facts = entries.active_facts().count();
    let fact_suffix = if facts > 0 {
        format!(", {facts} facts to review")
    } else {
        String::new()
    };
    let _ = writeln!(
        out,
        "{} waiting, {} saved in all, {} names, {} due / {} cards{log_suffix}{fact_suffix}",
        waiting.len(),
        entries.saves().count(),
        entries.names().count(),
        due,
        cards,
    );
    Ok(out)
}

/// How an agent reaches nota, so that every harness gets the same rules.
struct Calls {
    nota: &'static str,
    look_up: &'static str,
    search: &'static str,
    define: &'static str,
    log: &'static str,
    save: &'static str,
    card: &'static str,
    waiting: &'static str,
    follow_up: &'static str,
    note_name: &'static str,
    find_notes: &'static str,
    check: &'static str,
}

const SHELL: Calls = Calls {
    nota: "`nota`",
    look_up: "look it up: `nota name <name>...`",
    search: "`nota find <words>`, then `nota open <pointer>`",
    define: "while piggybacking on a shell step you're already running: `nota name <name> --is \"<one-line meaning>\"`",
    log: "while piggybacking on a shell step: `nota log \"<one-line milestone>\" [--tag <topic>] [--see <path>]`",
    save: "`nota save \"<what>\" --why \"<their reason>\"`",
    card: "`nota card add --prompt \"<prompt>\" --answer \"<answer>\"` (optionally `--deck \"<deck>\"`)",
    waiting: "`nota` lists what's waiting",
    follow_up: "`nota save <id>` with `--done`, `--drop`, or `--later <date>`",
    note_name: "`nota id --slug <slug>`",
    find_notes: "`nota find --notes/--under/--tag/--type/--unmapped` or `nota graph {maps,neighbors,backlinks,hubs,tags,bridges}`",
    check: "`nota check`",
};

/// The `memory` tool in Pi's extension, whose actions carry the same names as nota's commands.
const MEMORY_TOOL: Calls = Calls {
    nota: "The `memory` tool",
    look_up: "look it up with the `memory` tool: action `name`, with the name as `query`",
    search: "`memory` action `find` with words as `query`, then `open` with a pointer it returned",
    define: "alongside a tool call you're already making: `memory` action `name`, with the name as `query` and a one-line meaning as `is`",
    log: "alongside a tool call you're already making: `memory` action `log`, with the one-line milestone as `query`, and `tags` or a `see` path if they help",
    save: "`memory` action `save`, with what to save as `query` and their reason as `why`",
    card: "`memory` action `card`, with `prompt` and `answer` (optionally `deck`)",
    waiting: "`memory` action `save` without a `query` lists what's waiting",
    follow_up: "action `save` with the item's ID as `query`, and `status` `done` or `drop`, or a `later` date",
    note_name: "`YYYYMMDDTHHMMSS--slug.md`, in UTC",
    find_notes: "`memory` action `find`",
    check: "`memory` action `check`",
};

fn rules(
    entries: &Entries,
    vault: &Path,
    subagent: bool,
    mode: WakeMode,
    cwd: &Path,
    calls: &Calls,
) -> String {
    let mut out = format!(
        "# Nota\n\n{} keeps names, saved items, flash cards, activity logs, past sessions, and the OKF v0.3 wiki.\n\n",
        calls.nota
    );
    let names: Vec<&str> = sorted_names(entries)
        .iter()
        .map(|(entry, _)| entry.id.as_str())
        .collect();
    if !names.is_empty() {
        let _ = writeln!(
            out,
            "- These names mean something particular here, whatever else they mean elsewhere: {}. \
             Before relying on one you haven't seen explained, {}.",
            names.join(", "),
            calls.look_up
        );
    }
    let _ = writeln!(
        out,
        "- Before answering about earlier work or personal notes: {} (or read a matched Markdown file directly).",
        calls.search
    );
    if !subagent {
        out.push_str(&main_agent_rules(calls));
        let orientation = wiki::wake_context(vault, mode, cwd);
        out.push_str(&orientation);
    }
    out
}

/// What agents learned about the user and nobody has reviewed yet, newest first.
fn learned_facts(entries: &Entries) -> String {
    let mut out = String::from(
        "\n## Learned facts\n\n\
         Noted from earlier chats and not yet reviewed, so trust the user over these. \
         Asked to remember something about the user: `nota fact \"<one sentence>\"`. \
         To correct one: `nota fact <id> --is \"<new wording>\"`. \
         To forget one: `nota fact <id> --gone`.\n\n",
    );
    let mut facts: Vec<_> = entries.active_facts().collect();
    facts.reverse();
    let mut room = FACTS_MAX;
    for (shown, (entry, fact)) in facts.iter().enumerate() {
        let line = format!("- `{}` {}\n", entry.id, fact.what);
        if line.len() > room {
            let _ = writeln!(
                out,
                "\n{} older facts aren't shown; `nota fact` lists all of them.",
                facts.len() - shown
            );
            break;
        }
        room -= line.len();
        out.push_str(&line);
    }
    out
}

fn main_agent_rules(calls: &Calls) -> String {
    let Calls {
        define,
        log,
        save,
        card,
        waiting,
        follow_up,
        note_name,
        find_notes,
        check,
        ..
    } = calls;
    format!(
        "- When you encounter an unlisted local proper noun (a host, personal repo, custom tool, or cross-project term a fresh model wouldn't know or would misread), define it {define}. Never add repo-internal symbols, flags, or filenames.
- When a session reaches a high-signal milestone (a cross-project decision, architectural trade-off, solved root cause, or substantive personal thread — 0–3 lines per session, never routine edits, test runs, or git commits), log it {log}.
- Asked to save something for later? Do that the same way: {save}. Save only what the user asks you to.
- Asked to make a flash card? Use {card}.
- The user may be shown a saved item, due-card count, compiler status, or draft wiki count when a session starts; you aren't. If they mention a saved item, {waiting}. Then {follow_up} (in three days, unless they say).
- Personal OKF v0.3 wiki lives in `$MEMORY_DIR` (`~/wiki`). All knowledge notes live flat in `notes/` with Denote filenames ({note_name}), YAML `title:`, `type:`, `tags:`, optional `parent:` on `type: map`, and relative Markdown links (never `[[wikilinks]]`). Start from the Domains and Tag Atlas in `index.md` or query via {find_notes}; edit wiki Markdown directly only when asked or during `/tend`, then verify with {check}.
"
    )
}

fn check_cmd(vault: &Path, strict: bool, today: Date) -> Result<String> {
    let report = wiki::check_vault(vault, today)?;
    let mut out = String::new();
    for issue in &report.issues {
        let label = match issue.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        let _ = writeln!(
            out,
            "{}:{}: {label}: {}",
            issue.path, issue.line, issue.message
        );
    }
    let errors = report.error_count();
    let warnings = report.warning_count();
    let _ = writeln!(
        out,
        "{} pages checked ({} draft, {} stable, {} errors, {} warnings)",
        report.pages_checked, report.draft_pages, report.stable_pages, errors, warnings
    );
    if errors > 0 || (strict && warnings > 0) {
        bail!("{out}");
    }
    Ok(out)
}

fn sorted_names(entries: &Entries) -> Vec<(&Entry, &Name)> {
    let mut names: Vec<_> = entries.names().collect();
    names.sort_by_key(|(entry, _)| entry.id.to_lowercase());
    names
}

fn definition(entry: &Entry, name: &Name) -> String {
    let see = name
        .see
        .as_ref()
        .map(|see| format!(" See {see}."))
        .unwrap_or_default();
    format!("- {}: {}{see}", entry.id, name.is)
}

fn name(store: &Store, args: NameArgs) -> Result<String> {
    let entries = store.load()?;
    let is_change = args.is.is_some() || !args.also.is_empty() || args.see.is_some() || args.gone;
    if !is_change {
        if args.names.is_empty() {
            return Ok(sorted_names(&entries)
                .iter()
                .map(|(entry, name)| definition(entry, name) + "\n")
                .collect());
        }
        return Ok(args
            .names
            .iter()
            .map(|id| match entries.name(id) {
                Some((entry, name)) => definition(entry, name) + "\n",
                None => format!("- {id}: not defined\n"),
            })
            .collect());
    }
    let [id] = args.names.as_slice() else {
        bail!("change one name at a time");
    };
    let id = one_line("the name", id, LINE_MAX)?;
    let known = entries.name(&id);

    // A second spelling of a known name changes that name instead of adding another.
    let id = known.map_or(id, |(entry, _)| entry.id.clone());
    let mut name = known.map(|(_, name)| name.clone()).unwrap_or_default();
    if let Some(is) = args.is {
        name.is = one_line("the definition", &is, LINE_MAX)?;
    }
    if name.is.is_empty() {
        bail!("{id} is not defined yet; say what it is: nota name {id} --is \"…\"");
    }
    for spelling in args.also {
        let spelling = one_line("--also", &spelling, LINE_MAX)?;
        if !name.also.contains(&spelling) {
            name.also.push(spelling);
        }
    }
    name.see = args.see.or(name.see);
    name.gone = args.gone;
    let done = if name.gone { "hidden" } else { "defined" };
    store.append(id.clone(), by(), Body::Name(name))?;
    Ok(format!("{id} {done}\n"))
}

fn log_cmd(store: &Store, args: LogArgs) -> Result<String> {
    let entries = store.load()?;
    let Some(raw_what) = args.what else {
        let mut logs: Vec<(&Entry, &Log)> = entries
            .logs()
            .filter(|(entry, log)| {
                args.date
                    .is_none_or(|want| log.day.unwrap_or_else(|| day(entry.ts)) == want)
            })
            .collect();
        logs.reverse();
        logs.truncate(args.limit);
        let mut out = String::new();
        for (entry, log) in logs {
            let d = log.day.unwrap_or_else(|| day(entry.ts));
            let tags = if log.tags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", log.tags.join(", "))
            };
            let _ = writeln!(
                out,
                "{}  {}  {}  {}{tags}",
                entry.id, d, entry.host, log.what
            );
        }
        return Ok(out);
    };

    let what = one_line("the log entry", &raw_what, LINE_MAX)?;
    let mut tags = Vec::new();
    for raw_tag in args.tags {
        let tag = one_line("--tag", &raw_tag, TAG_MAX)?;
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    let see = args
        .see
        .as_deref()
        .map(|s| one_line("--see", s, LINE_MAX))
        .transpose()?;
    let from = session().map(|s| s.pointer);
    let id = new_id("l-", |id| entries.log(id).is_some());
    store.append(
        id.clone(),
        by(),
        Body::Log(Log {
            what,
            tags,
            see,
            from,
            day: args.date,
        }),
    )?;
    Ok(format!("{id} logged\n"))
}

fn fact(store: &Store, args: FactArgs) -> Result<String> {
    let entries = store.load()?;
    let Some(what) = args.what else {
        let mut facts: Vec<_> = entries
            .facts()
            .filter(|(_, fact)| args.all || !fact.gone)
            .collect();
        facts.reverse();
        let mut out = String::new();
        for (entry, fact) in facts {
            let retired = if fact.gone { "  (retired)" } else { "" };
            let _ = writeln!(
                out,
                "{}  {}  {}  {}{retired}",
                entry.id,
                day(entry.ts),
                entry.host,
                fact.what
            );
        }
        return Ok(out);
    };

    if is_prefixed_id("f-", &what) {
        let (entry, fact) = entries
            .fact(&what)
            .with_context(|| format!("no fact {what}"))?;
        let mut fact = fact.clone();
        let done = if let Some(is) = args.is {
            fact.what = one_line("the fact", &is, LINE_MAX)?;
            fact.gone = false;
            "corrected"
        } else if args.gone {
            fact.gone = true;
            "retired"
        } else {
            bail!("say how to change {what}: --is \"…\" or --gone");
        };
        fact.from = args.from.or(fact.from);
        store.append(entry.id.clone(), by(), Body::Fact(fact))?;
        return Ok(format!("{what} {done}\n"));
    }
    if args.is.is_some() || args.gone {
        bail!("{what} is not a fact's ID; `nota fact` lists them");
    }

    let what = one_line("the fact", &what, LINE_MAX)?;
    // Agents learn the same thing in more than one chat.
    if let Some((entry, _)) = entries
        .active_facts()
        .find(|(_, fact)| fact.what.eq_ignore_ascii_case(&what))
    {
        return Ok(format!("{} already known\n", entry.id));
    }
    let id = new_id("f-", |id| entries.fact(id).is_some());
    let from = args.from.or_else(|| session().map(|s| s.pointer));
    let fact = Fact {
        what,
        from,
        gone: false,
    };
    store.append(id.clone(), by(), Body::Fact(fact))?;
    Ok(format!("{id} noted\n"))
}

fn is_prefixed_id(prefix: &str, text: &str) -> bool {
    text.strip_prefix(prefix)
        .is_some_and(|rest| rest.len() == 4 && rest.chars().all(|c| c.is_ascii_alphanumeric()))
}

fn new_id(prefix: &str, exists: impl Fn(&str) -> bool) -> String {
    const LETTERS: &[u8] = b"23456789abcdefghjkmnpqrstvwxyz";
    let mut seed = Timestamp::now().as_nanosecond() as u64 ^ (u64::from(std::process::id()) << 40);
    loop {
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = (seed ^ (seed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let mut id = String::from(prefix);
        for _ in 0..4 {
            id.push(char::from(LETTERS[(bits % LETTERS.len() as u64) as usize]));
            bits /= LETTERS.len() as u64;
        }
        if !exists(&id) {
            return id;
        }
    }
}

fn save(store: &Store, args: SaveArgs) -> Result<String> {
    let entries = store.load()?;
    let state = args.state.state();
    let (id, mut save, done) = if is_prefixed_id("s-", &args.what) {
        let (entry, save) = entries
            .save(&args.what)
            .with_context(|| format!("no saved item {}", args.what))?;
        (entry.id.clone(), save.clone(), "changed")
    } else {
        let what = one_line("what you're saving", &args.what, LINE_MAX)?;
        let from = session().map(|session| session.pointer);
        (
            new_id("s-", |id| entries.save(id).is_some()),
            Save {
                what,
                why: None,
                from,
                quote: None,
                state: State::Open,
            },
            "saved",
        )
    };
    if let Some(why) = args.why {
        save.why = Some(one_line("--why", &why, QUOTE_MAX)?);
    }
    if let Some(quote) = args.quote {
        save.quote = Some(one_line("--quote", &quote, QUOTE_MAX)?);
    }
    save.from = args.from.or(save.from);
    save.state = state.unwrap_or(save.state);
    store.append(id.clone(), by(), Body::Save(save))?;
    Ok(format!("{id} {done}\n"))
}

fn card(store: &Store, cmd: CardCmd) -> Result<String> {
    match cmd
        .action
        .unwrap_or(CardAction::List(CardListArgs::default()))
    {
        CardAction::List(args) => card_list(store, args),
        CardAction::Add(args) => card_add(store, args),
        CardAction::Edit(args) => card_edit(store, args),
        CardAction::Status { deck } => card_status(store, deck.as_deref()),
    }
}

fn stage_summary(stage: CardStage, now: Timestamp) -> String {
    match stage {
        CardStage::New => "new (due)".into(),
        CardStage::Learning(p) | CardStage::Review(p) | CardStage::Relearning(p) => {
            if p.due <= now {
                format!("{} (due)", stage.label())
            } else {
                format!(
                    "{} (in {})",
                    stage.label(),
                    format_duration(p.due.duration_since(now))
                )
            }
        }
    }
}

fn card_list(store: &Store, args: CardListArgs) -> Result<String> {
    let entries = store.load()?;
    let reviews = store.load_reviews()?;
    let stages = replay_events(&reviews, &FsrsConfig::default());
    let now = Timestamp::now();

    let mut out = String::new();
    for (entry, card) in entries.cards() {
        if !args.all && card.suspended {
            continue;
        }
        if !deck_matches(card, args.deck.as_deref()) {
            continue;
        }
        let stage = stages.get(&entry.id).copied().unwrap_or(CardStage::New);
        if args.due && (card.suspended || !stage.is_due(now)) {
            continue;
        }
        let status = if card.suspended {
            "suspended".into()
        } else {
            stage_summary(stage, now)
        };
        let deck = card
            .deck
            .as_deref()
            .map(|d| format!("[{d}]  "))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "{}  {deck}{status}  {}",
            entry.id,
            first_line(&card.prompt)
        );
    }
    Ok(out)
}

fn card_add(store: &Store, args: CardAddArgs) -> Result<String> {
    let entries = store.load()?;
    let prompt = multiline("--prompt", &args.prompt, CARD_MAX)?;
    let answer = multiline("--answer", &args.answer, CARD_MAX)?;
    let deck = args
        .deck
        .as_deref()
        .map(|d| one_line("--deck", d, DECK_MAX))
        .transpose()?;
    let notes = args
        .notes
        .as_deref()
        .map(|n| multiline("--notes", n, CARD_MAX))
        .transpose()?;

    let promoted = match &args.promote {
        Some(save_id) => {
            let (entry, save) = entries
                .save(save_id)
                .with_context(|| format!("no saved item {save_id}"))?;
            Some((entry.id.clone(), save.clone()))
        }
        None => None,
    };

    let from = if let Some((save_id, _)) = &promoted {
        Some(save_id.clone())
    } else {
        args.from
            .or_else(|| session().map(|session| session.pointer))
    };

    let id = new_id("c-", |id| entries.card(id).is_some());
    let card = Card {
        prompt,
        answer,
        deck,
        notes,
        from,
        suspended: false,
    };
    let who = by();
    store.append(id.clone(), who, Body::Card(card))?;

    if let Some((save_id, mut save)) = promoted {
        save.state = State::Done;
        store.append(save_id, who, Body::Save(save))?;
    }
    Ok(format!("{id} added\n"))
}

fn card_edit(store: &Store, args: CardEditArgs) -> Result<String> {
    let entries = store.load()?;
    let (entry, existing) = entries
        .card(&args.id)
        .with_context(|| format!("no card {}", args.id))?;
    let is_change = args.prompt.is_some()
        || args.answer.is_some()
        || args.deck.is_some()
        || args.clear_deck
        || args.notes.is_some()
        || args.clear_notes
        || args.from.is_some()
        || args.suspend
        || args.resume;
    if !is_change {
        bail!("nothing to change on {}", entry.id);
    }
    let mut updated = existing.clone();
    if let Some(prompt) = args.prompt {
        updated.prompt = multiline("--prompt", &prompt, CARD_MAX)?;
    }
    if let Some(answer) = args.answer {
        updated.answer = multiline("--answer", &answer, CARD_MAX)?;
    }
    if args.clear_deck {
        updated.deck = None;
    } else if let Some(deck) = args.deck {
        updated.deck = Some(one_line("--deck", &deck, DECK_MAX)?);
    }
    if args.clear_notes {
        updated.notes = None;
    } else if let Some(notes) = args.notes {
        updated.notes = Some(multiline("--notes", &notes, CARD_MAX)?);
    }
    if let Some(from) = args.from {
        updated.from = Some(from);
    }
    if args.suspend {
        updated.suspended = true;
    } else if args.resume {
        updated.suspended = false;
    }
    let verb = if args.suspend {
        "suspended"
    } else if args.resume {
        "resumed"
    } else {
        "updated"
    };
    store.append(entry.id.clone(), by(), Body::Card(updated))?;
    Ok(format!("{} {verb}\n", entry.id))
}

#[derive(Default)]
struct CardCounts {
    active: usize,
    suspended: usize,
    due: usize,
    new: usize,
    learning: usize,
    review: usize,
    mastered: usize,
}

impl CardCounts {
    fn tally(&mut self, card: &Card, stage: CardStage, now: Timestamp) {
        if card.suspended {
            self.suspended += 1;
            return;
        }
        self.active += 1;
        if stage.is_due(now) {
            self.due += 1;
        }
        match stage {
            CardStage::New => self.new += 1,
            CardStage::Learning(_) | CardStage::Relearning(_) => self.learning += 1,
            CardStage::Review(_) => {
                self.review += 1;
                if stage.is_mastered() {
                    self.mastered += 1;
                }
            }
        }
    }
}

fn card_status(store: &Store, deck_filter: Option<&str>) -> Result<String> {
    let entries = store.load()?;
    let reviews = store.load_reviews()?;
    let stages = replay_events(&reviews, &FsrsConfig::default());
    let now = Timestamp::now();

    let mut total = CardCounts::default();
    let mut by_deck: BTreeMap<String, CardCounts> = BTreeMap::new();
    let mut scoped_ids = std::collections::HashSet::new();

    for (entry, card) in entries.cards() {
        if !deck_matches(card, deck_filter) {
            continue;
        }
        scoped_ids.insert(entry.id.as_str());
        let stage = stages.get(&entry.id).copied().unwrap_or(CardStage::New);
        total.tally(card, stage, now);
        let deck_name = card.deck.as_deref().unwrap_or("(default)").to_string();
        by_deck
            .entry(deck_name)
            .or_default()
            .tally(card, stage, now);
    }

    let reviewed_today = count_reviewed_on_day(&reviews, today(), &TimeZone::system(), |id| {
        scoped_ids.contains(id)
    });

    let mut out = format!(
        "{} due, {} active ({} new, {} learning, {} review, {} mastered), {} suspended, {} reviewed today\n",
        total.due,
        total.active,
        total.new,
        total.learning,
        total.review,
        total.mastered,
        total.suspended,
        reviewed_today,
    );
    if deck_filter.is_none() && by_deck.len() > 1 {
        for (deck_name, counts) in by_deck {
            let _ = writeln!(
                out,
                "  {deck_name}: {} due / {} active ({} new, {} mastered)",
                counts.due, counts.active, counts.new, counts.mastered
            );
        }
    }
    Ok(out)
}

fn review(store: &Store, args: ReviewArgs) -> Result<String> {
    let entries = store.load()?;
    let cfg = FsrsConfig::default();

    if let Some(card_id) = args.undo {
        if entries.card(&card_id).is_none() {
            bail!("no card {card_id}");
        }
        let reviews = store.load_reviews()?;
        let target_ts = last_active_review_ts(&reviews, &card_id)
            .with_context(|| format!("no review to undo for {card_id}"))?;
        let event = ReviewEvent::Undo {
            card_id: card_id.clone(),
            ts: Timestamp::now(),
            target_ts,
            host: store.host().to_string(),
        };
        store.append_review(&event)?;
        return Ok(format!("{card_id} review undone\n"));
    }

    if let (Some(card_id), Some(rating)) = (args.card, args.rate) {
        let (_, card) = entries
            .card(&card_id)
            .with_context(|| format!("no card {card_id}"))?;
        if card.suspended {
            bail!("{card_id} is suspended; resume it before reviewing");
        }
        let reviews = store.load_reviews()?;
        let stages = replay_events(&reviews, &cfg);
        let current = stages.get(&card_id).copied().unwrap_or(CardStage::New);
        let now = Timestamp::now();
        let next = step(current, rating, now, &cfg);
        let event = ReviewEvent::Review {
            card_id: card_id.clone(),
            ts: now,
            rating,
            elapsed_ms: None,
            host: store.host().to_string(),
        };
        store.append_review(&event)?;
        let interval = next
            .params()
            .map(|p| format_duration(p.due.duration_since(now)))
            .unwrap_or_else(|| "now".into());
        return Ok(format!("{card_id} rated {rating} (next in {interval})\n"));
    }

    interactive_review(store, &entries, args.deck.as_deref(), args.limit, &cfg)
}

fn interactive_review(
    store: &Store,
    entries: &Entries,
    deck: Option<&str>,
    limit: Option<usize>,
    cfg: &FsrsConfig,
) -> Result<String> {
    let mut reviews = store.load_reviews()?;
    let stages = replay_events(&reviews, cfg);
    let now = Timestamp::now();

    let mut queue: Vec<(&Entry, &Card, CardStage)> = entries
        .active_cards()
        .filter(|(_, card)| deck_matches(card, deck))
        .filter_map(|(entry, card)| {
            let stage = stages.get(&entry.id).copied().unwrap_or(CardStage::New);
            stage.is_due(now).then_some((entry, card, stage))
        })
        .collect();

    queue.sort_by(|a, b| {
        a.2.queue_rank()
            .cmp(&b.2.queue_rank())
            .then_with(|| {
                let due_a = a.2.params().map(|p| p.due);
                let due_b = b.2.params().map(|p| p.due);
                due_a.cmp(&due_b)
            })
            .then_with(|| a.0.ts.cmp(&b.0.ts))
    });
    if let Some(max) = limit {
        queue.truncate(max);
    }
    if queue.is_empty() {
        return Ok("No cards due.\n".into());
    }

    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut stdout = io::stdout();
    let mut reviewed = 0usize;
    let mut history: Vec<(String, Timestamp)> = Vec::new();
    let mut index = 0usize;

    while index < queue.len() {
        let (entry, card, _) = queue[index];
        let stage = replay_events(&reviews, cfg)
            .get(&entry.id)
            .copied()
            .unwrap_or(CardStage::New);
        let deck_label = card
            .deck
            .as_deref()
            .map(|d| format!(" [{d}]"))
            .unwrap_or_default();

        writeln!(
            stdout,
            "\n({}/{}) {}{deck_label} ({})\n\n{}\n",
            index + 1,
            queue.len(),
            entry.id,
            stage.label(),
            card.prompt
        )?;
        write!(stdout, "[Enter to reveal, s skip, u undo, q quit] ")?;
        stdout.flush()?;

        let started = Instant::now();
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "q" | "quit" => break,
            "s" | "skip" => {
                index += 1;
                continue;
            }
            "u" | "undo" => {
                if let Some((prev_id, target_ts)) = history.pop() {
                    let undo = ReviewEvent::Undo {
                        card_id: prev_id.clone(),
                        ts: Timestamp::now(),
                        target_ts,
                        host: store.host().to_string(),
                    };
                    store.append_review(&undo)?;
                    reviews.push(undo);
                    reviewed = reviewed.saturating_sub(1);
                    index = index.saturating_sub(1);
                    writeln!(stdout, "Undid last review of {prev_id}.")?;
                } else {
                    writeln!(stdout, "Nothing to undo in this session.")?;
                }
                continue;
            }
            _ => {}
        }

        writeln!(stdout, "\n---\n{}\n", card.answer)?;
        if let Some(notes) = &card.notes {
            writeln!(stdout, "Notes: {notes}\n")?;
        }

        let now = Timestamp::now();
        let previews = preview_intervals(stage, now, cfg);
        writeln!(
            stdout,
            "[1] Again ({})  [2] Hard ({})  [3] Good ({})  [4] Easy ({})  [s] Skip  [q] Quit",
            format_duration(previews[0].1),
            format_duration(previews[1].1),
            format_duration(previews[2].1),
            format_duration(previews[3].1),
        )?;

        loop {
            write!(stdout, "Rate: ")?;
            stdout.flush()?;
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Ok(format!("\nReviewed {reviewed} cards.\n"));
            }
            let choice = line.trim().to_ascii_lowercase();
            match choice.as_str() {
                "q" | "quit" => return Ok(format!("\nReviewed {reviewed} cards.\n")),
                "s" | "skip" => {
                    index += 1;
                    break;
                }
                _ => match choice.parse::<Rating>() {
                    Ok(rating) => {
                        let ts = Timestamp::now();
                        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).ok();
                        let event = ReviewEvent::Review {
                            card_id: entry.id.clone(),
                            ts,
                            rating,
                            elapsed_ms,
                            host: store.host().to_string(),
                        };
                        store.append_review(&event)?;
                        reviews.push(event);
                        history.push((entry.id.clone(), ts));
                        reviewed += 1;
                        index += 1;
                        break;
                    }
                    Err(_) => writeln!(stdout, "Enter 1-4 (or again/hard/good/easy), s, or q.")?,
                },
            }
        }
    }

    Ok(format!("\nReviewed {reviewed} cards.\n"))
}

fn show_save(entry: &Entry, save: &Save) -> String {
    let state = match &save.state {
        State::Open => "waiting".to_string(),
        State::Later { until } => format!("hidden until {until}"),
        State::Done => "followed up".to_string(),
        State::Dropped => "dropped".to_string(),
    };
    let mut out = format!("{}  {}  {state}\n{}\n", entry.id, day(entry.ts), save.what);
    for (label, value) in [
        ("why", &save.why),
        ("from", &save.from),
        ("quote", &save.quote),
    ] {
        if let Some(value) = value {
            let _ = writeln!(out, "{label}: {value}");
        }
    }
    out
}

fn show_log(entry: &Entry, log: &Log) -> String {
    let d = log.day.unwrap_or_else(|| day(entry.ts));
    let mut out = format!("{}  {}  {}  log\n{}\n", entry.id, d, entry.host, log.what);
    if !log.tags.is_empty() {
        let _ = writeln!(out, "tags: {}", log.tags.join(", "));
    }
    for (label, value) in [("see", &log.see), ("from", &log.from)] {
        if let Some(value) = value {
            let _ = writeln!(out, "{label}: {value}");
        }
    }
    out
}

fn show_fact(entry: &Entry, fact: &Fact) -> String {
    let state = if fact.gone { "retired" } else { "unreviewed" };
    let mut out = format!(
        "{}  {}  {}  {state} fact\n{}\n",
        entry.id,
        day(entry.ts),
        entry.host,
        fact.what
    );
    if let Some(from) = &fact.from {
        let _ = writeln!(out, "from: {from}");
    }
    out
}

fn show_card(entry: &Entry, card: &Card, stage: CardStage, now: Timestamp) -> String {
    let status = if card.suspended {
        "suspended".into()
    } else {
        stage_summary(stage, now)
    };
    let mut out = format!("{}  {}  {status}\n", entry.id, day(entry.ts));
    if let Some(deck) = &card.deck {
        let _ = writeln!(out, "deck: {deck}");
    }
    let _ = writeln!(out, "prompt: {}", card.prompt);
    let _ = writeln!(out, "answer: {}", card.answer);
    if let Some(notes) = &card.notes {
        let _ = writeln!(out, "notes: {notes}");
    }
    if let Some(from) = &card.from {
        let _ = writeln!(out, "from: {from}");
    }
    if let Some(params) = stage.params() {
        let _ = writeln!(
            out,
            "stats: reps={} lapses={} stability={:.1}d difficulty={:.1}",
            params.reps, params.lapses, params.stability, params.difficulty
        );
    }
    out
}

fn format_search_hit(hit: &SearchHit) -> String {
    let doc_type = hit.doc_type.as_deref().unwrap_or("-");
    let status = hit.status.map(|s| s.label()).unwrap_or("-");
    let mapped = if hit.mapped { "" } else { " unmapped" };
    let tags = if hit.tags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", hit.tags.join(", "))
    };
    let mut line = format!(
        "{}  {doc_type}  {status}  in:{} out:{}{mapped}  {}{tags}",
        hit.rel_path, hit.in_degree, hit.out_degree, hit.title
    );
    if let Some(snippet) = &hit.snippet {
        let _ = write!(line, "\n    {snippet}");
    }
    line
}

fn graph_cmd(home: &Path, vault: &Path, cmd: GraphCmd) -> Result<String> {
    let idx = WikiIndex::open_synced(home, vault)?;
    let mut out = String::new();
    match cmd.action {
        GraphAction::Maps { under } => {
            let nodes = idx.graph_maps(under.as_deref())?;
            if nodes.is_empty() {
                return Ok("no maps found\n".into());
            }
            for node in nodes {
                let indent = "  ".repeat(node.depth);
                let note_noun = if node.scoped_notes == 1 {
                    "note"
                } else {
                    "notes"
                };
                let counts = if node.child_maps > 0 {
                    let map_noun = if node.child_maps == 1 { "map" } else { "maps" };
                    format!(
                        "{} {map_noun} · {} {note_noun}",
                        node.child_maps, node.scoped_notes
                    )
                } else {
                    format!("{} {note_noun}", node.scoped_notes)
                };
                let _ = writeln!(
                    out,
                    "{indent}- {} ({counts})  [{}]",
                    node.title, node.rel_path
                );
            }
        }
        GraphAction::Backlinks { note } => {
            let (target_rel, target_title, links) = idx.graph_backlinks(&note)?;
            let _ = writeln!(out, "{}  ({target_rel})", target_title);
            let _ = writeln!(out, "Backlinks ({}):", links.len());
            for item in links {
                let t = item.doc_type.as_deref().unwrap_or("-");
                let _ = writeln!(
                    out,
                    "  {}  {t}  in:{} out:{}  {}",
                    item.rel_path, item.in_degree, item.out_degree, item.title
                );
            }
        }
        GraphAction::Neighbors { note, depth } => {
            if depth == 0 || depth > 2 {
                bail!("--depth must be 1 or 2");
            }
            let report = idx.graph_neighbors(&note, depth)?;
            let t = report.target_type.as_deref().unwrap_or("-");
            let _ = writeln!(
                out,
                "{}  [{t}]  ({})",
                report.target_title, report.target_rel
            );
            let _ = writeln!(out, "\nIncoming ({}):", report.incoming.len());
            for item in &report.incoming {
                let it = item.doc_type.as_deref().unwrap_or("-");
                let _ = writeln!(
                    out,
                    "  {}  {it}  in:{} out:{}  {}",
                    item.rel_path, item.in_degree, item.out_degree, item.title
                );
            }
            let _ = writeln!(out, "\nOutgoing ({}):", report.outgoing.len());
            for item in &report.outgoing {
                let it = item.doc_type.as_deref().unwrap_or("-");
                let _ = writeln!(
                    out,
                    "  {}  {it}  in:{} out:{}  {}",
                    item.rel_path, item.in_degree, item.out_degree, item.title
                );
            }
            if depth >= 2 {
                let _ = writeln!(out, "\nSecond-hop ({}):", report.second_hop.len());
                for item in &report.second_hop {
                    let it = item.doc_type.as_deref().unwrap_or("-");
                    let _ = writeln!(
                        out,
                        "  {}  {it}  via:{} in:{}  {}",
                        item.rel_path, item.shared, item.in_degree, item.title
                    );
                }
            }
        }
        GraphAction::Hubs {
            under,
            tag,
            doc_type,
            limit,
        } => {
            let hubs =
                idx.graph_hubs(under.as_deref(), tag.as_deref(), doc_type.as_deref(), limit)?;
            for item in hubs {
                let t = item.doc_type.as_deref().unwrap_or("-");
                let tags = if item.tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", item.tags.join(", "))
                };
                let _ = writeln!(
                    out,
                    "{}  {t}  in:{} out:{}  {}{tags}",
                    item.rel_path, item.in_degree, item.out_degree, item.title
                );
            }
        }
        GraphAction::Tags { under, limit, all } => {
            let cap = (!all).then_some(limit);
            let tags = idx.graph_tags(under.as_deref(), cap)?;
            for (tag, count) in tags {
                let _ = writeln!(out, "{count:>4}  {tag}");
            }
        }
        GraphAction::Bridges { limit } => {
            let bridges = idx.graph_bridges(limit)?;
            for item in bridges {
                let t = item.doc_type.as_deref().unwrap_or("-");
                let _ = writeln!(
                    out,
                    "{}  {t}  edges:{} in:{}  {}  [{}]",
                    item.rel_path,
                    item.cross_edges,
                    item.in_degree,
                    item.title,
                    item.domains.join(" ↔ ")
                );
            }
        }
    }
    Ok(out)
}

fn find(
    store: &Store,
    places: &Places,
    home: &Path,
    vault: &Path,
    args: FindArgs,
) -> Result<String> {
    let words: Vec<String> = args
        .words
        .iter()
        .flat_map(|word| word.split_whitespace())
        .map(String::from)
        .collect();
    let parsed_status = match args.status.as_deref() {
        None => None,
        Some(raw) => match DocStatus::parse(raw) {
            Some(status) => Some(status),
            None => bail!("invalid --status `{raw}` (expected draft, stable, or deprecated)"),
        },
    };
    let has_note_filters = args.notes
        || args.under.is_some()
        || !args.tags.is_empty()
        || args.doc_type.is_some()
        || parsed_status.is_some()
        || args.unmapped;
    if words.is_empty() && !has_note_filters {
        bail!(
            "nothing to look for (pass words, or --notes/--under/--tag/--type/--status/--unmapped)"
        );
    }

    let note_limit = if args.all {
        None
    } else if let Some(n) = args.limit {
        Some(n)
    } else if has_note_filters {
        Some(FILTERED_NOTE_LIMIT)
    } else {
        Some(MIXED_NOTE_LIMIT)
    };

    let wiki_result = if vault.join(wiki::NOTES_DIR).exists() {
        let idx = WikiIndex::open_synced(home, vault)?;
        idx.search(&SearchFilter {
            words: words.clone(),
            tags: args.tags,
            doc_type: args.doc_type,
            status: parsed_status,
            unmapped_only: args.unmapped,
            under_map: args.under,
            limit: note_limit,
        })?
    } else {
        index::SearchResult {
            total: 0,
            hits: Vec::new(),
        }
    };

    if has_note_filters {
        let noun = if wiki_result.total == 1 {
            "note"
        } else {
            "notes"
        };
        let mut out = format!("{FIND_HEADER} {} {noun}", wiki_result.total);
        if wiki_result.hits.len() < wiki_result.total {
            let _ = write!(out, "; showing {}", wiki_result.hits.len());
        }
        out.push('\n');
        for hit in &wiki_result.hits {
            let _ = writeln!(out, "{}", format_search_hit(hit));
        }
        return Ok(out);
    }

    let entries = store.load()?;
    let asking = session().map(|session| session.id);
    let found = places.find(&words, asking.as_deref(), HITS)?;

    let has_all = |text: &str| {
        let text = text.to_lowercase();
        words.iter().all(|word| text.contains(&word.to_lowercase()))
    };
    let mut out = format!(
        "{FIND_HEADER} {} matches in {} places",
        found.total, found.sessions
    );
    if found.total > 0 && found.words < words.len() {
        let _ = write!(
            out,
            ", each with only {} of the {} words",
            found.words,
            words.len()
        );
    }
    if found.hits.len() < found.total {
        let _ = write!(out, "; showing {}", found.hits.len());
    }
    if wiki_result.total > 0 {
        let noun = if wiki_result.total == 1 {
            "wiki note"
        } else {
            "wiki notes"
        };
        let _ = write!(out, " (+ {} {noun})", wiki_result.total);
    }
    out.push('\n');
    for hit in &wiki_result.hits {
        let _ = writeln!(out, "{}", format_search_hit(hit));
    }
    let overflow = wiki_result.total.saturating_sub(wiki_result.hits.len());
    if overflow > 0 {
        let _ = writeln!(
            out,
            "... +{overflow} more wiki notes (use `nota find --notes --limit {} ...`)",
            wiki_result.total
        );
    }
    for (entry, name) in entries.names().filter(|(entry, name)| {
        has_all(&format!("{} {} {}", entry.id, name.is, name.also.join(" ")))
    }) {
        let _ = writeln!(out, "{}", definition(entry, name));
    }
    for (entry, log) in entries.logs() {
        if has_all(&format!(
            "{} {} {}",
            log.what,
            log.tags.join(" "),
            log.see.as_deref().unwrap_or("")
        )) {
            let d = log.day.unwrap_or_else(|| day(entry.ts));
            let _ = writeln!(out, "{}  {d}  log: {}", entry.id, log.what);
        }
    }
    for (entry, fact) in entries.active_facts() {
        if has_all(&fact.what) {
            let _ = writeln!(
                out,
                "{}  {}  unreviewed fact: {}",
                entry.id,
                day(entry.ts),
                fact.what
            );
        }
    }
    for (entry, save) in entries.saves() {
        if has_all(&format!(
            "{} {} {}",
            save.what,
            save.why.as_deref().unwrap_or(""),
            save.quote.as_deref().unwrap_or("")
        )) {
            let _ = writeln!(out, "{}  {}  saved: {}", entry.id, day(entry.ts), save.what);
        }
    }
    for (entry, card) in entries.cards() {
        if has_all(&format!(
            "{} {} {} {}",
            card.prompt,
            card.answer,
            card.deck.as_deref().unwrap_or(""),
            card.notes.as_deref().unwrap_or("")
        )) {
            let _ = writeln!(
                out,
                "{}  {}  card: {}",
                entry.id,
                day(entry.ts),
                first_line(&card.prompt)
            );
        }
    }
    for hit in &found.hits {
        let day = hit.at.map(|at| day(at).to_string()).unwrap_or_default();
        let _ = writeln!(
            out,
            "{}  {day}  {}  {}\n    {}",
            hit.pointer,
            hit.project,
            hit.who.label(),
            hit.snippet
        );
    }
    Ok(out)
}

fn open(
    store: &Store,
    places: &Places,
    home: &Path,
    vault: &Path,
    what: &str,
    context: usize,
) -> Result<String> {
    let entries = store.load()?;
    if let Some((entry, save)) = entries.save(what) {
        return Ok(show_save(entry, save));
    }
    if let Some((entry, log)) = entries.log(what) {
        return Ok(show_log(entry, log));
    }
    if let Some((entry, fact)) = entries.fact(what) {
        return Ok(show_fact(entry, fact));
    }
    if let Some((entry, card)) = entries.card(what) {
        let reviews = store.load_reviews()?;
        let stages = replay_events(&reviews, &FsrsConfig::default());
        let stage = stages.get(&entry.id).copied().unwrap_or(CardStage::New);
        return Ok(show_card(entry, card, stage, Timestamp::now()));
    }
    if let Some((entry, name)) = entries.name(what) {
        return Ok(definition(entry, name) + "\n");
    }
    // `<session>:<line>`, or `<session>:<line>.<turn>` in a digest.
    let pointer = what.rsplit_once(':').and_then(|(id, place)| {
        let (line, turn) = match place.split_once('.') {
            Some((line, turn)) => (line, Some(turn.parse::<usize>().ok()?)),
            None => (place, None),
        };
        Some((id, line.parse::<usize>().ok()?, turn))
    });
    let Some((id, line, turn)) = pointer else {
        if vault.join(wiki::NOTES_DIR).exists() {
            let idx = WikiIndex::open_synced(home, vault)?;
            if let Some(rel) = idx.resolve_for_open(what)? {
                let abs = vault.join(&rel);
                let content = std::fs::read_to_string(&abs)
                    .with_context(|| format!("reading {}", abs.display()))?;
                let mut out = format!("# {rel}\n\n{content}");
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                return Ok(out);
            }
        }
        bail!("{what} is not a pointer, a saved item, a log entry, a fact, a card, or a name");
    };
    if id.contains('/') {
        bail!("{id} is a file; read it directly, at line {line}");
    }
    let messages = match turn {
        Some(turn) => places.open_digest(id, line, turn, context)?,
        None => places.open(id, line, context)?,
    };
    let mut out = String::new();
    for (number, message) in messages {
        let place = match turn {
            Some(_) => format!("{line}.{number}"),
            None => number.to_string(),
        };
        let at = message.at.map(|at| {
            at.to_zoned_datetime(TimeZone::system())
                .strftime("%Y-%m-%d %H:%M")
                .to_string()
        });
        for (who, text) in message.parts {
            let _ = writeln!(
                out,
                "## {id}:{place}  {}  {}\n{}\n",
                at.as_deref().unwrap_or(""),
                who.label(),
                text.trim_end()
            );
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use store::CompilerStatus;

    fn vault_store(test: &str) -> (PathBuf, Store) {
        let vault = env::temp_dir().join(format!("nota-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&vault);
        std::fs::create_dir_all(&vault).unwrap();
        let store = Store::new(vault.join("data"), "h".into());
        (vault, store)
    }

    #[test]
    fn looking_up_several_names_changes_none_of_them() {
        let (_, store) = vault_store("lookup");
        let run = |args: &[&str]| {
            let cli = Cli::parse_from([&["nota", "name"], args].concat());
            let Some(Command::Name(args)) = cli.command else {
                unreachable!()
            };
            name(&store, args)
        };
        run(&["clio", "--is", "A music library.", "--also", "muse"]).unwrap();
        assert_eq!(
            run(&["Muse", "meret"]).unwrap(),
            "- clio: A music library.\n- meret: not defined\n"
        );
        assert!(run(&["clio", "meret", "--is", "Both."]).is_err());
        assert!(run(&["--gone"]).is_err());
        assert_eq!(run(&[]).unwrap(), "- clio: A music library.\n");
    }

    #[test]
    fn reminder_combines_saves_cards_compiler_errors_and_wiki_drafts() {
        let (vault, store) = vault_store("reminder");
        let now = Timestamp::now();
        assert_eq!(
            reminder(&store, &vault, "2027-01-04".parse().unwrap(), now).unwrap(),
            None
        );

        store
            .append(
                "s-0001".into(),
                By::You,
                Body::Save(Save {
                    what: "obshchina".into(),
                    why: None,
                    from: None,
                    quote: None,
                    state: State::Open,
                }),
            )
            .unwrap();
        store
            .append(
                "c-0001".into(),
                By::You,
                Body::Card(Card {
                    prompt: "Q".into(),
                    answer: "A".into(),
                    deck: None,
                    notes: None,
                    from: None,
                    suspended: false,
                }),
            )
            .unwrap();
        store
            .save_compiler_status(&CompilerStatus {
                host: "amarna".into(),
                last_run_at: Some(now),
                last_ok_at: None,
                ok: false,
                error: Some("omp timed out".into()),
                ..Default::default()
            })
            .unwrap();
        std::fs::create_dir_all(vault.join("notes")).unwrap();
        std::fs::write(
            vault.join("notes/20270104T000000--okf.md"),
            "---\ntitle: OKF\ntype: concept\nstatus: draft\ndescription: OKF draft.\n---\n\n# OKF\n",
        )
        .unwrap();

        let text = reminder(&store, &vault, "2027-01-04".parse().unwrap(), now)
            .unwrap()
            .unwrap();
        assert!(text.contains("You saved: obshchina"));
        assert!(text.contains("1 card due (`nota review`)."));
        assert!(text.contains("Wiki compiler failed on amarna"));
        assert!(text.contains("omp timed out"));
        assert!(text.contains("Wiki: 1 draft page, 1 unmapped (`nota check` / `/tend`)."));
    }

    #[test]
    fn card_promote_marks_save_done_and_review_undo_restores_due() {
        let (_, store) = vault_store("promote");
        store
            .append(
                "s-0001".into(),
                By::You,
                Body::Save(Save {
                    what: "obshchina".into(),
                    why: None,
                    from: None,
                    quote: None,
                    state: State::Open,
                }),
            )
            .unwrap();

        let added = card_add(
            &store,
            CardAddArgs {
                prompt: "What is obshchina?".into(),
                answer: "Russian peasant commune".into(),
                deck: Some("history".into()),
                notes: None,
                from: None,
                promote: Some("s-0001".into()),
            },
        )
        .unwrap();
        let card_id = added.split_whitespace().next().unwrap().to_string();
        assert!(card_id.starts_with("c-"));

        let entries = store.load().unwrap();
        assert_eq!(entries.save("s-0001").unwrap().1.state, State::Done);
        assert_eq!(
            entries.card(&card_id).unwrap().1.from.as_deref(),
            Some("s-0001")
        );

        let rated = review(
            &store,
            ReviewArgs {
                deck: None,
                limit: None,
                card: Some(card_id.clone()),
                rate: Some(Rating::Good),
                undo: None,
            },
        )
        .unwrap();
        assert!(rated.contains("rated Good"));

        let undone = review(
            &store,
            ReviewArgs {
                deck: None,
                limit: None,
                card: None,
                rate: None,
                undo: Some(card_id.clone()),
            },
        )
        .unwrap();
        assert!(undone.contains("review undone"));

        let stages = replay_events(&store.load_reviews().unwrap(), &FsrsConfig::default());
        assert!(!stages.contains_key(&card_id));
    }
}
