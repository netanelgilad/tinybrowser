"""Duration-balanced WPT shards for the CI runner budget.

A shard is a list of test paths: directories, plus exact test URLs when a
directory is too heavy to keep whole. Every CI job runs one cli process that
executes several shards at once, so the number of runner slots follows the
shard count rather than the test count and each runner keeps all of its CPUs
busy.

The weights come from `timing.json.gz`, a checked-in table built from one
scored run by `cli.py timings`. It stores the summed cost of a path's query
variants, because a path selects them all; paths over 100 ms are listed and
everything else gets the lane's average fast path. A test missing from the table
(a new WPT directory, a bumped pin) therefore still has a weight and is still
run: weights decide balance only, never membership.

The split is a tree cut: a directory heavier than the target share becomes its
children plus the tests that sit directly in it. The leaves are then packed
longest-first into the shards (LPT), which lands close to the mean because the
table names the slow files exactly.
"""

from __future__ import annotations

import gzip
import json
import statistics
import sys
from collections import defaultdict
from collections.abc import Iterable
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TIMING_FILE = ROOT / "tools" / "wpt" / "timing.json.gz"
MEASURED_MS = 100.0


def eprint(*parts: object) -> None:
    print(*parts, file=sys.stderr)


def timing_key(test: str) -> str:
    """The table key of a test URL: no leading slash, no query or fragment."""
    return test.split("?", 1)[0].split("#", 1)[0].lstrip("/").rstrip("/")


@dataclass
class Shard:
    paths: list[str] = field(default_factory=list)
    tests: list[str] = field(default_factory=list)
    weight_ms: float = 0.0


def load_timing(path: Path = TIMING_FILE) -> dict[str, dict[str, object]] | None:
    try:
        with gzip.open(path, "rt", encoding="utf-8") as handle:
            data = json.load(handle)
    except FileNotFoundError:
        return None
    except (OSError, ValueError) as error:
        eprint(f"wpt: sharding: cannot read {path}: {error}")
        return None
    lanes = data.get("lanes")
    if not isinstance(lanes, dict):
        return None
    return lanes


def lane_weights(
    lanes: dict[str, dict[str, object]] | None, lane: str
) -> tuple[dict[str, float], float]:
    """Per-test milliseconds plus the fallback for a test without an entry."""
    entry = (lanes or {}).get(lane)
    if not isinstance(entry, dict):
        return {}, 1.0
    tests = entry.get("tests")
    default_ms = entry.get("default_ms")
    weights = {
        str(test): float(value)
        for test, value in (tests.items() if isinstance(tests, dict) else ())
        if isinstance(value, (int, float)) and value > 0
    }
    default = (
        float(default_ms)
        if isinstance(default_ms, (int, float)) and default_ms > 0
        else 1.0
    )
    return weights, default


def overlapping(paths: list[str]) -> tuple[str, str] | None:
    """The first pair of paths where one selects the other's subtree."""
    ordered = sorted({path.rstrip("/") for path in paths})
    for index, outer in enumerate(ordered):
        for inner in ordered[index + 1 :]:
            if inner == outer or inner.startswith(outer + "/"):
                return outer, inner
    return None


def normalize_roots(roots: Iterable[str]) -> list[str]:
    """The path roots a selection came from, shallowest first, without nesting.

    A test selected by `PATH /a/b` is also under `/a`, but a shard path may not
    be `//a`: listing `/a` would select tests the caller never asked for. The
    plan therefore cuts only below a requested root, and a root inside another
    is dropped because the shallower one already covers it.
    """
    keys = {timing_key(root) for root in roots}
    if not keys or "" in keys:
        return [""]
    ordered = sorted(keys, key=lambda root: (root.count("/"), root))
    kept: list[str] = []
    for root in ordered:
        if any(root == other or root.startswith(other + "/") for other in kept):
            continue
        kept.append(root)
    return kept


def shard_paths(
    tests: list[str],
    shards: int,
    weights: dict[str, float],
    default: float,
    roots: Iterable[str] = ("/",),
) -> list[Shard]:
    """Splits `tests` into `shards` near-equal-duration path lists.

    Every test belongs to exactly one shard. A shard entry is a directory URL
    that selects its whole subtree of the listing, or an exact test URL when
    its directory is cut. No entry reaches above a root the tests came from.
    """
    if shards < 1:
        raise ValueError("shards must be at least 1")
    ordered = sorted({timing_key(test) for test in tests})
    if not ordered:
        return [Shard() for _ in range(shards)]
    accepted = normalize_roots(roots)
    weight_of = {test: weights.get(test, default) for test in ordered}
    node_weight: dict[tuple[str, ...], float] = defaultdict(float)
    children: dict[tuple[str, ...], set[tuple[str, ...]]] = defaultdict(set)
    direct: dict[tuple[str, ...], list[str]] = defaultdict(list)
    for test in ordered:
        parts = test.split("/")
        parent = tuple(parts[:-1])
        direct[parent].append(test)
        for depth in range(len(parent) + 1):
            node_weight[parent[:depth]] += weight_of[test]
        for depth in range(len(parent)):
            children[parent[:depth]].add(parent[: depth + 1])

    target = sum(weight_of.values()) / shards
    leaves: list[tuple[str, float]] = []

    def inside(path: str) -> bool:
        return any(
            root == "" or path == root or path.startswith(root + "/")
            for root in accepted
        )

    def cut(node: tuple[str, ...]) -> None:
        weight = node_weight[node]
        path = "/".join(node)
        if inside(path) and weight <= target:
            leaves.append((f"/{path}", weight))
            return
        if len(children[node]) + len(direct[node]) <= 1:
            if children[node]:
                cut(next(iter(children[node])))
            elif inside(path):
                leaves.append((f"/{path}", weight))
            else:
                for test in direct[node]:
                    leaves.append((f"/{test}", weight_of[test]))
            return
        for child in sorted(children[node]):
            cut(child)
        for test in direct[node]:
            leaves.append((f"/{test}", weight_of[test]))

    for top in sorted(children[()]):
        cut(top)
    for test in direct[()]:
        leaves.append((f"/{test}", weight_of[test]))

    clash = overlapping([path for path, _ in leaves])
    if clash is not None:
        raise ValueError(f"shard paths overlap: {clash[0]} selects {clash[1]}")

    bins: list[Shard] = [Shard() for _ in range(shards)]
    loads = [0.0] * shards
    for path, weight in sorted(leaves, key=lambda leaf: (-leaf[1], leaf[0])):
        index = min(range(shards), key=lambda slot: (loads[slot], slot))
        bins[index].paths.append(path)
        bins[index].weight_ms += weight
        loads[index] += weight

    leaf_shard = {
        path: index for index, shard in enumerate(bins) for path in shard.paths
    }
    for test in ordered:
        exact = f"/{test}"
        index = leaf_shard.get(exact)
        if index is None:
            parts = test.split("/")
            for depth in range(len(parts) - 1, -1, -1):
                index = leaf_shard.get("/" + "/".join(parts[:depth]))
                if index is not None:
                    break
        if index is None:
            raise ValueError(f"no shard covers {test}")
        bins[index].tests.append(test)
    for shard in bins:
        shard.paths.sort()
        shard.tests.sort()
    return bins


def report_totals(reports: list[Path]) -> tuple[dict[str, float], float, str]:
    """Per-path milliseconds across reports, plus the fast-path default and
    WPT revision.

    A path selects every query variant of its file (the harness matches paths
    without the query), so the cost of one path is the sum of its variants, not
    the largest one. An `/encoding` decoder file with 18 variants costs the
    shard that runs it for all 18.
    """
    durations: dict[str, float] = {}
    revision = ""
    for report in reports:
        try:
            data = json.loads(report.read_text())
        except OSError as error:
            raise ValueError(f"cannot read {report}: {error}") from error
        except json.JSONDecodeError as error:
            raise ValueError(f"{report} is not JSON: {error}") from error
        run_info = data.get("run_info") or {}
        if not revision and isinstance(run_info.get("revision"), str):
            revision = run_info["revision"]
        for result in data.get("results") or []:
            test = result.get("test")
            if not isinstance(test, str) or not test:
                continue
            duration = result.get("duration")
            if not isinstance(duration, (int, float)) or duration <= 0:
                continue
            key = timing_key(test)
            durations[key] = durations.get(key, 0.0) + float(duration)
    if not durations:
        raise ValueError(f"no results in {len(reports)} report(s)")
    fast = [ms for ms in durations.values() if ms < MEASURED_MS]
    default = statistics.fmean(fast) if fast else statistics.median(durations.values())
    return durations, default, revision


def timings_main(argv: list[str]) -> int:
    import argparse

    from results import die

    if any(arg in ("-h", "--help") for arg in argv):
        print(
            "timings --in-process REPORT... --webdriver REPORT... [--out FILE]\n"
            "\n"
            "Writes the per-lane duration table that `run --shards` balances with."
        )
        return 0
    parser = argparse.ArgumentParser(prog="wpt timings", add_help=True)
    parser.add_argument("--in-process", nargs="+", default=[], metavar="REPORT")
    parser.add_argument("--webdriver", nargs="+", default=[], metavar="REPORT")
    parser.add_argument("--out", default=str(TIMING_FILE))
    try:
        args = parser.parse_args(argv)
    except SystemExit:
        return 2
    if not args.in_process and not args.webdriver:
        return die("timings", "give --in-process and/or --webdriver reports", 2)
    lanes: dict[str, dict[str, object]] = {}
    revisions: set[str] = set()
    for lane, names in (("in_process", args.in_process), ("webdriver", args.webdriver)):
        if not names:
            continue
        try:
            durations, default, revision = report_totals([Path(name) for name in names])
        except ValueError as error:
            return die("timings", str(error), 1)
        if revision:
            revisions.add(revision)
        lanes[lane] = {
            "default_ms": round(default, 3),
            "tests": {
                test: round(ms, 3)
                for test, ms in sorted(durations.items())
                if ms >= MEASURED_MS
            },
        }
    if len(revisions) > 1:
        return die(
            "timings",
            f"reports disagree on the WPT revision: {', '.join(sorted(revisions))}",
            1,
        )
    table = {
        "schema": 1,
        "wpt_revision": next(iter(revisions), ""),
        "measured_ms": MEASURED_MS,
        "lanes": lanes,
    }
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    body = json.dumps(table, sort_keys=True, separators=(",", ":")).encode()
    with gzip.open(out, "wb", compresslevel=9) as handle:
        handle.write(body)
    for lane, entry in lanes.items():
        eprint(
            f"wpt: timings: {lane}: {len(entry['tests'])} tests over "
            f"{MEASURED_MS:.0f} ms, fast default {entry['default_ms']} ms"
        )
    eprint(f"wpt: timings: wrote {out} ({out.stat().st_size} bytes)")
    return 0
