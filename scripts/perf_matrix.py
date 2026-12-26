"""Run from the repository root. All builds, fixtures and logs stay under target/."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import zipfile


PREVIOUS = "251eebe"
ROOT = Path(__file__).resolve().parents[1]
VARIANTS = ["A", "C", "G", "CG"]
GROUPS = ["medium", "mixed", "slow", "small", "video", "gc", "audio"]


def build(work, variant, compare):
    source = work / "source"
    files = [("src/catalog/reclaim.rs", "G")]
    if not compare:
        files.extend([("src/chunking.rs", "C"), ("src/blocks/repair.rs", "C")])
    if compare == "updates":
        files.extend([("src/folder.rs", "D"), ("src/folder/batch.rs", "D")])
    for path, flag in files:
        if compare and flag in variant:
            text = (ROOT / path).read_text(encoding="utf-8")
        else:
            # Keep the historical matrix reproducible as the worktree evolves.
            rev = PREVIOUS if compare or flag in variant else "091435f"
            text = subprocess.check_output(
                ["git", "show", f"{rev}:{path}"], cwd=ROOT
            ).decode()
        if flag == "G":
            # Only instrument the disposable copy. No production fault switch.
            call = "fs::remove_file(&path).is_ok()"
            if text.count(call) != 1:
                raise RuntimeError("unexpected cache deletion path")
            text = text.replace(call, """{
                if std::env::var("RS_GROUP").as_deref() == Ok("slow") {
                    std::thread::sleep(Duration::from_millis(1));
                }
                fs::remove_file(&path).is_ok()
            }""")
        (source / path).write_text(text, encoding="utf-8")
    output = subprocess.check_output(
        ["cargo", "test", "--lib", "--locked", "-j2", "--no-run",
         "--message-format=json-render-diagnostics"],
        env=dict(os.environ, CARGO_TARGET_DIR=str(work / "build"), CARGO_PROFILE_TEST_DEBUG="0"),
        cwd=source,
    )
    exe, = (line["executable"] for line in map(json.loads, output.splitlines())
            if line.get("executable"))
    return shutil.copy(exe, work / (variant + Path(exe).suffix))


def run(work, binaries, compare):
    groups = {"gc": ["gc", "slow"], "updates": ["mixed"]}.get(compare, GROUPS)
    variants = list(binaries)
    for index in range(3):
        for pos, group in enumerate(groups):
            start = (index + pos if compare else index) % len(variants)
            for variant in variants[start:] + variants[:start]:
                name = f"{index}-{group}-{variant}"
                state = work / name
                state.mkdir()
                env = dict(os.environ, RS_GROUP=group, TMP=str(state), TEMP=str(state),
                           TMPDIR=str(state), RUSTSYNC_STATE_DIR=str(state))
                if compare:
                    env["RUSTSYNC_MEASURE"] = "1"
                if name == "0-medium-A":
                    env["RS_KEEP"] = "1"
                for attempt in range(2):
                    log = state / f"attempt-{attempt}.log"
                    with log.open("wb") as out:
                        result = subprocess.run(
                            [binaries[variant], "perf_matrix::matrix", "--exact",
                             "--ignored", "--nocapture"], env=env, stdout=out, stderr=out,
                        )
                    if not result.returncode:
                        break
                    if attempt or b"database is locked" not in log.read_bytes():
                        result.check_returncode()
                    print(f"{name}: SQLite busy, retrying once. See {log}", flush=True)
                for line in log.read_text(encoding="utf-8").splitlines():
                    if line.startswith(("RESULT ", "SWEEP ")):
                        print(name, line, flush=True)
                    if line.startswith("FIXTURE "):
                        subprocess.run(
                            [binaries["CG"], "perf_matrix::previous_layout",
                             "--exact", "--ignored"],
                            env=dict(env, RS_PREVIOUS=line.removeprefix("FIXTURE ")),
                            check=True,
                        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compare", choices=["gc", "updates"])
    compare = parser.parse_args().compare
    variants = {"gc": ["G", "B"], "updates": ["GD", "G"]}.get(compare, VARIANTS)
    revision = PREVIOUS if compare else "091435f"
    (ROOT / "target").mkdir(exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="matrix-", dir=ROOT / "target"))
    print(work, flush=True)
    archive = work / "base.zip"
    subprocess.run(["git", "archive", "--format=zip", "-o", archive, revision],
                   cwd=ROOT, check=True)
    with zipfile.ZipFile(archive) as base:
        base.extractall(work / "source")
    for filename in ["src/lib.rs", "src/perf_matrix.rs"]:
        shutil.copy(ROOT / filename, work / "source" / filename)
    run(work, {v: build(work, v, compare) for v in variants}, compare)
