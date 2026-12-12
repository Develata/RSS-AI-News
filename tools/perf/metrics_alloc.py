"""Count heap allocations and time warmed Prometheus counter updates."""

import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
PROBE = Path(__file__).with_suffix(".rs").resolve()


def current_library():
    build = subprocess.run(
        ["cargo", "build", "--locked", "--release", "--bin", "rss-ai-news", "--message-format=json"],
        cwd=ROOT, stdout=subprocess.PIPE, text=True, check=True,
    )
    for artifact in map(json.loads, build.stdout.splitlines()):
        if artifact.get("target", {}).get("name") == "rss_ai_news_observability":
            for path in artifact.get("filenames", []):
                if path.endswith(".rlib"):
                    return Path(path)
    raise RuntimeError("Cargo did not report the observability release library")


def measure(library, executable):
    library = library.resolve(strict=True)
    subprocess.run([
        "rustc", "--edition=2024", "-C", "opt-level=3", str(PROBE),
        "--extern", f"rss_ai_news_observability={library}",
        "-L", f"dependency={library.parent}", "-o", str(executable),
    ], cwd=ROOT, check=True)
    result = subprocess.run([executable], capture_output=True, text=True, check=True)
    fields = ("round", "labels", "allocations", "requested_bytes", "elapsed_ns")
    samples = [dict(zip(fields, map(int, row), strict=True)) for row in csv.reader(result.stdout.splitlines())]
    medians = []
    for count in sorted({row["labels"] for row in samples}):
        medians.append({"labels": count, **{
            field: statistics.median(row[field] for row in samples if row["labels"] == count)
            for field in fields[2:]
        }})
    return {"library": str(library), "sha256": hashlib.sha256(library.read_bytes()).hexdigest(),
            "medians": medians, "samples": samples}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("libraries", nargs="*", type=Path, help="release .rlib files in their deps directories")
    libraries = parser.parse_args().libraries or [current_library()]
    with tempfile.TemporaryDirectory(prefix="rss-metrics-alloc-") as directory:
        executable = Path(directory) / ("probe.exe" if os.name == "nt" else "probe")
        print(json.dumps({
            "platform": platform.platform(),
            "rustc": subprocess.check_output(["rustc", "--version"], cwd=ROOT, text=True).strip(),
            "probe_sha256": hashlib.sha256(PROBE.read_bytes()).hexdigest(),
            "calls_per_sample": 10_000,
            "libraries": [measure(library, executable) for library in libraries],
        }, indent=2))


if __name__ == "__main__":
    main()
