//! Deterministic transcript scrubbing, cross-host digest extraction, compiler
//! batch packing, and watermarked completion with 30-day digest pruning.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};
use regex::bytes::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::record::{Places, Who};
use crate::store::{
    CompileManifest, CompilerStatus, DigestEntry, DigestTurn, Entries, Store, atomic_write,
};
use crate::wiki;

const TURN_MAX_BYTES: usize = 2_000;
/// Turns in one digest; a longer chat is split.
const DIGEST_MAX_TURNS: usize = 80;
pub const DIGEST_RETENTION_DAYS: i64 = 30;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct DigestState {
    #[serde(default)]
    files: BTreeMap<String, usize>,
}

pub struct DigestSummary {
    pub sessions_exported: usize,
    pub turns_exported: usize,
    pub skipped_active: usize,
}

fn secret_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
            r"AGE-SECRET-KEY-[A-Z0-9]{20,}",
            r"github_pat_[A-Za-z0-9_]{20,}",
            r"\bgh[pousr]_[A-Za-z0-9_]{20,}\b",
            r"\bsk-(?:proj-|ant-|live-|test-)?[A-Za-z0-9_-]{20,}\b",
            r"\bAKIA[0-9A-Z]{16}\b",
            r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b",
            r"\bAIza[0-9A-Za-z_-]{35}\b",
            r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{20,}\b",
            r"(?i)access-tokens\s*=\s*[A-Za-z0-9._~+/=:@-]+",
        ]
        .into_iter()
        .map(|pat| {
            RegexBuilder::new(pat)
                .unicode(false)
                .build()
                .expect("valid secret regex")
        })
        .collect()
    })
}

/// Deterministically replaces recognizable credentials and private keys before
/// text enters Obsidian-Sync-backed digest logs.
pub fn scrub_secrets(text: &str) -> String {
    let mut bytes = text.as_bytes().to_vec();
    for pat in secret_patterns() {
        bytes = pat.replace_all(&bytes, b"[REDACTED]").into_owned();
    }
    String::from_utf8(bytes)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

pub fn compact_turn(text: &str, max_bytes: usize) -> String {
    let scrubbed = scrub_secrets(text);
    let mut cleaned = String::new();
    let mut prev_blank = true;
    for raw_line in scrubbed.lines() {
        let line = raw_line.trim_end();
        if line.trim().is_empty() {
            if !prev_blank {
                cleaned.push('\n');
                prev_blank = true;
            }
        } else {
            if !cleaned.is_empty() && !cleaned.ends_with('\n') {
                cleaned.push('\n');
            }
            cleaned.push_str(line);
            cleaned.push('\n');
            prev_blank = false;
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let cut = trimmed.floor_char_boundary(max_bytes.saturating_sub(3));
    format!("{}…", trimmed[..cut].trim_end())
}

fn load_digest_state(path: &Path) -> Result<DigestState> {
    if !path.exists() {
        return Ok(DigestState::default());
    }
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    match serde_json::from_str(&text) {
        Ok(state) => Ok(state),
        Err(err) => {
            eprintln!("nota: reset corrupt digest state {}: {err}", path.display());
            Ok(DigestState::default())
        }
    }
}

fn save_digest_state(path: &Path, state: &DigestState) -> Result<()> {
    let mut json = serde_json::to_string_pretty(state)?;
    json.push('\n');
    atomic_write(path, json.as_bytes())
}

/// A turn as digests keep it, or nothing if no text is left.
fn digest_turn(who: Who, text: &str) -> Option<DigestTurn> {
    let text = compact_turn(text, TURN_MAX_BYTES);
    (!text.is_empty()).then(|| DigestTurn {
        who: who.label().to_string(),
        text,
    })
}

/// Splits a chat's new turns into digests, each with the last line it covers. The compiler
/// marks its progress by line and may stop between two digests, so one line's turns stay together.
fn split_turns(
    turns: impl IntoIterator<Item = (usize, DigestTurn)>,
) -> Vec<(usize, Vec<DigestTurn>)> {
    let mut parts: Vec<(usize, Vec<DigestTurn>)> = Vec::new();
    for (line, turn) in turns {
        match parts.last_mut() {
            Some((last, part)) if part.len() < DIGEST_MAX_TURNS || *last == line => {
                *last = line;
                part.push(turn);
            }
            _ => parts.push((line, vec![turn])),
        }
    }
    parts
}

/// Part of a chat, sent by a harness that keeps no transcript file nota can read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Chunk {
    session_id: String,
    harness: String,
    #[serde(default)]
    project: String,
    turns: Vec<ChunkTurn>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChunkTurn {
    who: Speaker,
    text: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Speaker {
    You,
    Agent,
}

/// Scrubs one JSON chunk of a chat and appends it as a digest. Returns the turns kept.
pub fn digest_chunk(store: &Store, json: &str, now: Timestamp) -> Result<usize> {
    let chunk: Chunk = serde_json::from_str(json).context("reading the chat from stdin")?;
    if chunk.session_id.trim().is_empty() || chunk.harness.trim().is_empty() {
        bail!("a chat needs a session_id and a harness");
    }
    if chunk.turns.len() > DIGEST_MAX_TURNS {
        bail!(
            "{} turns at once; send at most {DIGEST_MAX_TURNS}",
            chunk.turns.len()
        );
    }
    let turns: Vec<DigestTurn> = chunk
        .turns
        .iter()
        .filter_map(|turn| {
            let who = match turn.who {
                Speaker::You => Who::You,
                Speaker::Agent => Who::Agent,
            };
            digest_turn(who, &turn.text)
        })
        .collect();
    let kept = turns.len();
    if kept > 0 {
        let entry = DigestEntry {
            session_id: chunk.session_id,
            harness: chunk.harness,
            host: store.host().to_string(),
            project: chunk.project,
            ts: now,
            // There are no lines to count, and the compiler only needs a number that
            // grows with each chunk, even after older digests are pruned.
            up_to_line: usize::try_from(now.as_millisecond())?,
            turns,
        };
        store.append_digest(&entry, now)?;
    }
    Ok(kept)
}

pub fn extract_digests(
    store: &Store,
    places: &Places,
    state_path: &Path,
    min_age_secs: i64,
    lookback_days: i64,
    now: Timestamp,
) -> Result<DigestSummary> {
    let mut state = load_digest_state(state_path)?;
    let mut summary = DigestSummary {
        sessions_exported: 0,
        turns_exported: 0,
        skipped_active: 0,
    };

    let min_age = SignedDuration::from_secs(min_age_secs.max(0));
    let lookback = SignedDuration::from_hours(lookback_days.max(1) * 24);
    let mut state_dirty = false;

    for source in places.session_sources() {
        let key = source.path.display().to_string();
        let last_exported = state.files.get(&key).copied().unwrap_or(0);

        let modified = fs::metadata(&source.path)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|mtime| Timestamp::try_from(mtime).ok());

        if let Some(mtime) = modified {
            if min_age_secs > 0 && now.duration_since(mtime) < min_age {
                summary.skipped_active += 1;
                continue;
            }
            if last_exported == 0 && now.duration_since(mtime) > lookback {
                continue;
            }
        }

        let extracted = places.extract_session_since(&source, last_exported)?;
        if extracted.total_lines <= last_exported {
            continue;
        }

        if extracted.is_compiler_session {
            state.files.insert(key, extracted.total_lines);
            state_dirty = true;
            continue;
        }

        let turns = extracted
            .turns
            .iter()
            .filter_map(|(line, who, text)| Some((*line, digest_turn(*who, text)?)));
        let parts = split_turns(turns);
        summary.sessions_exported += usize::from(!parts.is_empty());
        for (up_to_line, turns) in parts {
            summary.turns_exported += turns.len();
            let entry = DigestEntry {
                session_id: extracted.id.clone(),
                harness: extracted.harness.to_string(),
                host: store.host().to_string(),
                project: extracted.project.clone(),
                ts: extracted.last_ts.or(modified).unwrap_or(now),
                up_to_line,
                turns,
            };
            store.append_digest(&entry, now)?;
        }

        state.files.insert(key, extracted.total_lines);
        state_dirty = true;
    }

    if state_dirty {
        save_digest_state(state_path, &state)?;
    }

    Ok(summary)
}

/// Packs uncompiled append-log entries and cross-host scrubbed digests into a
/// bounded Markdown prompt payload and writes a watermark manifest.
pub fn compile_pack(
    store: &Store,
    entries: &Entries,
    max_bytes: usize,
    manifest_out: Option<&Path>,
) -> Result<(String, CompileManifest)> {
    let status = store.load_compiler_status()?.unwrap_or_default();
    let digests = store.load_digests()?;
    let tz = TimeZone::system();

    let pending_logs: Vec<_> = entries
        .logs()
        .filter(|(entry, _)| status.last_log_ts.is_none_or(|last| entry.ts > last))
        .collect();

    let pending_digests: Vec<_> = digests
        .into_iter()
        .filter(|entry| {
            let watermark = status
                .compiled_digests
                .get(&entry.watermark_key())
                .copied()
                .unwrap_or(0);
            entry.up_to_line > watermark
        })
        .collect();

    let mut manifest = CompileManifest::default();
    let mut out = String::new();

    if !pending_logs.is_empty() {
        out.push_str("### Uncompiled `nota log` entries\n\n");
        for (entry, log) in pending_logs {
            let zdt = entry.ts.to_zoned_datetime(tz.clone());
            let tags = if log.tags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", log.tags.join(", "))
            };
            let see = log
                .see
                .as_deref()
                .map(|s| format!(" — {s}"))
                .unwrap_or_default();
            let line = format!(
                "- {} ({}, `{}`): {}{tags}{see}\n",
                zdt.strftime("%Y-%m-%d %H:%M"),
                entry.host,
                entry.id,
                log.what
            );
            if !out.is_empty() && out.len() + line.len() > max_bytes && manifest.log_count > 0 {
                break;
            }
            out.push_str(&line);
            manifest.log_count += 1;
            manifest.max_log_ts = Some(
                manifest
                    .max_log_ts
                    .map_or(entry.ts, |prev| prev.max(entry.ts)),
            );
        }
        out.push('\n');
    }

    if !pending_digests.is_empty() {
        let mut header_written = false;
        for entry in pending_digests {
            let zdt = entry.ts.to_zoned_datetime(tz.clone());
            let project = if entry.project.is_empty() {
                "general"
            } else {
                entry.project.as_str()
            };
            let mut section = String::new();
            let _ = writeln!(
                section,
                "#### {} {} ({}, {}, `{}`)",
                zdt.strftime("%Y-%m-%d %H:%M"),
                project,
                entry.host,
                entry.harness,
                entry.session_id
            );
            for turn in &entry.turns {
                let _ = writeln!(
                    section,
                    "- **{}**: {}",
                    turn.who,
                    turn.text.replace('\n', "\n  ")
                );
            }
            section.push('\n');

            if out.len() + section.len() > max_bytes
                && (manifest.log_count > 0 || manifest.digest_count > 0)
            {
                break;
            }
            if !header_written {
                out.push_str("### Uncompiled session digests\n\n");
                header_written = true;
            }
            out.push_str(&section);
            manifest.digest_count += 1;
            let key = entry.watermark_key();
            let prev = manifest.digests.get(&key).copied().unwrap_or(0);
            manifest.digests.insert(key, prev.max(entry.up_to_line));
        }
    }

    if let Some(path) = manifest_out {
        let mut json = serde_json::to_string_pretty(&manifest)?;
        json.push('\n');
        atomic_write(path, json.as_bytes())?;
    }

    Ok((out, manifest))
}

pub fn compile_finish(
    store: &Store,
    vault: &Path,
    ok: bool,
    error: Option<String>,
    manifest_path: Option<&Path>,
    today: Date,
    now: Timestamp,
) -> Result<(CompilerStatus, Vec<PathBuf>)> {
    let mut status = store.load_compiler_status()?.unwrap_or_default();
    status.host = store.host().to_string();
    status.last_run_at = Some(now);
    status.ok = ok;
    status.error = if ok { None } else { error };

    let mut pruned = Vec::new();
    if ok {
        status.last_ok_at = Some(now);
        if let Some(path) = manifest_path
            && path.exists()
        {
            let text =
                fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
            let manifest: CompileManifest = serde_json::from_str(&text)
                .with_context(|| format!("parsing {}", path.display()))?;
            if let Some(max_ts) = manifest.max_log_ts {
                status.last_log_ts = Some(status.last_log_ts.map_or(max_ts, |p| p.max(max_ts)));
            }
            for (key, line) in manifest.digests {
                let prev = status.compiled_digests.get(&key).copied().unwrap_or(0);
                status.compiled_digests.insert(key, prev.max(line));
            }
        }
        pruned = store.prune_compiled_digests(&status, today, DIGEST_RETENTION_DAYS)?;
    }

    let report = wiki::check_vault(vault, today)?;
    status.draft_count = report.draft_pages;
    status.stale_count = report.stale_pages;
    status.changed_since_verified = report.changed_since_verified;

    store.save_compiler_status(&status)?;
    Ok((status, pruned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_secrets_redacts_common_tokens_and_private_keys() {
        let gh = format!("{}_{}", "ghp", "1234567890abcdefghij1234567890");
        let pat = format!("{}_{}", "github_pat", "1234567890abcdefghij1234567890");
        let sk = format!("{}-{}", "sk-proj", "abcdefghijklmnopqrstuvwxyz1234");
        let bearer = format!("Bearer {}.abc", "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9");
        let age = format!(
            "{}-{}",
            "AGE-SECRET-KEY", "1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ"
        );
        let pem = format!(
            "{} OPENSSH PRIVATE KEY-----\nsecret-material\n{} OPENSSH PRIVATE KEY-----",
            "-----BEGIN", "-----END"
        );
        let raw = format!(
            "{gh}\n{pat}\n{sk}\nAuthorization: {bearer}\n{age}\n{pem}\nnormal text stays intact"
        );
        let scrubbed = scrub_secrets(&raw);
        assert!(!scrubbed.contains(&gh));
        assert!(!scrubbed.contains(&pat));
        assert!(!scrubbed.contains(&sk));
        assert!(!scrubbed.contains("eyJhbGci"));
        assert!(!scrubbed.contains(&age));
        assert!(!scrubbed.contains("secret-material"));
        assert!(scrubbed.contains("normal text stays intact"));
    }

    #[test]
    fn compact_turn_truncates_safely_on_utf8_boundaries() {
        let greek = "ὑπόμνημα ".repeat(500);
        let out = compact_turn(&greek, 120);
        assert!(out.len() <= 120);
        assert!(out.ends_with('…'));
    }
}
