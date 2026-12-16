import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]


def cargo_output(command, env):
    return subprocess.check_output(command, cwd=ROOT, env=env, text=True, encoding="utf-8")


def coverage(toolchain, output):
    rustc = ["rustc", f"+{toolchain}"]
    version = cargo_output([*rustc, "-vV"], os.environ)
    host = next(line.removeprefix("host: ") for line in version.splitlines() if line.startswith("host: "))
    sysroot = Path(cargo_output([*rustc, "--print", "sysroot"], os.environ).strip())
    bin_dir = sysroot / "lib" / "rustlib" / host / "bin"
    suffix = ".exe" if os.name == "nt" else ""
    llvm_cov = bin_dir / f"llvm-cov{suffix}"
    llvm_profdata = bin_dir / f"llvm-profdata{suffix}"
    if not llvm_cov.is_file() or not llvm_profdata.is_file():
        raise SystemExit(f"Missing llvm-tools-preview for {toolchain}")
    if not os.environ.get("KRYLITE_SQLITE3"):
        raise SystemExit("KRYLITE_SQLITE3 must name the independent SQLite CLI")
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="krylite-coverage-") as directory:
        work = Path(directory)
        env = os.environ.copy()
        env.pop("CARGO_ENCODED_RUSTFLAGS", None)
        env.update(
            CARGO_TARGET_DIR=str(work / "target"),
            LLVM_PROFILE_FILE=str(work / "%m-%p.profraw"),
            RUSTFLAGS="-C instrument-coverage -Z coverage-options=branch",
        )
        command = ["cargo", f"+{toolchain}", "test", "--locked", "--all-features", "--tests"]
        messages = cargo_output([*command, "--no-run", "--message-format=json"], env)
        executables = [
            message["executable"] for message in map(json.loads, messages.splitlines())
            if message.get("profile", {}).get("test") and message.get("executable")
        ]
        if not executables:
            raise RuntimeError("Cargo did not produce coverage test binaries")
        subprocess.run(command, cwd=ROOT, env=env, check=True)
        profiles = sorted(work.glob("*.profraw"))
        if not profiles:
            raise RuntimeError("No raw profiles were recorded")
        index = work / "merged.profdata"
        subprocess.run([llvm_profdata, "merge", "-sparse", *profiles, "-o", index], check=True)
        prefix = re.escape(str(ROOT))
        if os.name == "nt":
            prefix = re.escape(ROOT.as_posix()).replace("/", r"[\\/]")
        sources = sorted(path for path in (ROOT / "src").rglob("*.rs"))
        command = [llvm_cov, "export", "--summary-only", f"--instr-profile={index}", executables[0]]
        for executable in executables[1:]:
            command.extend(("--object", executable))
        report = json.loads(cargo_output([*command, *map(str, sources)], env))
        if len(report["data"]) != 1:
            raise RuntimeError("Unexpected number of LLVM coverage datasets")
        data = report["data"][0]
        for file in data["files"]:
            file["filename"] = re.sub(rf"^{prefix}[\\/]", "", file["filename"]).replace("\\", "/")
        if any(not file["filename"].startswith("src/") for file in data["files"]):
            raise RuntimeError("The LLVM report must be limited to Krylite library sources")
        if not data["totals"]["branches"]["count"]:
            raise RuntimeError("LLVM did not report instrumented branches")
        report["rustc"] = version.splitlines()[0]
        report["llvm"] = cargo_output([llvm_cov, "--version"], env).strip()
        (output / "coverage.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Measure Rust library line, region and branch coverage")
    parser.add_argument("toolchain")
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    try:
        coverage(args.toolchain, args.output)
    except subprocess.CalledProcessError as error:
        sys.exit(error.returncode)
