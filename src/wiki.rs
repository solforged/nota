//! OKF v0.3 frontmatter parsing, structural validation, deterministic Markdown
//! rendering (`daily/`, `entities/glossary.md`, `index.md`), and thin/rich wake
//! context assembly.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::{self, Write as _};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use saphyr::{AnnotatedMapping, AnnotatedSequence, LoadableYamlNode, MarkedYaml, Scalar, YamlData};

use crate::store::{Entries, Entry, Log, Name};

pub const CONCEPT_DIRS: &[(&str, &str)] = &[
    ("projects", "Projects"),
    ("concepts", "Concepts"),
    ("entities", "Entities"),
    ("investigations", "Investigations"),
    ("interests", "Interests"),
];

const USER_SNAPSHOT_MAX: usize = 1_200;
const NOW_MAX: usize = 1_500;
const INDEX_MAX: usize = 3_000;
const DAILY_RICH_MAX: usize = 2_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocStatus {
    Draft,
    Stable,
    Deprecated,
}

impl DocStatus {
    fn parse(s: &str) -> Option<Self> {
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
    pub aliases: Vec<String>,
    pub sources: Vec<String>,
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
            "aliases" => fm.aliases = yaml_string_list(value_node),
            "sources" => fm.sources = yaml_string_list(value_node),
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
        let parent_rel = rel.parent().unwrap_or(Path::new(""));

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

    Ok(report)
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
    for line in body.lines() {
        if let Some(h1) = line.strip_prefix("# ") {
            let t = h1.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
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

/// One line of an index map: a page, or a nested folder collapsed to its
/// `index.md`.
struct IndexEntry<'a> {
    rel: Cow<'a, Path>,
    title: Cow<'a, str>,
    /// Everything after the link.
    suffix: String,
}

fn index_suffix(note: &str, description: Option<&str>) -> String {
    match description {
        Some(description) => format!("{note} — {}", escape_inline(description)),
        None => note.to_string(),
    }
}

/// Splits the pages under concept directory `dir` into index map lines and
/// deprecated pages, each sorted by title. A direct subfolder with its own
/// hand-written `index.md` becomes one line linking to it, which counts the pages
/// below that aren't deprecated; none of those pages is listed.
fn index_entries<'a>(
    vault: &Path,
    dir: &str,
    pages: &'a [PageMeta],
) -> Result<(Vec<IndexEntry<'a>>, Vec<&'a PageMeta>)> {
    let mut entries = Vec::new();
    let mut deprecated = Vec::new();
    // Direct subfolders, with a live page count for those that have an `index.md`.
    let mut folders: BTreeMap<&OsStr, Option<usize>> = BTreeMap::new();
    for page in pages {
        let Ok(inside) = page.rel.strip_prefix(dir) else {
            continue;
        };
        let live = page.status != Some(DocStatus::Deprecated);
        let mut parts = inside.iter();
        if let (Some(folder), Some(_)) = (parts.next(), parts.next()) {
            let count = folders.entry(folder).or_insert_with(|| {
                let index = vault.join(dir).join(folder).join("index.md");
                index.is_file().then_some(0)
            });
            if let Some(count) = count {
                *count += usize::from(live);
                continue;
            }
        }
        if !live {
            deprecated.push(page);
            continue;
        }
        let draft = if page.status == Some(DocStatus::Draft) {
            " (`draft`)"
        } else {
            ""
        };
        entries.push(IndexEntry {
            rel: Cow::Borrowed(page.rel.as_path()),
            title: Cow::Borrowed(page.title.as_str()),
            suffix: index_suffix(draft, page.description.as_deref()),
        });
    }
    for (folder, count) in folders {
        let Some(count) = count else {
            continue;
        };
        let rel = Path::new(dir).join(folder).join("index.md");
        let path = vault.join(&rel);
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let (frontmatter, body) = split_page(&text);
        let fm = frontmatter.as_ref();
        let plural = if count == 1 { "" } else { "s" };
        entries.push(IndexEntry {
            rel: Cow::Owned(rel),
            title: Cow::Owned(page_title(fm, body, Some(folder))),
            suffix: index_suffix(
                &format!(" ({count} page{plural})"),
                fm.and_then(|f| f.description.as_deref()),
            ),
        });
    }
    entries.sort_by_key(|e| e.title.to_lowercase());
    deprecated.sort_by_key(|p| p.title.to_lowercase());
    Ok((entries, deprecated))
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

/// Deterministically renders `entities/glossary.md`, `daily/YYYY-MM-DD.md`,
/// subdirectory `index.md` files, and root `index.md`.
pub fn render_vault(
    vault: &Path,
    entries: &Entries,
    generator: Option<&str>,
) -> Result<RenderReport> {
    let mut report = RenderReport::default();
    let tz = TimeZone::system();

    // 1. Render `entities/glossary.md` from active `nota name` entries.
    let mut names: Vec<(&Entry, &Name)> = entries.names().collect();
    names.sort_by_key(|(entry, _)| entry.id.to_lowercase());
    let glossary_path = vault.join("entities/glossary.md");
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
                    .map(|s| format!(" ({})", format_see(vault, Path::new("entities"), s)))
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

    // 2. Render `daily/YYYY-MM-DD.md` from `nota log` + OKF concept page updates.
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
        if page.rel == Path::new("entities/glossary.md")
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

    // 3. Render subdirectory `index.md` files for populated OKF concept dirs and `daily/`.
    let mut category_summaries: Vec<(&str, &str, Vec<IndexEntry>)> = Vec::new();
    for &(dir, heading) in CONCEPT_DIRS {
        let (entries, deprecated) = index_entries(vault, dir, &concept_pages)?;

        if !entries.is_empty() || !deprecated.is_empty() {
            let mut inner = String::new();
            for entry in &entries {
                let link = link_destination(&relative_path(Path::new(dir), &entry.rel));
                let _ = writeln!(
                    inner,
                    "- [{}]({link}){}",
                    escape_inline(&entry.title),
                    entry.suffix
                );
            }
            if !deprecated.is_empty() {
                inner.push_str("\n## Deprecated\n\n");
                for page in &deprecated {
                    let link = link_destination(&relative_path(Path::new(dir), &page.rel));
                    let _ = writeln!(inner, "- [{}]({link})", escape_inline(&page.title));
                }
            }
            let sub_index = vault.join(dir).join("index.md");
            let existing = fs::read_to_string(&sub_index).ok();
            let default_doc = format!(
                "\
---
title: {heading}
---

# {heading}

<!-- nota:begin index -->
<!-- nota:end index -->
"
            );
            let rendered = splice_marked(existing.as_deref(), "index", &inner, &default_doc);
            write_if_changed(&sub_index, &rendered, &mut report)?;
        }
        category_summaries.push((dir, heading, entries));
    }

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

    // 4. Render root `index.md` (`okf_version: "0.3"`, no `type:`).
    let mut root_inner = String::new();
    let mut orientation_links = Vec::new();
    for (file, label) in [
        ("user.md", "User profile"),
        ("now.md", "Current focus"),
        ("log.md", "Wiki changelog"),
    ] {
        if vault.join(file).exists() {
            orientation_links.push(format!("- [{label}]({file})"));
        }
    }
    if !orientation_links.is_empty() {
        root_inner.push_str("## Orientation\n\n");
        for line in orientation_links {
            root_inner.push_str(&line);
            root_inner.push('\n');
        }
        root_inner.push('\n');
    }

    for (dir, heading, entries) in &category_summaries {
        if entries.is_empty() {
            continue;
        }
        let _ = writeln!(
            root_inner,
            "## [{heading}]({dir}/index.md) ({})\n",
            entries.len()
        );
        for entry in entries {
            let link = link_destination(&entry.rel.to_string_lossy());
            let _ = writeln!(
                root_inner,
                "- [{}]({link}){}",
                escape_inline(&entry.title),
                entry.suffix
            );
        }
        root_inner.push('\n');
    }

    if !daily_files.is_empty() {
        let _ = writeln!(
            root_inner,
            "## [Daily logs](daily/index.md) ({})\n",
            daily_files.len()
        );
        for rel in daily_files.iter().take(5) {
            let stem = rel
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let link = link_destination(&rel.to_string_lossy());
            let _ = writeln!(root_inner, "- [{stem}]({link})");
        }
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
        fs::create_dir_all(vault.join("projects")).unwrap();
        fs::write(
            vault.join("projects/nota.md"),
            "---\ntype: project\nstatus: stable\ndescription: Personal memory CLI.\ngenerated:\n  by: agent/test\n  at: 2026-12-20T00:00:00Z\nverified:\n  - by: human:test\n    at: 2026-12-20T00:00:00Z\nupdated_at: 2026-12-25T00:00:00Z\nstale_after: 2026-12-21\n---\n\n# Nota\n\nSee [[Broken]] and [missing](../concepts/none.md), but `[[code]]` is ignored.\n",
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
        assert!(report.issues.iter().any(|i| {
            i.message
                .contains("broken relative link `../concepts/none.md`")
        }));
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
        let glossary = fs::read_to_string(vault.join("entities/glossary.md")).unwrap();
        assert!(glossary.contains(r"Handles \<uid\> paths."), "{glossary}");
        let check = check_vault(&vault, "2026-12-29".parse().unwrap()).unwrap();
        assert_eq!(check.error_count(), 0, "{:?}", check.issues);
    }

    #[test]
    fn render_escapes_link_destinations_for_unusual_filenames() {
        let vault = temp_vault("links");
        let path = vault.join("concepts/Note (draft) >.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "---\ntype: concept\nstatus: draft\ndescription: Plain.\nupdated_at: 2026-12-29T12:00:00Z\n---\n\n# Note\n",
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

        let sub_index = fs::read_to_string(vault.join("concepts/index.md")).unwrap();
        assert!(
            sub_index.contains("- [Note](<Note (draft) \\>.md>) (`draft`) — Plain."),
            "{sub_index}"
        );
        let root_index = fs::read_to_string(vault.join("index.md")).unwrap();
        assert!(
            root_index.contains("- [Note](<concepts/Note (draft) \\>.md>) (`draft`) — Plain."),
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
    fn render_collapses_nested_folders_that_have_their_own_index() {
        let vault = temp_vault("nested");
        let write = |rel: &str, text: &str| {
            let path = vault.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let course = "---\ntitle: LLM course\ndescription: How models work.\n---\n\n# Contents\n\n- [Tokens](tokens.md)\n";
        write("concepts/llm/index.md", course);
        for (rel, title) in [
            ("concepts/alpha.md", "Alpha"),
            ("concepts/llm/tokens.md", "Tokens"),
            ("concepts/llm/softmax.md", "Softmax"),
            ("concepts/llm/attention.md", "Attention"),
            ("concepts/llm/extra/cache.md", "KV cache"),
            ("concepts/misc/zeta.md", "Zeta"),
        ] {
            write(rel, &format!("---\ntype: concept\n---\n\n# {title}\n"));
        }
        write(
            "concepts/llm/old.md",
            "---\ntype: concept\nstatus: deprecated\n---\n\n# Old\n",
        );

        let entries = Store::new(vault.join("data"), "hyperion".into())
            .load()
            .unwrap();
        render_vault(&vault, &entries, None).unwrap();

        let sub_index = fs::read_to_string(vault.join("concepts/index.md")).unwrap();
        assert!(
            sub_index.contains(
                "<!-- nota:begin index -->\n- [Alpha](alpha.md)\n- [LLM course](llm/index.md) (4 pages) — How models work.\n- [Zeta](misc/zeta.md)\n<!-- nota:end index -->"
            ),
            "{sub_index}"
        );
        let root_index = fs::read_to_string(vault.join("index.md")).unwrap();
        assert!(
            root_index.contains(
                "## [Concepts](concepts/index.md) (3)\n\n- [Alpha](concepts/alpha.md)\n- [LLM course](concepts/llm/index.md) (4 pages) — How models work.\n- [Zeta](concepts/misc/zeta.md)\n<!-- nota:end index -->"
            ),
            "{root_index}"
        );
        assert_eq!(
            fs::read_to_string(vault.join("concepts/llm/index.md")).unwrap(),
            course
        );

        let second = render_vault(&vault, &entries, None).unwrap();
        assert!(second.written.is_empty(), "{:?}", second.written);
    }

    #[test]
    fn rejects_invalid_yaml_and_duplicate_keys_with_file_and_line() {
        let vault = temp_vault("yaml");
        fs::create_dir_all(vault.join("projects")).unwrap();
        fs::write(
            vault.join("projects/broken.md"),
            "---\ntype: concept\ndescription: The fleet repository: host layout\n---\n\n# Broken\n",
        )
        .unwrap();
        fs::write(
            vault.join("projects/duplicate.md"),
            "---\ntype: concept\nstatus: draft\nstatus: stable\n---\n\n# Duplicate\n",
        )
        .unwrap();

        let report = check_vault(&vault, "2026-12-29".parse().unwrap()).unwrap();
        assert_eq!(report.error_count(), 2, "{:?}", report.issues);
        let broken = report
            .issues
            .iter()
            .find(|i| i.path == "projects/broken.md")
            .expect("broken YAML page must be reported");
        assert_eq!(broken.line, 3, "{broken:?}");
        assert!(broken.message.contains("invalid YAML frontmatter"));
        let duplicate = report
            .issues
            .iter()
            .find(|i| i.path == "projects/duplicate.md")
            .expect("duplicate key page must be reported");
        assert_eq!(duplicate.line, 4, "{duplicate:?}");
        assert!(duplicate.message.contains("duplicated key"));
    }

    #[test]
    fn reads_verified_list_and_single_mapping_as_current_events() {
        let vault = temp_vault("verified");
        fs::create_dir_all(vault.join("concepts")).unwrap();
        fs::write(
            vault.join("concepts/list.md"),
            "---\ntype: concept\nstatus: stable\ngenerated:\n  by: agent/test\n  at: 2026-12-20T00:00:00Z\nverified:\n  - by: human:test\n    at: 2026-12-21T00:00:00Z\n  - by: process:test\n    at: 2026-12-19T00:00:00Z\n---\n\n# List\n",
        )
        .unwrap();
        fs::write(
            vault.join("concepts/single.md"),
            "---\ntype: concept\nstatus: stable\ngenerated:\n  by: agent/test\n  at: 2026-12-20T00:00:00Z\nverified: { by: human:test, at: 2026-12-21T00:00:00Z }\n---\n\n# Single\n",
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
        fs::create_dir_all(vault.join("concepts")).unwrap();
        fs::write(
            vault.join("concepts/old.md"),
            "---\ntype: concept\nstatus: stable\ngenerated:\n  by: agent/test\n  at: 2026-12-25T00:00:00Z\nverified: { by: human:test, at: 2026-12-20T00:00:00Z }\n---\n\n# Old verification\n",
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
        fs::create_dir_all(vault.join("concepts")).unwrap();
        fs::write(
            vault.join("concepts/partial.md"),
            "---\ntype: concept\nstatus: stable\ngenerated:\n  by: agent/test\n  at: 2026-12-20T00:00:00Z\nverified:\n  - by: human:test\n  - { by: process:test, at: 2026-12-21T00:00:00Z }\n---\n\n# Partial\n",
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
        fs::create_dir_all(vault.join("concepts")).unwrap();
        fs::write(
            vault.join("concepts/legacy.md"),
            "---\ntype: concept\nstatus: stable\nverified_at: 2026-12-20T00:00:00Z\nverified_by: human:test\ntrust: human-reviewed\n---\n\n# Legacy\n",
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
    fn render_keeps_unparseable_pages_in_the_index() {
        let vault = temp_vault("broken-index");
        fs::create_dir_all(vault.join("concepts")).unwrap();
        let broken_path = vault.join("concepts/broken.md");
        let broken = "---\ntype: concept\ndescription: Broken: YAML\n---\n\n# Broken heading\n";
        fs::write(&broken_path, broken).unwrap();
        let store = Store::new(vault.join("data"), "hyperion".into());
        let entries = store.load().unwrap();

        render_vault(&vault, &entries, None).unwrap();

        let sub_index = fs::read_to_string(vault.join("concepts/index.md")).unwrap();
        assert!(sub_index.contains("(broken.md)"), "{sub_index}");
        assert_eq!(fs::read_to_string(&broken_path).unwrap(), broken);
    }
}
