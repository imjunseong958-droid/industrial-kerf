"""What this SDK was written against, and what the `kerf` it finds says of itself.

The SDK reaches the engine through the `kerf` program alone: it runs its commands and reads
the JSON they print. `kerf contract` prints what a `kerf` speaks, and the names below are what
this package reads and writes. Where the two differ the SDK says so (`ContractMismatch`)
before a command is run, rather than misread what a `kerf` of another version prints; a
`kerf` that gives no answer is `EngineUnavailable`, as one that is not there to ask.
"""

from __future__ import annotations

import json
import subprocess
from typing import Any

__version__ = "0.1.7"
"""This package's version: the version of the Kerf it ships in."""

CLI_CONTRACT = 1
"""The version of `kerf`'s commands and the JSON they print that this package reads. A `kerf`
adds commands, flags and fields without moving it; it moves when a command or flag is renamed
or taken away, or a field of that JSON renamed, retyped or taken away."""

WORLD_ANCHOR_SCHEMA = "kerf.world.v2"
"""What a world's anchor file names itself by, under `asset.extras.kerf.schema`."""

WORLD_OBJECT_SCHEMA = "kerf.world.object.v1"
"""What an object file of a world names itself by."""

WORLD_SHEET_SCHEMA = "kerf.world.sheet.v1"
"""What a world's matrix sheet names itself by."""

SCHEMAS = (WORLD_ANCHOR_SCHEMA, WORLD_OBJECT_SCHEMA, WORLD_SHEET_SCHEMA)
"""Every schema this package writes or reads by name."""


class EngineUnavailable(RuntimeError):
    """The `kerf` binary found here gave no answer: it does not start, or it is one from
    before what was asked of it (`kerf contract`, `kerf check --view`)."""


class ContractMismatch(RuntimeError):
    """The `kerf` found says it speaks something other than this SDK was written against:
    another version of the command contract, or without a schema this package writes. Its
    message names both sides."""


def engine_contract(kerf_bin: str) -> dict[str, Any]:
    """What the `kerf` at `kerf_bin` says it speaks (`kerf contract`): its version (`kerf`),
    the version of its commands (`cli`), of kerfd's protocol (`ipc`) and of MCP (`mcp`), and
    the `schemas` its world files name. `EngineUnavailable` where it gives no such answer."""
    try:
        ran = subprocess.run(
            [kerf_bin, "contract"],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=30,
            check=False,
        )
    except subprocess.TimeoutExpired:
        raise EngineUnavailable(
            f"the `kerf` at {kerf_bin} gave no answer to `kerf contract` in 30 seconds"
        ) from None
    except OSError as failed:
        raise EngineUnavailable(f"the `kerf` at {kerf_bin} did not start: {failed}") from failed
    # The answer is the last line: a program may warn of something before it.
    lines = [line for line in ran.stdout.splitlines() if line.strip()]
    try:
        said = json.loads(lines[-1]) if ran.returncode == 0 and lines else None
    except ValueError:
        said = None
    if not isinstance(said, dict):
        why = (ran.stderr.strip().splitlines() or ["nothing said"])[-1]
        raise EngineUnavailable(
            f"the `kerf` at {kerf_bin} did not say what it speaks (`kerf contract`: exit "
            f"{ran.returncode}, {why}): it does not start, or it is older than this SDK "
            f"({__version__}). Use the `kerf` this SDK came with, or set KERF_BIN to it."
        )
    return said


def check(kerf_bin: str) -> dict[str, Any]:
    """`engine_contract(kerf_bin)`, having made sure this SDK can work with it."""
    said = engine_contract(kerf_bin)
    theirs = f"the `kerf` at {kerf_bin} (version {said.get('kerf')})"
    if said.get("cli") != CLI_CONTRACT:
        raise ContractMismatch(
            f"{theirs} speaks version {said.get('cli')} of the command contract, and this SDK "
            f"({__version__}) version {CLI_CONTRACT}. Use the `kerf` this SDK came with, or "
            "set KERF_BIN to it."
        )
    known = said.get("schemas")
    missing = [name for name in SCHEMAS if not isinstance(known, list) or name not in known]
    if missing:
        raise ContractMismatch(
            f"{theirs} does not read {', '.join(missing)}, which this SDK ({__version__}) writes."
        )
    return said
