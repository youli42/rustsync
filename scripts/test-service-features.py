"""Exercise optional service registration and protocol access on Windows and Linux."""
import subprocess
import tempfile
import os

for feature in ("webdav", "sftp", "media-library", None):
    print(f"Enabled feature: {feature or 'none'}", flush=True)
    flags = ["--features", feature] if feature else []
    with tempfile.TemporaryDirectory() as state:
        subprocess.run(
            [
                "cargo", "test", "--locked", "-p", "rustsync", "-j", "2",
                "--no-default-features", *flags, "--lib", "--test", "webdav",
                "--test", "sftp", "--", "services::tests::", "sftp",
                "service_registry_dispatch_stop_and_restore",
                "openssh_enforces_directory_access_and_opt_in_writes",
            ],
            env={**os.environ, "RUSTSYNC_STATE_DIR": state},
            check=True,
        )
