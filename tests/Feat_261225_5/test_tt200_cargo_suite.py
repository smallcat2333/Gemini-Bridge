import json
import shutil
import subprocess
import sys
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
TARGET_ROOT = REPO_ROOT / "target" / "tt200"
TARGET_HARNESS = REPO_ROOT / "target" / "tt200-harness"
HARNESS_SANDBOX = TARGET_ROOT / "harness-sandbox" / "harness"


def run_cmd(label: str, args: list[str], cwd: Path = REPO_ROOT) -> tuple[int, str, float]:
    print(f"\n>>> [{label}] {' '.join(args)}", flush=True)
    t0 = time.time()
    creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
    proc = subprocess.run(
        args,
        cwd=str(cwd),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
        creationflags=creationflags,
    )
    elapsed = time.time() - t0
    print(f"<<< [{label}] exit={proc.returncode} ({elapsed:.2f}s)", flush=True)
    return proc.returncode, proc.stdout, elapsed


def count_compiler_warnings(json_output: str) -> list[str]:
    warnings = []
    for line in json_output.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            obj = json.loads(line)
        except Exception:
            continue
        if obj.get("reason") == "compiler-message":
            msg = obj.get("message") or {}
            if msg.get("level") == "warning":
                rendered = (msg.get("rendered") or msg.get("message") or "").strip()
                warnings.append(rendered)
    return warnings


def prepare_harness_sandbox() -> Path:
    """Copy harness/ into target/tt200/harness-sandbox/harness so Tauri build.rs
    never rewrites tracked harness/src-tauri/gen/schemas/*.json EOLs in worktree."""
    if HARNESS_SANDBOX.exists():
        shutil.rmtree(HARNESS_SANDBOX)
    HARNESS_SANDBOX.parent.mkdir(parents=True, exist_ok=True)
    shutil.copytree(REPO_ROOT / "harness", HARNESS_SANDBOX)
    return HARNESS_SANDBOX / "src-tauri" / "Cargo.toml"


def main() -> int:
    TARGET_ROOT.mkdir(parents=True, exist_ok=True)
    TARGET_HARNESS.mkdir(parents=True, exist_ok=True)
    failures = []

    rc_sha, out_sha, _ = run_cmd("git-head", ["git", "rev-parse", "HEAD"])
    print(f"HEAD_SHA={out_sha.strip()}", flush=True)

    # 1) Root crate cargo check --all-targets (zero warning)
    rc, out, dt = run_cmd(
        "root-check",
        [
            "cargo",
            "check",
            "--all-targets",
            "--message-format=json",
            "--target-dir",
            str(TARGET_ROOT),
        ],
    )
    root_warns = count_compiler_warnings(out)
    if rc != 0:
        print(out[-4000:])
        failures.append(f"root cargo check failed with exit {rc}")
    elif root_warns:
        for w in root_warns:
            print(w)
        failures.append(f"root cargo check emitted {len(root_warns)} warning(s)")
    else:
        print(f"[PASS] root cargo check --all-targets: 0 warnings ({dt:.2f}s)")

    # 2) Build root binary gemini-bridge.exe for black-box API/SSE & UI E2E tests
    rc, out, dt = run_cmd(
        "root-build-bin",
        [
            "cargo",
            "build",
            "--bin",
            "gemini-bridge",
            "--target-dir",
            str(TARGET_ROOT),
        ],
    )
    bin_path = TARGET_ROOT / "debug" / "gemini-bridge.exe"
    if rc != 0 or not bin_path.exists():
        print(out[-4000:])
        failures.append(f"root cargo build --bin gemini-bridge failed (rc={rc}, exists={bin_path.exists()})")
    else:
        print(f"[PASS] built isolated binary: {bin_path} ({dt:.2f}s)")

    # 3) Harness crate cargo check --all-targets in isolated sandbox (zero warning)
    sandbox_manifest = prepare_harness_sandbox()
    rc, out, dt = run_cmd(
        "harness-check",
        [
            "cargo",
            "check",
            "--manifest-path",
            str(sandbox_manifest),
            "--all-targets",
            "--message-format=json",
            "--target-dir",
            str(TARGET_HARNESS),
        ],
    )
    harness_warns = count_compiler_warnings(out)
    if rc != 0:
        print(out[-4000:])
        failures.append(f"harness cargo check failed with exit {rc}")
    elif harness_warns:
        for w in harness_warns:
            print(w)
        failures.append(f"harness cargo check emitted {len(harness_warns)} warning(s)")
    else:
        print(f"[PASS] harness cargo check --all-targets: 0 warnings ({dt:.2f}s)")

    # 4) Root crate cargo test (full unit + integration regression)
    rc, out, dt = run_cmd(
        "root-test",
        [
            "cargo",
            "test",
            "--target-dir",
            str(TARGET_ROOT),
        ],
    )
    for line in out.splitlines():
        if "test result:" in line or "Running " in line or "FAILED" in line:
            print("  ", line)
    if rc != 0:
        print(out[-4000:])
        failures.append(f"root cargo test failed with exit {rc}")
    else:
        print(f"[PASS] root cargo test passed ({dt:.2f}s)")

    # 5) Harness crate cargo test in isolated sandbox
    rc, out, dt = run_cmd(
        "harness-test",
        [
            "cargo",
            "test",
            "--manifest-path",
            str(sandbox_manifest),
            "--target-dir",
            str(TARGET_HARNESS),
        ],
    )
    for line in out.splitlines():
        if "test result:" in line or "Running " in line or "FAILED" in line:
            print("  ", line)
    if rc != 0:
        print(out[-4000:])
        failures.append(f"harness cargo test failed with exit {rc}")
    else:
        print(f"[PASS] harness cargo test passed ({dt:.2f}s)")

    # 6) Verify tracked gen/schemas/*.json in worktree remained 100% clean
    rc_git, out_git, _ = run_cmd(
        "verify-gen-clean",
        ["git", "status", "--porcelain", "--", "harness/src-tauri/gen"],
    )
    if rc_git != 0 or out_git.strip():
        failures.append(f"harness/src-tauri/gen became dirty: {out_git.strip()}")
    else:
        print("[PASS] worktree harness/src-tauri/gen/schemas/*.json remained untouched")

    if (TARGET_ROOT / "harness-sandbox").exists():
        shutil.rmtree(TARGET_ROOT / "harness-sandbox", ignore_errors=True)

    if failures:
        print("\n=== CARGO SUITE FAILURES ===")
        for f in failures:
            print(" -", f)
        return 1
    print("\nTT200_CARGO_SUITE_ALL_PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
