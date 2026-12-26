#!/usr/bin/env python3
"""
playdesk-hub macOS / iOS Worker (reverse-connecting client)

Zero external dependencies (Python 3 stdlib only):
- Connects outward to playdesk-hub with Bearer token auth (no open ports needed on the Mac)
- Reports live telemetry: CPU load, RAM, disk, battery, Xcode, Rust, iOS Simulators, codesign certs
- Enforces a strict task allowlist: mac-check, macos, ios-sim, ios-ipa
- Executes repository build scripts (scripts/macos.sh, scripts/ios-sim.sh, scripts/ios-ipa.sh)
  and uploads artifacts/screenshots from $PLAYDESK_OUT_DIR back to the hub.
"""

import argparse
import json
import os
import platform
import re
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

WORK_ROOT = Path.home() / ".local" / "share" / "playdesk-mac-worker"
CONF_ENV = Path.home() / ".config" / "playdesk-mac-worker" / "env"
ALLOWED_TARGETS = ["mac-check", "macos", "ios-sim", "ios-ipa"]


def load_user_env() -> dict:
    env = os.environ.copy()
    extra_paths = [
        str(Path.home() / ".cargo" / "bin"),
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/sbin",
    ]
    env["PATH"] = ":".join(extra_paths + [env.get("PATH", "")])
    if CONF_ENV.exists():
        for raw in CONF_ENV.read_text(encoding="utf-8", errors="ignore").splitlines():
            line = raw.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            k, v = line.split("=", 1)
            env[k.strip()] = v.strip().strip('"').strip("'")
    return env


def run_cmd_capture(cmd, timeout=10, env=None):
    try:
        r = subprocess.run(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=timeout,
            env=env,
        )
        return r.returncode, r.stdout.strip()
    except Exception as e:
        return -1, str(e)


def collect_telemetry(env=None) -> dict:
    t = {
        "os_version": f"macOS {platform.mac_ver()[0] or platform.release()}",
        "chip": platform.machine(),
        "simulators": [],
        "signing_identities": [],
    }

    rc, brand = run_cmd_capture(["sysctl", "-n", "machdep.cpu.brand_string"], env=env)
    if rc == 0 and brand:
        t["chip"] = brand

    rc, mem_total = run_cmd_capture(["sysctl", "-n", "hw.memsize"], env=env)
    if rc == 0 and mem_total.isdigit():
        t["mem_total_gb"] = round(int(mem_total) / (1024**3), 1)
    rc, vm = run_cmd_capture(["vm_stat"], env=env)
    if rc == 0 and vm:
        m_ps = re.search(r"page size of (\d+) bytes", vm)
        page_size = int(m_ps.group(1)) if m_ps else 16384
        used_pages = 0
        for key in ("Pages active", "Pages wired down", "Pages occupied by compressor"):
            m = re.search(rf"{key}:\s+(\d+)", vm)
            if m:
                used_pages += int(m.group(1))
        if used_pages > 0:
            t["mem_used_gb"] = round((used_pages * page_size) / (1024**3), 1)

    try:
        du = shutil.disk_usage(str(Path.home()))
        t["disk_free_gb"] = round(du.free / (1024**3), 1)
    except Exception:
        pass

    try:
        la = os.getloadavg()[0]
        ncpu = os.cpu_count() or 1
        t["cpu_pct"] = round(min(100.0, (la / ncpu) * 100.0), 1)
    except Exception:
        pass

    _, batt = run_cmd_capture(["pmset", "-g", "batt"], env=env)
    m_b = re.search(r"(\d+)%;\s*([^;]+);", batt)
    if m_b:
        t["battery_pct"] = float(m_b.group(1))
        st = m_b.group(2).lower()
        t["battery_charging"] = ("charging" in st or "charged" in st or "ac attached" in batt.lower()) and (
            "discharging" not in st
        )

    rc, xc = run_cmd_capture(["xcodebuild", "-version"], env=env)
    if rc == 0 and xc:
        t["xcode_version"] = xc.splitlines()[0]
    else:
        rc2, _ = run_cmd_capture(["xcode-select", "-p"], env=env)
        t["xcode_version"] = "Command Line Tools only (install full Xcode for iOS)" if rc2 == 0 else "Not installed"

    rc, rv = run_cmd_capture(["rustc", "--version"], timeout=5, env=env)
    if rc == 0 and rv:
        t["rust_version"] = rv

    rc, sim_json = run_cmd_capture(["xcrun", "simctl", "list", "devices", "available", "-j"], timeout=8, env=env)
    if rc == 0 and sim_json:
        try:
            data = json.loads(sim_json)
            sims = []
            for runtime, devs in data.get("devices", {}).items():
                if "iOS" not in runtime:
                    continue
                rt_short = runtime.split(".")[-1].replace("iOS-", "iOS ").replace("-", ".")
                for d in devs:
                    if d.get("isAvailable"):
                        state = " [Booted]" if d.get("state") == "Booted" else ""
                        sims.append(f"{d.get('name')} ({rt_short}){state}")
            t["simulators"] = sims[:12]
        except Exception:
            pass

    rc, ids = run_cmd_capture(["security", "find-identity", "-v", "-p", "codesigning"], timeout=6, env=env)
    if rc == 0 and ids:
        certs = []
        for line in ids.splitlines():
            m = re.search(r'"([^"]+)"', line)
            if m:
                certs.append(m.group(1))
        t["signing_identities"] = certs[:8]

    return t


class HubClient:
    def __init__(self, base_url: str, token: str):
        self.base_url = base_url.rstrip("/")
        self.token = token

    def _req(self, method: str, path: str, body=None, content_type="application/json", timeout=30):
        url = self.base_url + path
        data = None
        headers = {"Authorization": f"Bearer {self.token}"}
        if body is not None:
            if isinstance(body, (dict, list)):
                data = json.dumps(body).encode("utf-8")
            elif isinstance(body, bytes):
                data = body
            else:
                data = str(body).encode("utf-8")
            headers["Content-Type"] = content_type
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, resp.read()

    def heartbeat(self, payload: dict):
        self._req("POST", "/api/worker/heartbeat", payload, timeout=10)

    def poll(self, worker_id: str):
        q = urllib.parse.urlencode({"worker_id": worker_id})
        _, raw = self._req("GET", f"/api/worker/poll?{q}", timeout=30)
        return json.loads(raw.decode("utf-8")).get("job")

    def log(self, job_id: str, lines, summary=None):
        if isinstance(lines, str):
            lines = [lines]
        payload = {"lines": lines}
        if summary is not None:
            payload["summary"] = summary
        _, raw = self._req("POST", f"/api/worker/jobs/{job_id}/log", payload, timeout=15)
        try:
            return json.loads(raw.decode("utf-8")).get("cancelled", False)
        except Exception:
            return False

    def complete(self, job_id: str, exit_code: int, summary: str):
        self._req("POST", f"/api/worker/jobs/{job_id}/complete", {"exit_code": exit_code, "summary": summary}, timeout=15)

    def upload(self, job_id: str, file_path: Path, name: str, kind="artifact", label=None):
        params = {"name": name, "kind": kind}
        if label:
            params["label"] = label
        q = urllib.parse.urlencode(params)
        data = file_path.read_bytes()
        _, raw = self._req(
            "POST",
            f"/api/worker/jobs/{job_id}/artifact?{q}",
            body=data,
            content_type="application/octet-stream",
            timeout=180,
        )
        return json.loads(raw.decode("utf-8"))

    def download_source(self, dest_dir: Path, log_fn):
        log_fn("Downloading latest repository snapshot from hub...")
        _, raw = self._req("GET", "/api/source/repo.tar.gz", timeout=120)
        tgz = dest_dir / "source.tar.gz"
        tgz.write_bytes(raw)
        src_dir = dest_dir / "src"
        src_dir.mkdir(parents=True, exist_ok=True)
        with tarfile.open(tgz, "r:gz") as tf:
            # Files count as changed now. With the hub's times, cargo can take an edited file for an old
            # one (edited during the last build, or the clocks differ) and hand back the previous program
            members = tf.getmembers()
            for m in members:
                m.mtime = time.time()
            tf.extractall(src_dir, members)
        tgz.unlink(missing_ok=True)
        log_fn(f"Source snapshot extracted ({len(raw) / 1024:.0f} KB)")
        return src_dir


def stream_process(cmd, cwd, env, hub: HubClient, job_id: str):
    hub.log(job_id, f"$ {' '.join(cmd)}")
    proc = subprocess.Popen(
        cmd,
        cwd=str(cwd) if cwd else None,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        bufsize=1,
        errors="replace",
    )
    buf = []
    last_flush = time.time()
    cancelled = False
    try:
        assert proc.stdout is not None
        for line in proc.stdout:
            buf.append(line.rstrip("\r\n"))
            now = time.time()
            if len(buf) >= 20 or (now - last_flush) >= 0.8:
                cancelled = hub.log(job_id, buf)
                buf = []
                last_flush = now
                if cancelled:
                    proc.terminate()
                    break
        if buf:
            hub.log(job_id, buf)
        rc = proc.wait()
        return rc, cancelled
    except Exception as e:
        proc.kill()
        hub.log(job_id, f"[worker error] {e}")
        return 1, cancelled


def upload_out_dir(out_dir: Path, hub: HubClient, job_id: str, label_prefix: str) -> int:
    uploaded = 0
    for p in sorted(out_dir.iterdir()):
        if not p.is_file():
            continue
        if p.suffix.lower() == ".png":
            hub.upload(job_id, p, p.name, kind="screenshot", label=f"{label_prefix} {p.stem}")
            hub.log(job_id, f"Uploaded screenshot: {p.name}")
        else:
            res = hub.upload(job_id, p, p.name, kind="artifact")
            hub.log(job_id, f"Uploaded artifact: {res.get('name')} ({res.get('size')} bytes)")
        uploaded += 1
    return uploaded


def handle_mac_check(hub: HubClient, job_id: str, env):
    t = collect_telemetry(env)
    lines = [
        "=== macOS Worker Health Check ===",
        f"Host: {socket.gethostname()} ({platform.machine()})",
        f"OS: {t.get('os_version')} / Chip: {t.get('chip')}",
        f"Memory: {t.get('mem_used_gb', '?')} / {t.get('mem_total_gb', '?')} GB, Disk free: {t.get('disk_free_gb', '?')} GB",
        f"Battery: {t.get('battery_pct', '?')}% ({'Charging' if t.get('battery_charging') else 'On battery'})",
        f"Xcode: {t.get('xcode_version')}",
        f"Rust: {t.get('rust_version', 'Not installed')}",
        f"iOS Simulators ({len(t.get('simulators', []))}): {', '.join(t.get('simulators', [])[:5]) or 'None'}",
        f"Signing certs ({len(t.get('signing_identities', []))}): {', '.join(t.get('signing_identities', [])) or 'None (ad-hoc only)'}",
    ]
    hub.log(job_id, lines, summary="Checking macOS environment...")
    if shutil.which("rustup", path=env["PATH"]):
        stream_process(["rustup", "target", "list", "--installed"], None, env, hub, job_id)
    return 0, f"Healthy ({t.get('xcode_version')})"


def handle_script_target(hub: HubClient, job_id: str, env, target: str):
    if not shutil.which("cargo", path=env["PATH"]):
        hub.log(job_id, "Error: Rust (cargo) is not installed on this Mac.")
        return 1, "Missing Rust toolchain"

    if target.startswith("ios"):
        rc_xc, _ = run_cmd_capture(["xcodebuild", "-version"], env=env)
        if rc_xc != 0:
            hub.log(job_id, "Error: full Xcode is required for iOS builds (sudo xcode-select -s /Applications/Xcode.app/Contents/Developer).")
            return 1, "Full Xcode not configured"

    script_map = {
        "macos": env.get("PLAYDESK_MACOS_SCRIPT", "scripts/macos.sh"),
        "ios-sim": env.get("PLAYDESK_IOS_SIM_SCRIPT", "scripts/ios-sim.sh"),
        "ios-ipa": env.get("PLAYDESK_IOS_IPA_SCRIPT", "scripts/ios-ipa.sh"),
    }
    rel_script = script_map[target]

    with tempfile.TemporaryDirectory(prefix=f"playdesk-{target}-") as td:
        tmp = Path(td)
        src = hub.download_source(tmp, lambda m: hub.log(job_id, m, summary="Downloading source..."))
        out_dir = tmp / "out"
        out_dir.mkdir(parents=True, exist_ok=True)

        cache_target = WORK_ROOT / ("target-ios" if target.startswith("ios") else "target-macos")
        cache_target.mkdir(parents=True, exist_ok=True)
        env["CARGO_TARGET_DIR"] = str(cache_target)
        env["PLAYDESK_OUT_DIR"] = str(out_dir)
        env["IOS_OUT_DIR"] = str(out_dir)

        script_path = src / rel_script
        if script_path.exists():
            hub.log(job_id, f"Running repository script: {rel_script}", summary=f"Building {target}...")
            rc, cancelled = stream_process(["bash", str(script_path)], src, env, hub, job_id)
            if cancelled:
                return 130, "Cancelled"
            if rc != 0:
                return rc, f"{target} failed (exit {rc})"
            uploaded = upload_out_dir(out_dir, hub, job_id, target)
            return 0, f"{target} succeeded ({uploaded} file(s) uploaded)"

        if target != "macos":
            hub.log(job_id, f"Build script not found in repository: {rel_script}")
            return 1, f"Missing {rel_script}"

        # Default fallback for `macos` when no scripts/macos.sh exists: cargo build --release
        hub.log(job_id, f"No {rel_script} found; running default 'cargo build --release'...", summary="Building macOS release...")
        rc, cancelled = stream_process(["cargo", "build", "--release"], src, env, hub, job_id)
        if cancelled:
            return 130, "Cancelled"
        if rc != 0:
            return rc, f"cargo build failed (exit {rc})"

        rel_dir = cache_target / "release"
        bins = [p for p in rel_dir.iterdir() if p.is_file() and os.access(p, os.X_OK) and not p.suffix]
        if not bins:
            return 1, "No release binary found"
        bin_path = sorted(bins, key=lambda p: p.stat().st_mtime, reverse=True)[0]
        app_name = env.get("PLAYDESK_APP_NAME", bin_path.name)
        bundle_id = env.get("PLAYDESK_BUNDLE_ID", f"io.github.playdesk.{bin_path.name}")

        dmg_stage = tmp / "dmg-stage"
        dmg_stage.mkdir(parents=True, exist_ok=True)
        app_dir = dmg_stage / f"{app_name}.app"
        (app_dir / "Contents" / "MacOS").mkdir(parents=True, exist_ok=True)
        (app_dir / "Contents" / "Resources").mkdir(parents=True, exist_ok=True)
        shutil.copy2(bin_path, app_dir / "Contents" / "MacOS" / app_name)
        os.chmod(app_dir / "Contents" / "MacOS" / app_name, 0o755)
        plist = f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>{app_name}</string>
  <key>CFBundleDisplayName</key><string>{app_name}</string>
  <key>CFBundleIdentifier</key><string>{bundle_id}</string>
  <key>CFBundleVersion</key><string>0.1.0</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleExecutable</key><string>{app_name}</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
"""
        (app_dir / "Contents" / "Info.plist").write_text(plist, encoding="utf-8")
        sign_id = env.get("MACOS_SIGN_IDENTITY", "-")
        stream_process(["codesign", "--force", "--deep", "--sign", sign_id, str(app_dir)], tmp, env, hub, job_id)
        os.symlink("/Applications", dmg_stage / "Applications")

        dmg_path = out_dir / f"{app_name}-macOS-{platform.machine()}.dmg"
        rc, _ = stream_process(
            ["hdiutil", "create", "-volname", app_name, "-srcfolder", str(dmg_stage), "-ov", "-format", "UDZO", str(dmg_path)],
            tmp,
            env,
            hub,
            job_id,
        )
        if rc != 0 or not dmg_path.exists():
            return rc or 1, "hdiutil DMG creation failed"

        uploaded = upload_out_dir(out_dir, hub, job_id, "macOS")
        return 0, f"macOS DMG built ({uploaded} file(s) uploaded)"


def main():
    ap = argparse.ArgumentParser(description="playdesk-hub macOS / iOS Worker")
    ap.add_argument("--hub", required=True, help="playdesk-hub URL, e.g. http://192.168.1.100:8080")
    ap.add_argument("--token", required=True, help="Bearer token from playdesk-hub")
    ap.add_argument("--name", default="Mac Worker", help="Display name on the dashboard")
    ap.add_argument("--id", default=f"mac-{socket.gethostname().split('.')[0].lower()}", help="Unique Worker ID")
    args = ap.parse_args()

    WORK_ROOT.mkdir(parents=True, exist_ok=True)
    hub = HubClient(args.hub, args.token)

    state = {"status": "idle", "current_job": None}
    state_lock = threading.Lock()
    cached_telemetry = {"data": collect_telemetry(load_user_env()), "at": time.time()}

    def heartbeat_loop():
        while True:
            try:
                if time.time() - cached_telemetry["at"] > 30:
                    cached_telemetry["data"] = collect_telemetry(load_user_env())
                    cached_telemetry["at"] = time.time()
                with state_lock:
                    st = state["status"]
                    cj = state["current_job"]
                hub.heartbeat(
                    {
                        "id": args.id,
                        "name": args.name,
                        "os": "macos",
                        "arch": platform.machine(),
                        "hostname": socket.gethostname(),
                        "capabilities": ALLOWED_TARGETS,
                        "status": st,
                        "current_job": cj,
                        "telemetry": cached_telemetry["data"],
                    }
                )
            except Exception as e:
                print(f"[heartbeat] {e}", file=sys.stderr, flush=True)
            time.sleep(5)

    threading.Thread(target=heartbeat_loop, daemon=True).start()
    print(f"[playdesk-mac-worker] Connected to {args.hub} as {args.name} ({args.id})", flush=True)

    while True:
        try:
            job = hub.poll(args.id)
            if not job:
                continue
            job_id = job["id"]
            target = job["target"]
            print(f"[job] Claimed {job_id} ({target})", flush=True)
            with state_lock:
                state["status"] = "busy"
                state["current_job"] = job_id

            env = load_user_env()
            try:
                if target not in ALLOWED_TARGETS:
                    rc, summary = 1, f"Target not in allowlist: {target}"
                elif target == "mac-check":
                    rc, summary = handle_mac_check(hub, job_id, env)
                else:
                    rc, summary = handle_script_target(hub, job_id, env, target)
            except Exception as e:
                hub.log(job_id, f"[worker exception] {e}")
                rc, summary = 1, f"Worker exception: {e}"

            try:
                hub.complete(job_id, rc, summary)
            except Exception as e:
                print(f"[complete] {e}", file=sys.stderr, flush=True)

            with state_lock:
                state["status"] = "idle"
                state["current_job"] = None
            cached_telemetry["at"] = 0
        except urllib.error.HTTPError as e:
            print(f"[poll http {e.code}] {e.reason}", file=sys.stderr, flush=True)
            time.sleep(5)
        except Exception as e:
            print(f"[poll] {e}", file=sys.stderr, flush=True)
            time.sleep(4)


if __name__ == "__main__":
    main()
