#!/usr/bin/env python3
"""Check the Hermes plugin against a build of nota, with stand-ins for Hermes's own modules.

  conform_hermes.py <nota>
"""

import contextvars
import importlib.util
import json
import os
import sys
import tempfile
import threading
import time
import types
from pathlib import Path

from conform import Home, equal, includes

CASES = []


def case(check):
    CASES.append(check)
    return check


class Model:
    """Answers `call_llm` with the next reply, and keeps what it was asked."""

    def __init__(self):
        self.replies = []
        self.asked = []
        self.gate = threading.Event()
        self.gate.set()

    def __call__(self, *, task, messages):
        equal(task, "nota_facts")
        self.gate.wait(10)
        self.asked.append(json.loads(messages[1]["content"]))
        reply = self.replies.pop(0) if self.replies else "none"
        if isinstance(reply, Exception):
            raise reply
        message = types.SimpleNamespace(content=reply)
        return types.SimpleNamespace(choices=[types.SimpleNamespace(message=message)])


def load(model):
    def spawn(target, *, name, args=()):
        context = contextvars.copy_context()
        return threading.Thread(target=context.run, args=(target, *args), name=name, daemon=True)

    stubs = {
        "agent": {},
        "agent.auxiliary_client": {"call_llm": model},
        "agent.credits_tracker": {"AgentNotice": types.SimpleNamespace},
        "agent.memory_provider": {"MemoryProvider": object, "spawn_context_thread": spawn},
        "agent.runtime_cwd": {"resolve_agent_cwd": lambda: Path(os.environ["HOME"])},
    }
    for name, values in stubs.items():
        module = types.ModuleType(name)
        vars(module).update(values)
        sys.modules[name] = module
    path = Path(__file__).parent.parent / "hermes/__init__.py"
    spec = importlib.util.spec_from_file_location("nota_hermes", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Chat:
    def __init__(self, home, plugin, model):
        self.home, self.plugin, self.model = home, plugin, model
        self.notices = []

    def start(self, session="s1", **kwargs):
        provider = self.plugin.Nota()
        equal(provider.is_available(), True)
        kwargs = {"agent_context": "primary", "notice_callback": self.notices.append, **kwargs}
        provider.initialize(session, **kwargs)
        return provider

    def digests(self):
        files = sorted((self.home.root / "wiki/data/digest").glob("*.jsonl"))
        return [json.loads(line) for file in files for line in file.read_text().splitlines()]

    def facts(self, *args):
        return [line.split("  ", 3)[3] for line in self.home.prints("fact", *args).splitlines()]


def until(true):
    deadline = time.monotonic() + 5
    while not true():
        equal(time.monotonic() < deadline, True)
        time.sleep(0.01)


@case
def a_quiet_chat_is_digested_once_and_its_facts_kept(chat):
    chat.plugin.QUIET_SECONDS = 0.3
    chat.model.replies = ["- Reads Greek.\n- Lives in Lyon.\nnot a fact"]
    nota = chat.start(cwd="/x/pinax")
    nota.sync_turn("I read Greek", "Noted", session_id="s1")
    nota.sync_turn("and live in Lyon", "Good to know", session_id="s1")
    equal(chat.digests(), [])
    until(lambda: len(chat.facts()) == 2)
    [digest] = chat.digests()
    equal([digest[key] for key in ("session_id", "harness", "project")], ["s1", "hermes", "pinax"])
    equal([turn["text"] for turn in digest["turns"]], ["I read Greek", "Noted", "and live in Lyon", "Good to know"])
    logged = chat.home.logged()
    equal([(e["by"], e["from"], e["what"]) for e in logged], [("agent", "s1", "Reads Greek."), ("agent", "s1", "Lives in Lyon.")])

    # A chat that goes on after a quiet spell sends only what is new.
    nota.sync_turn("back again", "Hello", session_id="s1")
    until(lambda: len(chat.digests()) == 2)
    equal([turn["text"] for turn in chat.digests()[1]["turns"]], ["back again", "Hello"])
    nota.on_session_end([])
    nota.shutdown()
    equal(len(chat.digests()), 2)


@case
def a_new_chat_and_compression_keep_turns_under_the_right_session(chat):
    nota = chat.start()
    nota.sync_turn("one", "1", session_id="s1")
    nota.on_session_switch("s1", rewound=True)
    equal(nota.on_pre_compress([]), "")
    nota.sync_turn("two", "2", session_id="s1")
    nota.on_session_end([])
    nota.on_session_switch("s2", parent_session_id="s1", reset=True)
    nota.sync_turn("three", "3")
    nota.shutdown()
    kept = sorted((d["session_id"], d["turns"][0]["text"]) for d in chat.digests())
    equal(kept, [("s1", "one"), ("s1", "two"), ("s2", "three")])


@case
def a_model_can_replace_only_facts_that_are_still_active(chat):
    chat.home.prints("fact", "Lives in Lyon.")
    chat.home.prints("fact", "Uses mise.")
    ids = [line[:6] for line in chat.home.prints("fact").splitlines()]
    chat.home.prints("fact", ids[0], "--gone")
    chat.model.replies = [
        f"- {ids[1]}: Lives in Marseille.\n- {ids[0]}: Uses mise again.\n- f-zzzz: Made up.\n- {'x' * 201}\n- --gone"
    ]
    nota = chat.start()
    nota.sync_turn("I moved to Marseille", "Noted")
    nota.shutdown()
    equal(sorted(chat.facts()), ["--gone", "Lives in Marseille."])
    includes(chat.model.asked[0]["facts"], "Uses mise.  (retired)")
    equal(chat.notices, [])


@case
def a_long_chat_goes_in_batches(chat):
    nota = chat.start()
    for n in range(100):
        nota.sync_turn(f"q{n}", f"a{n}")
    nota.shutdown()
    equal([len(d["turns"]) for d in chat.digests()], [80, 80, 40])
    equal(len(chat.model.asked), 3)


@case
def scheduled_runs_and_subagents_write_nothing(chat):
    for context in ("cron", "subagent", "flush"):
        nota = chat.start(agent_context=context)
        nota.sync_turn("run", "done")
        nota.shutdown()
    equal((chat.digests(), chat.model.asked), ([], []))


@case
def startup_context_has_facts_but_not_for_subagents(chat):
    chat.home.prints("fact", "Reads Greek.")
    includes(chat.start().system_prompt_block(), "Reads Greek.")
    subagent = chat.start(agent_context="subagent").system_prompt_block()
    includes(subagent, "nota find")
    equal("Reads Greek." in subagent, False)


@case
def a_failing_model_loses_no_digest_and_is_reported_on_the_next_turn(chat):
    chat.model.replies = [RuntimeError("no credit")]
    nota = chat.start()
    nota.sync_turn("one", "1")
    nota.on_pre_compress([])
    until(lambda: nota._trouble)
    equal((len(chat.digests()), chat.notices), (1, []))
    nota.on_turn_start(2, "hello")
    nota.on_turn_start(3, "hello")
    equal([notice.text for notice in chat.notices], ["Nota couldn't pick out facts from a chat: no credit"])
    nota.shutdown()

    # The command line can show it at once.
    shown = []
    chat.model.replies = [RuntimeError("no credit")]
    nota = chat.start(warning_callback=shown.append)
    nota.sync_turn("one", "1")
    nota.shutdown()
    equal(shown, ["Nota couldn't pick out facts from a chat: no credit"])


@case
def a_broken_nota_is_reported_and_the_chat_goes_on(chat):
    # A file where the data folder should be makes every read and write fail.
    chat.home.write("wiki/data/log", "")
    chat.home.write("wiki/data/digest", "")
    nota = chat.start()
    equal(nota.system_prompt_block(), "")
    nota.on_turn_start(1, "hello")
    includes(chat.notices[0].text, "Nota isn't working, so this chat started without memory: ")
    nota.sync_turn("one", "1")
    nota.shutdown()
    includes(nota._trouble, "Nota couldn't")


@case
def quitting_waits_for_facts_but_not_forever(chat):
    chat.model.replies = ["- Reads Greek."]
    chat.model.gate.clear()
    nota = chat.start()
    nota.sync_turn("I read Greek", "Noted")
    threading.Timer(0.3, chat.model.gate.set).start()
    nota.shutdown()
    equal(chat.facts(), ["Reads Greek."])

    chat.plugin.SHUTDOWN_SECONDS = 0.2
    chat.model.gate.clear()
    nota = chat.start("s2")
    nota.sync_turn("more", "ok")
    began = time.monotonic()
    nota.shutdown()
    equal(time.monotonic() - began < 2, True)
    equal([d["session_id"] for d in chat.digests()], ["s1", "s2"])
    chat.model.gate.set()
    for keeper in nota._keepers:
        keeper.join()


@case
def nota_is_unavailable_when_missing_or_turned_off(chat):
    os.environ["NOTA_DISABLE"] = "1"
    includes(chat.plugin.Nota().unavailable_reason(), "NOTA_DISABLE")
    del os.environ["NOTA_DISABLE"]
    os.environ["PATH"] = "/nonexistent"
    equal(chat.plugin.Nota().is_available(), False)


def main():
    program = Path(sys.argv[1]).resolve()
    failed = 0
    for check in CASES:
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            (root / "bin").mkdir()
            (root / "bin/nota").symlink_to(program)
            home = Home(str(program), root)
            os.environ.clear()
            # As if an omp session had started Hermes.
            os.environ.update(home.env({"PATH": f"{root}/bin", "PI_SESSION_ID": "omp", "PI_SESSION_FILE": "/dev/null"}))
            model = Model()
            try:
                check(Chat(home, load(model), model))
            except Exception as error:
                failed += 1
                print(f"FAILED {check.__name__}\n{type(error).__name__}: {error}\n")
    print(f"{len(CASES) - failed} of {len(CASES)} Hermes cases passed")
    sys.exit(failed > 0)


if __name__ == "__main__":
    main()
