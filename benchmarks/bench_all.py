#!/usr/bin/env python3
"""Interleaved JavaScript benchmark comparison.

Runs microbench_supported plus fannkuch/nbody (x amplify) and DeltaBlue on
several engines, computes per-benchmark geomeans, writes CSV/JSON, and plots a
normalized microbench heatmap plus log-scale fannkuch/nbody and linear
DeltaBlue bar charts.

Example:
  python3 benchmarks/bench_all.py \
    --kette-nightly target/release/kettevm \
    --kette-stable /path/to/stable/kettevm \
    --quickjs /path/to/qjs --d8 /path/to/d8 \
    --node "$(command -v node)" --js /path/to/js \
    --runs 10 --amplify 10

The runner is resumable: raw rows are appended as measurements finish, and
--resume skips rows already present.
"""

from __future__ import annotations

import argparse
import csv
import json
import math
import os
import re
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
import numpy as np
from matplotlib import ticker
from matplotlib.colors import LogNorm

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_OUT = ROOT / "benchmarks" / "results"

ENGINE_META = {
    "kette-nightly": ("KetteVM nightly", "#1f77b4"),
    "kette-stable": ("KetteVM stable", "#17becf"),
    "quickjs": ("QuickJS", "#ff7f0e"),
    "v8": ("V8 d8 --jitless", "#2ca02c"),
    "node": ("Node V8 --jitless", "#98df8a"),
    "spidermonkey": ("SpiderMonkey --no-jit", "#d62728"),
}


@dataclass
class Engine:
    key: str
    label: str
    cmd: list[str]
    microbench: str
    deltablue: str
    color: str


def is_float(text: str) -> bool:
    try:
        float(text)
        return True
    except ValueError:
        return False


def geomean(values):
    vals = [v for v in values if v is not None and v > 0]
    if not vals:
        return None
    return math.exp(sum(math.log(v) for v in vals) / len(vals))


def run_cmd(cmd: list[str], cwd: Path, timeout: int) -> tuple[subprocess.CompletedProcess, float]:
    start = time.perf_counter()
    proc = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout)
    return proc, time.perf_counter() - start


def parse_microbench(stdout: str) -> tuple[dict[str, float], dict[str, str]]:
    values: dict[str, float] = {}
    failures: dict[str, str] = {}
    for line in stdout.splitlines():
        if line.startswith("FAILED:"):
            match = re.match(r"FAILED:\s*(\S+):\s*(.*)", line)
            if match:
                failures[match.group(1)] = match.group(2)
            continue
        parts = line.split()
        if (
            len(parts) == 3
            and parts[0] != "total"
            and is_float(parts[1])
            and is_float(parts[2])
        ):
            values[parts[0]] = float(parts[2])
    return values, failures


def write_if_changed(path: Path, text: str) -> None:
    if not path.exists() or path.read_text() != text:
        path.write_text(text)


def prepare_work(work: Path, microbench_path: Path, amplify: int) -> None:
    work.mkdir(parents=True, exist_ok=True)
    mb = microbench_path.read_text()
    write_if_changed(work / "mb.js", mb)
    write_if_changed(work / "mb_sm.js", "var console = { log: print };\n" + mb)

    def amplify_file(src: Path, dst: Path, driver_marker: str) -> None:
        text = src.read_text()
        idx = text.index(driver_marker)
        defs, driver = text[:idx], text[idx:]
        runner = (
            defs
            + "\nfunction __bench_body() {\n"
            + driver
            + "\n}\n"
            + f"for (var __i = 0; __i < {amplify}; __i++) __bench_body();\n"
        )
        write_if_changed(dst, runner)

    amplify_file(ROOT / "benchmarks/fannkuch/fannkuch.js", work / "fannkuch.js", "var n = 8;")
    amplify_file(ROOT / "benchmarks/nbody/nbody.js", work / "nbody.js", "var ret = 0;")

    deltablue = (
        (ROOT / "benchmarks/octane/base.js").read_text()
        + "\n"
        + (ROOT / "benchmarks/octane/deltablue/deltablue.js").read_text()
        + "\n"
        + (ROOT / "benchmarks/octane/run.js").read_text()
    )
    write_if_changed(work / "deltablue.js", deltablue)
    write_if_changed(
        work / "deltablue_node.js", "globalThis.print = console.log;\n" + deltablue
    )


def load_raw(path: Path, fields: list[str]) -> list[dict[str, str]]:
    if not path.exists():
        return []
    with path.open(newline="") as handle:
        return list(csv.DictReader(handle))


def append_row(path: Path, fields: list[str], row: dict) -> None:
    new = not path.exists()
    with path.open("a", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=fields)
        if new:
            writer.writeheader()
        writer.writerow(row)


def microbench_order(raw: list[dict[str, str]]) -> list[str]:
    # Use the engine with the most benchmarks as the canonical order.
    best: list[str] = []
    by_key: dict[tuple[int, str], list[str]] = {}
    for row in raw:
        by_key.setdefault((int(row["run"]), row["engine"]), []).append(row["benchmark"])
    for names in by_key.values():
        if len(names) > len(best):
            best = names
    return best


def fmt_value(value: float | None) -> str:
    if value is None or not math.isfinite(value):
        return ""
    if abs(value) >= 1000:
        return f"{value:.0f}"
    if abs(value) >= 100:
        return f"{value:.1f}"
    return f"{value:.2f}"


def plot_microbench_halves(
    matrix: np.ndarray, tests: list[str], engines: list[Engine], out_dir: Path
) -> None:
    """Two row-normalized heatmaps, split in half so rows stay readable."""
    rows = len(tests)
    cols = len(engines)
    safe_full = np.where(np.isfinite(matrix), matrix, np.nan)
    with np.errstate(invalid="ignore"):
        vmax = float(np.nanmax(safe_full)) if np.isfinite(safe_full).any() else 2.0
    vmax = max(2.0, vmax)
    split = (rows + 1) // 2
    for part, (lo, hi) in enumerate(((0, split), (split, rows)), 1):
        part_tests = tests[lo:hi]
        part_matrix = matrix[lo:hi]
        part_rows = len(part_tests)
        fig, ax = plt.subplots(
            figsize=(max(9.0, cols * 2.1 + 3.0), max(6.0, part_rows * 0.34 + 2.4))
        )
        image = ax.imshow(
            np.ma.masked_invalid(part_matrix),
            aspect="auto",
            cmap="RdYlGn_r",
            norm=LogNorm(vmin=1.0, vmax=vmax),
            interpolation="nearest",
        )
        ax.set_xticks(np.arange(cols))
        ax.set_xticklabels([e.label for e in engines], fontsize=9)
        ax.set_yticks(np.arange(part_rows))
        ax.set_yticklabels(part_tests, fontsize=8.5)
        ax.set_xticks(np.arange(-0.5, cols, 1), minor=True)
        ax.set_yticks(np.arange(-0.5, part_rows, 1), minor=True)
        ax.grid(which="minor", color="white", linewidth=0.8)
        ax.tick_params(which="minor", length=0)
        ax.set_xlabel("engine", fontsize=9)
        ax.set_ylabel("benchmark", fontsize=9)

        for row in range(part_rows):
            for col in range(cols):
                value = part_matrix[row, col]
                text = "N/A" if not math.isfinite(value) else fmt_value(value)
                if not math.isfinite(value):
                    color = "0.35"
                else:
                    r, g, b, _ = image.cmap(image.norm(value))
                    luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b
                    color = "black" if luminance > 0.5 else "white"
                ax.text(col, row, text, ha="center", va="center", fontsize=8, color=color)

        cbar = fig.colorbar(image, ax=ax, fraction=0.035, pad=0.02)
        cbar.set_label("slower than fastest engine (per test, log)", fontsize=9)
        ax.set_title(
            f"microbench_supported - row-normalized ({part}/2)", fontsize=11
        )
        fig.tight_layout()
        fig.savefig(out_dir / f"microbench_heatmap_{part}.png", dpi=200)
        plt.close(fig)


def plot_bars(suite: dict[str, dict[str, float]], engines: list[Engine], out: Path) -> None:
    fig, (ax_time, ax_score) = plt.subplots(
        1, 2, figsize=(16, 6), gridspec_kw={"width_ratios": [2.0, 1.0]}
    )
    n = len(engines)
    width = 0.8 / n
    x = np.arange(2)
    for i, engine in enumerate(engines):
        vals = [
            suite["fannkuch"].get(engine.key),
            suite["nbody"].get(engine.key),
        ]
        vals = [v * 1000.0 if v is not None else 0.0 for v in vals]
        pos = x - 0.4 + width / 2 + i * width
        ax_time.bar(pos, vals, width * 0.92, label=engine.label, color=engine.color)
        for xpos, value in zip(pos, vals):
            if value > 0:
                ax_time.text(
                    xpos, value * 1.06, f"{value:.2f}", ha="center", va="bottom", fontsize=7
                )
    ax_time.set_xticks(x)
    ax_time.set_xticklabels(["fannkuch", "nbody"])
    ax_time.set_xlabel("benchmark")
    ax_time.set_ylabel("ms per amplified run")
    ax_time.set_title("fannkuch / nbody - lower is better", fontsize=11)
    finite = [
        v * 1000.0
        for bench in ("fannkuch", "nbody")
        for v in suite[bench].values()
        if v is not None
    ]
    if finite:
        ax_time.set_ylim(bottom=0, top=max(finite) * 1.15)
    ax_time.yaxis.set_major_locator(ticker.MaxNLocator(nbins=12))
    ax_time.yaxis.set_minor_locator(ticker.AutoMinorLocator(5))
    ax_time.grid(axis="y", which="major", linestyle=":", linewidth=0.7, alpha=0.6)

    scores = [suite["deltablue"].get(engine.key, 0.0) for engine in engines]
    ax_score.bar(range(n), scores, color=[engine.color for engine in engines], width=0.72)
    for i, value in enumerate(scores):
        if value > 0:
            ax_score.text(i, value * 1.01, f"{value:.0f}", ha="center", va="bottom", fontsize=8)
    ax_score.set_xticks(range(n))
    ax_score.set_xticklabels(
        [engine.label.replace(" ", "\n") for engine in engines], fontsize=7.5
    )
    ax_score.set_xlabel("engine")
    ax_score.set_ylabel("score")
    ax_score.set_title("DeltaBlue - higher is better", fontsize=11)
    ax_score.set_ylim(bottom=0, top=max(scores + [1.0]) * 1.16)
    ax_score.yaxis.set_major_locator(ticker.MaxNLocator(nbins=12))
    ax_score.yaxis.set_minor_locator(ticker.AutoMinorLocator(5))
    ax_score.grid(axis="y", which="major", linestyle=":", linewidth=0.7, alpha=0.6)

    handles, labels = ax_time.get_legend_handles_labels()
    fig.legend(
        handles,
        labels,
        loc="lower center",
        ncol=min(6, n),
        frameon=False,
        fontsize=9,
        bbox_to_anchor=(0.5, 0.0),
    )
    fig.tight_layout(rect=(0, 0.08, 1, 1))
    fig.savefig(out, dpi=200)
    plt.close(fig)


def write_matrix_csv(path: Path, rows: list[str], keys: list[str], matrix: np.ndarray) -> None:
    with path.open("w", newline="") as handle:
        writer = csv.writer(handle)
        writer.writerow(["benchmark", *keys])
        for name, row in zip(rows, matrix):
            writer.writerow([name, *[("" if not math.isfinite(v) else f"{v:.6g}") for v in row]])


def read_matrix_csv(path: Path) -> tuple[list[str], list[str], np.ndarray]:
    with path.open(newline="") as handle:
        rows = list(csv.reader(handle))
    keys = rows[0][1:]
    tests = [row[0] for row in rows[1:]]
    matrix = np.full((len(tests), len(keys)), np.nan)
    for i, row in enumerate(rows[1:]):
        for j, value in enumerate(row[1:]):
            if value:
                matrix[i, j] = float(value)
    return tests, keys, matrix


def read_suite_csv(path: Path) -> tuple[list[str], dict[str, dict[str, float]]]:
    with path.open(newline="") as handle:
        rows = list(csv.DictReader(handle))
    keys = [key for key in rows[0] if key != "benchmark"]
    suite = {row["benchmark"]: {} for row in rows}
    for row in rows:
        for key in keys:
            if row[key]:
                suite[row["benchmark"]][key] = float(row[key])
    return keys, suite


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kette-nightly", default=str(ROOT / "target/release/kettevm"))
    parser.add_argument("--kette-stable", default="")
    parser.add_argument("--quickjs", default="qjs")
    parser.add_argument("--d8", default="d8")
    parser.add_argument("--node", default="node")
    parser.add_argument("--js", default="js")
    parser.add_argument("--runs", type=int, default=10)
    parser.add_argument("--amplify", type=int, default=10)
    parser.add_argument("--out", default=str(DEFAULT_OUT))
    parser.add_argument("--microbench", default=str(ROOT / "benchmarks/microbench_supported.js"))
    parser.add_argument("--resume", action="store_true")
    parser.add_argument("--skip-microbench", action="store_true")
    parser.add_argument("--skip-suite", action="store_true")
    parser.add_argument("--skip-plots", action="store_true")
    parser.add_argument("--engines", default="")
    parser.add_argument(
        "--heatmap-engines",
        default="kette-nightly,quickjs,node,spidermonkey",
        help="comma-separated engines shown in the microbench heatmaps",
    )
    parser.add_argument(
        "--plot-only",
        action="store_true",
        help="regenerate plots from existing geomean CSVs without running benchmarks",
    )
    args = parser.parse_args()

    out = Path(args.out)
    work = out / "work"
    out.mkdir(parents=True, exist_ok=True)
    if not args.plot_only:
        prepare_work(work, Path(args.microbench), args.amplify)

    all_engines = [
        Engine("kette-nightly", "KetteVM nightly", [args.kette_nightly], "mb.js", "deltablue.js", "#1f77b4"),
    ]
    if args.kette_stable:
        all_engines.append(
            Engine("kette-stable", "KetteVM stable", [args.kette_stable], "mb.js", "deltablue.js", "#17becf")
        )
    all_engines += [
        Engine("quickjs", "QuickJS", [args.quickjs, "--std"], "mb.js", "deltablue.js", "#ff7f0e"),
        Engine("v8", "V8 d8 --jitless", [args.d8, "--jitless"], "mb.js", "deltablue.js", "#2ca02c"),
        Engine("node", "Node V8 --jitless", [args.node, "--jitless"], "mb.js", "deltablue_node.js", "#98df8a"),
        Engine(
            "spidermonkey",
            "SpiderMonkey --no-jit",
            [args.js, "--blinterp-eager", "--no-baseline", "--no-ion"],
            "mb_sm.js",
            "deltablue.js",
            "#d62728",
        ),
    ]
    if args.engines:
        wanted = {name.strip() for name in args.engines.split(",") if name.strip()}
        all_engines = [engine for engine in all_engines if engine.key in wanted]
    if not all_engines:
        parser.error("no engines selected")
    if not args.skip_microbench and not Path(args.microbench).exists():
        parser.error(f"microbench not found: {args.microbench}")

    if args.plot_only:
        mb_csv = out / "microbench_geomean.csv"
        suite_csv = out / "bench_geomean.csv"
        if not mb_csv.exists() or not suite_csv.exists():
            parser.error("--plot-only needs microbench_geomean.csv and bench_geomean.csv")
        tests, mb_keys, mb_geo = read_matrix_csv(mb_csv)
        suite_keys, suite_geo = read_suite_csv(suite_csv)

        def engine_for(key: str) -> Engine:
            label, color = ENGINE_META.get(key, (key, "#777777"))
            return Engine(key, label, [], "mb.js", "deltablue.js", color)

        heat_keys = [name.strip() for name in args.heatmap_engines.split(",") if name.strip()]
        heat_keys = [key for key in heat_keys if key in mb_keys]
        if not heat_keys:
            heat_keys = mb_keys
        heat_idx = [mb_keys.index(key) for key in heat_keys]
        heat_engines = [engine_for(key) for key in heat_keys]
        sub = mb_geo[:, heat_idx]
        with np.errstate(invalid="ignore"):
            row_min = np.nanmin(sub, axis=1)
        normalized = sub / row_min[:, None]
        plot_microbench_halves(normalized, tests, heat_engines, out)
        plot_bars(suite_geo, [engine_for(key) for key in suite_keys], out / "bench_bars.png")
        print(f"\nRegenerated plots from {out}")
        return 0

    mb_path = out / "raw_microbench.csv"
    suite_path = out / "raw_suite.csv"
    mb_fields = ["run", "engine", "benchmark", "ns", "failed"]
    suite_fields = ["run", "engine", "benchmark", "value", "unit"]

    mb_rows = load_raw(mb_path, mb_fields) if args.resume else []
    suite_rows = load_raw(suite_path, suite_fields) if args.resume else []
    if not args.resume:
        for path in (mb_path, suite_path):
            if path.exists():
                path.unlink()

    seen_mb = {(row["run"], row["engine"], row["benchmark"]) for row in mb_rows}
    seen_suite = {(row["run"], row["engine"], row["benchmark"]) for row in suite_rows}

    # Discover the benchmark list once from an engine that is likely to run
    # every test (the interpreter engines are cheaper at this than the
    # kette loop-match fallback).
    order_source: list[str] = []
    probe_engines = sorted(
        all_engines, key=lambda engine: 1 if engine.key.startswith("kette") else 0
    )
    for engine in probe_engines:
        if args.skip_microbench or len(order_source) >= 60:
            break
        print(f"probing microbench order with {engine.label}", flush=True)
        proc, _ = run_cmd(engine.cmd + [engine.microbench], work, 1800)
        values, _ = parse_microbench(proc.stdout)
        if len(values) > len(order_source):
            order_source = list(values)
    if not order_source and mb_rows:
        order_source = microbench_order(mb_rows)

    for run in range(1, args.runs + 1):
        order = all_engines[(run - 1) % len(all_engines):] + all_engines[: (run - 1) % len(all_engines)]
        print(f"=== round {run}/{args.runs} ===", flush=True)
        if not args.skip_microbench:
            for engine in order:
                key = (str(run), engine.key, "*")
                if args.resume and any(
                    r["run"] == str(run) and r["engine"] == engine.key for r in mb_rows
                ):
                    print(f"  {engine.key}: microbench (cached)", flush=True)
                    continue
                print(f"  {engine.key}: microbench ...", flush=True)
                try:
                    proc, _ = run_cmd(engine.cmd + [engine.microbench], work, 1800)
                except subprocess.TimeoutExpired:
                    print(f"  {engine.key}: microbench TIMEOUT", flush=True)
                    continue
                values, failures = parse_microbench(proc.stdout)
                if proc.returncode != 0:
                    print(f"  {engine.key}: microbench exit {proc.returncode}", flush=True)
                names = order_source or list(values)
                if not order_source:
                    order_source = names
                for name in names:
                    row = {
                        "run": run,
                        "engine": engine.key,
                        "benchmark": name,
                        "ns": "" if name not in values else f"{values[name]:.8g}",
                        "failed": failures.get(name, ""),
                    }
                    append_row(mb_path, mb_fields, row)
                    mb_rows.append({k: str(v) for k, v in row.items()})
                    seen_mb.add((str(run), engine.key, name))
                for name in values:
                    if name not in names:
                        row = {
                            "run": run,
                            "engine": engine.key,
                            "benchmark": name,
                            "ns": f"{values[name]:.8g}",
                            "failed": "",
                        }
                        append_row(mb_path, mb_fields, row)
                        mb_rows.append({k: str(v) for k, v in row.items()})
                        order_source.append(name)
                print(f"  {engine.key}: microbench {len(values)} ok, {len(failures)} failed", flush=True)

        if not args.skip_suite:
            for engine in order:
                for bench in ("fannkuch", "nbody", "deltablue"):
                    if args.resume and any(
                        r["run"] == str(run) and r["engine"] == engine.key and r["benchmark"] == bench
                        for r in suite_rows
                    ):
                        continue
                    if bench == "deltablue":
                        try:
                            proc, _ = run_cmd(engine.cmd + [engine.deltablue], work, 600)
                        except subprocess.TimeoutExpired:
                            print(f"  {engine.key}: deltablue TIMEOUT", flush=True)
                            continue
                        match = re.search(r"^DeltaBlue:\s*(\S+)", proc.stdout, re.M)
                        value = float(match.group(1)) if match else None
                        if proc.returncode != 0 or value is None:
                            print(f"  {engine.key}: deltablue failed ({proc.returncode})", flush=True)
                            continue
                        row = {
                            "run": run,
                            "engine": engine.key,
                            "benchmark": bench,
                            "value": value,
                            "unit": "score",
                        }
                    else:
                        try:
                            proc, elapsed = run_cmd(engine.cmd + [f"{bench}.js"], work, 600)
                        except subprocess.TimeoutExpired:
                            print(f"  {engine.key}: {bench} TIMEOUT", flush=True)
                            continue
                        if proc.returncode != 0:
                            print(f"  {engine.key}: {bench} failed ({proc.returncode})", flush=True)
                            continue
                        value = elapsed
                        row = {
                            "run": run,
                            "engine": engine.key,
                            "benchmark": bench,
                            "value": f"{value:.6f}",
                            "unit": "s",
                        }
                    append_row(suite_path, suite_fields, row)
                    suite_rows.append({k: str(v) for k, v in row.items()})
                print(f"  {engine.key}: suite done", flush=True)

    # Geomeans.
    tests = order_source or microbench_order(mb_rows)
    mb_values: dict[str, dict[str, list[float]]] = {e.key: {} for e in all_engines}
    for row in mb_rows:
        if row["ns"] == "":
            continue
        mb_values[row["engine"]].setdefault(row["benchmark"], []).append(float(row["ns"]))
    mb_geo = np.full((len(tests), len(all_engines)), np.nan)
    for i, test in enumerate(tests):
        for j, engine in enumerate(all_engines):
            value = geomean(mb_values[engine.key].get(test, []))
            if value is not None:
                mb_geo[i, j] = value
    with np.errstate(invalid="ignore"):
        row_min = np.nanmin(mb_geo, axis=1) if mb_geo.size else np.array([])
    normalized = mb_geo / row_min[:, None] if row_min.size else mb_geo
    write_matrix_csv(out / "microbench_geomean.csv", tests, [e.key for e in all_engines], mb_geo)
    write_matrix_csv(
        out / "microbench_normalized.csv", tests, [e.key for e in all_engines], normalized
    )

    suite_geo: dict[str, dict[str, float]] = {b: {} for b in ("fannkuch", "nbody", "deltablue")}
    for bench in suite_geo:
        for engine in all_engines:
            values = [
                float(row["value"])
                for row in suite_rows
                if row["benchmark"] == bench and row["engine"] == engine.key
            ]
            value = geomean(values)
            if value is not None:
                suite_geo[bench][engine.key] = value
    with (out / "bench_geomean.csv").open("w", newline="") as handle:
        writer = csv.writer(handle)
        writer.writerow(["benchmark", *[e.key for e in all_engines]])
        for bench in ("fannkuch", "nbody", "deltablue"):
            writer.writerow([bench, *[f"{suite_geo[bench].get(e.key, ''):.8g}" if e.key in suite_geo[bench] else "" for e in all_engines]])

    metadata = {
        "date": time.strftime("%Y-%m-%dT%H:%M:%S"),
        "runs": args.runs,
        "amplify": args.amplify,
        "engines": {e.key: {"label": e.label, "cmd": e.cmd} for e in all_engines},
        "microbench": str(args.microbench),
    }
    (out / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")

    if not args.skip_plots:
        if tests and np.isfinite(mb_geo).any():
            heat_keys = [name.strip() for name in args.heatmap_engines.split(",") if name.strip()]
            heat_keys = [key for key in heat_keys if key in [e.key for e in all_engines]]
            if not heat_keys:
                heat_keys = [e.key for e in all_engines]
            heat_idx = [[e.key for e in all_engines].index(key) for key in heat_keys]
            heat_engines = [next(e for e in all_engines if e.key == key) for key in heat_keys]
            sub = mb_geo[:, heat_idx]
            with np.errstate(invalid="ignore"):
                row_min = np.nanmin(sub, axis=1)
            plot_microbench_halves(sub / row_min[:, None], tests, heat_engines, out)
        if any(suite_geo[bench] for bench in suite_geo):
            plot_bars(suite_geo, all_engines, out / "bench_bars.png")

    print("\nGeomean microbench (ns):")
    for engine in all_engines:
        vals = [v for v in mb_geo[:, all_engines.index(engine)] if math.isfinite(v)]
        overall = geomean(vals)
        print(f"  {engine.label:24s} {overall:.2f} ns over {len(vals)} tests" if overall else f"  {engine.label}: no data")
    print("\nGeomean suite:")
    for bench in ("fannkuch", "nbody", "deltablue"):
        print(f"  {bench}:")
        for engine in all_engines:
            value = suite_geo[bench].get(engine.key)
            print(f"    {engine.label:24s} {value:.6g}" if value is not None else f"    {engine.label:24s} N/A")
    print(f"\nWrote {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
