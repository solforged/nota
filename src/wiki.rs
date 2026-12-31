//! OKF v0.3 frontmatter parsing, structural validation, deterministic Markdown
//! rendering (`glossary.md`, `daily/`, and bounded root `index.md`), recursive
//! Map hierarchy analysis, and thin/rich wake context.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::fmt::{self, Write as _};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};
use saphyr::{AnnotatedMapping, AnnotatedSequence, LoadableYamlNode, MarkedYaml, Scalar, YamlData};

use crate::store::{Entries, Entry, Log, Name};

pub const NOTES_DIR: &str = "notes";
const LEGACY_DIRS: &[&str] = &[
    "projects",
    "concepts",
    "entities",
    "investigations",
    "interests",
];
const CANONICAL_TYPES: &[&str] = &[
    "map",
    "project",
    "investigation",
    "claim",
    "debate",
    "reference",
    "concept",
    "entity",
    "profile",
    "daily",
    "status",
];
pub const ENTRY_TYPES: &[&str] = &["map", "project", "investigation"];
const EMERGENT_HUB_MIN_BACKLINKS: usize = 4;
const EMERGENT_CLUSTER_MIN_BACKLINKS: usize = 2;
const MAX_EMERGENT_HUBS: usize = 5;
const MAX_ROOT_TAGS: usize = 20;
const MAX_ROOT_PROJECTS: usize = 8;
const MAX_ROOT_INVESTIGATIONS: usize = 8;
const MAX_DOMAIN_DESC_CHARS: usize = 100;
pub const OVERSIZED_MAP_LINKS: usize = 35;

const USER_SNAPSHOT_MAX: usize = 1_200;
const NOW_MAX: usize = 1_500;
const INDEX_MAX: usize = 4_500;
const DAILY_RICH_MAX: usize = 2_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocStatus {
    Draft,
    Stable,
    Deprecated,
}

impl DocStatus {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "draft" => Some(DocStatus::Draft),
            "stable" => Some(DocStatus::Stable),
            "deprecated" => Some(DocStatus::Deprecated),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DocStatus::Draft => "draft",
            DocStatus::Stable => "stable",
            DocStatus::Deprecated => "deprecated",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verification {
    pub by: String,
    pub at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrontmatterIssue {
    LegacyKey { key: String, line: usize },
    IncompleteVerification { line: usize, missing: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Frontmatter {
    pub okf_version: Option<String>,
    pub title: Option<String>,
    pub doc_type: Option<String>,
    pub status: Option<DocStatus>,
    pub status_raw: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub aliases: Vec<String>,
    pub sources: Vec<String>,
    pub parent: Option<String>,
    pub generated_by: Option<String>,
    pub generated_at: Option<String>,
    pub updated_at: Option<String>,
    pub verified: Vec<Verification>,
    pub stale_after: Option<String>,
    pub superseded_by: Option<String>,
    pub issues: Vec<FrontmatterIssue>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FrontmatterParseError {
    line: usize,
    message: String,
}

impl fmt::Display for FrontmatterParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FrontmatterParseError {}

#[derive(Clone, Debug)]
pub struct ParsedDoc<'a> {
    pub frontmatter: Option<Frontmatter>,
    pub body: &'a str,
    pub body_start_line: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    pub path: String,
    pub line: usize,
    pub severity: Severity,
    pub message: String,
}

#[derive(Clone, Debug, Default)]
pub struct CheckReport {
    pub pages_checked: usize,
    pub draft_pages: usize,
    pub stable_pages: usize,
    pub stale_pages: usize,
    pub changed_since_verified: usize,
    pub unmapped_notes: usize,
    pub oversized_maps: usize,
    pub issues: Vec<Issue>,
}

impl CheckReport {
    pub fn error_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == Severity::Error)
            .count()
    }

    pub fn warning_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == Severity::Warning)
            .count()
    }
}

#[derive(Clone, Debug, Default)]
pub struct RenderReport {
    pub written: Vec<PathBuf>,
    pub unchanged: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeMode {
    Auto,
    Thin,
    Rich,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FoundLink {
    Wikilink { line: usize, raw: String },
    Markdown { line: usize, target: String },
}

/// Parses optional YAML 1.2 frontmatter (`--- ... ---`) at the top of a Markdown file.
pub fn parse_markdown(text: &str) -> Result<ParsedDoc<'_>> {
    let rest = if let Some(after) = text.strip_prefix("---\n") {
        after
    } else if let Some(after) = text.strip_prefix("---\r\n") {
        after
    } else {
        return Ok(ParsedDoc {
            frontmatter: None,
            body: text,
            body_start_line: 1,
        });
    };

    let mut fm_end_offset = None;
    let mut body_offset = None;
    let mut line_no = 2usize;
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\r', '\n']);
        if bare == "---" {
            fm_end_offset = Some(offset);
            body_offset = Some(offset + line.len());
            break;
        }
        offset += line.len();
        line_no += 1;
    }
    // Handle closing `---` at EOF without trailing newline.
    if fm_end_offset.is_none() && rest[offset..].trim_end_matches(['\r', '\n']) == "---" {
        fm_end_offset = Some(offset);
        body_offset = Some(rest.len());
    }

    let (Some(fm_end), Some(body_start)) = (fm_end_offset, body_offset) else {
        return Err(FrontmatterParseError {
            line: 1,
            message: "unterminated YAML frontmatter (missing closing `---`)".into(),
        }
        .into());
    };

    let yaml = &rest[..fm_end];
    let fm = parse_frontmatter_yaml(yaml).map_err(anyhow::Error::new)?;
    Ok(ParsedDoc {
        frontmatter: Some(fm),
        body: &rest[body_start..],
        body_start_line: line_no + 1,
    })
}

fn parse_frontmatter_yaml(yaml: &str) -> std::result::Result<Frontmatter, FrontmatterParseError> {
    let docs = MarkedYaml::load_from_str(yaml).map_err(|err| FrontmatterParseError {
        line: err.marker().line() + 1,
        message: format!("invalid YAML frontmatter: {}", err.info()),
    })?;
    let Some(root) = docs.first() else {
        return Ok(Frontmatter::default());
    };
    let Some(mapping) = yaml_mapping(root) else {
        if matches!(root.data, YamlData::Value(Scalar::Null)) {
            return Ok(Frontmatter::default());
        }
        return Err(FrontmatterParseError {
            line: root.span.start.line() + 1,
            message: "invalid YAML frontmatter: root must be a mapping".into(),
        });
    };

    let mut fm = Frontmatter::default();
    for (key_node, value_node) in mapping {
        let Some(key) = yaml_scalar(key_node) else {
            continue;
        };
        let line = key_node.span.start.line() + 1;
        match key.as_str() {
            "okf_version" => fm.okf_version = yaml_scalar(value_node),
            "title" => fm.title = yaml_scalar(value_node),
            "type" => fm.doc_type = yaml_scalar(value_node),
            "status" => {
                if let Some(scalar) = yaml_scalar(value_node) {
                    fm.status = DocStatus::parse(&scalar);
                    fm.status_raw = Some(scalar);
                }
            }
            "description" => fm.description = yaml_scalar(value_node),
            "tags" => fm.tags = yaml_string_list(value_node),
            "aliases" => fm.aliases = yaml_string_list(value_node),
            "sources" => fm.sources = yaml_string_list(value_node),
            "parent" => fm.parent = yaml_scalar(value_node),
            "generated" => {
                let Some(generated) = yaml_mapping(value_node) else {
                    continue;
                };
                for (subkey_node, subvalue_node) in generated {
                    let Some(subkey) = yaml_scalar(subkey_node) else {
                        continue;
                    };
                    match subkey.as_str() {
                        "by" => fm.generated_by = yaml_scalar(subvalue_node),
                        "at" => fm.generated_at = yaml_scalar(subvalue_node),
                        _ => {}
                    }
                }
            }
            "updated_at" => fm.updated_at = yaml_scalar(value_node),
            "verified" => parse_verified(value_node, &mut fm),
            "stale_after" => fm.stale_after = yaml_scalar(value_node),
            "superseded_by" => fm.superseded_by = yaml_scalar(value_node),
            "verified_at" | "verified_by" | "trust" => {
                fm.issues.push(FrontmatterIssue::LegacyKey { key, line });
            }
            _ => {}
        }
    }

    Ok(fm)
}

fn yaml_scalar(node: &MarkedYaml<'_>) -> Option<String> {
    match &node.data {
        YamlData::Value(Scalar::String(value)) => (!value.is_empty()).then(|| value.to_string()),
        YamlData::Value(Scalar::Boolean(value)) => Some(value.to_string()),
        YamlData::Value(Scalar::Integer(value)) => Some(value.to_string()),
        YamlData::Value(Scalar::FloatingPoint(value)) => Some(value.to_string()),
        YamlData::Value(Scalar::Null) => None,
        YamlData::Tagged(_, inner) => yaml_scalar(inner),
        _ => None,
    }
}

fn yaml_mapping<'a, 'input>(
    node: &'a MarkedYaml<'input>,
) -> Option<&'a AnnotatedMapping<'input, MarkedYaml<'input>>> {
    match &node.data {
        YamlData::Mapping(mapping) => Some(mapping),
        YamlData::Tagged(_, inner) => yaml_mapping(inner),
        _ => None,
    }
}

fn yaml_sequence<'a, 'input>(
    node: &'a MarkedYaml<'input>,
) -> Option<&'a AnnotatedSequence<MarkedYaml<'input>>> {
    match &node.data {
        YamlData::Sequence(items) => Some(items),
        YamlData::Tagged(_, inner) => yaml_sequence(inner),
        _ => None,
    }
}

fn yaml_string_list(node: &MarkedYaml<'_>) -> Vec<String> {
    if let Some(items) = yaml_sequence(node) {
        return items.iter().filter_map(yaml_scalar).collect();
    }
    yaml_scalar(node).into_iter().collect()
}

fn parse_verified(node: &MarkedYaml<'_>, fm: &mut Frontmatter) {
    match &node.data {
        YamlData::Value(Scalar::Null) => return,
        YamlData::Value(Scalar::String(value)) if value.is_empty() => return,
        _ => {}
    }
    if let Some(items) = yaml_sequence(node) {
        for item in items {
            parse_verified_event(item, fm);
        }
    } else if yaml_mapping(node).is_some() {
        parse_verified_event(node, fm);
    } else {
        fm.issues.push(FrontmatterIssue::IncompleteVerification {
            line: node.span.start.line() + 1,
            missing: "`by` and `at`".into(),
        });
    }
}

fn parse_verified_event(node: &MarkedYaml<'_>, fm: &mut Frontmatter) {
    let line = node.span.start.line() + 1;
    let Some(mapping) = yaml_mapping(node) else {
        fm.issues.push(FrontmatterIssue::IncompleteVerification {
            line,
            missing: "`by` and `at`".into(),
        });
        return;
    };
    let mut by = None;
    let mut at = None;
    for (key_node, value_node) in mapping {
        let Some(key) = yaml_scalar(key_node) else {
            continue;
        };
        match key.as_str() {
            "by" => by = yaml_scalar(value_node),
            "at" => at = yaml_scalar(value_node),
            _ => {}
        }
    }
    match (by, at) {
        (Some(by), Some(at)) => fm.verified.push(Verification { by, at }),
        (by, at) => {
            let missing = match (by.is_some(), at.is_some()) {
                (true, false) => "`at`",
                (false, true) => "`by`",
                _ => "`by` and `at`",
            };
            fm.issues.push(FrontmatterIssue::IncompleteVerification {
                line,
                missing: missing.into(),
            });
        }
    }
}

fn parse_timestamp_or_date(raw: &str) -> Option<(Timestamp, Date)> {
    if let Ok(ts) = raw.parse::<Timestamp>() {
        let date = ts.to_zoned_datetime(TimeZone::system()).date();
        return Some((ts, date));
    }
    if let Ok(date) = raw.parse::<Date>() {
        let ts = format!("{date}T00:00:00Z").parse::<Timestamp>().ok()?;
        return Some((ts, date));
    }
    None
}

fn extract_links(body: &str, start_line: usize) -> Vec<FoundLink> {
    let mut links = Vec::new();
    let mut fence: Option<(char, usize)> = None;

    for (idx, line) in body.lines().enumerate() {
        let line_no = start_line + idx;
        let trimmed = line.trim_start();
        if let Some((fch, flen)) = fence {
            let run = trimmed.chars().take_while(|&c| c == fch).count();
            if run >= flen && trimmed[run..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if let Some(first) = trimmed.chars().next()
            && (first == '`' || first == '~')
        {
            let run = trimmed.chars().take_while(|&c| c == first).count();
            if run >= 3 {
                fence = Some((first, run));
                continue;
            }
        }

        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            // Skip inline code spans (`...`, ``...``, etc.).
            if bytes[i] == b'`' {
                let tick_start = i;
                while i < bytes.len() && bytes[i] == b'`' {
                    i += 1;
                }
                let tick_len = i - tick_start;
                let mut found_close = false;
                while i < bytes.len() {
                    if bytes[i] == b'`' {
                        let close_start = i;
                        while i < bytes.len() && bytes[i] == b'`' {
                            i += 1;
                        }
                        if i - close_start == tick_len {
                            found_close = true;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                if !found_close {
                    break;
                }
                continue;
            }

            // Detect forbidden [[wikilinks]].
            if bytes[i] == b'['
                && i + 1 < bytes.len()
                && bytes[i + 1] == b'['
                && let Some(end_rel) = line[i + 2..].find("]]")
            {
                let raw = line[i..i + 2 + end_rel + 2].to_string();
                links.push(FoundLink::Wikilink { line: line_no, raw });
                i += 2 + end_rel + 2;
                continue;
            }

            // Detect standard Markdown links `[text](target)`.
            if bytes[i] == b'['
                && let Some(close_bracket_rel) = find_closing_bracket(line, i + 1)
            {
                let close_bracket = i + 1 + close_bracket_rel;
                if close_bracket + 1 < bytes.len()
                    && bytes[close_bracket + 1] == b'('
                    && let Some(close_paren_rel) = find_closing_paren(line, close_bracket + 2)
                {
                    let target = line[close_bracket + 2..close_bracket + 2 + close_paren_rel]
                        .trim()
                        .to_string();
                    if !target.is_empty() {
                        links.push(FoundLink::Markdown {
                            line: line_no,
                            target,
                        });
                    }
                    i = close_bracket + 2 + close_paren_rel + 1;
                    continue;
                }
            }
            i += 1;
        }
    }

    links
}

fn find_closing_bracket(line: &str, start: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut depth = 1usize;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i - start);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn find_closing_paren(line: &str, start: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut depth = 1usize;
    let mut i = start;
    while i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'<' {
        let mut closed = false;
        i += 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2,
                b'>' => {
                    i += 1;
                    closed = true;
                    break;
                }
                _ => i += 1,
            }
        }
        if !closed {
            return None;
        }
    }
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i - start);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn angle_destination(rest: &str) -> Option<&str> {
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'>' => return Some(&rest[..i]),
            _ => i += 1,
        }
    }
    None
}

fn unescape_destination(target: &str) -> String {
    let mut out = String::with_capacity(target.len());
    let mut chars = target.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.peek().copied() {
                Some(next) if next.is_ascii_punctuation() => {
                    chars.next();
                    out.push(next);
                }
                _ => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn clean_link_target(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let path_part = if let Some(rest) = trimmed.strip_prefix('<') {
        unescape_destination(angle_destination(rest).unwrap_or(rest))
    } else {
        let first = trimmed.split_whitespace().next().unwrap_or("");
        unescape_destination(first)
    };
    if path_part.is_empty()
        || path_part.starts_with('#')
        || path_part.starts_with("http://")
        || path_part.starts_with("https://")
        || path_part.starts_with("mailto:")
        || path_part.starts_with("file://")
        || path_part.starts_with("data:")
    {
        return None;
    }
    let without_anchor = path_part.split('#').next().unwrap_or("");
    (!without_anchor.is_empty()).then(|| without_anchor.to_string())
}

fn normalize_relative(base: &Path, target: &str) -> Option<PathBuf> {
    let joined = base.join(target);
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Normal(part) => out.push(part),
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

pub fn collect_markdown_files(vault: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, is_root: bool, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.starts_with('.') {
                continue;
            }
            if is_root && matches!(name.as_ref(), "data" | "vocabulary" | "spool") {
                continue;
            }
            if path.is_dir() {
                walk(&path, false, out);
            } else if path.extension().is_some_and(|ext| ext == "md") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    if vault.exists() {
        walk(vault, true, &mut out);
    }
    out.sort_unstable();
    out
}

fn is_reserved_path(rel: &Path) -> bool {
    let file_name = rel.file_name().and_then(|s| s.to_str()).unwrap_or("");
    file_name == "index.md" || rel == Path::new("log.md")
}

fn is_daily_path(rel: &Path) -> bool {
    rel.starts_with("daily") && rel != Path::new("daily/index.md")
}

fn is_note_path(rel: &Path) -> bool {
    rel.starts_with(NOTES_DIR) && rel != Path::new("notes/index.md")
}

fn legacy_dir_of(rel: &Path) -> Option<&'static str> {
    let first = rel.components().next()?.as_os_str().to_str()?;
    LEGACY_DIRS.iter().copied().find(|&dir| dir == first)
}

fn is_valid_tag(tag: &str) -> bool {
    if tag.is_empty() {
        return false;
    }
    let bytes = tag.as_bytes();
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    let mut prev_hyphen = false;
    for &b in bytes {
        if b == b'-' {
            if prev_hyphen {
                return false;
            }
            prev_hyphen = true;
        } else if b.is_ascii_lowercase() || b.is_ascii_digit() {
            prev_hyphen = false;
        } else {
            return false;
        }
    }
    true
}

fn first_h1(body: &str) -> Option<String> {
    let mut fence: Option<(char, usize)> = None;
    for line in body.lines() {
        let trimmed = line.trim_start();
        if let Some((fch, flen)) = fence {
            let run = trimmed.chars().take_while(|&c| c == fch).count();
            if run >= flen && trimmed[run..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if let Some(first) = trimmed.chars().next()
            && (first == '`' || first == '~')
        {
            let run = trimmed.chars().take_while(|&c| c == first).count();
            if run >= 3 {
                fence = Some((first, run));
                continue;
            }
        }
        if let Some(h1) = line.strip_prefix("# ") {
            let t = h1.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Generates a collision-free UTC Denote timestamp (`YYYYMMDDTHHMMSS`), or a
/// full filename (`YYYYMMDDTHHMMSS--<slug>.md`) when `slug` is provided.
pub fn next_denote_id(vault: &Path, now: Timestamp, slug: Option<&str>) -> Result<String> {
    let mut existing = BTreeSet::new();
    let notes_dir = vault.join(NOTES_DIR);
    if let Ok(entries) = fs::read_dir(&notes_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.len() >= 15 && s.as_bytes()[8] == b'T' {
                existing.insert(s[..15].to_string());
            }
        }
    }
    let mut ts = now;
    let id = loop {
        let candidate = ts
            .to_zoned_datetime(TimeZone::UTC)
            .strftime("%Y%m%dT%H%M%S")
            .to_string();
        if !existing.contains(&candidate) {
            break candidate;
        }
        ts = ts
            .checked_add(SignedDuration::from_secs(1))
            .context("advancing denote timestamp")?;
    };
    if let Some(raw_slug) = slug {
        let clean = sanitize_slug(raw_slug);
        if clean.is_empty() {
            bail!("slug `{raw_slug}` has no ASCII letters or digits");
        }
        Ok(format!("{id}--{clean}.md"))
    } else {
        Ok(id)
    }
}

/// Validates OKF v0.3 frontmatter, strict relative links (forbidding `[[wikilinks]]`),
/// broken internal links, trust expiry (`verified`), and `stale_after`.
pub fn check_vault(vault: &Path, today: Date) -> Result<CheckReport> {
    let mut report = CheckReport::default();
    let files = collect_markdown_files(vault);

    for path in files {
        let rel = path.strip_prefix(vault).unwrap_or(&path);
        let rel_str = rel.display().to_string();
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        report.pages_checked += 1;

        let parsed = match parse_markdown(&text) {
            Ok(doc) => doc,
            Err(err) => {
                let line = err
                    .downcast_ref::<FrontmatterParseError>()
                    .map_or(1, |e| e.line);
                report.issues.push(Issue {
                    path: rel_str,
                    line,
                    severity: Severity::Error,
                    message: err.to_string(),
                });
                continue;
            }
        };

        let reserved = is_reserved_path(rel);
        let daily = is_daily_path(rel);
        let note = is_note_path(rel);
        let parent_rel = rel.parent().unwrap_or(Path::new(""));

        if let Some(legacy_dir) = legacy_dir_of(rel) {
            report.issues.push(Issue {
                path: rel_str.clone(),
                line: 1,
                severity: Severity::Warning,
                message: format!(
                    "legacy folder `{legacy_dir}/`; move pages into flat `notes/` (or root `glossary.md`)"
                ),
            });
        }

        if let Some(fm) = &parsed.frontmatter {
            for note in &fm.issues {
                match note {
                    FrontmatterIssue::LegacyKey { key, line } => report.issues.push(Issue {
                        path: rel_str.clone(),
                        line: *line,
                        severity: Severity::Error,
                        message: format!(
                            "`{key}` is not an OKF v0.3 field; replace it with `verified: [{{ by, at }}]`"
                        ),
                    }),
                    FrontmatterIssue::IncompleteVerification { line, missing } => {
                        report.issues.push(Issue {
                            path: rel_str.clone(),
                            line: *line,
                            severity: Severity::Warning,
                            message: format!("ignored `verified` event missing {missing}"),
                        });
                    }
                }
            }
        }

        if reserved {
            if let Some(fm) = &parsed.frontmatter
                && fm.doc_type.as_deref().is_some_and(|t| !t.is_empty())
            {
                report.issues.push(Issue {
                    path: rel_str.clone(),
                    line: 1,
                    severity: Severity::Error,
                    message: "reserved index.md / log.md must not declare `type:` frontmatter"
                        .into(),
                });
            }
            if rel == Path::new("index.md") {
                let has_okf = parsed
                    .frontmatter
                    .as_ref()
                    .and_then(|fm| fm.okf_version.as_deref())
                    .is_some_and(|v| v == "0.3");
                if !has_okf {
                    report.issues.push(Issue {
                        path: rel_str.clone(),
                        line: 1,
                        severity: Severity::Error,
                        message: "root index.md must declare `okf_version: \"0.3\"`".into(),
                    });
                }
            }
        } else {
            let Some(fm) = &parsed.frontmatter else {
                report.issues.push(Issue {
                    path: rel_str.clone(),
                    line: 1,
                    severity: Severity::Error,
                    message: "missing YAML frontmatter with required `type:` field".into(),
                });
                check_links_in_body(
                    vault,
                    parent_rel,
                    &rel_str,
                    parsed.body,
                    parsed.body_start_line,
                    &mut report,
                );
                continue;
            };

            if fm.doc_type.as_deref().is_none_or(|t| t.trim().is_empty()) {
                report.issues.push(Issue {
                    path: rel_str.clone(),
                    line: 1,
                    severity: Severity::Error,
                    message: "missing required non-empty `type:` field in frontmatter".into(),
                });
            }

            if note {
                match fm.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                    None => {
                        report.issues.push(Issue {
                            path: rel_str.clone(),
                            line: 1,
                            severity: Severity::Warning,
                            message: "note in `notes/` is missing YAML `title:` (needed by Obsidian Bases)".into(),
                        });
                    }
                    Some(yaml_title) => {
                        if let Some(h1) = first_h1(parsed.body)
                            && h1 != yaml_title
                        {
                            report.issues.push(Issue {
                                path: rel_str.clone(),
                                line: 1,
                                severity: Severity::Warning,
                                message: format!(
                                    "YAML `title:` (`{yaml_title}`) does not match `# ` heading (`{h1}`)"
                                ),
                            });
                        }
                    }
                }
            }

            for tag in &fm.tags {
                if !is_valid_tag(tag) {
                    report.issues.push(Issue {
                        path: rel_str.clone(),
                        line: 1,
                        severity: Severity::Warning,
                        message: format!(
                            "tag `{tag}` should be lowercase kebab-case (e.g. `my-tag`)"
                        ),
                    });
                } else if CANONICAL_TYPES.contains(&tag.as_str()) {
                    report.issues.push(Issue {
                        path: rel_str.clone(),
                        line: 1,
                        severity: Severity::Warning,
                        message: format!("tag `{tag}` duplicates canonical `type:` vocabulary"),
                    });
                }
            }

            if let Some(raw_status) = &fm.status_raw
                && fm.status.is_none()
            {
                report.issues.push(Issue {
                    path: rel_str.clone(),
                    line: 1,
                    severity: Severity::Error,
                    message: format!(
                        "invalid `status: {raw_status}` (expected draft, stable, or deprecated)"
                    ),
                });
            }

            if !daily {
                match fm.status {
                    Some(DocStatus::Draft) => report.draft_pages += 1,
                    Some(DocStatus::Stable) => report.stable_pages += 1,
                    _ => {}
                }
            }

            let parsed_gen = validate_date_field(
                &rel_str,
                "generated.at",
                fm.generated_at.as_deref(),
                &mut report,
            );
            let parsed_upd = validate_date_field(
                &rel_str,
                "updated_at",
                fm.updated_at.as_deref(),
                &mut report,
            );
            let mut verified_times = Vec::new();
            for (idx, event) in fm.verified.iter().enumerate() {
                let field = format!("verified[{idx}].at");
                if let Some((ts, _)) =
                    validate_date_field(&rel_str, &field, Some(event.at.as_str()), &mut report)
                {
                    verified_times.push(ts);
                }
            }
            let parsed_stale = validate_date_field(
                &rel_str,
                "stale_after",
                fm.stale_after.as_deref(),
                &mut report,
            );

            // OKF v0.3 trust expiry: an event is current only when it is at or after
            // `generated.at`; `updated_at` is also compared to keep existing warnings.
            if !verified_times.is_empty() {
                let latest_mod = match (parsed_upd, parsed_gen) {
                    (Some((u, _)), Some((g, _))) => Some(u.max(g)),
                    (Some((u, _)), None) => Some(u),
                    (None, Some((g, _))) => Some(g),
                    (None, None) => None,
                };
                if latest_mod.is_some_and(|m| verified_times.iter().all(|ver_ts| m > *ver_ts)) {
                    report.changed_since_verified += 1;
                    report.issues.push(Issue {
                        path: rel_str.clone(),
                        line: 1,
                        severity: Severity::Warning,
                        message: "changed since verified (`updated_at` / `generated.at` is newer than every `verified` event)".into(),
                    });
                }
            }

            if let Some((_, stale_date)) = parsed_stale
                && stale_date < today
            {
                report.stale_pages += 1;
                report.issues.push(Issue {
                    path: rel_str.clone(),
                    line: 1,
                    severity: Severity::Warning,
                    message: format!("stale since {stale_date}"),
                });
            }

            if fm.status == Some(DocStatus::Deprecated) {
                match fm.superseded_by.as_deref() {
                    None | Some("") => {
                        report.issues.push(Issue {
                            path: rel_str.clone(),
                            line: 1,
                            severity: Severity::Warning,
                            message: "deprecated page has no `superseded_by:` link".into(),
                        });
                    }
                    Some(target) => {
                        if target.starts_with('/') {
                            report.issues.push(Issue {
                                path: rel_str.clone(),
                                line: 1,
                                severity: Severity::Error,
                                message: format!(
                                    "`superseded_by` must be a relative path, got `{target}`"
                                ),
                            });
                        } else if normalize_relative(parent_rel, target)
                            .is_none_or(|resolved| !vault.join(resolved).exists())
                        {
                            report.issues.push(Issue {
                                path: rel_str.clone(),
                                line: 1,
                                severity: Severity::Error,
                                message: format!(
                                    "`superseded_by` points to missing file `{target}`"
                                ),
                            });
                        }
                    }
                }
            }
        }

        check_links_in_body(
            vault,
            parent_rel,
            &rel_str,
            parsed.body,
            parsed.body_start_line,
            &mut report,
        );
    }

    // Validate `parent:` Map hierarchy invariants and collect graph-level counts
    // for `nota reminder` (unmapped notes and oversized maps).
    validate_map_parents(vault, &mut report)?;
    let graph = analyze_notes(vault)?;
    report.unmapped_notes = graph.unmapped.len();
    report.oversized_maps = graph
        .notes
        .iter()
        .filter(|n| {
            n.is_live()
                && n.doc_type.as_deref() == Some("map")
                && n.out_links.len() > OVERSIZED_MAP_LINKS
        })
        .count();

    Ok(report)
}

fn validate_map_parents(vault: &Path, report: &mut CheckReport) -> Result<()> {
    struct MapMeta {
        doc_type: Option<String>,
        status: Option<DocStatus>,
        raw_parent: Option<String>,
        resolved_parent: Option<PathBuf>,
    }

    let mut by_rel: BTreeMap<PathBuf, MapMeta> = BTreeMap::new();
    for rel in collect_note_files(vault) {
        let path = vault.join(&rel);
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let Ok(parsed) = parse_markdown(&text) else {
            continue;
        };
        let Some(fm) = parsed.frontmatter else {
            continue;
        };
        let raw_parent = fm
            .parent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let parent_dir = rel.parent().unwrap_or(Path::new(""));
        let resolved_parent = raw_parent
            .as_deref()
            .filter(|p| !p.starts_with('/'))
            .and_then(|p| normalize_relative(parent_dir, p));
        by_rel.insert(
            rel,
            MapMeta {
                doc_type: fm.doc_type,
                status: fm.status,
                raw_parent,
                resolved_parent,
            },
        );
    }

    let mut parent_edges: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for (rel, meta) in &by_rel {
        let Some(raw) = &meta.raw_parent else {
            continue;
        };
        let rel_str = rel.to_string_lossy().into_owned();
        if meta.doc_type.as_deref() != Some("map") {
            report.issues.push(Issue {
                path: rel_str,
                line: 1,
                severity: Severity::Warning,
                message: "`parent:` is only supported on `type: map` notes".into(),
            });
            continue;
        }
        if raw.starts_with('/') {
            report.issues.push(Issue {
                path: rel_str,
                line: 1,
                severity: Severity::Error,
                message: format!("`parent` must be a relative path, got `{raw}`"),
            });
            continue;
        }
        let Some(resolved) = &meta.resolved_parent else {
            report.issues.push(Issue {
                path: rel_str,
                line: 1,
                severity: Severity::Error,
                message: format!("`parent` path `{raw}` escapes vault root"),
            });
            continue;
        };
        if !vault.join(resolved).exists() {
            report.issues.push(Issue {
                path: rel_str,
                line: 1,
                severity: Severity::Error,
                message: format!("`parent` points to missing file `{raw}`"),
            });
            continue;
        }
        let Some(target_meta) = by_rel.get(resolved) else {
            report.issues.push(Issue {
                path: rel_str,
                line: 1,
                severity: Severity::Error,
                message: format!("`parent` target `{raw}` must be a note inside `notes/`"),
            });
            continue;
        };
        if target_meta.doc_type.as_deref() != Some("map")
            || target_meta.status == Some(DocStatus::Deprecated)
        {
            report.issues.push(Issue {
                path: rel_str,
                line: 1,
                severity: Severity::Error,
                message: format!("`parent` target `{raw}` must be an active `type: map` note"),
            });
            continue;
        }
        parent_edges.insert(rel.clone(), resolved.clone());
    }

    for start in parent_edges.keys() {
        let mut seen = BTreeSet::new();
        let mut curr = start;
        while let Some(next) = parent_edges.get(curr) {
            if next == start {
                report.issues.push(Issue {
                    path: start.to_string_lossy().into_owned(),
                    line: 1,
                    severity: Severity::Error,
                    message: format!("`parent` forms a cycle involving `{}`", start.display()),
                });
                break;
            }
            if !seen.insert(next) {
                break;
            }
            curr = next;
        }
    }

    Ok(())
}

fn validate_date_field(
    path: &str,
    field: &str,
    value: Option<&str>,
    report: &mut CheckReport,
) -> Option<(Timestamp, Date)> {
    let raw = value?;
    if raw.is_empty() {
        return None;
    }
    match parse_timestamp_or_date(raw) {
        Some(parsed) => Some(parsed),
        None => {
            report.issues.push(Issue {
                path: path.to_string(),
                line: 1,
                severity: Severity::Error,
                message: format!(
                    "invalid `{field}` timestamp `{raw}` (expected RFC 3339 or YYYY-MM-DD)"
                ),
            });
            None
        }
    }
}

fn check_links_in_body(
    vault: &Path,
    parent_rel: &Path,
    rel_str: &str,
    body: &str,
    body_start_line: usize,
    report: &mut CheckReport,
) {
    for found in extract_links(body, body_start_line) {
        match found {
            FoundLink::Wikilink { line, raw } => {
                report.issues.push(Issue {
                    path: rel_str.to_string(),
                    line,
                    severity: Severity::Error,
                    message: format!(
                        "forbidden wikilink `{raw}`; use a standard relative Markdown link"
                    ),
                });
            }
            FoundLink::Markdown { line, target } => {
                let Some(path_part) = clean_link_target(&target) else {
                    continue;
                };
                if path_part.starts_with('/') {
                    report.issues.push(Issue {
                        path: rel_str.to_string(),
                        line,
                        severity: Severity::Error,
                        message: format!(
                            "absolute internal link `{path_part}`; use a relative Markdown link"
                        ),
                    });
                    continue;
                }
                match normalize_relative(parent_rel, &path_part) {
                    None => {
                        report.issues.push(Issue {
                            path: rel_str.to_string(),
                            line,
                            severity: Severity::Error,
                            message: format!("link `{path_part}` escapes vault root"),
                        });
                    }
                    Some(resolved) => {
                        if !vault.join(&resolved).exists() {
                            report.issues.push(Issue {
                                path: rel_str.to_string(),
                                line,
                                severity: Severity::Error,
                                message: format!("broken relative link `{path_part}`"),
                            });
                        }
                    }
                }
            }
        }
    }
}

/// Writes `content` to `path` only when bytes actually changed, avoiding spurious
/// Obsidian Sync updates.
fn write_if_changed(path: &Path, content: &str, report: &mut RenderReport) -> Result<()> {
    if let Ok(existing) = fs::read_to_string(path)
        && existing == content
    {
        report.unchanged += 1;
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::write(path, content).with_context(|| format!("writing {}", path.display()))?;
    report.written.push(path.to_path_buf());
    Ok(())
}

/// Replaces content strictly between `<!-- nota:begin <name> -->` and
/// `<!-- nota:end <name> -->` while preserving manual text outside the markers.
fn splice_marked(existing: Option<&str>, marker: &str, inner: &str, default_doc: &str) -> String {
    let begin = format!("<!-- nota:begin {marker} -->");
    let end = format!("<!-- nota:end {marker} -->");
    let block = format!("{begin}\n{}\n{end}", inner.trim_end());

    if let Some(doc) = existing
        && let Some(start_idx) = doc.find(&begin)
        && let Some(rel_end) = doc[start_idx..].find(&end)
    {
        let end_idx = start_idx + rel_end + end.len();
        return format!("{}{block}{}", &doc[..start_idx], &doc[end_idx..]);
    }
    default_doc.replace(&format!("{begin}\n{end}"), &block)
}

/// Escapes inline Markdown and HTML syntax in plain text inserted into rendered
/// notes, so log entries and page metadata render literally instead of altering
/// the document (for example `<uid>` being parsed as an HTML tag).
fn escape_inline(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (i, &ch) in chars.iter().enumerate() {
        let paired =
            |needle: char| (i > 0 && chars[i - 1] == needle) || chars.get(i + 1) == Some(&needle);
        let escape = match ch {
            '\\' | '`' | '*' | '[' | ']' | '<' | '>' | '&' | '$' | '#' | '|' => true,
            // CommonMark keeps underscores between word characters literal.
            '_' => {
                !(i > 0
                    && chars[i - 1].is_alphanumeric()
                    && chars.get(i + 1).is_some_and(|c| c.is_alphanumeric()))
            }
            '~' => paired('~'),
            '=' => paired('='),
            '%' => paired('%'),
            _ => false,
        };
        if escape {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Wraps `text` in a CommonMark code span whose fence is longer than any
/// backtick run inside it.
fn code_span(text: &str) -> String {
    let mut longest = 0usize;
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(longest + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

/// Formats a link destination for CommonMark: paths with whitespace,
/// parentheses, angle brackets, or backslashes use the `<...>` form with
/// escapes so they cannot terminate or alter the surrounding link.
fn link_destination(target: &str) -> String {
    let needs_angle =
        target.contains(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '<' | '>' | '\\'));
    if !needs_angle {
        return target.to_string();
    }
    let mut out = String::with_capacity(target.len() + 4);
    out.push('<');
    for ch in target.chars() {
        if matches!(ch, '\\' | '<' | '>') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('>');
    out
}

fn format_see(vault: &Path, from_dir: &Path, see: &str) -> String {
    if see.starts_with("http://") || see.starts_with("https://") {
        return format!("[source]({})", link_destination(see));
    }
    if !see.starts_with('/') && !see.starts_with('~') {
        let candidate = vault.join(see);
        if candidate.exists() {
            let rel = link_destination(&relative_path(from_dir, Path::new(see)));
            return format!("[{}]({rel})", escape_inline(see));
        }
    }
    code_span(see)
}

fn relative_path(from_dir: &Path, to_rel: &Path) -> String {
    let from_parts: Vec<_> = from_dir.components().collect();
    let to_parts: Vec<_> = to_rel.components().collect();
    let common = from_parts
        .iter()
        .zip(&to_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = Vec::new();
    for _ in common..from_parts.len() {
        out.push("..".to_string());
    }
    for part in &to_parts[common..] {
        out.push(part.as_os_str().to_string_lossy().into_owned());
    }
    out.join("/")
}

fn page_title(fm: Option<&Frontmatter>, body: &str, fallback: Option<&OsStr>) -> String {
    if let Some(title) = fm.and_then(|f| f.title.as_deref())
        && !title.is_empty()
    {
        return title.to_string();
    }
    if let Some(h1) = first_h1(body) {
        return h1;
    }
    fallback.unwrap_or_default().to_string_lossy().into_owned()
}

/// Splits a page into frontmatter and body. A page with broken frontmatter keeps
/// its whole text as body, so it stays in the index instead of dropping out.
fn split_page(text: &str) -> (Option<Frontmatter>, &str) {
    match parse_markdown(text) {
        Ok(parsed) => (parsed.frontmatter, parsed.body),
        Err(_) => (None, text),
    }
}

struct PageMeta {
    rel: PathBuf,
    title: String,
    status: Option<DocStatus>,
    description: Option<String>,
    activity_day: Option<Date>,
}

#[derive(Clone, Debug)]
pub struct ParsedNote {
    pub rel: PathBuf,
    pub denote_id: Option<String>,
    pub title: String,
    pub doc_type: Option<String>,
    pub status: Option<DocStatus>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub aliases: Vec<String>,
    pub parent_rel: Option<PathBuf>,
    pub updated_at: Option<String>,
    pub body: String,
    pub body_hash: String,
    pub out_links: BTreeSet<PathBuf>,
}

/// Deterministic 64-bit FNV-1a hash used for vault cache naming and note body
/// change detection (future embedding cache reuse).
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Extracts the 15-character UTC Denote timestamp (`YYYYMMDDTHHMMSS`) from a
/// note's filename if present.
pub fn extract_denote_id(rel: &Path) -> Option<String> {
    let stem = rel.file_stem()?.to_str()?;
    let prefix = stem.get(..15)?;
    let bytes = prefix.as_bytes();
    let valid = bytes[8] == b'T'
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && (stem.len() == 15 || stem[15..].starts_with("--"));
    valid.then(|| prefix.to_string())
}

/// Lists all vault-relative note files inside `notes/` (excluding reserved
/// `notes/index.md` and hidden files).
pub fn collect_note_files(vault: &Path) -> Vec<PathBuf> {
    collect_markdown_files(vault)
        .into_iter()
        .filter_map(|path| {
            let rel = path.strip_prefix(vault).ok()?.to_path_buf();
            is_note_path(&rel).then_some(rel)
        })
        .collect()
}

/// Parses a single Markdown note inside `notes/` into structured metadata,
/// normalized outgoing note links, and a content hash.
pub fn parse_note_text(rel: &Path, text: &str) -> ParsedNote {
    let (frontmatter, body) = split_page(text);
    let fm = frontmatter.as_ref();
    let title = page_title(fm, body, rel.file_stem());
    let doc_type = fm.and_then(|f| f.doc_type.clone());
    let status = fm.and_then(|f| f.status);
    let description = fm.and_then(|f| f.description.clone());
    let tags = fm.map(|f| f.tags.clone()).unwrap_or_default();
    let aliases = fm.map(|f| f.aliases.clone()).unwrap_or_default();
    let updated_at = fm.and_then(|f| f.updated_at.clone().or_else(|| f.generated_at.clone()));

    let parent_dir = rel.parent().unwrap_or(Path::new(""));
    let parent_rel = fm
        .and_then(|f| f.parent.as_deref())
        .map(str::trim)
        .filter(|p| !p.is_empty() && !p.starts_with('/'))
        .and_then(|p| normalize_relative(parent_dir, p))
        .filter(|p| is_note_path(p) && p != rel);

    let mut out_links = BTreeSet::new();
    for found in extract_links(body, 1) {
        let FoundLink::Markdown { target, .. } = found else {
            continue;
        };
        let Some(path_part) = clean_link_target(&target) else {
            continue;
        };
        if path_part.starts_with('/') {
            continue;
        }
        if let Some(resolved) = normalize_relative(parent_dir, &path_part)
            && is_note_path(&resolved)
            && resolved != rel
        {
            out_links.insert(resolved);
        }
    }

    let mut hash_input = String::with_capacity(
        title.len() + description.as_deref().map_or(0, str::len) + body.len() + 2,
    );
    hash_input.push_str(&title);
    hash_input.push('\0');
    if let Some(desc) = &description {
        hash_input.push_str(desc);
    }
    hash_input.push('\0');
    hash_input.push_str(body.trim());
    let body_hash = format!("{:016x}", fnv1a_64(hash_input.as_bytes()));

    ParsedNote {
        denote_id: extract_denote_id(rel),
        rel: rel.to_path_buf(),
        title,
        doc_type,
        status,
        description,
        tags,
        aliases,
        parent_rel,
        updated_at,
        body: body.to_string(),
        body_hash,
        out_links,
    }
}

#[derive(Clone, Debug)]
struct NoteInfo {
    rel: PathBuf,
    title: String,
    doc_type: Option<String>,
    status: Option<DocStatus>,
    tags: Vec<String>,
    description: Option<String>,
    parent: Option<PathBuf>,
    updated_at: Option<String>,
    out_links: BTreeSet<PathBuf>,
    in_links: BTreeSet<PathBuf>,
    mapped: bool,
}

impl NoteInfo {
    fn is_live(&self) -> bool {
        self.status != Some(DocStatus::Deprecated)
    }

    fn is_entry_point(&self) -> bool {
        self.is_live()
            && self
                .doc_type
                .as_deref()
                .is_some_and(|t| ENTRY_TYPES.contains(&t))
    }
}

struct NoteGraph {
    notes: Vec<NoteInfo>,
    unmapped: Vec<usize>,
    emergent_hubs: Vec<usize>,
    tag_counts: Vec<(String, usize)>,
}

fn scan_concept_pages(vault: &Path) -> Result<Vec<PageMeta>> {
    let mut pages = Vec::new();
    for path in collect_markdown_files(vault) {
        let rel = path.strip_prefix(vault).unwrap_or(&path).to_path_buf();
        if is_reserved_path(&rel) || is_daily_path(&rel) {
            continue;
        }
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let (frontmatter, body) = split_page(&text);
        let fm = frontmatter.as_ref();
        let activity_day = fm
            .and_then(|f| f.updated_at.as_deref().or(f.generated_at.as_deref()))
            .and_then(parse_timestamp_or_date)
            .map(|(_, d)| d);
        pages.push(PageMeta {
            title: page_title(fm, body, rel.file_stem()),
            status: fm.and_then(|f| f.status),
            description: fm.and_then(|f| f.description.clone()),
            activity_day,
            rel,
        });
    }
    Ok(pages)
}

fn analyze_notes(vault: &Path) -> Result<NoteGraph> {
    let mut notes = Vec::new();
    let mut index_by_rel: BTreeMap<PathBuf, usize> = BTreeMap::new();
    let mut raw_links: Vec<BTreeSet<PathBuf>> = Vec::new();

    for rel in collect_note_files(vault) {
        let path = vault.join(&rel);
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let parsed = parse_note_text(&rel, &text);
        let idx = notes.len();
        index_by_rel.insert(rel.clone(), idx);
        raw_links.push(parsed.out_links);
        notes.push(NoteInfo {
            rel: parsed.rel,
            title: parsed.title,
            doc_type: parsed.doc_type,
            status: parsed.status,
            tags: parsed.tags,
            description: parsed.description,
            parent: parsed.parent_rel,
            updated_at: parsed.updated_at,
            out_links: BTreeSet::new(),
            in_links: BTreeSet::new(),
            mapped: false,
        });
    }

    // Build directed link graph among live notes inside `notes/`.
    let mut edges: Vec<(usize, usize)> = Vec::new();
    for (idx, note) in notes.iter().enumerate() {
        if !note.is_live() {
            continue;
        }
        for target_rel in &raw_links[idx] {
            if let Some(&dst) = index_by_rel.get(target_rel)
                && dst != idx
                && notes[dst].is_live()
            {
                edges.push((idx, dst));
            }
        }
    }
    for (src, dst) in edges {
        let src_rel = notes[src].rel.clone();
        let dst_rel = notes[dst].rel.clone();
        notes[src].out_links.insert(dst_rel);
        notes[dst].in_links.insert(src_rel);
    }

    // Directed BFS reachability from root entry points (map, project, investigation).
    let mut queue = VecDeque::new();
    for (idx, note) in notes.iter_mut().enumerate() {
        if note.is_entry_point() {
            note.mapped = true;
            queue.push_back(idx);
        }
    }
    while let Some(curr) = queue.pop_front() {
        let targets: Vec<PathBuf> = notes[curr].out_links.iter().cloned().collect();
        for target_rel in targets {
            if let Some(&next) = index_by_rel.get(&target_rel)
                && !notes[next].mapped
                && notes[next].is_live()
            {
                notes[next].mapped = true;
                queue.push_back(next);
            }
        }
    }

    let mut unmapped: Vec<usize> = notes
        .iter()
        .enumerate()
        .filter(|(_, n)| n.is_live() && !n.mapped)
        .map(|(i, _)| i)
        .collect();
    unmapped.sort_by_key(|&i| notes[i].title.to_lowercase());

    // Emergent hubs: non-entry live notes with >= EMERGENT_HUB_MIN_BACKLINKS, plus
    // the highest-in-degree (>= EMERGENT_CLUSTER_MIN_BACKLINKS) node in each unmapped
    // undirected component of size >= 2.
    let mut hub_set: BTreeSet<usize> = BTreeSet::new();
    for (idx, note) in notes.iter().enumerate() {
        if note.is_live()
            && !note.is_entry_point()
            && note.in_links.len() >= EMERGENT_HUB_MIN_BACKLINKS
        {
            hub_set.insert(idx);
        }
    }
    let unmapped_set: BTreeSet<usize> = unmapped.iter().copied().collect();
    let mut visited: BTreeSet<usize> = BTreeSet::new();
    for &start in &unmapped {
        if !visited.insert(start) {
            continue;
        }
        let mut comp = vec![start];
        let mut q = VecDeque::from([start]);
        while let Some(u) = q.pop_front() {
            let neighbors = notes[u].out_links.iter().chain(notes[u].in_links.iter());
            for rel in neighbors {
                if let Some(&v) = index_by_rel.get(rel)
                    && unmapped_set.contains(&v)
                    && visited.insert(v)
                {
                    comp.push(v);
                    q.push_back(v);
                }
            }
        }
        if comp.len() >= 2 {
            comp.sort_by(|&a, &b| {
                notes[b]
                    .in_links
                    .len()
                    .cmp(&notes[a].in_links.len())
                    .then_with(|| {
                        notes[a]
                            .title
                            .to_lowercase()
                            .cmp(&notes[b].title.to_lowercase())
                    })
            });
            let top = comp[0];
            if notes[top].in_links.len() >= EMERGENT_CLUSTER_MIN_BACKLINKS {
                hub_set.insert(top);
            }
        }
    }
    let mut emergent_hubs: Vec<usize> = hub_set.into_iter().collect();
    emergent_hubs.sort_by(|&a, &b| {
        notes[b]
            .in_links
            .len()
            .cmp(&notes[a].in_links.len())
            .then_with(|| {
                notes[a]
                    .title
                    .to_lowercase()
                    .cmp(&notes[b].title.to_lowercase())
            })
    });
    emergent_hubs.truncate(MAX_EMERGENT_HUBS);

    // Tag atlas across live notes.
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for note in notes.iter().filter(|n| n.is_live()) {
        let mut seen = BTreeSet::new();
        for tag in &note.tags {
            if seen.insert(tag.as_str()) {
                *counts.entry(tag.clone()).or_default() += 1;
            }
        }
    }
    let mut tag_counts: Vec<(String, usize)> = counts.into_iter().collect();
    tag_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    Ok(NoteGraph {
        notes,
        unmapped,
        emergent_hubs,
        tag_counts,
    })
}

fn truncate_inline(text: &str, max_chars: usize) -> String {
    let normalized: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max_chars {
        return normalized;
    }
    let limit = max_chars.saturating_sub(1);
    let mut cut = 0usize;
    let mut last_space = None;
    for (count, (idx, ch)) in normalized.char_indices().enumerate() {
        if count == limit {
            cut = idx;
            break;
        }
        if ch.is_whitespace() {
            last_space = Some(idx);
        }
    }
    let end = last_space.filter(|&s| s > cut / 2).unwrap_or(cut);
    let trimmed = normalized[..end].trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, ',' | ';' | ':' | '-' | '—' | '–')
    });
    format!("{trimmed}…")
}

fn write_recent_entries(out: &mut String, heading: &str, items: &[&NoteInfo], cap: usize) {
    if items.is_empty() {
        return;
    }
    let _ = writeln!(out, "## {heading} ({})\n", items.len());
    for note in items.iter().take(cap) {
        let link = link_destination(&note.rel.to_string_lossy());
        let _ = writeln!(out, "- [{}]({link})", escape_inline(&note.title));
    }
    let overflow = items.len().saturating_sub(cap);
    if overflow > 0 {
        let _ = writeln!(out, "- _+{overflow} more_");
    }
    out.push('\n');
}

fn map_tree_scope(
    graph: &NoteGraph,
    index_by_rel: &BTreeMap<PathBuf, usize>,
    children_by_map: &BTreeMap<usize, Vec<usize>>,
    root_idx: usize,
) -> (usize, usize) {
    let mut owned_maps = Vec::new();
    let mut seen_maps = BTreeSet::from([root_idx]);
    let mut queue = VecDeque::from([root_idx]);
    while let Some(curr) = queue.pop_front() {
        owned_maps.push(curr);
        if let Some(kids) = children_by_map.get(&curr) {
            for &kid in kids {
                if seen_maps.insert(kid) {
                    queue.push_back(kid);
                }
            }
        }
    }
    let mut scoped_notes = BTreeSet::new();
    for &map_idx in &owned_maps {
        for target_rel in &graph.notes[map_idx].out_links {
            if let Some(&dst) = index_by_rel.get(target_rel) {
                let target = &graph.notes[dst];
                if target.is_live() && target.doc_type.as_deref() != Some("map") {
                    scoped_notes.insert(dst);
                }
            }
        }
    }
    (owned_maps.len().saturating_sub(1), scoped_notes.len())
}

fn sort_recent_first(items: &mut [&NoteInfo]) {
    items.sort_by(|a, b| {
        let key_a = a.updated_at.as_deref().unwrap_or("");
        let key_b = b.updated_at.as_deref().unwrap_or("");
        key_b
            .cmp(key_a)
            .then_with(|| b.rel.cmp(&a.rel))
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });
}

fn generated_block(generator: Option<&str>) -> String {
    generator
        .map(|by| format!("generated:\n  by: {by}\n"))
        .unwrap_or_default()
}

/// Records the harness and model type that rendered a page in `generated.by`,
/// inserting the `generated` mapping when the page does not have one yet.
fn stamp_generated_by(doc: String, by: Option<&str>) -> String {
    let Some(by) = by else {
        return doc;
    };
    let Some(rest) = doc.strip_prefix("---\n") else {
        return doc;
    };
    let (fm, after) = if let Some(close) = rest.find("\n---\n") {
        (&rest[..close], &rest[close + 5..])
    } else if let Some(fm) = rest.strip_suffix("\n---") {
        (fm, "")
    } else {
        return doc;
    };
    let mut lines: Vec<String> = fm.split('\n').map(String::from).collect();
    if let Some(index) = lines
        .iter()
        .position(|line| line.trim_end() == "generated:")
    {
        let end = lines[index + 1..]
            .iter()
            .position(|line| {
                !line.trim().is_empty() && !matches!(line.chars().next(), Some(' ' | '\t'))
            })
            .map_or(lines.len(), |offset| index + 1 + offset);
        let by_index = (index + 1..end).find(|&line| {
            matches!(lines[line].chars().next(), Some(' ' | '\t'))
                && lines[line].trim_start().starts_with("by:")
        });
        if let Some(line) = by_index {
            let indent: String = lines[line]
                .chars()
                .take_while(|ch| *ch == ' ' || *ch == '\t')
                .collect();
            lines[line] = format!("{indent}by: {by}");
        } else {
            lines.insert(index + 1, format!("  by: {by}"));
        }
    } else {
        while lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.pop();
        }
        lines.push("generated:".into());
        lines.push(format!("  by: {by}"));
    }
    let mut out = String::with_capacity(doc.len() + by.len() + 16);
    out.push_str("---\n");
    out.push_str(&lines.join("\n"));
    out.push_str("\n---\n");
    out.push_str(after);
    out
}

/// Deterministically renders root `glossary.md`, `daily/YYYY-MM-DD.md`,
/// `daily/index.md`, and the bounded altitude-based root `index.md`.
pub fn render_vault(
    vault: &Path,
    entries: &Entries,
    generator: Option<&str>,
) -> Result<RenderReport> {
    let mut report = RenderReport::default();
    let tz = TimeZone::system();

    // 1. Render root `glossary.md` from active `nota name` entries.
    let mut names: Vec<(&Entry, &Name)> = entries.names().collect();
    names.sort_by_key(|(entry, _)| entry.id.to_lowercase());
    let glossary_path = vault.join("glossary.md");
    if !names.is_empty() || glossary_path.exists() {
        let mut inner = String::new();
        if names.is_empty() {
            inner.push_str("_No local names defined yet._\n");
        } else {
            for (entry, name) in &names {
                let also = if name.also.is_empty() {
                    String::new()
                } else {
                    let also = name
                        .also
                        .iter()
                        .map(|s| escape_inline(s))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(" _(also: {also})_")
                };
                let see = name
                    .see
                    .as_deref()
                    .map(|s| format!(" ({})", format_see(vault, Path::new(""), s)))
                    .unwrap_or_default();
                let _ = writeln!(
                    inner,
                    "- **{}**{also} — {}{see}",
                    escape_inline(&entry.id),
                    escape_inline(&name.is)
                );
            }
        }
        let existing = fs::read_to_string(&glossary_path).ok();
        let generated = generated_block(generator);
        let default_doc = format!(
            "\
---
title: Glossary
type: entity
status: stable
description: Canonical local names, hosts, repositories, and cross-project terms.
{generated}---

# Glossary

<!-- nota:begin glossary -->
<!-- nota:end glossary -->
"
        );
        let rendered = splice_marked(existing.as_deref(), "glossary", &inner, &default_doc);
        let rendered = stamp_generated_by(rendered, generator);
        write_if_changed(&glossary_path, &rendered, &mut report)?;
    }

    // 2. Render `daily/YYYY-MM-DD.md` from `nota log` + OKF page updates.
    let concept_pages = scan_concept_pages(vault)?;
    let mut logs_by_day: BTreeMap<Date, Vec<(&Entry, &Log)>> = BTreeMap::new();
    for (entry, log) in entries.logs() {
        let d = log
            .day
            .unwrap_or_else(|| entry.ts.to_zoned_datetime(tz.clone()).date());
        logs_by_day.entry(d).or_default().push((entry, log));
    }

    let mut updates_by_day: BTreeMap<Date, Vec<&PageMeta>> = BTreeMap::new();
    for page in &concept_pages {
        if page.rel == Path::new("glossary.md")
            || page.rel == Path::new("entities/glossary.md")
            || page.rel == Path::new("user.md")
            || page.rel == Path::new("now.md")
        {
            continue;
        }
        if let Some(d) = page.activity_day {
            updates_by_day.entry(d).or_default().push(page);
        }
    }

    let mut all_days: BTreeSet<Date> = BTreeSet::new();
    all_days.extend(logs_by_day.keys().copied());
    all_days.extend(updates_by_day.keys().copied());

    for d in all_days {
        let daily_path = vault.join(format!("daily/{d}.md"));
        let mut inner = String::new();
        if let Some(day_logs) = logs_by_day.get(&d) {
            inner.push_str("## Log\n\n");
            for (entry, log) in day_logs {
                let hm = entry.ts.to_zoned_datetime(tz.clone()).strftime("%H:%M");
                let tags = if log.tags.is_empty() {
                    String::new()
                } else {
                    let tags = log
                        .tags
                        .iter()
                        .map(|t| escape_inline(t))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(" [{tags}]")
                };
                let see = log
                    .see
                    .as_deref()
                    .map(|s| format!(" — {}", format_see(vault, Path::new("daily"), s)))
                    .unwrap_or_default();
                let _ = writeln!(
                    inner,
                    "- `{hm}` ({}, `{}`) {}{tags}{see}",
                    entry.host,
                    entry.id,
                    escape_inline(&log.what)
                );
            }
            inner.push('\n');
        }
        if let Some(day_pages) = updates_by_day.get(&d) {
            inner.push_str("## Wiki updates\n\n");
            let mut sorted = day_pages.to_vec();
            sorted.sort_by(|a, b| a.rel.cmp(&b.rel));
            for page in sorted {
                let link = link_destination(&relative_path(Path::new("daily"), &page.rel));
                let status = page
                    .status
                    .map(|s| format!(" (`{}`)", s.label()))
                    .unwrap_or_default();
                let desc = page
                    .description
                    .as_deref()
                    .map(|s| format!(" — {}", escape_inline(s)))
                    .unwrap_or_default();
                let _ = writeln!(
                    inner,
                    "- [{}]({link}){status}{desc}",
                    escape_inline(&page.title)
                );
            }
        }
        let existing = fs::read_to_string(&daily_path).ok();
        let generated = generated_block(generator);
        let default_doc = format!(
            "\
---
type: daily
status: draft
description: Activity log and wiki updates for {d}.
{generated}---

# {d}

<!-- nota:begin daily -->
<!-- nota:end daily -->
"
        );
        let rendered = splice_marked(existing.as_deref(), "daily", &inner, &default_doc);
        let rendered = stamp_generated_by(rendered, generator);
        write_if_changed(&daily_path, &rendered, &mut report)?;
    }

    // 3. Analyze flat `notes/` graph (notes/index.md is retired; Obsidian uses
    // library.base + Domain Maps and agents use `nota find` / `nota graph`).
    let graph = analyze_notes(vault)?;
    let live_notes_count = graph.notes.iter().filter(|n| n.is_live()).count();

    // 4. Render `daily/index.md`.
    let mut daily_files: Vec<PathBuf> = collect_markdown_files(vault)
        .into_iter()
        .filter_map(|p| {
            let rel = p.strip_prefix(vault).ok()?.to_path_buf();
            is_daily_path(&rel).then_some(rel)
        })
        .collect();
    daily_files.sort_unstable();
    daily_files.reverse();

    if !daily_files.is_empty() {
        let mut inner = String::new();
        for rel in &daily_files {
            let stem = rel
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let link = link_destination(&relative_path(Path::new("daily"), rel));
            let _ = writeln!(inner, "- [{stem}]({link})");
        }
        let daily_index = vault.join("daily/index.md");
        let existing = fs::read_to_string(&daily_index).ok();
        let default_doc = "\
---
title: Daily logs
---

# Daily logs

<!-- nota:begin index -->
<!-- nota:end index -->
";
        let rendered = splice_marked(existing.as_deref(), "index", &inner, default_doc);
        write_if_changed(&daily_index, &rendered, &mut report)?;
    }

    // 5. Render bounded O(1) root `index.md` (`okf_version: "0.3"`, no `type:`).
    let mut root_inner = String::new();
    let mut orientation_links = Vec::new();
    for (file, label) in [
        ("user.md", "User profile"),
        ("now.md", "Current focus"),
        ("glossary.md", "Glossary"),
        ("log.md", "Changelog"),
        ("library.base", "Library"),
    ] {
        if vault.join(file).exists() {
            orientation_links.push(format!("[{label}]({file})"));
        }
    }
    if !orientation_links.is_empty() || live_notes_count > 0 {
        root_inner.push_str("## Orientation\n\n");
        let noun = if live_notes_count == 1 {
            "note"
        } else {
            "notes"
        };
        if orientation_links.is_empty() {
            let _ = writeln!(root_inner, "- {live_notes_count} {noun}\n");
        } else if live_notes_count > 0 {
            let _ = writeln!(
                root_inner,
                "- {} ({live_notes_count} {noun})\n",
                orientation_links.join(" · ")
            );
        } else {
            let _ = writeln!(root_inner, "- {}\n", orientation_links.join(" · "));
        }
    }

    let index_by_rel: BTreeMap<PathBuf, usize> = graph
        .notes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.rel.clone(), i))
        .collect();
    let mut children_by_map: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut root_map_indices: Vec<usize> = Vec::new();
    for (idx, note) in graph.notes.iter().enumerate() {
        if !note.is_live() || note.doc_type.as_deref() != Some("map") {
            continue;
        }
        let live_parent = note
            .parent
            .as_ref()
            .and_then(|p| index_by_rel.get(p).copied())
            .filter(|&p_idx| {
                p_idx != idx
                    && graph.notes[p_idx].is_live()
                    && graph.notes[p_idx].doc_type.as_deref() == Some("map")
            });
        if let Some(p_idx) = live_parent {
            children_by_map.entry(p_idx).or_default().push(idx);
        } else {
            root_map_indices.push(idx);
        }
    }
    root_map_indices.sort_by_key(|&i| graph.notes[i].title.to_lowercase());
    if !root_map_indices.is_empty() {
        let _ = writeln!(root_inner, "## Domains ({})\n", root_map_indices.len());
        for &idx in &root_map_indices {
            let map = &graph.notes[idx];
            let link = link_destination(&map.rel.to_string_lossy());
            let (child_maps, scoped_notes) =
                map_tree_scope(&graph, &index_by_rel, &children_by_map, idx);
            let note_noun = if scoped_notes == 1 { "note" } else { "notes" };
            let counts = if child_maps > 0 {
                let map_noun = if child_maps == 1 { "map" } else { "maps" };
                format!("{child_maps} {map_noun} · {scoped_notes} {note_noun}")
            } else {
                format!("{scoped_notes} {note_noun}")
            };
            let desc = map
                .description
                .as_deref()
                .map(|d| truncate_inline(d, MAX_DOMAIN_DESC_CHARS))
                .filter(|d| !d.is_empty())
                .map(|d| format!(" — {}", escape_inline(&d)))
                .unwrap_or_default();
            let _ = writeln!(
                root_inner,
                "- [{}]({link}) ({counts}){desc}",
                escape_inline(&map.title)
            );
        }
        root_inner.push('\n');
    }

    let mut projects: Vec<&NoteInfo> = graph
        .notes
        .iter()
        .filter(|n| n.is_live() && n.doc_type.as_deref() == Some("project"))
        .collect();
    sort_recent_first(&mut projects);
    write_recent_entries(&mut root_inner, "Projects", &projects, MAX_ROOT_PROJECTS);

    let mut investigations: Vec<&NoteInfo> = graph
        .notes
        .iter()
        .filter(|n| n.is_live() && n.doc_type.as_deref() == Some("investigation"))
        .collect();
    sort_recent_first(&mut investigations);
    write_recent_entries(
        &mut root_inner,
        "Investigations",
        &investigations,
        MAX_ROOT_INVESTIGATIONS,
    );

    if !graph.tag_counts.is_empty() {
        root_inner.push_str("## Tag atlas\n\n");
        let shown: Vec<String> = graph
            .tag_counts
            .iter()
            .take(MAX_ROOT_TAGS)
            .map(|(tag, count)| format!("{} ({count})", code_span(tag)))
            .collect();
        let overflow = graph.tag_counts.len().saturating_sub(MAX_ROOT_TAGS);
        if overflow > 0 {
            let _ = writeln!(root_inner, "{} · _+{overflow} more_\n", shown.join(" · "));
        } else {
            let _ = writeln!(root_inner, "{}\n", shown.join(" · "));
        }
    }

    if !graph.emergent_hubs.is_empty() || !graph.unmapped.is_empty() {
        root_inner.push_str("## Graph health\n\n");
        if !graph.emergent_hubs.is_empty() {
            let hubs = graph
                .emergent_hubs
                .iter()
                .map(|&idx| {
                    let note = &graph.notes[idx];
                    let link = link_destination(&note.rel.to_string_lossy());
                    let n = note.in_links.len();
                    format!("[{}]({link}) ({n} backlinks)", escape_inline(&note.title))
                })
                .collect::<Vec<_>>()
                .join(" · ");
            let _ = writeln!(root_inner, "- **Emergent hubs:** {hubs}");
        }
        if !graph.unmapped.is_empty() {
            let _ = writeln!(root_inner, "- **Unmapped notes:** {}", graph.unmapped.len());
        }
        root_inner.push('\n');
    }

    if !daily_files.is_empty() {
        let _ = writeln!(
            root_inner,
            "## [Daily logs](daily/index.md) ({})\n",
            daily_files.len()
        );
        let recent = daily_files
            .iter()
            .take(5)
            .map(|rel| {
                let stem = rel
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let link = link_destination(&rel.to_string_lossy());
                format!("[{stem}]({link})")
            })
            .collect::<Vec<_>>()
            .join(" · ");
        let _ = writeln!(root_inner, "- {recent}");
    }

    if root_inner.trim().is_empty() {
        root_inner.push_str("_No wiki pages rendered yet._\n");
    }

    let root_index = vault.join("index.md");
    let existing_root = fs::read_to_string(&root_index).ok();
    let default_root = "\
---
okf_version: \"0.3\"
title: Personal wiki
---

# Personal wiki

<!-- nota:begin index -->
<!-- nota:end index -->
";
    let rendered_root = splice_marked(existing_root.as_deref(), "index", &root_inner, default_root);
    write_if_changed(&root_index, &rendered_root, &mut report)?;

    Ok(report)
}

fn is_in_git_repo(cwd: &Path) -> bool {
    let mut dir = Some(cwd);
    while let Some(current) = dir {
        if current.join(".git").exists() {
            return true;
        }
        dir = current.parent();
    }
    false
}

fn is_inside_vault(cwd: &Path, vault: &Path) -> bool {
    match (fs::canonicalize(cwd), fs::canonicalize(vault)) {
        (Ok(c), Ok(v)) => c.starts_with(v),
        _ => cwd.starts_with(vault),
    }
}

pub fn resolve_wake_mode(mode: WakeMode, cwd: &Path, vault: &Path) -> WakeMode {
    match mode {
        WakeMode::Thin => WakeMode::Thin,
        WakeMode::Rich => WakeMode::Rich,
        WakeMode::Auto => {
            if is_inside_vault(cwd, vault) || !is_in_git_repo(cwd) {
                WakeMode::Rich
            } else {
                WakeMode::Thin
            }
        }
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    let trimmed = text.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let cut = trimmed.floor_char_boundary(max_bytes.saturating_sub(4));
    format!("{}\n…", trimmed[..cut].trim_end())
}

fn read_body_stripped(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let body = match parse_markdown(&text) {
        Ok(doc) => doc.body,
        Err(_) => text.as_str(),
    };
    let cleaned = body.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

fn extract_snapshot_section(body: &str) -> &str {
    let mut start_offset = None;
    let mut end_offset = body.len();
    let mut offset = 0usize;

    for line in body.split_inclusive('\n') {
        let trimmed = line.trim();
        if start_offset.is_none() {
            if trimmed.eq_ignore_ascii_case("## Snapshot") {
                start_offset = Some(offset + line.len());
            }
        } else if trimmed.starts_with("## ") {
            end_offset = offset;
            break;
        }
        offset += line.len();
    }

    match start_offset {
        Some(start) if start <= end_offset => body[start..end_offset].trim(),
        _ => body.trim(),
    }
}

/// Builds bounded, prompt-cache-stable wiki orientation for `nota rules`.
pub fn wake_context(vault: &Path, mode: WakeMode, cwd: &Path) -> String {
    let effective = resolve_wake_mode(mode, cwd, vault);
    let mut out = String::new();

    if let Some(user_body) = read_body_stripped(&vault.join("user.md")) {
        let snapshot = truncate_utf8(extract_snapshot_section(&user_body), USER_SNAPSHOT_MAX);
        if !snapshot.is_empty() {
            let _ = write!(out, "\n## User snapshot\n\n{snapshot}\n");
        }
    }

    if let Some(now_body) = read_body_stripped(&vault.join("now.md")) {
        let snippet = truncate_utf8(&now_body, NOW_MAX);
        if !snippet.is_empty() {
            let _ = write!(out, "\n## Current focus (`now.md`)\n\n{snippet}\n");
        }
    }

    if let Some(index_body) = read_body_stripped(&vault.join("index.md")) {
        let stripped = strip_html_comments(&index_body);
        let snippet = truncate_utf8(&stripped, INDEX_MAX);
        if !snippet.is_empty() {
            let _ = write!(out, "\n## Wiki map (`index.md`)\n\n{snippet}\n");
        }
    }

    if effective == WakeMode::Rich {
        let mut dailies: Vec<PathBuf> = collect_markdown_files(vault)
            .into_iter()
            .filter(|p| p.strip_prefix(vault).ok().is_some_and(is_daily_path))
            .collect();
        dailies.sort_unstable();
        dailies.reverse();

        let mut daily_buf = String::new();
        for path in dailies.into_iter().take(2) {
            if let Some(body) = read_body_stripped(&path) {
                let stripped = strip_html_comments(&body);
                if stripped.is_empty() {
                    continue;
                }
                if !daily_buf.is_empty() {
                    daily_buf.push('\n');
                }
                daily_buf.push_str(&stripped);
                daily_buf.push('\n');
            }
        }
        let snippet = truncate_utf8(&daily_buf, DAILY_RICH_MAX);
        if !snippet.is_empty() {
            let _ = write!(out, "\n## Recent daily logs\n\n{snippet}\n");
        }
    }

    out
}

fn strip_html_comments(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let t = line.trim();
            !(t.starts_with("<!--") && t.ends_with("-->"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Body, By, Store};

    fn temp_vault(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nota-wiki-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_okf_frontmatter_and_rejects_wikilinks_and_broken_links() {
        let vault = temp_vault("check");
        fs::write(
            vault.join("index.md"),
            "---\nokf_version: \"0.3\"\ntitle: Wiki\n---\n\n# Wiki\n",
        )
        .unwrap();
        fs::create_dir_all(vault.join("notes")).unwrap();
        fs::write(
            vault.join("notes/20261220T000000--nota.md"),
            "---\ntitle: Nota\ntype: project\nstatus: stable\ntags: [cli, rust]\ndescription: Personal memory CLI.\ngenerated:\n  by: agent/test\n  at: 2026-12-20T00:00:00Z\nverified:\n  - by: human:test\n    at: 2026-12-20T00:00:00Z\nupdated_at: 2026-12-25T00:00:00Z\nstale_after: 2026-12-21\n---\n\n# Nota\n\nSee [[Broken]] and [missing](./none.md), but `[[code]]` is ignored.\n",
        )
        .unwrap();

        let report = check_vault(&vault, "2026-12-29".parse().unwrap()).unwrap();
        assert_eq!(report.error_count(), 2);
        assert_eq!(report.changed_since_verified, 1);
        assert_eq!(report.stale_pages, 1);
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.message.contains("forbidden wikilink `[[Broken]]`"))
        );
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.message.contains("broken relative link `./none.md`"))
        );
    }

    #[test]
    fn warns_on_legacy_folders_title_drift_and_tag_hygiene() {
        let vault = temp_vault("warnings");
        fs::create_dir_all(vault.join("concepts")).unwrap();
        fs::write(
            vault.join("concepts/old.md"),
            "---\ntype: concept\nstatus: draft\n---\n\n# Old\n",
        )
        .unwrap();
        fs::create_dir_all(vault.join("notes")).unwrap();
        fs::write(
            vault.join("notes/20261230T000001--missing-title.md"),
            "---\ntype: claim\nstatus: draft\ntags: [BadTag, claim, good-tag]\n---\n\n# Heading only\n",
        )
        .unwrap();
        fs::write(
            vault.join("notes/20261230T000002--drift.md"),
            "---\ntitle: YAML Title\ntype: claim\nstatus: draft\n---\n\n# Different Heading\n",
        )
        .unwrap();

        let report = check_vault(&vault, "2026-12-30".parse().unwrap()).unwrap();
        assert_eq!(report.error_count(), 0, "{:?}", report.issues);
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.path == "concepts/old.md" && i.message.contains("legacy folder"))
        );
        assert!(report.issues.iter().any(|i| {
            i.path.ends_with("missing-title.md") && i.message.contains("missing YAML `title:`")
        }));
        assert!(report.issues.iter().any(|i| {
            i.message
                .contains("tag `BadTag` should be lowercase kebab-case")
        }));
        assert!(report.issues.iter().any(|i| {
            i.message
                .contains("tag `claim` duplicates canonical `type:`")
        }));
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.path.ends_with("drift.md") && i.message.contains("does not match"))
        );
    }

    #[test]
    fn render_is_deterministic_idempotent_and_preserves_manual_notes() {
        let vault = temp_vault("render");
        let store = Store::new(vault.join("data"), "hyperion".into());
        store
            .append(
                "Pinax".into(),
                By::You,
                Body::Name(Name {
                    is: "Personal reading library.".into(),
                    also: vec!["πίναιξ".into()],
                    see: Some("~/src/pinax".into()),
                    gone: false,
                }),
            )
            .unwrap();
        store
            .append(
                "l-1234".into(),
                By::Agent,
                Body::Log(Log {
                    what: "Unified fleet on nix-config".into(),
                    tags: vec!["fleet".into()],
                    see: None,
                    from: None,
                    day: Some("2026-12-29".parse().unwrap()),
                }),
            )
            .unwrap();

        let entries = store.load().unwrap();
        let first = render_vault(&vault, &entries, Some("omp/deepseek-v4.1-flash")).unwrap();
        assert!(!first.written.is_empty());
        assert!(vault.join("glossary.md").exists());
        assert!(
            fs::read_to_string(vault.join("daily/2026-12-29.md"))
                .unwrap()
                .contains("  by: omp/deepseek-v4.1-flash")
        );

        // Append manual prose below the daily marker and confirm re-render preserves it.
        let daily_path = vault.join("daily/2026-12-29.md");
        let mut daily = fs::read_to_string(&daily_path).unwrap();
        daily.push_str("\n## Personal notes\n\nKeep this manual note intact.\n");
        fs::write(&daily_path, &daily).unwrap();

        let second = render_vault(&vault, &entries, Some("omp/deepseek-v4.1-flash")).unwrap();
        assert!(second.written.is_empty());
        assert!(
            fs::read_to_string(&daily_path)
                .unwrap()
                .contains("Keep this manual note intact.")
        );

        let check = check_vault(&vault, "2026-12-29".parse().unwrap()).unwrap();
        assert_eq!(check.error_count(), 0, "{:?}", check.issues);
        assert_eq!(check.warning_count(), 0, "{:?}", check.issues);
    }

    #[test]
    fn render_escapes_markdown_and_html_in_log_text() {
        let vault = temp_vault("escape");
        let store = Store::new(vault.join("data"), "hyperion".into());
        store
            .append(
                "l-5678".into(),
                By::Agent,
                Body::Log(Log {
                    what: "Fixed user/<uid> handling on x86_64 with `ticks` and [brackets]".into(),
                    tags: vec!["darwin".into()],
                    see: Some("~/src/example".into()),
                    from: None,
                    day: Some("2026-12-29".parse().unwrap()),
                }),
            )
            .unwrap();
        store
            .append(
                "Pinax".into(),
                By::You,
                Body::Name(Name {
                    is: "Handles <uid> paths.".into(),
                    also: vec![],
                    see: None,
                    gone: false,
                }),
            )
            .unwrap();

        let entries = store.load().unwrap();
        render_vault(&vault, &entries, None).unwrap();

        let daily = fs::read_to_string(vault.join("daily/2026-12-29.md")).unwrap();
        assert!(
            daily.contains(
                r"Fixed user/\<uid\> handling on x86_64 with \`ticks\` and \[brackets\] [darwin]"
            ),
            "{daily}"
        );
        let glossary = fs::read_to_string(vault.join("glossary.md")).unwrap();
        assert!(glossary.contains(r"Handles \<uid\> paths."), "{glossary}");
        let check = check_vault(&vault, "2026-12-29".parse().unwrap()).unwrap();
        assert_eq!(check.error_count(), 0, "{:?}", check.issues);
    }

    #[test]
    fn render_escapes_link_destinations_for_unusual_filenames() {
        let vault = temp_vault("links");
        let path = vault.join("notes/Note (draft) >.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "---\ntitle: Note\ntype: map\nstatus: draft\ndescription: Plain.\nupdated_at: 2026-12-29T12:00:00Z\n---\n\n# Note\n",
        )
        .unwrap();
        let store = Store::new(vault.join("data"), "hyperion".into());
        store
            .append(
                "l-5678".into(),
                By::You,
                Body::Log(Log {
                    what: "Linked page".into(),
                    tags: vec![],
                    see: Some("https://example.com/a_(b)".into()),
                    from: None,
                    day: Some("2026-12-29".parse().unwrap()),
                }),
            )
            .unwrap();

        let entries = store.load().unwrap();
        render_vault(&vault, &entries, None).unwrap();

        assert!(!vault.join("notes/index.md").exists());
        let root_index = fs::read_to_string(vault.join("index.md")).unwrap();
        assert!(
            root_index.contains("- [Note](<notes/Note (draft) \\>.md>) (0 notes) — Plain."),
            "{root_index}"
        );
        let daily = fs::read_to_string(vault.join("daily/2026-12-29.md")).unwrap();
        assert!(
            daily.contains("[source](<https://example.com/a_(b)>)"),
            "{daily}"
        );
        let check = check_vault(&vault, "2026-12-29".parse().unwrap()).unwrap();
        assert_eq!(check.error_count(), 0, "{:?}", check.issues);
    }

    #[test]
    fn render_builds_altitude_index_reachability_emergent_hubs_and_queries() {
        let vault = temp_vault("altitude");
        let write = |rel: &str, text: &str| {
            let path = vault.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };

        write(
            "notes/20261230T000000--medieval-domain.md",
            "---\ntitle: Medieval Europe\ntype: map\nstatus: draft\ntags: [medieval]\ndescription: Top-level Domain Map for medieval studies.\n---\n\n# Medieval Europe\n\n- [Medieval transmission](./20261230T000001--medieval-map.md)\n",
        );
        write(
            "notes/20261230T000001--medieval-map.md",
            "---\ntitle: Medieval transmission\ntype: map\nstatus: draft\nparent: 20261230T000000--medieval-domain.md\ntags: [medieval, historiography]\ndescription: Entry map for Toledo and scholasticism.\n---\n\n# Medieval transmission\n\nStarts at [Demand](./20261230T000002--demand.md) and [Debate](./20261230T000004--debate.md).\n",
        );
        // 1-hop mapped claim linking to 2-hop mapped claim.
        write(
            "notes/20261230T000002--demand.md",
            "---\ntitle: Domestic demand drove translations\ntype: claim\nstatus: draft\ntags: [medieval, toledo]\ndescription: Demand came first.\n---\n\n# Domestic demand drove translations\n\nSee [Proclus](./20261230T000003--proclus.md) and [Debate](./20261230T000004--debate.md).\n",
        );
        write(
            "notes/20261230T000003--proclus.md",
            "---\ntitle: Liber de causis came from Proclus\ntype: claim\nstatus: stable\ntags: [medieval, philology]\ndescription: Proclus in Aristotle's cloak.\n---\n\n# Liber de causis came from Proclus\n",
        );
        write(
            "notes/20261230T000004--debate.md",
            "---\ntitle: Arabic vs Greek channels\ntype: debate\nstatus: draft\ntags: [medieval, historiography]\ndescription: Competing channels.\n---\n\n# Arabic vs Greek channels\n\nCites [Proclus](./20261230T000003--proclus.md).\n",
        );
        // Unmapped connected cluster of 3 notes with an emergent hub (2 incoming links).
        write(
            "notes/20261230T000005--frederick.md",
            "---\ntitle: Frederick II in Sicily\ntype: claim\nstatus: draft\ntags: [hohenstaufen, sicily]\n---\n\n# Frederick II in Sicily\n",
        );
        write(
            "notes/20261230T000006--naples.md",
            "---\ntitle: University of Naples 1224\ntype: claim\nstatus: draft\ntags: [hohenstaufen, universities]\n---\n\n# University of Naples 1224\n\nFounded by [Frederick](./20261230T000005--frederick.md).\n",
        );
        write(
            "notes/20261230T000007--melfi.md",
            "---\ntitle: Constitutions of Melfi 1231\ntype: claim\nstatus: draft\ntags: [hohenstaufen, law]\n---\n\n# Constitutions of Melfi 1231\n\nIssued by [Frederick](./20261230T000005--frederick.md).\n",
        );

        let entries = Store::new(vault.join("data"), "amarna".into())
            .load()
            .unwrap();
        render_vault(&vault, &entries, None).unwrap();

        assert!(!vault.join("notes/index.md").exists());
        let root = fs::read_to_string(vault.join("index.md")).unwrap();
        assert!(root.contains("## Domains (1)"), "{root}");
        assert!(
            root.contains("[Medieval Europe](notes/20261230T000000--medieval-domain.md) (1 map · 2 notes) — Top-level Domain Map for medieval studies."),
            "{root}"
        );
        // Child map is rolled up under its Domain rather than listed flat in root index.md.
        assert!(!root.contains("Medieval transmission"), "{root}");
        assert!(root.contains("`medieval` (5)"), "{root}");
        assert!(root.contains("`hohenstaufen` (3)"), "{root}");
        // Leaf mapped claims do not bloat root index.md.
        assert!(
            !root.contains("Liber de causis came from Proclus"),
            "{root}"
        );
        // Unmapped cluster hub surfaces automatically in Graph health.
        assert!(root.contains("Frederick II in Sicily"), "{root}");
        assert!(root.contains("**Unmapped notes:** 3"), "{root}");

        let check = check_vault(&vault, "2026-12-30".parse().unwrap()).unwrap();
        assert_eq!(check.error_count(), 0, "{:?}", check.issues);
        assert_eq!(check.warning_count(), 0, "{:?}", check.issues);
        assert_eq!(check.unmapped_notes, 3);
    }

    #[test]
    fn validates_map_parent_targets_and_cycles() {
        let vault = temp_vault("parent-check");
        fs::create_dir_all(vault.join("notes")).unwrap();
        fs::write(
            vault.join("notes/20261230T000001--a.md"),
            "---\ntitle: Map A\ntype: map\nstatus: draft\nparent: 20261230T000002--b.md\n---\n\n# Map A\n",
        )
        .unwrap();
        fs::write(
            vault.join("notes/20261230T000002--b.md"),
            "---\ntitle: Map B\ntype: map\nstatus: draft\nparent: 20261230T000001--a.md\n---\n\n# Map B\n",
        )
        .unwrap();
        fs::write(
            vault.join("notes/20261230T000003--claim.md"),
            "---\ntitle: Plain claim\ntype: claim\nstatus: draft\nparent: 20261230T000001--a.md\n---\n\n# Plain claim\n",
        )
        .unwrap();
        fs::write(
            vault.join("notes/20261230T000004--bad-target.md"),
            "---\ntitle: Bad target map\ntype: map\nstatus: draft\nparent: 20261230T000003--claim.md\n---\n\n# Bad target map\n",
        )
        .unwrap();

        let report = check_vault(&vault, "2026-12-30".parse().unwrap()).unwrap();
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.severity == Severity::Error && i.message.contains("forms a cycle")),
            "{:?}",
            report.issues
        );
        assert!(
            report.issues.iter().any(|i| {
                i.severity == Severity::Warning
                    && i.message.contains("only supported on `type: map`")
            }),
            "{:?}",
            report.issues
        );
        assert!(
            report.issues.iter().any(|i| {
                i.severity == Severity::Error && i.message.contains("must be an active `type: map`")
            }),
            "{:?}",
            report.issues
        );
    }

    #[test]
    fn next_denote_id_avoids_collisions_and_sanitizes_slugs() {
        let vault = temp_vault("denote-id");
        fs::create_dir_all(vault.join("notes")).unwrap();
        fs::write(vault.join("notes/20261231T014500--first.md"), "").unwrap();

        let ts: Timestamp = "2026-12-31T01:45:00Z".parse().unwrap();
        assert_eq!(next_denote_id(&vault, ts, None).unwrap(), "20261231T014501");
        assert_eq!(
            next_denote_id(&vault, ts, Some("Frederick II & Sicily!")).unwrap(),
            "20261231T014501--frederick-ii-sicily.md"
        );
    }

    #[test]
    fn rejects_invalid_yaml_and_duplicate_keys_with_file_and_line() {
        let vault = temp_vault("yaml");
        fs::create_dir_all(vault.join("notes")).unwrap();
        fs::write(
            vault.join("notes/20261229T000001--broken.md"),
            "---\ntitle: Broken\ntype: concept\ndescription: The fleet repository: host layout\n---\n\n# Broken\n",
        )
        .unwrap();
        fs::write(
            vault.join("notes/20261229T000002--duplicate.md"),
            "---\ntitle: Duplicate\ntype: concept\nstatus: draft\nstatus: stable\n---\n\n# Duplicate\n",
        )
        .unwrap();

        let report = check_vault(&vault, "2026-12-29".parse().unwrap()).unwrap();
        assert_eq!(report.error_count(), 2, "{:?}", report.issues);
        let broken = report
            .issues
            .iter()
            .find(|i| i.path == "notes/20261229T000001--broken.md")
            .expect("broken YAML page must be reported");
        assert_eq!(broken.line, 4, "{broken:?}");
        assert!(broken.message.contains("invalid YAML frontmatter"));
        let duplicate = report
            .issues
            .iter()
            .find(|i| i.path == "notes/20261229T000002--duplicate.md")
            .expect("duplicate key page must be reported");
        assert_eq!(duplicate.line, 5, "{duplicate:?}");
        assert!(duplicate.message.contains("duplicated key"));
    }

    #[test]
    fn reads_verified_list_and_single_mapping_as_current_events() {
        let vault = temp_vault("verified");
        fs::create_dir_all(vault.join("notes")).unwrap();
        fs::write(
            vault.join("notes/20261220T000001--list.md"),
            "---\ntitle: List\ntype: concept\nstatus: stable\ngenerated:\n  by: agent/test\n  at: 2026-12-20T00:00:00Z\nverified:\n  - by: human:test\n    at: 2026-12-21T00:00:00Z\n  - by: process:test\n    at: 2026-12-19T00:00:00Z\n---\n\n# List\n",
        )
        .unwrap();
        fs::write(
            vault.join("notes/20261220T000002--single.md"),
            "---\ntitle: Single\ntype: concept\nstatus: stable\ngenerated:\n  by: agent/test\n  at: 2026-12-20T00:00:00Z\nverified: { by: human:test, at: 2026-12-21T00:00:00Z }\n---\n\n# Single\n",
        )
        .unwrap();

        let report = check_vault(&vault, "2026-12-29".parse().unwrap()).unwrap();
        assert_eq!(report.error_count(), 0, "{:?}", report.issues);
        assert_eq!(report.warning_count(), 0, "{:?}", report.issues);
        assert_eq!(report.changed_since_verified, 0);
    }

    #[test]
    fn warns_when_generated_is_newer_than_every_verified_event() {
        let vault = temp_vault("stale-verification");
        fs::create_dir_all(vault.join("notes")).unwrap();
        fs::write(
            vault.join("notes/20261225T000001--old.md"),
            "---\ntitle: Old verification\ntype: concept\nstatus: stable\ngenerated:\n  by: agent/test\n  at: 2026-12-25T00:00:00Z\nverified: { by: human:test, at: 2026-12-20T00:00:00Z }\n---\n\n# Old verification\n",
        )
        .unwrap();

        let report = check_vault(&vault, "2026-12-29".parse().unwrap()).unwrap();
        assert_eq!(report.error_count(), 0, "{:?}", report.issues);
        assert_eq!(report.changed_since_verified, 1);
        assert_eq!(report.warning_count(), 1, "{:?}", report.issues);
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.message.contains("changed since verified"))
        );
    }

    #[test]
    fn ignores_incomplete_verified_events_with_a_warning() {
        let vault = temp_vault("incomplete-verified");
        fs::create_dir_all(vault.join("notes")).unwrap();
        fs::write(
            vault.join("notes/20261220T000001--partial.md"),
            "---\ntitle: Partial\ntype: concept\nstatus: stable\ngenerated:\n  by: agent/test\n  at: 2026-12-20T00:00:00Z\nverified:\n  - by: human:test\n  - { by: process:test, at: 2026-12-21T00:00:00Z }\n---\n\n# Partial\n",
        )
        .unwrap();

        let report = check_vault(&vault, "2026-12-29".parse().unwrap()).unwrap();
        assert_eq!(report.error_count(), 0, "{:?}", report.issues);
        assert_eq!(report.warning_count(), 1, "{:?}", report.issues);
        assert_eq!(report.changed_since_verified, 0);
        assert!(report.issues.iter().any(|i| {
            i.severity == Severity::Warning
                && i.message.contains("ignored `verified` event missing `at`")
        }));
    }

    #[test]
    fn rejects_legacy_verification_keys() {
        let vault = temp_vault("legacy");
        fs::create_dir_all(vault.join("notes")).unwrap();
        fs::write(
            vault.join("notes/20261220T000001--legacy.md"),
            "---\ntitle: Legacy\ntype: concept\nstatus: stable\nverified_at: 2026-12-20T00:00:00Z\nverified_by: human:test\ntrust: human-reviewed\n---\n\n# Legacy\n",
        )
        .unwrap();

        let report = check_vault(&vault, "2026-12-29".parse().unwrap()).unwrap();
        assert_eq!(report.error_count(), 3, "{:?}", report.issues);
        for key in ["verified_at", "verified_by", "trust"] {
            assert!(report.issues.iter().any(|i| {
                i.severity == Severity::Error
                    && i.message.contains(key)
                    && i.message.contains("`verified:")
            }));
        }
    }

    #[test]
    fn render_tolerates_unparseable_pages_without_modifying_them() {
        let vault = temp_vault("broken-index");
        fs::create_dir_all(vault.join("notes")).unwrap();
        let broken_path = vault.join("notes/20261229T000001--broken.md");
        let broken = "---\ntitle: Broken heading\ntype: concept\ndescription: Broken: YAML\n---\n\n# Broken heading\n";
        fs::write(&broken_path, broken).unwrap();
        let store = Store::new(vault.join("data"), "hyperion".into());
        let entries = store.load().unwrap();

        render_vault(&vault, &entries, None).unwrap();

        let root_index = fs::read_to_string(vault.join("index.md")).unwrap();
        assert!(root_index.contains("1 note"), "{root_index}");
        assert_eq!(fs::read_to_string(&broken_path).unwrap(), broken);
    }
}
