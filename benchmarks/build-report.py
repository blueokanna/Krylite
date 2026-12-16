import argparse
import csv
from datetime import UTC, datetime
import json
import math
import os
from pathlib import Path
import re
from statistics import median
import tomllib


ROOT = Path(__file__).resolve().parents[1]
BACKENDS = ("krylite", "sqlite", "turso", "turso-mvcc")
WAL_ORDER = ("sqlite", "turso", "turso", "sqlite", "sqlite", "turso")
LEGACY_WAL_ORDER = ("krylite-file", "sqlite", "turso", "sqlite", "turso", "krylite-file", "turso", "krylite-file", "sqlite")
LIMIT = 192 * 1024**2
CASES = {
    "fixed-serial": ("Fixed", "Serial", 8, 8, 12, 8, 24),
    "fixed-adaptive": ("Fixed", "Adaptive", 8, 8, 12, 8, 24),
    "writes": ("Free", "Adaptive", 8, 0, 96, 8, 0),
    "reads": ("Free", "Adaptive", 0, 8, 0, 1, 4096),
    "visibility": ("Mixed", "Adaptive", 32, 32, 24, 8, 24),
}
JOBS = {
    "native": "原生与文件后端（Linux、Windows、macOS）",
    "portable": "MSRV、裸机、WASM 与 Cargo 打包",
    "coverage": "Linux LLVM 覆盖率",
    "benchmarks": "多负载对照（Turso 稳定版和预发布版）",
    "steady": "限内存稳态、流式镜像和进程恢复",
}
NATIVE_JOBS = JOBS | {"native": "自研核心（Linux、Windows、macOS）"}
TEST_RESULT = re.compile(r"test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;")
PORTABLE = {
    "msrv": "Rust 1.89.0 最低版本测试",
    "thumbv6m-none-eabi": "Cortex-M 裸机编译",
    "aarch64-unknown-none-softfloat": "AArch64 裸机编译",
    "wasm32-unknown-unknown": "WebAssembly 构建与 Node.js 执行",
    "cargo-package": "Cargo 打包与编译验证",
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def read_text(path):
    evidence = path.read_bytes()
    encoding = "utf-16" if evidence.startswith((b"\xff\xfe", b"\xfe\xff")) else "utf-8-sig"
    return evidence.decode(encoding, errors="replace").replace("\r\n", "\n")


def number(value):
    parsed = float(value)
    require(math.isfinite(parsed) and parsed >= 0, f"Invalid number {value!r}")
    return parsed


def kv(line):
    return dict(field.split("=", 1) for field in line.split(","))


def lines_with(text, prefix):
    return [kv(line) for line in text.splitlines() if line.startswith(prefix)]


def table(lines, headers, rows):
    lines.extend(["", "| " + " | ".join(headers) + " |", "| " + " | ".join("---" for _ in headers) + " |"])
    lines.extend("| " + " | ".join(map(str, row)) + " |" for row in rows)


def metric_range(values, digits):
    return f"{median(values):,.{digits}f} [{min(values):,.{digits}f}–{max(values):,.{digits}f}]"


def native_results(root, *, legacy=False):
    release_mode = "all-features" if legacy else "release"
    results = []
    markers = []
    sql_file = []
    finished = 0
    for runner in ("ubuntu-latest", "windows-latest", "macos-latest"):
        folder = root / f"benchmark-evidence-native-{runner}"
        cli_path = folder / "sqlite-cli.log"
        cli = read_text(cli_path).split()[0] if cli_path.is_file() else "—"
        for mode in ("default", release_mode):
            path = folder / f"{mode}.log"
            if not path.is_file():
                continue
            log = read_text(path)
            sums = list(TEST_RESULT.findall(log))
            if not sums:
                continue
            totals = [sum(map(int, column)) for column in zip(*sums)]
            diff = lines_with(log, "sqlite_differential_queries=")
            crash = lines_with(log, "native_crash_processes=")
            results.append((runner, mode, cli, *totals,
                            diff[0]["sqlite_differential_queries"] if diff else "—",
                            crash[0]["native_crash_processes"] if crash else "—"))
            wal_verified = legacy or mode != release_mode or all(
                marker in log for marker in (
                    "sqlite-wal-oracle: verified",
                    "sqlite-wal-write-oracle: verified",
                    "sqlite-blob-oracle: verified",
                )
            )
            if totals[1] == 0 and diff and crash and wal_verified and "test_suite_completed=1" in log:
                finished += 1
            if mode == release_mode:
                fault = lines_with(log, "native_io_faults=")
                mut = lines_with(log, "image_truncations=")
                if fault and mut:
                    markers.append((runner, fault[0]["native_io_faults"], fault[0]["compound_recovery_faults"], mut[0]["image_truncations"], mut[0]["paired_inputs"], mut[0]["query_executions"], mut[0]["execution_rejections"]))
                if legacy:
                    file_tests = re.findall(r"\bsqlite_file_differential_cases=(\d+) sqlite_file_differential_queries=(\d+) sqlite_file_differential_errors=(\d+)", log)
                    if len(file_tests) == 1 and all(int(value) > 0 for value in file_tests[0]):
                        sql_file.append((runner, cli, *map(int, file_tests[0])))
    return results, markers, sql_file, finished == 6 and len(markers) == 3


def native_evidence(lines, root):
    results, markers, _, complete = native_results(root)
    if results:
        table(lines, ("Runner", "配置", "SQLite CLI", "通过", "失败", "忽略", "生成差分查询", "原生中断点"), results)
    if markers:
        table(lines, ("Runner", "I/O 注入", "复合恢复注入", "截断前缀", "SQL/镜像输入对", "查询执行", "执行返回错误"), markers)
    return complete


def blob_memory_evidence(path, lines):
    log = read_text(path)
    blob_bytes = 192 * 1024**2
    memory_limit = 64 * 1024**2
    require(f"sqlite-blob-write: completed ({blob_bytes} bytes)" in log, "Missing capped SQLite BLOB write")
    require(f"sqlite-blob-oracle: verified ({blob_bytes} bytes)" in log, "Missing large SQLite BLOB verification")
    memory, = lines_with(log, "memory_limit=")
    peak = int(memory["peak_process_commit"])
    require(memory["exit"] == "0" and int(memory["memory_limit"]) == memory_limit and 0 < peak <= memory_limit, "Invalid SQLite BLOB process limit")
    lines.extend(["", f"Krylite 写入进程限额为 64 MiB。已有 SQLite 文件的 {blob_bytes:,} 字节 BLOB 经原生 WAL 原地更新，进程峰值提交为 {peak:,} 字节。独立 SQLite 在该限额之外生成种子文件并逐字节复验。"])


def portable_evidence(path, lines, *, legacy=False):
    checks = PORTABLE if legacy else PORTABLE | {"zero-dependencies": "全目标 Cargo 依赖图"}
    passed = {result["portable_pass"] for result in lines_with(read_text(path), "portable_pass=")}
    table(lines, ("检查", "证据"), ((label, "通过" if key in passed else "缺失") for key, label in checks.items()))
    require(passed == set(checks), "可移植性检查未齐备")


def benchmark_environment(path, lines=None):
    text = read_text(path)
    environment = {key: value.strip() for key, value in re.findall(r"^(cpu|windows|runner_image)=([^\n]+)", text, re.M)}
    rust = re.search(r"^rustc [^\n]+", text, re.M)
    sqlite = re.search(r"SQLite ([\d.]+), Turso|sqlite_version=([\d.]+)", text)
    require(environment.get("cpu") and environment.get("windows") and rust and sqlite, "Incomplete benchmark environment")
    environment["rust"] = rust[0]
    environment["sqlite"] = next(group for group in sqlite.groups() if group)
    if lines is not None:
        parts = [environment.get("cpu"), environment.get("windows"), environment.get("runner_image"), environment["rust"], f"SQLite {environment['sqlite']}"]
        lines.extend(["", " · ".join(part for part in parts if part and part != "/")])
    return environment


def native_measurements(path, case):
    with path.open(encoding="utf-8-sig", newline="") as data:
        rows = list(csv.DictReader(data))
    pattern, scheduling, writers, readers, batches, batch_size, reads = CASES[case]
    engines = ("krylite",) if case == "visibility" else BACKENDS
    require(len(rows) == 4 * len(engines), f"Incomplete trials for {case}")
    expected = (pattern, scheduling, writers, readers, batches, batch_size, reads)
    count = writers * batches * batch_size
    queries = readers * reads * (1 if pattern == "Free" else batches)
    fixed_rows = readers * batches * ((reads + 3) // 4 + (reads - (reads + 3) // 4) * batch_size)
    for trial in range(1, 5):
        group = [row for row in rows if int(row["trial"]) == trial]
        require({row["engine"] for row in group} == set(engines), f"Incorrect engine set in trial {trial}")
        require([int(row["position"]) for row in group] == list(range(1, len(engines) + 1)), "Incorrect engine positions")
    for row in rows:
        actual = (row["pattern"], row["scheduling"], *(int(row[key]) for key in ("writers", "readers", "batches", "batch_size", "reads")))
        require(actual == expected, f"Unexpected workload in {path.name}")
        require(number(row["elapsed_ns"]) > 0, "Measurement window must be positive")
        require(0 <= int(row["krylite_inside_sync"]) <= int(row["overlap"]) <= queries, "Invalid overlap counters")
        for role in ("read", "write"):
            percentiles = [number(row[f"{role}_p{p}_us"]) for p in (50, 95, 99)]
            require(percentiles == sorted(percentiles), "Nonmonotonic latency percentiles")
        returned = int(row["returned_rows"])
        if pattern == "Fixed":
            require(returned == fixed_rows, "Fixed workload result count differs")
        elif pattern == "Free":
            require(returned == queries, "Free workload result count differs")
        else:
            require(queries // 4 <= returned <= fixed_rows, "Visibility workload result count out of range")

    output = []
    for engine in engines:
        samples = [row for row in rows if row["engine"] == engine]
        require(sorted(int(row["position"]) for row in samples) == sorted((list(range(1, len(engines) + 1)) * (4 // len(engines)))), "Execution order was not rotated")
        elapsed = [number(row["elapsed_ns"]) / 1e9 for row in samples]
        stat = lambda key: median(number(row[key]) for row in samples)
        output.append({
            "backend": engine,
            "workload": case,
            "rows_per_second": [count / seconds for seconds in elapsed] if count else [],
            "queries_per_second": [queries / seconds for seconds in elapsed] if queries else [],
            "write_p99_us": stat("write_p99_us") if count else None,
            "read_p99_us": stat("read_p99_us") if queries else None,
            "final_checkpoint_ms": stat("checkpoint_ns") / 1e6,
            "overlap": int(stat("overlap")),
            "inside_sync": int(stat("krylite_inside_sync")),
        })
    return output


def native_benchmark(path, case):
    return [
        (case, row["backend"],
         *(metric_range(row[key], 0) if row[key] else "—" for key in ("rows_per_second", "queries_per_second")),
         *(f"{row[key]:.2f}" if row[key] is not None else "—" for key in ("write_p99_us", "read_p99_us")),
         f"{row['final_checkpoint_ms']:.3f}", row["overlap"], row["inside_sync"])
        for row in native_measurements(path, case)
    ]


def read_compute_write_trials(path, *, legacy=False):
    engines = ("sqlite", "turso-wal", "turso-mvcc")
    if legacy:
        engines = ("krylite-file", *engines)
    worker_counts = (1, 4, 16)
    with path.open(encoding="utf-8-sig", newline="") as data:
        rows = list(csv.DictReader(data))
    require(len(rows) == 4 * len(engines) * len(worker_counts), "Incomplete read–compute–write trials")
    for workers in worker_counts:
        for trial in range(1, 5):
            group = [row for row in rows if int(row["workers"]) == workers and int(row["trial"]) == trial]
            ordered = sorted(group, key=lambda row: int(row["position"]))
            shift = trial % len(engines)
            require(tuple(row["backend"] for row in ordered) == engines[shift:] + engines[:shift], "Incorrect concurrent backend rotation")
            require([int(row["position"]) for row in ordered] == list(range(1, len(engines) + 1)), "Incorrect concurrent execution positions")
    for row in rows:
        count = int(row["transactions"])
        require(int(row["transactions_per_worker"]) == 256 and count == int(row["workers"]) * 256, "Unexpected transaction count")
        require(int(row["verified_rows"]) == 1024, "The complete ledger was not verified")
        require(0 <= int(row["retried_requests"]) <= min(count, int(row["retries"])), "Invalid retry counters")
        percentiles = [number(row[f"p{rank}_us"]) for rank in (50, 95, 99)]
        require(0 < percentiles[0] and percentiles == sorted(percentiles), "Invalid concurrent percentiles")
        elapsed = number(row["elapsed_ns"])
        require(elapsed > 0 and math.isclose(number(row["tx_per_s"]), count * 1e9 / elapsed, abs_tol=0.01), "Throughput differs from elapsed time and commits")
        number(row["checkpoint_us"])
    return {
        (workers, backend): [row for row in rows if int(row["workers"]) == workers and row["backend"] == backend]
        for workers in worker_counts
        for backend in engines
    }


def concurrent_evidence(folder, lines):
    groups = read_compute_write_trials(folder / "read-compute-write.csv")
    benchmark_environment(folder / "bench.log", lines)
    table(lines, ("并发连接", "后端", "事务/秒（中位数 [范围]）", "请求 P99（ms）", "重试请求占比", "结束检查点（ms）"), (
        (workers, backend, metric_range([number(row["tx_per_s"]) for row in group], 2),
         f"{median(number(row['p99_us']) for row in group) / 1000:.3f}",
         f"{100 * median(int(row['retried_requests']) / int(row['transactions']) for row in group):.2f}%",
         f"{median(number(row['checkpoint_us']) for row in group) / 1000:.3f}")
        for (workers, backend), group in groups.items()
    ))


def steady_measurements(path, *, legacy=False):
    order = LEGACY_WAL_ORDER if legacy else WAL_ORDER
    text = read_text(path)
    phases = {name: section for name, section in re.findall(r"^phase=(\w+)\n(.*?)(?=^phase=|\Z)", text, re.M | re.S)}
    require(set(phases) == {"image", "seed", "steady", "recovery"}, "Incomplete capped benchmark phases")
    seed, = lines_with(phases["seed"], "seed_bytes=")
    require(int(seed["seed_bytes"]) > LIMIT and int(seed["seed_rows"]) == 65_536, "Seed must exceed the process memory limit")
    image, = lines_with(phases["image"], "image_bytes=")
    image_cap, = lines_with(phases["image"], "memory_limit=")
    require(int(image["blob_bytes"]) == 192 * 1024**2, "Unexpected image BLOB length")
    require(int(image_cap["memory_limit"]) == 64 * 1024**2 and int(image_cap["peak_process_commit"]) <= 64 * 1024**2 and image_cap["exit"] == "0", "Invalid image memory check")
    trials = lines_with(phases["steady"], "trial=")
    measurements = lines_with(phases["steady"], "seconds=")
    caps = lines_with(phases["steady"], "memory_limit=")
    require(tuple(trial["backend"] for trial in trials) == order, "Incorrect or missing WAL trials")
    require(len(measurements) == len(caps) == len(trials), "Each WAL trial requires measurements and memory results")
    rows = []
    for i, (trial, sample, cap) in enumerate(zip(trials, measurements, caps, strict=True), 1):
        require(int(trial["trial"]) == i, "Nonsequential WAL trials")
        require(int(sample["transactions"]) > 0 and int(sample["checkpoints"]) > 0, "WAL trial must cover transactions and checkpoints")
        require(int(cap["memory_limit"]) == LIMIT and int(cap["peak_process_commit"]) <= LIMIT and cap["exit"] == "0", "Invalid WAL memory check")
        rows.append(trial | sample | cap)
    recovery = lines_with(phases["recovery"], "backend=")
    rec_cap, = lines_with(phases["recovery"], "memory_limit=")
    require(rec_cap["exit"] == "0" and int(rec_cap["memory_limit"]) == LIMIT and int(rec_cap["peak_process_commit"]) <= LIMIT, "Recovery did not finish under the expected limit")
    cases = {(engine, stage) for engine in set(order) for stage in ("uncommitted", "committed")}
    require(len(recovery) == len(cases) and {(row["backend"], row["stage"]) for row in recovery} == cases, "Incomplete WAL recovery matrix")
    require(all(row["integrity"] == "ok" for row in recovery), "Missing integrity verification")
    return rows, recovery, seed, image, image_cap


def steady_evidence(path, lines):
    rows, recovery, _, image, image_cap = steady_measurements(path)
    table(lines, ("后端", "事务/秒（中位数 [范围]）", "请求 P99（ms）", "检查点请求 P99（ms）", "检查点 P99（ms）", "峰值提交内存（MiB）"), (
        (engine, metric_range([number(row["transactions_per_s"]) for row in samples], 2),
         *(f"{median(number(row[key]) for row in samples) / divisor:.3f}" for key, divisor in (("p99_us", 1000), ("p99_with_checkpoint_us", 1000), ("checkpoint_p99_us", 1000), ("peak_process_commit", 1024**2))))
        for engine in ("krylite-file", "sqlite", "turso")
        if (samples := [row for row in rows if row["backend"] == engine])
    ))
    table(lines, ("轮次", "后端", "秒", "事务", "全体 P99（µs）", "未执行检查点 P99（µs）", "含检查点 P99（µs）", "检查点次数", "峰值提交内存（字节）"),
          ([row[key] for key in ("trial", "backend", "seconds", "transactions", "p99_us", "p99_without_checkpoint_us", "p99_with_checkpoint_us", "checkpoints", "peak_process_commit")] for row in rows))
    lines.extend(["", f"镜像构建通过 64 MiB 进程上限，逐字节复验 {int(image['blob_bytes']):,} 字节 BLOB，并通过 `integrity_check`。生成文件 {int(image['image_bytes']):,} 字节，写入与同步 {number(image['write_and_sync_seconds']):.3f} 秒，峰值提交内存 {int(image_cap['peak_process_commit']):,} 字节。", "", "### WAL 提交边界恢复"])
    table(lines, ("后端", "子进程退出位置", "重开并核对用时（ms）", "完整性"),
          ((row["backend"], row["stage"], f"{number(row['reopen_and_verify_ms']):.3f}", row["integrity"]) for row in recovery))
    lines.extend(["", f"恢复计时包含重开和逐行核对，后续检查点与完整性检查独立执行。{len(recovery)} 个场景各执行一次。"])


def coverage_evidence(path, lines):
    report = json.loads(read_text(path))
    data, = report["data"]
    metrics = ("lines", "regions", "branches")
    totals = data["totals"]
    lines.extend(["", f"Rust 工具链 `{report['rustc']}`。范围为 `src` 下带插桩的 Rust 代码。"])
    def ratio(item):
        covered, count = item["covered"], item["count"]
        return f"{100 * covered / count:.2f}%（{covered}/{count}）" if count else "—"
    require(totals["branches"]["count"] > 0, "Coverage has no branch denominator")
    table(lines, ("文件", "行", "区域", "分支"), [
        ("**合计**", *(ratio(totals[key]) for key in metrics)),
        *((f"`{file['filename']}`", *(ratio(file["summary"][key]) for key in metrics)) for file in sorted(data["files"], key=lambda file: file["filename"]))
    ])


def build(root, statuses):
    errors = []
    version = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
    packages = tomllib.loads((ROOT / "benchmarks" / "Cargo.lock").read_text(encoding="utf-8"))["package"]
    turso = [package["version"] for package in packages if package["name"] == "turso"]
    stable, = [v for v in turso if "-" not in v]
    preview, = [v for v in turso if "-" in v]
    lines = [f"# Krylite {version} · Benchmark", "", "## 运行来源", ""]
    if statuses:
        run = f"{os.environ['GITHUB_SERVER_URL']}/{os.environ['GITHUB_REPOSITORY']}/actions/runs/{os.environ['GITHUB_RUN_ID']}"
        lines.append(f"提交 `{os.environ['GITHUB_SHA']}` · 第 {os.environ['GITHUB_RUN_ATTEMPT']} 次运行 · [GitHub Actions 原始运行]({run})")
        table(lines, ("验证任务", "结论"), ((label, statuses.get(key, {}).get("result", "missing")) for key, label in NATIVE_JOBS.items()))
    else:
        lines.append("本机执行。计量和平台覆盖以本报告收集到的本机证据为准。")
    lines.append(f"\n生成于 {datetime.now(UTC).isoformat(timespec='seconds')}。原始测试日志、逐轮 CSV 和 LLVM JSON 随报告归档。")

    def record_error(message):
        errors.append(message)
        lines.append(f"\n**证据缺口** · {message}")

    def evidence(job, action, missing):
        try:
            action()
        except (OSError, ValueError, KeyError, TypeError) as error:
            message = f"{missing}（{error}）"
            if statuses.get(job, {}).get("result") == "success":
                record_error(message)
            else:
                lines.append(f"\n**证据缺口** · {message}")

    lines.extend([
        "", "## SQLite 上游基线", "",
        "SQLite 3.55.0 官方公开 `make test` 在 Ubuntu 24.04 上完成 1,014,279 项检查，0 项错误。"
        "运行校验了官方发布源码归档的 SHA3-256。"
        "0.1.2 使用同源 CLI 的互操作日志为独立历史记录。"
        "该基线于 2026-12-16 独立执行。"
        "[上游与互操作日志](https://github.com/blueokanna/Krylite/actions/runs/49757602418/job/153284205857)",
    ])
    lines.extend(["", "## 正确性与故障覆盖", "", "测试采用独立 SQLite CLI 进行 SQL 差分与文件交叉验证。原生故障矩阵枚举一次性、持续性 I/O 故障及恢复期间的二次故障。自研核心的源码构建检查全目标依赖图。SQL 与镜像联合变异采用固定种子。"])
    def native():
        if not native_evidence(lines, root):
            raise ValueError("三平台的调试与发布构建日志未齐备")
    evidence("native", native, "原生测试矩阵不完整")
    evidence("native", lambda: blob_memory_evidence(root / "benchmark-evidence-native-windows-latest" / "blob-memory.log", lines), "SQLite 限内存原地写入证据缺失")
    lines.extend(["", "### 可移植性"])
    evidence("portable", lambda: portable_evidence(root / "benchmark-evidence-portable" / "portable.log", lines), "可移植性日志缺失")
    lines.extend(["", "## 覆盖率", "", "LLVM 报告按已插桩代码列出行、区域和分支覆盖率。文档测试处于统计范围之外。"])
    evidence("coverage", lambda: coverage_evidence(root / "benchmark-evidence-coverage" / "coverage.json", lines), "覆盖率缺失或无效")

    lines.extend(["", "## 本地状态引擎对照", "", "四轮计量、每个引擎一次预热。吞吐采用中位数及范围，延迟与结束时显式检查点取各轮指标的中位数。写入对照包含持久化。串行准入和各引擎并发模式分别列出，原生内存表与页缓存的内存预算在本组未统一。"])
    for suite, v in (("turso", stable), ("turso-preview", preview)):
        folder = root / f"benchmark-evidence-{suite}"
        lines.extend(["", f"### Turso {v}"])
        evidence("benchmarks", lambda: benchmark_environment(folder / "bench.log", lines), "对照环境日志缺失")
        data = []
        for case in CASES:
            if case == "visibility" and suite != "turso":
                continue
            def load_case(case=case):
                data.extend(native_benchmark(folder / f"{case}.csv", case))
            evidence("benchmarks", load_case, f"{case} 的四轮原始数据缺失或未通过校验")
        if data:
            table(lines, ("负载", "后端", "写入行/秒 [范围]", "查询/秒 [范围]", "写 P99（µs）", "读 P99（µs）", "结束检查点（ms）", "重叠查询", "完全落入原生 WAL 同步的查询"), data)
    lines.extend(["", "## 事务内 2 ms 计算与并发写入", "", f"各引擎使用 1、4、16 条连接，每连接提交 256 笔事务。WAL 使用 `BEGIN IMMEDIATE`，Turso {preview} 的 MVCC 使用 `BEGIN CONCURRENT`。每组四轮，准备和结束检查点独立计时，重开逐行核对 1,024 行。源码随仓库的 `benchmarks/read-compute-write.md` 提供复现步骤。"])
    concurrent_folder = root / "benchmark-evidence-turso-preview"
    evidence("benchmarks", lambda: concurrent_evidence(concurrent_folder, lines), "并发读改写原始数据缺失或未通过校验")
    lines.extend(["", "## 限内存页式 WAL 对照", "", "SQLite 与 Turso 使用同一 270 MB 种子文件。每笔事务更新一行并校验二级索引 JOIN。两个对照引擎均使用 `FULL`、8 MiB 主库页缓存目标、192 MiB 私有提交内存上限，每 256 笔提交执行截断检查点。操作系统文件缓存独立于进程上限。Krylite 单独进行流式镜像验证。"])
    steady_log = root / "benchmark-evidence-steady" / "steady.log"
    if steady_log.is_file():
        evidence("steady", lambda: benchmark_environment(steady_log, lines), "稳态环境日志缺失")
    evidence("steady", lambda: steady_evidence(steady_log, lines), "限内存稳态或恢复证据缺失")

    lines.extend(["", "## 验证边界", "", "- 参考 SQLite 测试的异常注入、回归、差分、边界值和插桩覆盖率方法。完整上游 TCL、专有 TH3、完整 SQLLogicTest、覆盖引导模糊浸泡、MC/DC 和全局 Rust 分配点枚举仍属独立验证范围。", "- 进程中断和模拟 I/O 故障结果对应测试使用的存储适配器。物理断电行为需要在目标文件系统和介质上单独验证。", "- GitHub 托管 runner 的资源和 I/O 存在波动。结果适用于记录的负载和环境，跨运行比较需匹配硬件、引擎版本、数据库和同步策略。", "", "[SQLite 测试方法](https://sqlite.ac.cn/testing.html)", ""])
    return "\n".join(lines), errors


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Assemble Benchmark.md from test and benchmark evidence")
    parser.add_argument("evidence", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    statuses = json.loads(os.environ.get("KRYLITE_CI_RESULTS", "{}"))
    report, errors = build(args.evidence, statuses)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(report, encoding="utf-8")
    if errors:
        raise SystemExit("\n".join(errors))
