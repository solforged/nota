# Nota Specification

Memory for one person and the agents they work with, stored in one Obsidian-Sync-backed folder (`~/wiki`).

It combines three layers in one binary:

1. **Append-only structured logs (OptMem pattern):** local names (`nota name`), high-signal milestones (`nota log`), facts learned about the user (`nota fact`), explicit saved items (`nota save`), and FSRS-4.5 flash cards (`nota card`, `nota review`).
2. **Cross-host scrubbed digests & deterministic daily views:** periodic `nota digest` extracts compact user/assistant conversational text across `omp`, Pi, Claude Code, and Antigravity; `nota render` deterministically builds `glossary.md`, `daily/YYYY-MM-DD.md`, `daily/index.md`, and the bounded $O(1)$ root `index.md`.
3. **Flat Denote OKF v0.3 wiki + local SQLite FTS5 & graph index:** all durable knowledge notes live flat inside `notes/` (`YYYYMMDDTHHMMSS--slug.md`, minted with `nota id`) with orthogonal YAML `title:`, `type:` (`map`, `claim`, `debate`, `reference`, `project`, `investigation`, `concept`, `entity`), `tags:`, and optional `parent:` on `type: map` notes to build recursive Domain → Cluster Map hierarchies. A disposable, host-local SQLite + FTS5 + directed-link-graph cache (`$XDG_CACHE_HOME/nota/wiki-<hash>.db`, never synced) transparently powers BM25-ranked `nota find`, `nota graph {maps, backlinks, neighbors, hubs, tags, bridges}`, and `nota open <denote-id>`, while `nota check` validates live Markdown directly from disk.

## Storage

```text
<vault>/
  index.md                          Bounded altitude map (OKF v0.3, no `type:`, rendered by `nota render`)
  log.md                            Compile/tend changelog and suggested updates for stable pages
  user.md                           Durable user profile (`## Snapshot` & `## Working style` protected)
  now.md                            Current focus and active threads
  glossary.md                       Deterministically rendered local names (`type: entity`)
  library.base                      Multi-view Obsidian Base over `notes/` (ignored by `nota check`)
  notes/                            One flat Denote drawer (`YYYYMMDDTHHMMSS--slug.md`; no generated `notes/index.md`)
  daily/YYYY-MM-DD.md               Deterministically rendered daily activity logs (+ `daily/index.md`)
  assets/                           Images, SVGs, and manuscript plates
  data/
    log/<host>-YYYY-MM.jsonl        names, milestones, facts, saved items, and card definitions
    reviews/<host>-YYYY-MM.jsonl    FSRS-4.5 review and undo events
    digest/<host>-YYYY-MM.jsonl     scrubbed conversational session digests
    state/compiler-status.json      single-writer compiler watermarks and health status
```

Root `index.md` stays permanently $O(1)$-bounded for waking agents (`INDEX_MAX` = 4,500 bytes): `nota render` emits `## Orientation` (linking `library.base` and live note count), top-level `## Domains` (root `type: map` notes without `parent:`, with transitive `(K maps · N notes)` counts and ≤100-char descriptions), recency-capped `## Projects` and `## Investigations` (top 8 each), a `## Tag atlas` (top 20 tags), `## Graph health` (top 5 emergent backlink hubs and unmapped count), and recent daily logs. Generated `notes/index.md` is retired to avoid linear Obsidian Sync churn; Obsidian uses Domain Maps + `library.base`, while agents and terminal workflows query `$XDG_CACHE_HOME/nota/wiki-<hash>.db` via `nota find` and `nota graph` (rebuilt cleanly via `nota reindex`).

Directed graph reachability from live root entry points (`map`, `project`, `investigation`) defines whether a note in `notes/` is mapped or unmapped. Domain/Map scope (`--under <map>`, Domain counts, and cross-Domain `nota graph bridges`) covers live non-map notes linked directly by a map or any of its `parent:`-descendant maps, preventing cross-cluster leaf bridges from leaking counts across Domains.

The vault is `$NOTA_DIR`, else `$MEMORY_DIR`, else `~/wiki`.

Each host only appends to its own monthly JSONL files (`data/log/`, `data/reviews/`, `data/digest/`), while one designated host (`amarna`) owns scheduled `nota render` and background compilation so Obsidian Sync (`ob` with `unsupported` file types enabled) avoids merge conflicts. Raw agent transcripts stay local on the machine that created them.

### Entity log (`data/log/<host>-YYYY-MM.jsonl`)

Each line is one complete JSON entry. An edit appends a new line with the same `id` and `kind`. Latest `(ts, host)` wins; ties in the same file go to the later line.

| Field | Kind | Meaning |
| --- | --- | --- |
| `id` | all | Canonical name, `l-xxxx` log ID, `f-xxxx` fact ID, `s-xxxx` save ID, or `c-xxxx` card ID |
| `ts` | all | UTC timestamp, RFC 3339 |
| `host` | all | Short hostname that wrote the line |
| `by` | all | `you` or `agent` |
| `kind` | all | `name`, `log`, `fact`, `save`, or `card` |
| `is` | `name` | One-line definition (max 200 bytes) |
| `also` | `name` | Alternate spellings (optional) |
| `see` | `name`, `log` | Path, wiki relative path, or URL (optional) |
| `gone` | `name`, `fact` | `true` hides the name everywhere or retires the fact (optional) |
| `what` | `log`, `fact`, `save` | One-line description (max 200 bytes) |
| `tags` | `log` | Topic tags (each max 64 bytes, optional) |
| `day` | `log` | Explicit local `YYYY-MM-DD` date override (optional) |
| `why` | `save` | Reason in your words (max 500 bytes, optional) |
| `from` | `log`, `fact`, `save`, `card` | Pointer, file, URL, save ID, or Hermes session ID (auto-filled from session when present) |
| `quote` | `save` | Excerpt up to 500 bytes in case the source disappears (optional) |
| `state` | `save` | `"open"`, `{"later":{"until":"YYYY-MM-DD"}}`, `"done"`, or `"dropped"` |
| `prompt` | `card` | Front of the card (max 2000 bytes, newlines allowed) |
| `answer` | `card` | Back of the card (max 2000 bytes, newlines allowed) |
| `deck` | `card` | Optional grouping label (max 64 bytes) |
| `notes` | `card` | Optional extra explanation shown after reveal (max 2000 bytes) |
| `suspended` | `card` | `true` excludes the card from reviews without losing review history |

A fact is something an agent learned about the user and nobody has reviewed. Accepting it means writing it into `user.md` and retiring the entry, so it lives in one place. Adding a fact that is already active changes nothing. Builds without the `fact` kind skip those lines with a warning, so update every host before writing the first one.

### Review log (`data/reviews/<host>-YYYY-MM.jsonl`)

Append-only FSRS-4.5 events folded deterministically by `(ts, host, seq)`:

- `{"op":"review","card_id":"c-7k2m","ts":"…","rating":"again|hard|good|easy","elapsed_ms":3200,"host":"hyperion"}`
- `{"op":"undo","card_id":"c-7k2m","ts":"…","target_ts":"…","host":"hyperion"}`

An `undo` event cancels the matching `(card_id, target_ts)` review event before folding, so logs stay strictly immutable.

### Scrubbed session digests (`data/digest/<host>-YYYY-MM.jsonl`)

- `nota digest` tracks per-host file line watermarks in `$XDG_STATE_HOME/nota/digest-state.json`.
- Exports only user/assistant conversational text (no tool calls, tool outputs, thinking blocks, or `<!-- nota-compile -->` compiler self-sessions), redacting recognizable secret patterns and capping turn lengths. A chat with more than 80 new turns is split into several digests.
- `nota digest --stdin` takes part of one chat from a harness without transcript files, such as Hermes: `{"session_id":"…","harness":"hermes","project":"…","turns":[{"who":"you|agent","text":"…"}]}`, with at most 80 turns and an optional `project`. It scrubs and caps text the same way, and uses the time in milliseconds as `up_to_line`.
- `nota find` searches the digests of sessions whose transcript isn't on this machine. Their pointers are `<session>:<line>.<turn>`, naming a line of the digest file, and stop working once that file is pruned.
- Writes into the current UTC month (`<host>-YYYY-MM.jsonl`) so closed past months are never reopened after pruning.
- `nota compile-finish --ok` auto-prunes closed past-month digest files older than 30 days once every contained entry is watermarked compiled.

### OKF v0.3 validation (`nota check`)

- Frontmatter must be valid YAML 1.2, including unique keys; invalid frontmatter is reported as an error with the file and line.
- Every non-reserved `.md` file must begin with YAML frontmatter containing a non-empty `type:` field.
- Reserved `index.md`, subdirectory `index.md`, and `log.md` must not declare `type:`; root `index.md` must declare `okf_version: "0.3"`.
- Internal links must be standard relative Markdown links pointing to existing files inside the vault; `[[wikilinks]]` and leading-`/` internal links are rejected.
- Reviews use OKF's `verified` list of `{by, at}` events (a single mapping is accepted). An event is current when its `at` is at or after `generated.at` (or when `generated` is absent); Nota also compares `updated_at`. Events missing `by` or `at` are ignored with a warning.
- The old `verified_at`, `verified_by`, and `trust` keys are errors; replace them with `verified`.
- Trust expiry (a verified page with no current event), `stale_after` dates before today, deprecated pages without `superseded_by`, `parent:` on non-map notes, missing YAML `title:` or `title:`/`# ` heading drift inside `notes/`, non-kebab-case or `type:`-duplicating YAML `tags:`, and stray Markdown files in legacy category folders (`projects/`, `concepts/`, `entities/`, `investigations/`, `interests/`) are reported as warnings (or errors under `--strict`). Invalid, missing, non-map, or cyclic `parent:` targets on `type: map` notes are errors.
- Rendered `daily/` and root `glossary.md` pages stamp `generated.by` with the active harness and model type (for example `omp/deepseek-v4.1-flash`), reusing the newest local session transcript when a render has no live session, such as the periodic timer.

## Harness contract

- **Agents (`nota rules [--mode auto|thin|rich]`):** injected once per context window so prompt caches stay stable.
  - **Thin mode** (inside a git repo outside `~/wiki`): sorted active names, command instructions, `user.md` `## Snapshot`, `now.md`, and root `index.md`.
  - **Rich mode** (outside a git repo, or inside `~/wiki`): thin mode plus the 2 most recent `daily/` logs.
  - **Subagents (`--subagent`):** read-only lookup/search instructions and sorted active names only.
  - **Hermes (`--harness hermes`):** plain text, plus up to 3,500 bytes of unreviewed facts, newest first. Other harnesses get a fact only once it is in `user.md`, though `nota find` shows it as unreviewed.
  - **Pi (`--harness pi`):** plain text with the same rules, worded for the `memory` tool of the extension in `~/src/pi-mono`, which runs nota on the host. Pi's sandbox has no nota to run in a shell.
- **Hermes plugin (`hermes/`):** the only memory Hermes has once its built-in store is off.
  - After 30 quiet minutes, on `/new`, when a chat ends, and before compression, it sends the turns since the last time to `nota digest --stdin`, then asks Hermes's model for at most 5 facts and adds or corrects them with `nota fact`. Scheduled runs and subagents write nothing.
  - Turns wait in memory until then, so a crash loses at most what was said since the last time. Hermes still has them in its own session store.
  - If nota or the model fails, Hermes says so, right away on the command line and with the next message elsewhere, and never falls back to its built-in store.
- **Human (`nota reminder`):** shown quietly at the start of a new interactive session outside the agent's context (rotating waiting save, due FSRS cards, compiler failures or >48h staleness from `data/state/compiler-status.json`, and pending `draft`/stale/changed-since-verified/unmapped/oversized-map wiki counts). Costs zero tokens.
- **Escape hatch:** `NOTA_DISABLE=1` or `MEMO_DISABLE=1` silences harness hooks and refuses interactive commands.
