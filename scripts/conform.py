#!/usr/bin/env python3
"""Check a build of nota by running it.

  conform.py <nota> [--repeat N] [-k TEXT]

Each case gets an empty home of its own in America/New_York and never touches the real one.
"""

import argparse
import difflib
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import time
from collections import namedtuple
from concurrent.futures import ThreadPoolExecutor
from datetime import UTC, datetime, timedelta
from pathlib import Path
from zoneinfo import ZoneInfo

ZONE = "America/New_York"
HOST = socket.gethostname().split(".")[0]
SAVE_ID = "s-[2-9a-hjkmnp-tv-z]{4}"
LOG_ID = "l-[2-9a-hjkmnp-tv-z]{4}"
CARD_ID = "c-[2-9a-hjkmnp-tv-z]{4}"
FACT_ID = "f-[2-9a-hjkmnp-tv-z]{4}"
SESSION = "01a29b86-1160-77ad-af85-42108798920e"
SHORT = "01a29b86-1160"

CASES = []
Ran = namedtuple("Ran", "code out err")


def case(check):
    CASES.append(check)
    return check


class Failed(Exception):
    pass


def equal(got, want):
    if got == want:
        return
    if isinstance(got, str) and isinstance(want, str):
        lines = difflib.unified_diff(
            want.splitlines(), got.splitlines(), "wanted", "got", lineterm=""
        )
        raise Failed("\n".join(lines) or f"wanted {want!r}\ngot    {got!r}")
    raise Failed(f"wanted {want!r}\ngot    {got!r}")


def includes(text, part):
    if part not in text:
        raise Failed(f"wanted {part!r} in\n{text}")


def today():
    return datetime.now(ZoneInfo(ZONE)).date()


class Home:
    def __init__(self, program, root):
        self.program = program
        self.root = root
        self.log_dir = root / "wiki/data/log"
        self.reviews_dir = root / "wiki/data/reviews"

    def env(self, extra):
        env = {"HOME": str(self.root), "TZ": ZONE, "PATH": "/usr/bin:/bin"}
        # A Nix build has no /usr/share/zoneinfo; the flake check says where to look instead.
        if zoneinfo := os.environ.get("TZDIR"):
            env["TZDIR"] = zoneinfo
        return env | extra

    def run(self, *args, stdin=None, cwd=None, **env):
        done = subprocess.run(
            [self.program, *args],
            env=self.env(env),
            cwd=cwd,
            input=stdin.encode() if isinstance(stdin, str) else stdin,
            capture_output=True,
            timeout=30,
            check=False,
        )
        return Ran(done.returncode, done.stdout.decode(), done.stderr.decode())

    def prints(self, *args, stdin=None, cwd=None, **env):
        ran = self.run(*args, stdin=stdin, cwd=cwd, **env)
        equal((ran.code, ran.err), (0, ""))
        return ran.out

    def refuses(self, reason, *args, stdin=None, cwd=None, **env):
        ran = self.run(*args, stdin=stdin, cwd=cwd, **env)
        equal((ran.code, ran.out), (1, ""))
        includes(ran.err, reason)

    def misused(self, *args):
        ran = self.run(*args)
        equal((ran.code, ran.out), (2, ""))

    def write(self, path, text, modified=None):
        path = self.root / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(text if isinstance(text, bytes) else text.encode())
        if modified:
            at = datetime.fromisoformat(modified).timestamp()
            os.utime(path, (at, at))
        return path

    def log(self, *entries, file="other-2026-12.jsonl"):
        text = "".join(json.dumps(e, ensure_ascii=False) + "\n" for e in entries)
        self.write(self.log_dir / file, text)

    def logged(self):
        month = datetime.now(UTC).strftime("%Y-%m")
        text = (self.log_dir / f"{HOST}-{month}.jsonl").read_text()
        equal(text[-1], "\n")
        entries = [json.loads(line) for line in text.splitlines()]
        for entry in entries:
            at = entry.pop("ts")
            equal(at[-1], "Z")
            age = datetime.now(UTC) - datetime.fromisoformat(at[:19] + "+00:00")
            equal(timedelta(0) <= age < timedelta(minutes=1), True)
        return entries

    def reviewed(self):
        month = datetime.now(UTC).strftime("%Y-%m")
        text = (self.reviews_dir / f"{HOST}-{month}.jsonl").read_text()
        equal(text[-1], "\n")
        return [json.loads(line) for line in text.splitlines()]

    def omp(self, *messages, session=SESSION, project="pinax"):
        first = {"type": "session", "id": session, "cwd": f"/Users/x/src/{project}"}
        return self.write(
            f".omp/agent/sessions/-src-{project}/2026-12-22T02-13-04-480Z_{session}.jsonl",
            lines(first, *messages),
        )

    def pi(self, *messages, session="01a2bbbb-0002-77ad-af85-42108798920e", project="pi-mono"):
        first = {"type": "session", "version": 3, "id": session, "cwd": f"/Users/x/src/{project}"}
        return self.write(
            f".pi/agent/sessions/--Users-x-src-{project}--/2026-12-22T02-13-04-480Z_{session}.jsonl",
            lines(first, *messages),
        )

    def claude(self, *entries, session="7c42cbd8-2338-438b-a803-dfa58cf80ffb"):
        return self.write(f".claude/projects/-x/{session}.jsonl", lines(*entries))

    def antigravity(self, *entries, session="92c95616-0e68-445b-ba4c-f41714e8f392"):
        logs = f".gemini/antigravity-cli/brain/{session}/.system_generated/logs"
        return self.write(f"{logs}/transcript.jsonl", lines(*entries))


def lines(*entries):
    return "".join(
        json.dumps(e, ensure_ascii=False, separators=(",", ":")) + "\n" for e in entries
    )


def text(value):
    return {"type": "text", "text": value}


def said(role, at, *content):
    blocks = [text(c) if isinstance(c, str) else c for c in content]
    message = {"role": role, "content": blocks}
    return {"type": "message", "timestamp": f"2026-12-22T{at}Z", "message": message}


def name(id, meaning, ts="2026-12-22T05:00:00Z", host="h", **more):
    return {
        "id": id,
        "ts": ts,
        "host": host,
        "by": "you",
        "kind": "name",
        "is": meaning,
        **more,
    }


def save(id, what, ts="2026-12-22T05:00:00Z", state="open", **more):
    entry = {"id": id, "ts": ts, "host": "h", "by": "you", "kind": "save", "what": what}
    return {**entry, **more, "state": state}


def card(id, prompt, answer, ts="2026-12-22T05:00:00Z", **more):
    return {
        "id": id,
        "ts": ts,
        "host": "h",
        "by": "you",
        "kind": "card",
        "prompt": prompt,
        "answer": answer,
        **more,
    }


def entry(id, kind, by="you", **fields):
    return {"id": id, "host": HOST, "by": by, "kind": kind, **fields}


# The store


@case
def an_empty_store_has_nothing_waiting(home):
    equal(home.prints(), "0 waiting, 0 saved in all, 0 names, 0 due / 0 cards\n")
    equal(home.prints("name"), "")
    equal(home.prints("card"), "")
    equal(home.prints("reminder"), "")
    equal(home.log_dir.exists(), False)


@case
def the_latest_line_wins_and_ties_go_to_the_later_host(home):
    home.log(
        name("Tern", "tied, later host", ts="2026-12-22T05:00:00.5Z", host="sigil"),
        name("Tern", "older", ts="2026-12-22T05:00:00Z", host="zeta"),
        file="a.jsonl",
    )
    home.log(
        name("Tern", "tied", ts="2026-12-22T05:00:00.5Z", host="aster"), file="b.jsonl"
    )
    equal(home.prints("name", "Tern"), "- Tern: tied, later host\n")


@case
def a_damaged_line_is_reported_and_hides_nothing_else(home):
    good = lines(save("s-0001", "obshchina"))
    path = home.write(home.log_dir / "a.jsonl", '{"id":"s-\n\n' + good)
    home.write(home.log_dir / "notes.txt", "not a log")
    ran = home.run()
    equal(
        (ran.code, ran.out),
        (
            0,
            "s-0001  2026-12-22  obshchina\n1 waiting, 1 saved in all, 0 names, 0 due / 0 cards\n",
        ),
    )
    includes(ran.err, f"nota: skipped {path}:1: ")
    equal(ran.err.count("\n"), 1)


@case
def the_vault_can_be_somewhere_else(home):
    elsewhere = home.root / "elsewhere"
    equal(
        home.prints("name", "Tern", "--is", "Terminal.", NOTA_DIR=str(elsewhere)),
        "Tern defined\n",
    )
    equal(len(list((elsewhere / "data/log").iterdir())), 1)
    equal(home.prints("name"), "")
    home.write("vault/data/log/a.jsonl", lines(name("clio", "A music library.")))
    equal(
        home.prints("name", MEMORY_DIR=str(home.root / "vault")),
        "- clio: A music library.\n",
    )
    # NOTA_DIR takes precedence over MEMORY_DIR.
    equal(
        home.prints(
            "name",
            NOTA_DIR=str(elsewhere),
            MEMORY_DIR=str(home.root / "vault"),
        ),
        "- Tern: Terminal.\n",
    )


@case
def agents_saving_at_once_keep_every_line_whole(home):
    count = 16
    with ThreadPoolExecutor(count) as pool:
        list(
            pool.map(
                lambda n: home.prints("save", f"item {n}", "--quote", "x" * 400),
                range(count),
            )
        )
    equal(
        sorted(e["what"] for e in home.logged()),
        sorted(f"item {n}" for n in range(count)),
    )


@case
def memory_can_be_turned_off_by_either_env_var(home):
    home.log(name("Tern", "Terminal."), save("s-0001", "obshchina"))
    for key in ["NOTA_DISABLE", "MEMO_DISABLE"]:
        equal(home.prints("rules", **{key: "1"}), "")
        equal(home.prints("reminder", **{key: "1"}), "")
        home.refuses("memory is off in this session", **{key: "1"})
        home.refuses("memory is off in this session", "name", "Tern", **{key: "1"})


# Names


@case
def a_name_is_defined_and_looked_up_by_any_spelling(home):
    equal(home.prints("name", "clio", "--is", "A music library."), "clio defined\n")
    equal(home.logged(), [entry("clio", "name", **{"is": "A music library."})])
    home.prints(
        "name", "clio", "--also", "muse", "--also", "κλειώ", "--see", "~/src/clio"
    )
    shown = "- clio: A music library. See ~/src/clio.\n"
    equal(
        home.prints("name", "MUSE", "meret", "κλειώ"),
        shown + "- meret: not defined\n" + shown,
    )


@case
def correcting_and_hiding_names(home):
    home.log(name("clio", "Old.", also=["muse"], see="~/src/clio"))
    equal(
        home.prints("name", "Muse", "--is", "New.", "--also", "kleio"),
        "clio defined\n",
    )
    equal(home.prints("name", "clio", "--gone"), "clio hidden\n")
    equal(home.prints("name", "clio"), "- clio: not defined\n")
    equal(home.prints("name"), "")


@case
def text_limits_and_single_line_normalization(home):
    home.prints("name", "clio", "--is", " A\u00a0 music\n\u2003library\t. ")
    equal(home.logged()[0]["is"], "A music library .")
    home.prints("save", "ά" * 100)
    home.refuses("is 202 bytes; the limit is 200", "save", "ά" * 101)
    home.refuses(
        "--why is 501 bytes; the limit is 500", "save", "x", "--why", "y" * 501
    )
    home.refuses(
        "--quote is 501 bytes; the limit is 500", "save", "x", "--quote", "z" * 501
    )


# Saved items


@case
def a_saved_item_gets_an_id_tracks_session_and_transitions(home):
    transcript = home.omp(
        said("user", "02:20:00", "save this"), said("assistant", "02:21:00", "ok")
    )
    out = home.prints(
        "save",
        "obshchina",
        "--why",
        "Zasulich drafts",
        PI_SESSION_ID=SESSION,
        PI_SESSION_FILE=str(transcript),
    )
    equal(bool(re.fullmatch(f"{SAVE_ID} saved\n", out)), True)
    save_id = out.split()[0]
    logged = home.logged()
    equal(logged[0]["by"], "agent")
    equal(logged[0]["from"], f"{SHORT}:3")
    equal(home.prints("save", save_id, "--later", "2027-01-04"), f"{save_id} changed\n")
    equal(home.prints("save", save_id, "--done"), f"{save_id} changed\n")
    includes(home.prints("open", save_id), f"{save_id}  {today()}  followed up\nobshchina\n")


# Cards and FSRS reviews


@case
def cards_promote_edit_suspend_review_and_undo(home):
    home.log(save("s-0001", "obshchina"))
    out = home.prints(
        "card",
        "add",
        "--prompt",
        "What is obshchina?",
        "--answer",
        "Russian peasant commune",
        "--deck",
        "history",
        "--notes",
        "Discussed in Marx-Zasulich letters.",
        "--promote",
        "s-0001",
    )
    equal(bool(re.fullmatch(f"{CARD_ID} added\n", out)), True)
    card_id = out.split()[0]

    # Promoting marked the saved item done and linked the card back to it.
    includes(home.prints("open", "s-0001"), "followed up\nobshchina\n")
    opened = home.prints("open", card_id)
    includes(opened, "new (due)\ndeck: history\nprompt: What is obshchina?\n")
    includes(opened, "from: s-0001\n")

    # Reminder mentions the due card.
    equal(home.prints("reminder"), "1 card due (`nota review`).\n")

    # Non-interactive review records FSRS event and schedules card out of due queue.
    rated = home.prints("review", "--card", card_id, "--rate", "good")
    includes(rated, f"{card_id} rated Good (next in ")
    equal(home.prints("card", "list", "--due"), "")
    includes(home.prints("card", "status"), "0 due, 1 active (0 new, 0 learning, 1 review, 0 mastered), 0 suspended, 1 reviewed today")
    includes(home.prints("open", card_id), "stats: reps=1 lapses=0")

    # Undo cancels the review cleanly and makes the card due again.
    equal(home.prints("review", "--undo", card_id), f"{card_id} review undone\n")
    includes(home.prints("card", "list", "--due"), f"{card_id}  [history]  new (due)")
    equal(len(home.reviewed()), 2)

    # Suspend hides card from default list and review; resume brings it back.
    equal(home.prints("card", "edit", card_id, "--suspend"), f"{card_id} suspended\n")
    equal(home.prints("card", "list"), "")
    includes(home.prints("card", "list", "--all"), f"{card_id}  [history]  suspended")
    home.refuses("is suspended", "review", "--card", card_id, "--rate", "good")
    equal(home.prints("card", "edit", card_id, "--resume"), f"{card_id} resumed\n")
    includes(home.prints("card", "list", "--due"), f"{card_id}  [history]  new (due)")


@case
def interactive_review_handles_reveal_rate_undo_and_quit(home):
    home.log(
        card("c-0001", "First prompt", "First answer", deck="latin"),
        card("c-0002", "Second prompt", "Second answer", deck="latin"),
    )
    # Reveal card 1 -> rate 3 (good) -> on card 2 undo card 1 -> reveal card 1 -> rate 4 (easy) -> quit on card 2
    out = home.prints("review", "--deck", "latin", stdin="\n3\nu\n\n4\nq\n")
    includes(out, "First prompt")
    includes(out, "First answer")
    includes(out, "Undid last review of c-0001.")
    includes(out, "Reviewed 1 cards.")
    events = home.reviewed()
    equal([e["op"] for e in events], ["review", "undo", "review"])
    equal(events[2]["rating"], "easy")


# Harnesses


@case
def rules_and_harness_wrapping(home):
    home.log(
        name("Tern", "x"),
        name("clio", "x"),
        name("GFS", "x", gone=True),
        name("aster", "x"),
    )
    rules = home.prints("rules")
    includes(rules, ": aster, clio, Tern. ")
    includes(rules, "nota save")
    includes(rules, "nota card add")
    subagent = home.prints("rules", "--subagent")
    includes(subagent, ": aster, clio, Tern. ")
    equal("nota save" in subagent, False)
    equal(
        json.loads(home.prints("rules", "--harness", "claude")),
        {"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": rules}},
    )
    equal(
        json.loads(home.prints("rules", "--harness", "agy")),
        {"injectSteps": [{"systemMessage": {"systemMessage": rules}}]},
    )

    # Pi's agent has a tool instead of a shell command, which its sandbox may lack.
    pi = home.prints("rules", "--harness", "pi")
    includes(pi, ": aster, clio, Tern. ")
    includes(pi, "`memory` action `card`")
    equal("`nota" in pi, False)
    equal(pi.count("\n"), rules.count("\n"))


# Search & open


@case
def search_covers_all_harnesses_notes_names_saves_and_cards(home):
    home.omp(said("user", "05:00:00", "zebra omp"))
    home.pi(said("user", "04:00:00", "zebra pi"))
    home.claude(
        {
            "type": "user",
            "cwd": "/x/clio",
            "timestamp": "2026-12-21T12:00:00Z",
            "message": {"content": "zebra claude"},
        },
        {"type": "user", "isMeta": True, "message": {"content": "zebra meta"}},
    )
    home.antigravity(
        {
            "type": "USER_INPUT",
            "created_at": "2026-12-20T12:00:00Z",
            "content": "zebra antigravity",
        }
    )
    home.write("wiki/notes/20261219T120000--zebra.md", "---\ntitle: Zebra note\ntype: claim\nstatus: draft\ntags: [animals]\n---\n\n# Zebra note\n\nA zebra note\n", "2026-12-19T12:00:00+00:00")
    daily = home.write("wiki/daily/2026-12-19.md", "# 2026-12-19\n\nA zebra log\n", "2026-12-19T12:00:00+00:00")
    home.write("wiki/data/ignore.md", "zebra data")
    home.write("wiki/.obsidian/a.md", "zebra hidden")
    home.log(
        name("ZebraTool", "A zebra tool."),
        save("s-0001", "Read about zebra"),
        card("c-0001", "What is a zebra?", "Striped equid"),
    )
    out = home.prints("find", "zebra")
    includes(out, "nota find: 5 matches in 5 places (+ 1 wiki note)\n")
    includes(out, "notes/20261219T120000--zebra.md  claim  draft  in:0 out:0 unmapped  Zebra note [animals]\n")
    includes(out, "01a2bbbb-0002:2  2026-12-21  pi-mono  you\n    zebra pi\n")
    includes(out, "- ZebraTool: A zebra tool.\n")
    includes(out, "s-0001  2026-12-22  saved: Read about zebra\n")
    includes(out, "c-0001  2026-12-22  card: What is a zebra?\n")
    includes(out, f"{daily}:3  2026-12-19  wiki  note\n    A zebra log\n")
    equal("zebra data" in out, False)
    equal("zebra hidden" in out, False)


@case
def pi_sessions_are_told_apart_from_omps(home):
    home.log(name("Tern", "x"))
    omp = home.omp(
        {"type": "model_change", "model": "a/omp-model"},
        said("user", "02:20:00", "omp chat"),
        said("assistant", "02:21:00", "ok"),
    )
    pi = home.pi(
        {"type": "model_change", "provider": "b", "modelId": "pi-model"},
        said("user", "02:20:00", "pi chat"),
        said("assistant", "02:21:00", "ok"),
    )

    glossary = home.root / "wiki/glossary.md"
    # Both set the same variables, and either can have started the other.
    for by, env in (
        ("pi/pi-model", {"PI_SESSION_ID": "x", "PI_SESSION_FILE": str(pi)}),
        (
            "omp/omp-model",
            {"PI_SESSION_ID": "x", "PI_SESSION_FILE": str(omp), "PI_CODING_AGENT": "true"},
        ),
        ("pi/pi-model", {"PI_SESSION_ID": "x", "PI_CODING_AGENT": "true"}),
    ):
        home.prints("render", **env)
        includes(glossary.read_text(), f"by: {by}\n")

    home.prints("digest", "--state", str(home.root / "digest.json"), "--min-age-secs", "0")
    (digests,) = (home.root / "wiki/data/digest").iterdir()
    entries = [json.loads(line) for line in digests.read_text().splitlines()]
    equal(sorted((e["harness"], e["turns"][0]["text"]) for e in entries), [("omp", "omp chat"), ("pi", "pi chat")])


@case
def open_handles_pointers_context_and_errors(home):
    home.omp(
        said("user", "02:20:00", "one"),
        said("assistant", "02:21:00", "two"),
        said("toolResult", "17:05:00", "three"),
    )
    out = home.prints("open", f"{SHORT}:3", "-C", "1")
    includes(out, f"## {SHORT}:2  2026-12-21 21:20  you\none\n")
    includes(out, f"## {SHORT}:3  2026-12-21 21:21  agent\ntwo\n")
    includes(out, f"## {SHORT}:4  2026-12-22 12:05  tool output\nthree\n")
    home.refuses("no session ffff here", "open", "ffff:1")
    home.refuses("/x/a.md is a file; read it directly, at line 3", "open", "/x/a.md:3")
    home.refuses(
        "zebra is not a pointer, a saved item, a log entry, a fact, a card, or a name",
        "open",
        "zebra",
    )


@case
def digests_of_sessions_kept_elsewhere_are_searched_and_opened(home):
    def digest(session, line, *turns, host="sigil", project="pinax"):
        return {
            "session_id": session,
            "harness": "omp",
            "host": host,
            "project": project,
            "ts": "2026-12-21T12:00:00Z",
            "up_to_line": line,
            "turns": [{"who": who, "text": text} for who, text in turns],
        }

    away = "01a2aaaa-0001-77ad-af85-42108798920e"
    home.omp(said("user", "05:00:00", "zebra here"))
    home.write(
        "wiki/data/digest/sigil-2026-12.jsonl",
        "not json about a zebra\n"
        + lines(
            digest(SESSION, 9, ("you", "zebra repeated in a digest")),
            digest(away, 4, ("you", "one"), ("agent", "a zebra away"), ("you", "three")),
        ),
    )
    out = home.prints("find", "zebra")
    includes(out, "nota find: 2 matches in 2 places\n")
    includes(out, "01a2aaaa-0001:3.2  2026-12-21  pinax@sigil  agent\n    a zebra away\n")
    equal("repeated in a digest" in out, False)

    equal(
        home.prints("open", "01a2aaaa-0001:3.2"),
        "## 01a2aaaa-0001:3.2  2026-12-21 07:00  agent\na zebra away\n\n",
    )
    around = home.prints("open", "01a2aaaa-0001:3.2", "-C", "9")
    equal(re.findall(r"^## \S+", around, re.M), [f"## 01a2aaaa-0001:3.{n}" for n in (1, 2, 3)])
    home.refuses("01a2aaaa-0001:3 has 3 turns", "open", "01a2aaaa-0001:3.4")
    home.refuses("01a2aaaa-0001:3 has 3 turns", "open", "01a2aaaa-0001:3.0")
    home.refuses("no digest of session 01a2aaaa-0001 at line 1", "open", "01a2aaaa-0001:1.1")
    home.refuses("no digest of session 01a2aaaa-0001 at line 0", "open", "01a2aaaa-0001:0.1")


# Facts


@case
def facts_are_noted_once_corrected_retired_and_searched(home):
    out = home.prints("fact", "Prefers short  replies", HERMES_SESSION_ID="local-d73ddd47")
    equal(bool(re.fullmatch(f"{FACT_ID} noted\n", out)), True)
    fact = out.split()[0]
    equal(
        home.logged(),
        [entry(fact, "fact", by="agent", what="Prefers short replies", **{"from": "local-d73ddd47"})],
    )
    equal(home.prints("fact", "prefers short replies"), f"{fact} already known\n")
    equal(len(home.logged()), 1)

    equal(home.prints("fact", fact, "--is", "Prefers short replies on mobile"), f"{fact} corrected\n")
    equal(home.prints("fact"), f"{fact}  {today()}  {HOST}  Prefers short replies on mobile\n")
    includes(home.prints("find", "mobile"), f"{fact}  {today()}  unreviewed fact: Prefers short replies on mobile\n")
    includes(home.prints(), "0 cards, 1 facts to review\n")

    equal(home.prints("fact", fact, "--gone"), f"{fact} retired\n")
    equal(home.prints("fact"), "")
    includes(home.prints("fact", "--all"), "Prefers short replies on mobile  (retired)\n")
    equal("mobile" in home.prints("find", "mobile"), False)
    includes(home.prints("open", fact), "retired fact\nPrefers short replies on mobile\nfrom: local-d73ddd47\n")
    # A retired fact can be learned again, as a new one.
    includes(home.prints("fact", "Prefers short replies on mobile"), " noted\n")

    home.refuses("say how to change", "fact", fact)
    home.refuses("no fact f-zzzz", "fact", "f-zzzz", "--gone")
    home.refuses("is not a fact's ID", "fact", "Reads Greek", "--gone")
    home.refuses("the limit is 200", "fact", "x" * 201)
    home.refuses("the fact is empty", "fact", " ")
    home.misused("fact", "--gone")


@case
def only_hermes_is_told_unreviewed_facts_and_the_newest_come_first(home):
    home.log(
        *(
            {
                "id": f"f-{n:04}",
                "ts": f"2026-12-22T05:{n:02}:00Z",
                "host": "h",
                "by": "agent",
                "kind": "fact",
                "what": f"fact {n:02} " + "x" * 180,
            }
            for n in range(30)
        )
    )
    hermes = home.prints("rules", "--harness", "hermes")
    shown = re.findall(r"^- `f-\d{4}` fact (\d\d)", hermes, re.M)
    equal(shown, [f"{n:02}" for n in range(29, 29 - len(shown), -1)])
    equal(0 < len(shown) < 30, True)
    includes(hermes, f"\n{30 - len(shown)} older facts aren't shown; `nota fact` lists all of them.\n")
    for others in ([], ["--harness", "claude"], ["--harness", "hermes", "--subagent"]):
        equal("fact 29" in home.prints("rules", *others), False)


@case
def a_chat_sent_on_stdin_is_scrubbed_searched_and_compiled_once(home):
    token = "gh" + "p_" + "a" * 30

    def chat(*turns, **more):
        turns = [{"who": who, "text": text} for who, text in turns]
        return json.dumps({"session_id": "20261230_113012_ab12cd34", "harness": "hermes", "turns": turns, **more})

    def send(*turns):
        return home.prints("digest", "--stdin", stdin=chat(*turns))

    equal(send(("you", f"zebra {token}"), ("agent", " \n "), ("agent", "Noted.")), "digested 2 turns\n")
    equal(send(("you", " ")), "digested 0 turns\n")
    includes(home.prints("find", "zebra"), f":1.1  {today()}  hermes@{HOST}  you\n    zebra [REDACTED]\n")
    # The chat doing the asking is left out.
    includes(home.prints("find", "zebra", HERMES_SESSION_ID="20261230_113012_ab12cd34"), "nota find: 0 matches")

    manifest = home.root / "manifest.json"
    includes(home.prints("compile-pack", "--manifest-out", str(manifest)), "zebra [REDACTED]")
    home.prints("compile-finish", "--ok", "--manifest", str(manifest))
    equal(home.prints("compile-pack"), "")
    # A later part of the same chat is still new to the compiler.
    send(("you", "a second zebra"))
    later = home.prints("compile-pack")
    includes(later, "a second zebra")
    equal("[REDACTED]" in later, False)

    before = [path.read_bytes() for path in (home.root / "wiki/data/digest").iterdir()]
    for reason, stdin in (
        ("reading the chat from stdin", "{"),
        ("unknown variant `tool`", chat(("tool", "x"))),
        ("a chat needs a session_id", chat(("you", "x"), session_id=" ")),
        ("81 turns at once; send at most 80", chat(*[("you", "x")] * 81)),
    ):
        home.refuses(reason, "digest", "--stdin", stdin=stdin)
    home.misused("digest", "--stdin", "--min-age-secs", "0")
    equal([path.read_bytes() for path in (home.root / "wiki/data/digest").iterdir()], before)


# Activity log, rendering, OKF check, digest, compile plumbing, and thin/rich wake


@case
def log_entries_are_recorded_searchable_and_rendered_deterministically(home):
    out = home.prints(
        "log",
        "Unified fleet on nix-config",
        "--tag",
        "fleet",
        "--tag",
        "nix",
        "--date",
        "2026-12-29",
    )
    equal(bool(re.fullmatch(f"{LOG_ID} logged\n", out)), True)
    log_id = out.split()[0]

    includes(home.prints("log", "--date", "2026-12-29"), f"{log_id}  2026-12-29  {HOST}  Unified fleet on nix-config [fleet, nix]")
    includes(home.prints("open", log_id), f"{log_id}  2026-12-29  {HOST}  log\nUnified fleet on nix-config\ntags: fleet, nix\n")
    includes(home.prints("find", "Unified", "fleet"), f"{log_id}  2026-12-29  log: Unified fleet on nix-config\n")

    home.prints("name", "Amarna", "--is", "Bare-metal NixOS workstation.", "--see", "~/src/nix-config")
    home.write(
        "wiki/notes/20261229T120000--nix-config.md",
        "---\ntitle: Nix config\ntype: project\nstatus: stable\ntags: [fleet, nix]\ndescription: Unified fleet configuration.\ngenerated:\n  by: human:sol\n  at: 2026-12-29T12:00:00Z\n---\n\n# Nix config\n\nSee [Glossary](../glossary.md).\n",
    )

    first = home.prints("render")
    includes(first, "rendered ")
    equal(home.prints("render"), "rendered 0 updated, 4 unchanged\n")

    # Daily log preserves manual prose outside markers across re-renders.
    daily_path = home.root / "wiki/daily/2026-12-29.md"
    daily_text = daily_path.read_text()
    includes(daily_text, "Unified fleet on nix-config [fleet, nix]")
    includes(daily_text, "[Nix config](../notes/20261229T120000--nix-config.md) (`stable`)")
    daily_path.write_text(daily_text + "\n## Manual note\n\nHandwritten context.\n")
    equal(home.prints("render"), "rendered 0 updated, 4 unchanged\n")
    includes(daily_path.read_text(), "Handwritten context.")

    includes((home.root / "wiki/glossary.md").read_text(), "- **Amarna** — Bare-metal NixOS workstation. (`~/src/nix-config`)")
    root_index = (home.root / "wiki/index.md").read_text()
    includes(root_index, 'okf_version: "0.3"')
    includes(root_index, "## Projects (1)")
    includes(root_index, "`fleet` (1)")
    equal((home.root / "wiki/notes/index.md").exists(), False)
    includes(home.prints("find", "--tag", "nix", "--type", "project"), "Nix config")
    denote = home.prints("id", "--slug", "Toledo Demand!").strip()
    equal(bool(re.fullmatch(r"\d{8}T\d{6}--toledo-demand\.md", denote)), True)
    includes(home.prints("check", "--strict"), "0 errors, 0 warnings")


@case
def hierarchical_maps_fts5_search_graph_commands_and_open(home):
    home.write("wiki/library.base", "filters:\n  and:\n    - file.inFolder(\"notes\")\n")
    home.write(
        "wiki/notes/20261231T010000--medieval-domain.md",
        "---\ntitle: Medieval Europe\ntype: map\nstatus: draft\ntags: [medieval]\ndescription: Top-level domain for medieval Mediterranean clusters.\n---\n\n# Medieval Europe\n\n- [Hohenstaufen Sicily](./20261231T010001--sicily-map.md)\n",
    )
    home.write(
        "wiki/notes/20261231T010001--sicily-map.md",
        "---\ntitle: Hohenstaufen Sicily\ntype: map\nstatus: draft\nparent: 20261231T010000--medieval-domain.md\ntags: [medieval, sicily]\ndescription: Norman and Hohenstaufen Sicily.\n---\n\n# Hohenstaufen Sicily\n\n- [Ḥunayn ibn Isḥāq](./20261231T010002--hunayn.md)\n- [Frederick II](./20261231T010003--frederick.md)\n",
    )
    home.write(
        "wiki/notes/20261231T010002--hunayn.md",
        "---\ntitle: Ḥunayn ibn Isḥāq collation method\ntype: claim\nstatus: draft\ntags: [medieval, philology]\ndescription: Collation across al-Andalus and Baghdad.\n---\n\n# Ḥunayn ibn Isḥāq collation method\n\nCross-references [Frederick II](./20261231T010003--frederick.md) and [Hegel](./20261231T010005--hegel.md).\n",
    )
    home.write(
        "wiki/notes/20261231T010003--frederick.md",
        "---\ntitle: Frederick II in Sicily\ntype: claim\nstatus: draft\ntags: [medieval, sicily]\ndescription: Imperial court in Palermo.\n---\n\n# Frederick II in Sicily\n\nStudied texts from al-Andalus.\n",
    )
    home.write(
        "wiki/notes/20261231T010004--philosophy-domain.md",
        "---\ntitle: Philosophy\ntype: map\nstatus: draft\ntags: [philosophy]\ndescription: Modern and ancient philosophy.\n---\n\n# Philosophy\n\n- [Hegel](./20261231T010005--hegel.md)\n",
    )
    home.write(
        "wiki/notes/20261231T010005--hegel.md",
        "---\ntitle: Hegel\ntype: concept\nstatus: draft\ntags: [philosophy]\ndescription: German idealism.\n---\n\n# Hegel\n\nDialectics.\n",
    )

    home.prints("render")
    equal((home.root / "wiki/notes/index.md").exists(), False)
    root = (home.root / "wiki/index.md").read_text()
    includes(root, "[Library](library.base)")
    includes(root, "## Domains (2)")
    includes(root, "[Medieval Europe](notes/20261231T010000--medieval-domain.md) (1 map · 2 notes)")
    equal("Hohenstaufen Sicily" in root, False)

    # FTS5 folds diacritics and handles hyphens cleanly.
    found = home.prints("find", "--notes", "Hunayn", "al-Andalus")
    includes(found, "nota find: 1 note\n")
    includes(found, "20261231T010002--hunayn.md")

    # --under scopes strictly to the Domain's owned maps.
    scoped = home.prints("find", "--under", "Medieval Europe")
    includes(scoped, "20261231T010003--frederick.md")
    equal("20261231T010005--hegel.md" in scoped, False)

    # Graph commands & open by Denote ID & reindex.
    maps = home.prints("graph", "maps")
    includes(maps, "- Medieval Europe (1 map · 2 notes)")
    includes(maps, "  - Hohenstaufen Sicily (2 notes)")
    includes(home.prints("graph", "backlinks", "20261231T010003"), "20261231T010002--hunayn.md")
    neighbors = home.prints("graph", "neighbors", "20261231T010003", "--depth", "2")
    includes(neighbors, "Second-hop (")
    includes(neighbors, "20261231T010005--hegel.md")
    includes(home.prints("graph", "hubs"), "20261231T010003--frederick.md")
    includes(home.prints("graph", "tags", "--under", "Medieval Europe"), "sicily")
    bridges = home.prints("graph", "bridges")
    includes(bridges, "20261231T010002--hunayn.md")
    includes(bridges, "[Medieval Europe ↔ Philosophy]")
    includes(home.prints("open", "20261231T010002"), "# notes/20261231T010002--hunayn.md")
    includes(home.prints("reindex"), "reindexed 6 notes,")
    includes(home.prints("check", "--strict"), "0 errors, 0 warnings")


@case
def check_enforces_okf_frontmatter_relative_links_and_trust_expiry(home):
    home.write("wiki/index.md", "---\nokf_version: \"0.3\"\ntitle: Wiki\n---\n\n# Wiki\n")
    home.write("wiki/log.md", "---\ntype: log\n---\n\n# Log\n")
    home.write(
        "wiki/notes/20261225T000000--sample.md",
        "---\ntitle: Sample\ntype: concept\nstatus: stable\nverified:\n  - {by: human:test, at: 2026-12-20T00:00:00Z}\nupdated_at: 2026-12-25T00:00:00Z\nstale_after: 2020-01-01\n---\n\n# Sample\n\nBad [[WikiLink]] and [missing](./none.md).\n",
    )
    home.refuses("reserved index.md / log.md must not declare `type:`", "check")

    # Fix errors, leaving only warnings: passes normal check, fails --strict.
    home.write("wiki/log.md", "# Log\n")
    home.write(
        "wiki/notes/20261225T000000--sample.md",
        "---\ntitle: Sample\ntype: concept\nstatus: stable\nverified:\n  - {by: human:test, at: 2026-12-20T00:00:00Z}\nupdated_at: 2026-12-25T00:00:00Z\nstale_after: 2020-01-01\n---\n\n# Sample\n\nValid link to [Wiki](../index.md).\n",
    )
    out = home.prints("check")
    includes(out, "changed since verified")
    includes(out, "stale since 2020-01-01")
    includes(out, "0 errors, 2 warnings")
    home.refuses("0 errors, 2 warnings", "check", "--strict")


@case
def check_reports_invalid_yaml_duplicate_keys_and_old_trust_keys(home):
    home.write("wiki/index.md", "---\nokf_version: \"0.3\"\ntitle: Wiki\n---\n\n# Wiki\n")
    home.write(
        "wiki/notes/20261229T000001--colon.md",
        "---\ntitle: Colon\ntype: concept\ndescription: Fleet repository: host layout\n---\n\n# Colon\n",
    )
    home.write(
        "wiki/notes/20261229T000002--duplicate.md",
        "---\ntitle: Duplicate\ntype: concept\nstatus: draft\nstatus: stable\n---\n\n# Duplicate\n",
    )
    home.write(
        "wiki/user.md",
        "---\ntype: profile\nstatus: stable\nverified_at: 2026-12-29T15:30:00Z\nverified_by: human:sol\ntrust: human-reviewed\n---\n\n# User\n",
    )
    ran = home.run("check")
    equal((ran.code, ran.out), (1, ""))
    includes(ran.err, "notes/20261229T000001--colon.md:4: error: invalid YAML frontmatter")
    includes(ran.err, "notes/20261229T000002--duplicate.md:5: error: invalid YAML frontmatter: duplicated key")
    includes(
        ran.err,
        "user.md:4: error: `verified_at` is not an OKF v0.3 field; replace it with `verified:",
    )
    includes(
        ran.err,
        "user.md:5: error: `verified_by` is not an OKF v0.3 field; replace it with `verified:",
    )
    includes(
        ran.err,
        "user.md:6: error: `trust` is not an OKF v0.3 field; replace it with `verified:",
    )
    includes(ran.err, "5 errors, 0 warnings")


@case
def digest_scrubs_secrets_skips_compiler_sessions_and_compiles_with_pruning(home):
    fake_tok = "gh" + "p_" + "a" * 30
    old_time = (datetime.now(UTC) - timedelta(hours=1)).isoformat()
    sess = home.omp(
        said("user", "02:20:00", f"My token is {fake_tok} and I read Thucydides."),
        said("assistant", "02:21:00", "Noted your reading on Thucydides."),
        said("toolResult", "02:22:00", "huge tool dump should be excluded"),
    )
    os.utime(sess, (datetime.fromisoformat(old_time).timestamp(),) * 2)

    compiler_sess = home.omp(
        said("user", "02:30:00", "<!-- nota-compile -->\nCompile these notes."),
        said("assistant", "02:31:00", "Compiled."),
        session="01a29b86-9999-77ad-af85-42108798920e",
        project="wiki",
    )
    os.utime(compiler_sess, (datetime.fromisoformat(old_time).timestamp(),) * 2)

    state = home.root / "state/digest.json"
    includes(
        home.prints("digest", "--state", str(state), "--min-age-secs", "0"),
        "exported 1 sessions (2 turns, 0 active skipped)\n",
    )
    # Re-running digest is incremental and exports zero duplicates.
    equal(
        home.prints("digest", "--state", str(state), "--min-age-secs", "0"),
        "exported 0 sessions (0 turns, 0 active skipped)\n",
    )

    manifest = home.root / "manifest.json"
    packed = home.prints("compile-pack", "--manifest-out", str(manifest))
    includes(packed, "Thucydides")
    includes(packed, "[REDACTED]")
    equal(fake_tok in packed, False)
    equal("huge tool dump" in packed, False)
    equal("Compile these notes" in packed, False)

    # Record a failure and confirm reminder surfaces it loudly without advancing watermarks.
    home.prints("compile-finish", "--fail", "omp timed out")
    includes(home.prints("reminder"), f"Wiki compiler failed on {HOST}")
    includes(home.prints("reminder"), "omp timed out")
    includes(home.prints("compile-pack"), "Thucydides")

    # Seed an old closed-month digest covered by the same session to verify 30-day pruning.
    old_digest = home.root / "wiki/data/digest/other-2020-01.jsonl"
    old_digest.parent.mkdir(parents=True, exist_ok=True)
    old_digest.write_text(
        json.dumps(
            {
                "session_id": SESSION,
                "harness": "omp",
                "host": HOST,
                "project": "pinax",
                "ts": "2020-01-15T12:00:00Z",
                "up_to_line": 1,
                "turns": [{"who": "you", "text": "old"}],
            }
        )
        + "\n"
    )

    finished = home.prints("compile-finish", "--ok", "--manifest", str(manifest))
    includes(finished, "compile ok")
    includes(finished, "1 digests pruned")
    equal(old_digest.exists(), False)
    equal(home.prints("compile-pack"), "")


@case
def a_long_chat_is_digested_whole_and_compiled_in_parts(home):
    turns = [
        said("user" if n % 2 else "assistant", f"05:{n // 60:02}:{n % 60:02}", f"turn {n:03}")
        for n in range(200)
    ]
    # One message with several blocks must not be split between two digests.
    turns[79] = said("user", "05:01:19", "turn 079", "same line")
    home.omp(*turns)
    state = str(home.root / "state.json")
    includes(
        home.prints("digest", "--state", state, "--min-age-secs", "0", "--lookback-days", "100000"),
        "exported 1 sessions (201 turns, 0 active skipped)\n",
    )

    manifest = str(home.root / "manifest.json")
    seen = []
    while packed := home.prints("compile-pack", "--max-bytes", "1", "--manifest-out", manifest):
        part = re.findall(r"turn \d{3}|same line", packed)
        equal(len(part) <= 81, True)
        seen += part
        home.prints("compile-finish", "--ok", "--manifest", manifest)
    equal(seen, [f"turn {n:03}" for n in range(80)] + ["same line"] + [f"turn {n:03}" for n in range(80, 200)])


@case
def rules_switches_between_thin_in_git_repo_and_rich_outside(home):
    home.write(
        "wiki/user.md",
        "---\ntype: profile\nstatus: stable\n---\n\n# User\n\n## Snapshot\n\nPhilologist and Nix user.\n\n## Working style\n\nHidden in thin wake.\n",
    )
    home.write(
        "wiki/now.md",
        "---\ntype: status\nstatus: draft\n---\n\n# Now\n\nBuilding nota v2.\n",
    )
    home.write(
        "wiki/index.md",
        "---\nokf_version: \"0.3\"\ntitle: Wiki\n---\n\n# Wiki\n\n- [Now](now.md)\n",
    )
    home.write(
        "wiki/daily/2026-12-29.md",
        "---\ntype: daily\nstatus: draft\n---\n\n# 2026-12-29\n\n- Finished grill-me design.\n",
    )

    repo = home.root / "repo"
    (repo / ".git").mkdir(parents=True)
    thin = home.prints("rules", cwd=repo)
    includes(thin, "Philologist and Nix user.")
    equal("Hidden in thin wake." in thin, False)
    includes(thin, "Building nota v2.")
    includes(thin, "- [Now](now.md)")
    equal("Finished grill-me design." in thin, False)

    rich = home.prints("rules", cwd=home.root)
    includes(rich, "Philologist and Nix user.")
    includes(rich, "Finished grill-me design.")

    # Inside the wiki vault itself, auto selects rich mode even if it has a .git dir.
    (home.root / "wiki/.git").mkdir()
    vault_rich = home.prints("rules", cwd=home.root / "wiki")
    includes(vault_rich, "Finished grill-me design.")


@case
def broken_pipe_exits_cleanly(home):
    home.log(*(name(f"name{n:04}", "x" * 150) for n in range(1000)))
    with subprocess.Popen(
        [home.program, "name"],
        env=home.env({}),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    ) as proc:
        proc.stdout.close()
        equal((proc.stderr.read(), proc.wait()), (b"", 0))


def check(program, run):
    while True:
        day = today()
        with tempfile.TemporaryDirectory(prefix="nota-conform-") as root:
            try:
                run(Home(program, Path(root)))
                reason = None
            except (Failed, subprocess.TimeoutExpired) as failure:
                reason = str(failure)
        if reason is None or today() == day:
            return reason


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("program", type=Path)
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("-k", default="", metavar="TEXT")
    args = parser.parse_args()
    program = args.program.resolve(strict=True)
    cases = [c for c in CASES if args.k in c.__name__]
    if not cases:
        sys.exit(f"no case has {args.k!r} in its name")

    started, failed = time.monotonic(), {}
    for _ in range(args.repeat):
        for run in cases:
            if reason := check(program, run):
                failed.setdefault(run.__name__, []).append(reason)
    for title, reasons in failed.items():
        print(f"FAILED {title} ({len(reasons)} of {args.repeat})\n{reasons[0]}\n")
    took = time.monotonic() - started
    print(
        f"{len(cases) - len(failed)} of {len(cases)} cases passed, {args.repeat}x in {took:.1f}s"
    )
    sys.exit(bool(failed))


if __name__ == "__main__":
    main()
