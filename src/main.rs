//! `nota`: names, saved items, FSRS cards, and past sessions, for one person and their agents.

mod fsrs;
mod record;
mod store;

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as _;
use std::io::{self, BufRead, ErrorKind, Write as _};
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use jiff::{Timestamp, ZonedDateTime, civil::Date, tz::TimeZone};
use serde_json::json;

use fsrs::{
    CardStage, FsrsConfig, Rating, ReviewEvent, count_reviewed_on_day, format_duration,
    last_active_review_ts, preview_intervals, replay_events, step,
};
use record::{FIND_HEADER, ID_PREFIX, Places};
use store::{
    Body, By, CARD_MAX, Card, DECK_MAX, Entries, Entry, LINE_MAX, Name, QUOTE_MAX, Save, State,
    Store, multiline, one_line,
};

const HITS: usize = 10;

/// Names, saved items, FSRS cards, and past sessions. Alone, it lists what is waiting.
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
    /// Save something for later, or change a saved item by its ID
    Save(SaveArgs),
    /// Manage FSRS flash cards
    Card(CardCmd),
    /// Review due flash cards with FSRS-4.5
    Review(ReviewArgs),
    /// Search past sessions, Markdown notes, saved items, cards, and names
    Find {
        /// Words to look for; a match has all of them, in any order
        #[arg(required = true)]
        words: Vec<String>,
    },
    /// Show a search result, saved item, card, or name in full
    Open {
        /// A pointer from `nota find`, a saved item's ID, a card's ID, or a name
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
    },
    /// Print one waiting item and/or due card count for the human; for harnesses
    #[command(hide = true)]
    Reminder,
}

#[derive(Clone, Copy, ValueEnum)]
enum Harness {
    Claude,
    Agy,
}

impl Harness {
    fn wrap(self, text: &str) -> String {
        match self {
            Harness::Claude => json!({
                "hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}
            }),
            Harness::Agy => json!({"injectSteps": [{"systemMessage": {"systemMessage": text}}]}),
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

struct Session {
    id: String,
    pointer: String,
}

fn session() -> Option<Session> {
    let id = env::var("PI_SESSION_ID").ok()?;
    let lines = std::fs::read(env::var("PI_SESSION_FILE").ok()?)
        .ok()?
        .iter()
        .filter(|&&b| b == b'\n')
        .count();
    let pointer = format!("{}:{lines}", id.get(..ID_PREFIX).unwrap_or(&id));
    Some(Session { id, pointer })
}

fn by() -> By {
    let is_agent = ["PI_SESSION_ID", "CLAUDECODE", "AGENT"]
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
    let places = Places { home, vault };

    let output = match cli.command {
        None => overview(&store)?,
        Some(Command::Name(args)) => name(&store, args)?,
        Some(Command::Save(args)) => save(&store, args)?,
        Some(Command::Card(cmd)) => card(&store, cmd)?,
        Some(Command::Review(args)) => review(&store, args)?,
        Some(Command::Find { words }) => find(&store, &places, &words)?,
        Some(Command::Open { what, context }) => open(&store, &places, &what, context)?,
        Some(Command::Rules { subagent, harness }) => {
            let rules = rules(&store.load()?, subagent);
            match harness {
                Some(harness) => harness.wrap(&rules),
                None => rules,
            }
        }
        Some(Command::Reminder) => reminder(&store, today(), Timestamp::now())?.unwrap_or_default(),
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

fn reminder(store: &Store, today: Date, now: Timestamp) -> Result<Option<String>> {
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
    let _ = writeln!(
        out,
        "{} waiting, {} saved in all, {} names, {} due / {} cards",
        waiting.len(),
        entries.saves().count(),
        entries.names().count(),
        due,
        cards,
    );
    Ok(out)
}

fn rules(entries: &Entries, subagent: bool) -> String {
    let mut out = "# Nota\n\n`nota` keeps names, saved items, flash cards, and past sessions.\n\n"
        .to_string();
    let names: Vec<&str> = sorted_names(entries)
        .iter()
        .map(|(entry, _)| entry.id.as_str())
        .collect();
    if !names.is_empty() {
        let _ = writeln!(
            out,
            "- These names mean something particular here, whatever else they mean elsewhere: {}. \
             Before relying on one you haven't seen explained, look it up: `nota name <name>...`.",
            names.join(", ")
        );
    }
    out.push_str(
        "- Before answering about earlier work or personal notes: `nota find <words>`, then `nota open <pointer>` (or read a matched Markdown file directly).\n",
    );
    if !subagent {
        out.push_str(MAIN_AGENT_RULES);
    }
    out
}

const MAIN_AGENT_RULES: &str = r#"- When you encounter an unlisted local proper noun (a host, personal repo, custom tool, or cross-project term a fresh model wouldn't know or would misread), define it while piggybacking on a shell step you're already running: `nota name <name> --is "<one-line meaning>"`. Never add repo-internal symbols, flags, or filenames.
- Asked to save something for later? Do that the same way: `nota save "<what>" --why "<their reason>"`. Save only what the user asks you to.
- Asked to make a flash card? Use `nota card add --prompt "<prompt>" --answer "<answer>"` (optionally `--deck "<deck>"`).
- The user may be shown a saved item or due-card count when a session starts; you aren't. If they mention a saved item, `nota` lists what's waiting. Then `nota save <id>` with `--done`, `--drop`, or `--later <date>` (in three days, unless they say).
- Plain Markdown notes live in `$MEMORY_DIR` (`~/wiki`). Edit them only when asked.
"#;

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

fn find(store: &Store, places: &Places, words: &[String]) -> Result<String> {
    let words: Vec<String> = words
        .iter()
        .flat_map(|word| word.split_whitespace())
        .map(String::from)
        .collect();
    if words.is_empty() {
        bail!("nothing to look for");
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
    out.push('\n');
    for (entry, name) in entries.names().filter(|(entry, name)| {
        has_all(&format!("{} {} {}", entry.id, name.is, name.also.join(" ")))
    }) {
        let _ = writeln!(out, "{}", definition(entry, name));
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

fn open(store: &Store, places: &Places, what: &str, context: usize) -> Result<String> {
    let entries = store.load()?;
    if let Some((entry, save)) = entries.save(what) {
        return Ok(show_save(entry, save));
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
    let pointer = what
        .rsplit_once(':')
        .and_then(|(id, line)| Some((id, line.parse::<usize>().ok()?)));
    let Some((id, line)) = pointer else {
        bail!("{what} is not a pointer, a saved item, a card, or a name");
    };
    if id.contains('/') {
        bail!("{id} is a file; read it directly, at line {line}");
    }
    let mut out = String::new();
    for (line, message) in places.open(id, line, context)? {
        let at = message.at.map(|at| {
            at.to_zoned_datetime(TimeZone::system())
                .strftime("%Y-%m-%d %H:%M")
                .to_string()
        });
        for (who, text) in message.parts {
            let _ = writeln!(
                out,
                "## {id}:{line}  {}  {}\n{}\n",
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

    fn store(test: &str) -> Store {
        let dir = env::temp_dir().join(format!("nota-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Store::new(dir, "h".into())
    }

    #[test]
    fn looking_up_several_names_changes_none_of_them() {
        let store = store("lookup");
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
    fn reminder_combines_rotating_save_and_due_cards() {
        let store = store("reminder");
        let now = Timestamp::now();
        assert_eq!(
            reminder(&store, "2027-01-04".parse().unwrap(), now).unwrap(),
            None
        );

        let save_entry = Save {
            what: "obshchina".into(),
            why: None,
            from: None,
            quote: None,
            state: State::Open,
        };
        store
            .append("s-0001".into(), By::You, Body::Save(save_entry))
            .unwrap();
        let card_entry = Card {
            prompt: "Q".into(),
            answer: "A".into(),
            deck: None,
            notes: None,
            from: None,
            suspended: false,
        };
        store
            .append("c-0001".into(), By::You, Body::Card(card_entry))
            .unwrap();

        let text = reminder(&store, "2027-01-04".parse().unwrap(), now)
            .unwrap()
            .unwrap();
        assert!(text.contains("You saved: obshchina"));
        assert!(text.contains("1 card due (`nota review`)."));
    }

    #[test]
    fn card_promote_marks_save_done_and_review_undo_restores_due() {
        let store = store("promote");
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
