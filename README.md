# Nota

Personal memory for one person and the coding agents they work with: local names, explicit saved items, FSRS-4.5 flash cards, and live search across past sessions and plain Markdown notes.

Everything lives in one Obsidian-Sync-backed folder (`~/wiki`, overrideable with `NOTA_DIR` or `MEMORY_DIR`) with zero database, zero background indexer, and zero automated transcript summarization.

## Vault layout

```text
~/wiki/
├── data/
│   ├── log/<host>-YYYY-MM.jsonl      # append-only names, saved items, and cards
│   └── reviews/<host>-YYYY-MM.jsonl  # append-only FSRS-4.5 review and undo events
└── **/*.md                           # plain Obsidian Markdown notes
```

Each host only ever appends to its own monthly JSONL files, so `obsidian-headless` (`ob`) with `unsupported` file types syncs structured state across hosts without merge conflicts. Raw agent transcripts stay local to the machine that created them.

## Commands

```sh
nota                                          # waiting saved items and summary counts
nota name                                     # list every defined name
nota name tern clio                           # look up one or more names
nota name aster --is "Second Mac, a laptop."  # define or update a name
nota name aster --gone                        # hide a name

nota save "obshchina" --why "Zasulich drafts" # save something for later
nota save s-c24w --done                       # or --drop, --open, --later 2027-01-04

nota card add --prompt "…" --answer "…" --deck greek
nota card list [--deck greek] [--due] [--all]
nota card edit c-7k2m --suspend               # or --resume, --prompt, --answer, --deck
nota card status [--deck greek]
nota review [--deck greek] [--limit 20]       # interactive FSRS-4.5 review session
nota review --card c-7k2m --rate good         # non-interactive single rating
nota review --undo c-7k2m                     # undo the latest review for a card

nota find porson license                      # search sessions, notes, names, saves, cards
nota open 01a29b86-1160:216 -C 2              # open a transcript pointer, save, card, or name
```

Harnesses call hidden `nota rules` and `nota reminder`. Set `NOTA_DISABLE=1` (or `MEMO_DISABLE=1`) to disable `nota` in a session.

## Development

```sh
nix flake check
nix develop -c cargo clippy --all-targets -- -D warnings
nix develop -c cargo test
nix develop -c python3 scripts/conform.py target/debug/nota
```

See [docs/spec.md](docs/spec.md) for the design and storage schema.
