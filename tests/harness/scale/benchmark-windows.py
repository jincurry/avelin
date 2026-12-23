"""Compare Windows Release CLIs using the same components. Never executes Setup.

The default build comparison requires byte-identical P002 outputs. Stage metrics
describe retained files after the CLI exits, not peak disk usage or total I/O.
"""
import argparse
import ctypes
from ctypes import wintypes
import hashlib
import json
import os
from pathlib import Path
import random
import shutil
import stat
import statistics
import subprocess
import time
import uuid


class MemoryCounters(ctypes.Structure):
    _fields_ = [("cb", wintypes.DWORD), ("faults", wintypes.DWORD),
                ("peak", ctypes.c_size_t), ("working_set", ctypes.c_size_t),
                ("other", ctypes.c_size_t * 6)]


def measure(argv, output):
    query = ctypes.WinDLL("psapi", use_last_error=True).GetProcessMemoryInfo
    query.argtypes = [wintypes.HANDLE, ctypes.POINTER(MemoryCounters), wintypes.DWORD]
    query.restype = wintypes.BOOL
    with output.open("xb") as stream:
        start = time.perf_counter()
        with subprocess.Popen(argv, stdout=stream, stdin=subprocess.DEVNULL) as p:
            if p.wait():
                raise RuntimeError(f"{argv[0]} {argv[1]} failed with {p.returncode}")
            elapsed = time.perf_counter() - start
            memory = MemoryCounters()
            memory.cb = ctypes.sizeof(memory)
            # Keep the process handle open until the kernel reports its peak.
            if not query(int(p._handle), ctypes.byref(memory), memory.cb):
                raise ctypes.WinError(ctypes.get_last_error())
    return {"ms": round(elapsed * 1000, 2), "peak_bytes": memory.peak}


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def build_evidence(dest, hashes, worker, version):
    """Measure only the fresh run directory, never traverse a path from stdout."""
    report = json.loads((dest / "stdout.json").read_text(encoding="utf-8"))
    with (dest / "Setup.backend.exe").open("rb") as backend:
        backend.seek(worker.stat().st_size)
        magic = backend.read(16)
        actual = int.from_bytes(backend.read(4), "little")
    if (magic != f"AVELIN-RUST-P{version:03d}".encode() or actual != version
            or report.get("payload", {}).get("version", 1) != version):
        raise RuntimeError(f"Expected payload P{version:03d} in {dest}")

    # Include any leftover intermediates even when the builder no longer
    # returns a stage field. A hard link doesn't consume a second file's bytes.
    by_hash = {value: name for name, value in hashes.items()}
    outputs = {name: (dest / name).stat() for name in hashes}
    sizes = {info.st_size for info in outputs.values()}
    seen = {info.st_ino for info in outputs.values()}
    pending = [dest]
    files = {}
    separate = duplicates = 0
    while pending:
        for path in sorted(pending.pop().iterdir()):
            if path.parent == dest and (path.name in hashes or path.name == "stdout.json"):
                continue
            info = path.lstat()
            if getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT:
                raise RuntimeError(f"Unexpected reparse point in build output: {path}")
            if stat.S_ISDIR(info.st_mode):
                pending.append(path)
                continue
            if not stat.S_ISREG(info.st_mode):
                raise RuntimeError(f"Unexpected build output: {path}")
            match = by_hash.get(digest(path)) if info.st_size in sizes else None
            linked = bool(info.st_ino and info.st_ino in seen)
            seen.add(info.st_ino)
            if not linked:
                separate += info.st_size
                if match:
                    duplicates += info.st_size
            files[path.relative_to(dest).as_posix()] = dict(
                bytes=info.st_size, matches_output=match, shared_file=linked)
    return dict(payload_version=version, stage_files=files,
                stage_bytes=sum(item["bytes"] for item in files.values()),
                stage_unique_bytes=separate, stage_duplicate_output_bytes=duplicates,
                output_bytes={name: info.st_size for name, info in outputs.items()})


def fixture(root, sample, case, count, mib):
    payload = root / "payload"
    payload.mkdir(parents=True)
    shutil.copyfile(sample, payload / "app.exe")
    paths = ["app.exe"]
    if case in ("large", "mixed"):
        with (payload / "large.bin").open("xb") as f:
            block = bytes(range(256)) * 4096
            for _ in range(mib):
                f.write(block)
        paths.append("large.bin")
        if case == "mixed":
            rng = random.Random(1042)
            with (payload / "random.bin").open("xb") as f:
                for _ in range(mib):
                    f.write(rng.randbytes(1024 * 1024))
            shutil.copyfile(payload / "random.bin", payload / "copy.bin")
            paths += ["random.bin", "copy.bin"]
    else:
        if case == "rules":
            count = min(count, 1000)
        for i in range(1, count):
            name = f"files/{i // 100:03d}/asset-{i:05d}.bin"
            path = payload / name
            if i == 1 or i % 100 == 0:
                path.parent.mkdir(parents=True)
            path.write_bytes(i.to_bytes(4, "little") * 256)
            paths.append(name)
    rules = paths if case != "small" else ["app.exe", "files/"]
    config = root / "avelin.toml"
    config.write_text(f"""schema_version = 2
[app]
id = "dev.avelin.bench.{case}"
name = "Avelin benchmark"
version = "1.0.0"
entry = "app.exe"
[payload]
directory = "payload"
[install]
directory_name = "AvelinBenchmark"
[[components]]
id = "core"
required = true
name = {{ "en-US" = "App", "zh-CN" = "应用" }}
description = {{ "en-US" = "Required", "zh-CN" = "必要文件" }}
paths = {json.dumps(rules)}
""", encoding="utf-8")
    return config, len(paths)


def benchmark(args):
    tools = args.tools.resolve(strict=True)
    clis = {label: (getattr(args, label) / "avelin-cli.exe").resolve(strict=True)
            for label in ("before", "after")}
    cli_hashes = {name: digest(p) for name, p in clis.items()}
    if cli_hashes["before"] == cli_hashes["after"]:
        raise ValueError("Identical CLI binaries. Build the two revisions in separate target directories.")
    runtime, worker, sample = [tools / p for p in ("avelin-app.exe", "avelin-engine.exe", "nimbus-demo.exe")]
    root = Path(__file__).resolve().parents[3] / "target" / ("bench-" + uuid.uuid4().hex[:10])
    root.mkdir(parents=True, exist_ok=False)
    print(root, flush=True)
    report = {"tools": {p.name: digest(p) for p in [runtime, worker, sample]},
              "cli": cli_hashes,
              "repeats": args.repeats, "large_mib": args.mib, "results": [],
              "stage_measurement": "Retained after CLI exit. Unique bytes exclude hard links. "
                                   "Duplicate output bytes count separate identical files."}
    for case in args.cases:
        config, files = fixture(root / case, sample, case, args.files, args.mib)
        for operation in (["check"] if case == "rules" else ["check", "build", "update-feed"]):
            if args.build_only and operation != "build":
                continue
            if case == "small" and operation == "update-feed":
                continue
            reference = None
            results = []
            for iteration in range(args.repeats):
                order = list(clis) if iteration % 2 == 0 else list(clis)[::-1]
                for name in order:
                    dest = config.parent / f"{operation}-{iteration}-{name}"
                    dest.mkdir()
                    cmd = [clis[name], operation]
                    if operation == "update-feed":
                        # Both versions inspect the exact same, previously verified Setup.
                        cmd += ["--setup", config.parent / "build-0-before/Setup.exe",
                                "--setup-url", "https://example.org/Setup.exe",
                                "--output", dest / "feed.json"]
                        names = ["feed.json"]
                    else:
                        cmd += ["--config", config]
                        names = ["stdout.json"]
                        if operation == "build":
                            if name == "after" and args.legacy_after:
                                cmd.append("--legacy-payload")
                            cmd += ["--runtime", runtime, "--rust-worker", worker,
                                    "--output", dest / "Setup.exe"]
                            names = ["Setup.exe", "Setup.backend.exe", "Setup.manifest.json"]
                    result = measure(cmd, dest / "stdout.json")
                    hashes = {p: digest(dest / p) for p in names}
                    if reference is None:
                        reference = hashes
                    if hashes != reference:
                        raise RuntimeError(f"{case} {operation} output differs from the reference")
                    if operation == "build":
                        result.update(build_evidence(dest, hashes, worker, 1 if args.legacy_after else 2))
                    result.update(tool=name, iteration=iteration)
                    results.append(result)
                    print(case, operation, {k: v for k, v in result.items() if k != "stage_files"}, flush=True)
            keys = ["ms", "peak_bytes"]
            if operation == "build":
                keys += ["stage_bytes", "stage_unique_bytes", "stage_duplicate_output_bytes"]
            medians = {name: {key: statistics.median(r[key] for r in results if r["tool"] == name)
                              for key in keys} for name in clis}
            report["results"].append(dict(case=case, files=files, operation=operation,
                                           median=medians, samples=results, sha256=reference,
                                           identical_outputs=True))
            (root / "results.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
            print("Median", case, operation, medians, flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ["before", "after", "tools"]:
        parser.add_argument("--" + name, required=True, type=Path, help="Path to the binary directory")
    parser.add_argument("--cases", nargs="+", choices=["rules", "small", "large", "mixed"],
                        default=["rules", "small", "large"],
                        help="mixed uses --mib each of compressible, random and duplicate data")
    parser.add_argument("--build-only", action="store_true", help="Skip check and update-feed timings")
    parser.add_argument("--files", type=int, default=10000)
    parser.add_argument("--mib", type=int, default=128)
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--legacy-after", action="store_true",
                        help="Compare P001 output with an older CLI that predates packed payloads")
    options = parser.parse_args()
    if options.build_only:
        options.cases = [case for case in options.cases if case != "rules"]
        if not options.cases:
            parser.error("--build-only requires a small, large or mixed case")
    if os.name != "nt" or not 2 <= options.files <= 10000 or not 1 <= options.mib <= 256 or not 1 <= options.repeats <= 10:
        parser.error("Requires Windows, 2..10000 files, 1..256 MiB and 1..10 repetitions")
    benchmark(options)
