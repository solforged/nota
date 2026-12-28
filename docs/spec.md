# Nota Specification

Memory for one person and the agents they work with, stored in one plain-text folder (`~/wiki`).

It does four things:

1. **Names:** tells an agent which local or ambiguous names mean something particular here, and what they mean when it asks.
2. **Saved items:** keeps what you explicitly ask to keep, and brings it back later.
3. **Cards:** spaced-repetition flash cards scheduled with pure FSRS-4.5 over an append-only review log.
4. **The record:** searches past local sessions (`omp`, Claude Code, Antigravity) and plain Markdown notes without summarizing or indexing them.

## What doesn't belong here

| If it's... | It goes in... |
| --- | --- |
| Checkable by a machine | Lint, a test, or a hook |
| A rule that can't be checked | `AGENTS.md`, kept short |
| A reason behind code | A comment or a commit message |
| What was done | Git and the session itself |
| Where a long session left off | The harness's own compaction |
| Automated transcript summaries | Nowhere |

## Storage

```text
<vault>/
  data/
    log/<host>-YYYY-MM.jsonl       names, saved items, and card definitions
    reviews/<host>-YYYY-MM.jsonl   FSRS-4.5 review and undo events
  **/*.md                          plain Obsidian Markdown notes
```

The vault is `$NOTA_DIR`, else `$MEMORY_DIR`, else `~/wiki`.

A host only appends to its own monthly JSONL files, so Obsidian Sync (`ob` with `unsupported` file types enabled) never hits merge conflicts on structured state. Raw transcripts stay on the machine that created them.

### Entity log (`data/log/<host>-YYYY-MM.jsonl`)

Each line is one complete JSON entry. An edit appends a new line with the same `id` and `kind`. Latest `(ts, host)` wins; ties in the same file go to the later line.

| Field | Kind | Meaning |
| --- | --- | --- |
| `id` | all | Canonical name, `s-xxxx` save ID, or `c-xxxx` card ID |
| `ts` | all | UTC timestamp, RFC 3339 |
| `host` | all | Short hostname that wrote the line |
| `by` | all | `you` or `agent` |
| `kind` | all | `name`, `save`, or `card` |
| `is` | `name` | One-line definition (max 200 bytes) |
| `also` | `name` | Alternate spellings (optional) |
| `see` | `name` | Path or URL with more detail (optional) |
| `gone` | `name` | `true` hides the name everywhere (optional) |
| `what` | `save` | One-line description (max 200 bytes) |
| `why` | `save` | Reason in your words (max 500 bytes, optional) |
| `from` | `save`, `card` | Pointer, file, URL, or save ID (auto-filled from session when present) |
| `quote` | `save` | Excerpt up to 500 bytes in case the source disappears (optional) |
| `state` | `save` | `"open"`, `{"later":{"until":"YYYY-MM-DD"}}`, `"done"`, or `"dropped"` |
| `prompt` | `card` | Front of the card (max 2000 bytes, newlines allowed) |
| `answer` | `card` | Back of the card (max 2000 bytes, newlines allowed) |
| `deck` | `card` | Optional grouping label (max 64 bytes) |
| `notes` | `card` | Optional extra explanation shown after reveal (max 2000 bytes) |
| `suspended` | `card` | `true` excludes the card from reviews without losing review history |

### Review log (`data/reviews/<host>-YYYY-MM.jsonl`)

Append-only FSRS-4.5 events folded deterministically by `(ts, host, seq)`:

- `{"op":"review","card_id":"c-7k2m","ts":"…","rating":"again|hard|good|easy","elapsed_ms":3200,"host":"hyperion"}`
- `{"op":"undo","card_id":"c-7k2m","ts":"…","target_ts":"…","host":"hyperion"}`

An `undo` event cancels the matching `(card_id, target_ts)` review event before folding, so logs stay strictly immutable.

## Harness contract

- **Agents (`nota rules`):** receive only the sorted list of active names plus brief command instructions once per context window (prompt cache stays stable). Subagents (`--subagent`) get lookup and search instructions only.
- **Human (`nota reminder`):** shown quietly at the start of a new interactive session outside the agent's context (one rotating waiting save and/or due-card count). Costs zero tokens.
- **Escape hatch:** `NOTA_DISABLE=1` or `MEMO_DISABLE=1` silences harness hooks and refuses interactive commands.
