import argparse
import json
from pathlib import Path
import re
from shutil import copyfile
from statistics import median

from importlib import import_module

report = import_module("build-report")


def with_range(record, key, samples):
    if samples:
        record[key] = median(samples)
        record[f"{key}_min"] = min(samples)
        record[f"{key}_max"] = max(samples)


def collect(evidence, versions, *, legacy):
    native_results, fault_results, sql_file, complete = report.native_results(evidence, legacy=legacy)
    report.require(complete, "Incomplete or failed native verification matrix")
    if not legacy:
        report.blob_memory_evidence(evidence / "benchmark-evidence-native-windows-latest" / "blob-memory.log", [])
    report.portable_evidence(evidence / "benchmark-evidence-portable" / "portable.log", [], legacy=legacy)
    coverage_path = evidence / "benchmark-evidence-coverage" / "coverage.json"
    report.coverage_evidence(coverage_path, [])
    coverage = json.loads(report.read_text(coverage_path))["data"][0]["totals"]

    steady_path = evidence / "benchmark-evidence-steady" / "steady.log"
    trials, recovery, seed, _, _ = report.steady_measurements(steady_path, legacy=legacy)
    steady = []
    for backend in dict.fromkeys(row["backend"] for row in trials):
        samples = [row for row in trials if row["backend"] == backend]
        row = {"backend": backend}
        for target, source, divisor in (
            ("transactions_per_second", "transactions_per_s", 1),
            ("request_p99_ms", "p99_us", 1000),
            ("checkpoint_p99_ms", "checkpoint_p99_us", 1000),
            ("peak_process_commit_mib", "peak_process_commit", 1024**2),
        ):
            with_range(row, target, [report.number(sample[source]) / divisor for sample in samples])
        steady.append(row)

    native = []
    environments = {"steady": report.benchmark_environment(steady_path)}
    for suite, version in zip(("turso", "turso-preview"), versions, strict=True):
        folder = evidence / f"benchmark-evidence-{suite}"
        environments[version] = report.benchmark_environment(folder / "bench.log")
        for case in report.CASES:
            if case == "visibility" and suite != "turso":
                continue
            for row in report.native_measurements(folder / f"{case}.csv", case):
                for key in ("rows_per_second", "queries_per_second"):
                    with_range(row, key, row.pop(key))
                native.append(row | {"turso_version": version})

    groups = report.read_compute_write_trials(evidence / "benchmark-evidence-turso-preview" / "read-compute-write.csv", legacy=legacy)
    concurrent = []
    for (workers, backend), samples in groups.items():
        row = {
            "workers": workers,
            "backend": backend,
            "request_p99_ms": median(report.number(sample["p99_us"]) / 1000 for sample in samples),
            "retries": median(int(sample["retries"]) for sample in samples),
            "retry_pct": 100 * median(int(sample["retried_requests"]) / int(sample["transactions"]) for sample in samples),
            "final_checkpoint_ms": median(report.number(sample["checkpoint_us"]) / 1000 for sample in samples),
        }
        with_range(row, "transactions_per_second", [report.number(sample["tx_per_s"]) for sample in samples])
        concurrent.append(row)

    return {
        "environments": environments,
        "seed_bytes": int(seed["seed_bytes"]),
        "versions": versions,
        "steady": steady,
        "native": native,
        "concurrent": concurrent,
        "tests": [dict(zip(("runner", "mode", "sqlite", "passed", "failed", "ignored", "differential", "crash"), row, strict=True)) for row in native_results],
        "faults": [dict(zip(("runner", "compound"), (row[0], row[2]), strict=True)) for row in fault_results],
        "sql_file": [dict(zip(("runner", "sqlite", "cases", "queries", "errors"), row, strict=True)) for row in sql_file],
        "coverage": {key: coverage[key] for key in ("lines", "regions", "branches")},
        "trials": [
            {"trial": int(row["trial"]), "backend": row["backend"], "request_p99_us": report.number(row["p99_us"]), "checkpoint_count": int(row["checkpoints"])}
            for row in trials
        ],
        "recovery": [
            {"backend": row["backend"], "stage": row["stage"], "reopen_verify_ms": report.number(row["reopen_and_verify_ms"]), "integrity": row["integrity"]}
            for row in recovery
        ],
    }


def publish(args):
    run = json.loads(args.run.read_text(encoding="utf-8"))
    sha, run_id, attempt = run["head_sha"], int(run["id"]), int(run["run_attempt"])
    report.require(re.fullmatch(r"[a-f0-9]{40}", sha) and run_id > 0 and attempt > 0, "Invalid workflow identity")
    report.require(run["head_branch"] == "main" and run["conclusion"] == "success" and run["status"] == "completed", "Expected successful main verification")
    repo_url = run["head_repository"]["html_url"]
    url = f"{repo_url}/actions/runs/{run_id}"
    markdown_path = args.artifact / "Benchmark.md"
    markdown = markdown_path.read_text(encoding="utf-8")
    report.require(f"`{sha}` · 第 {attempt} 次运行 · [GitHub Actions 原始运行]({url})" in markdown, "Report identity differs from the selected run attempt")
    report.require("**证据缺口**" not in markdown, "The report contains incomplete evidence")
    versions = re.findall(r"^### Turso ([0-9][\w.-]+)$", markdown, re.M)
    version = re.search(r"^# Krylite ([0-9][\w.-]+) · Benchmark$", markdown, re.M)
    measured = re.search(r"^生成于 (\S+)。", markdown, re.M)
    report.require(len(versions) == 2 and version and measured, "Missing report version or measurement date")
    legacy = version[1] == "0.1.2"
    jobs = report.JOBS if legacy else report.NATIVE_JOBS
    for label in jobs.values():
        report.require(f"| {label} | success |" in markdown, f"Report does not confirm success for {label}")

    data = collect(args.artifact / "evidence", versions, legacy=legacy)
    asset = args.site / "benchmark" / f"{run_id}-{attempt}"
    asset.mkdir(parents=True)
    copyfile(markdown_path, asset / "Benchmark.md")
    copyfile(args.artifact / "evidence/benchmark-evidence-turso-preview/read-compute-write.csv", asset / "read-compute-write.csv")
    data["source"] = {"run": run_id, "attempt": attempt, "commit": sha, "date": measured[1], "version": version[1], "url": url}
    (asset / "data.js").write_text("window.KRYLITE_BENCHMARK = " + json.dumps(data, ensure_ascii=True, allow_nan=False) + ";\n", encoding="utf-8")
    for route, prefix in (("index.html", "./"), ("en/index.html", "../"), ("compare/index.html", "../"), ("en/compare/index.html", "../../")):
        page = args.site / route
        html = page.read_text(encoding="utf-8")
        marker = "<!-- benchmark-data -->"
        report.require(html.count(marker) == 1, f"Missing benchmark insertion point in {route}")
        relative = prefix + asset.relative_to(args.site).as_posix()
        html = html.replace(marker, f'<script src="{relative}/data.js" defer></script>')
        for field, filename in (("report", "Benchmark.md"), ("csv", "read-compute-write.csv")):
            html = re.sub(rf'data-benchmark-{field} href="[^"]+"', f'href="{relative}/{filename}" download="{filename}"', html)
        page.write_text(html, encoding="utf-8")
    print(f"Packaged verified benchmark run {run_id}, attempt {attempt}, at {sha}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Publish a verified main benchmark archive with the project site")
    parser.add_argument("run", type=Path)
    parser.add_argument("artifact", type=Path)
    parser.add_argument("site", type=Path)
    publish(parser.parse_args())
