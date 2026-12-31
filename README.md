# Nota

Personal memory and OKF v0.3 LLM-wiki tooling for one person and the agents they work with: conflict-free append logs (`name`, `log`, `fact`, `save`, `card`), FSRS-4.5 flash cards, live transcript search, scrubbed cross-host session digests, deterministic Markdown rendering (`glossary.md`, `daily/`, and bounded $O(1)$ root `index.md` with recursive `parent:` Domain Maps), Denote timestamp IDs (`nota id`), host-local SQLite FTS5 BM25 search and link-graph queries (`nota find`, `nota graph`, `nota reindex`), and structural OKF v0.3 validation.

Everything canonical lives in plain text inside one Obsidian-Sync-backed folder (`~/wiki`, overrideable with `NOTA_DIR` or `MEMORY_DIR`), paired with a disposable, non-synced host-local SQLite FTS5 cache under `$XDG_CACHE_HOME/nota/`.

## Commands

```sh
nota                                              # waiting saved items and summary counts
nota name                                         # list every defined name
nota name tern clio                               # look up one or more names
nota name aster --is "Second Mac, a laptop."      # define or update a name
nota name aster --gone                            # hide a name

nota log "Unified fleet on nix-config" --tag nix  # record a high-signal milestone
nota log [--date 2026-12-29] [--limit 20]         # list recent milestones

nota fact                                         # facts agents learned about you, to review
nota fact "Prefers short replies on mobile"       # add one
nota fact f-3k9p --is "Prefers short replies"     # correct it, or retire it with --gone

nota save "obshchina" --why "Zasulich drafts"     # save something for later
nota save s-c24w --done                           # or --drop, --open, --later 2027-01-04

nota card add --prompt "…" --answer "…" --deck greek
nota card list [--deck greek] [--due] [--all]
nota card edit c-7k2m --suspend                   # or --resume, --prompt, --answer, --deck
nota card status [--deck greek]
nota review [--deck greek] [--limit 20]           # interactive FSRS-4.5 review session
nota review --card c-7k2m --rate good             # non-interactive single rating
nota review --undo c-7k2m                         # undo the latest review for a card

nota digest                                       # extract scrubbed local session digests
nota digest --stdin < chat.json                   # digest part of a chat sent by a harness
nota id [--slug toledo-demand]                    # collision-free UTC Denote ID / filename
nota render                                       # render glossary.md, daily/, and bounded root index.md
nota check [--strict]                             # validate OKF v0.3 frontmatter, links, map parents, tags, and trust
nota reindex                                      # rebuild host-local SQLite FTS5 + link graph cache

nota find porson license                          # mixed BM25 wiki search + sessions, digests, logs, saves, cards, names
nota find --notes --under "Medieval Europe" --type debate --limit 20
nota find --tag medieval --unmapped
nota graph maps [--under "Medieval Europe"]       # indented recursive Map tree with transitive counts
nota graph backlinks 20261231T033208              # incoming links to a note
nota graph neighbors 20261231T033208 --depth 2    # 1-hop and 2-hop neighborhood
nota graph hubs [--under <map>] [--tag <tag>]     # top backlinked notes
nota graph tags [--under <map>] [--all]           # tag frequency table
nota graph bridges                                # notes bridging 2+ top-level Domains
nota open 20261231T033213                         # open a wiki note, pointer, save, log, fact, card, or name
```

Harnesses call hidden `nota rules [--mode auto|thin|rich] [--subagent] [--harness claude|agy|hermes|pi]` and `nota reminder`. The single-host background compiler calls hidden `nota compile-pack` and `nota compile-finish`. Set `NOTA_DISABLE=1` (or `MEMO_DISABLE=1`) to disable `nota` in a session.

## Hermes Agent

`hermes/` is a memory provider for [Hermes Agent](https://hermes-agent.nousresearch.com). Put `nota` on Hermes's `PATH`, link the folder to `~/.hermes/plugins/nota`, and set this in `~/.hermes/config.yaml`:

```yaml
memory:
  memory_enabled: false        # turns off MEMORY.md
  user_profile_enabled: false  # turns off USER.md
  provider: nota
```

Leave the `memory` toolset on, since Hermes ties providers to it. To pick the model that finds facts, set `auxiliary.nota_facts` or use Hermes's model picker.

## Development

```sh
nix flake check
nix develop -c cargo clippy --all-targets -- -D warnings
nix develop -c cargo test
nix develop -c cargo build
nix develop -c python3 scripts/conform.py target/debug/nota
nix develop -c python3 scripts/conform_hermes.py target/debug/nota
```

See [docs/spec.md](docs/spec.md) for the design and storage schema.
