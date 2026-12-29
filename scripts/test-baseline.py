"""Keep first-run failures visible even when a diagnostic retry passes."""
import os
import platform
import subprocess
import sys
import tempfile
from pathlib import Path

base = Path("target/test-reports")
base.mkdir(parents=True, exist_ok=True)
reports = Path(tempfile.mkdtemp(prefix=platform.system() + "-", dir=base))
print(f"Test reports in {reports}", flush=True)
command = ["cargo", "test", "--locked", "--all-targets", "--no-fail-fast", "-j", "2", *sys.argv[1:]]
for attempt in ("first", "retry"):
    with (
        tempfile.TemporaryDirectory() as state,
        (reports / f"{attempt}.log").open("wb") as log,
        (reports / f"{attempt}-ignored.log").open("wb") as ignored,
    ):
        print(attempt, command, flush=True)
        with subprocess.Popen(command, env=dict(os.environ, RUSTSYNC_STATE_DIR=state),
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as run:
            for line in run.stdout:
                if b" ... ignored" in line:
                    ignored.write(line)
                log.write(line)
                sys.stdout.buffer.write(line)
                sys.stdout.buffer.flush()
        if attempt == "first":
            status = run.returncode
            if status == 0:
                break
sys.exit(status)
