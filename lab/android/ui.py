#!/usr/bin/env python3
"""playdesk lab: text-first Android driver prototype (to be folded into playdesk's Android host).
  ui.py tree                    list on-screen elements (class, text or description, clickable, bounds)
  ui.py tap TEXT [--contains]   tap the element whose text or description matches
  ui.py tapclass CLASS N        tap the Nth element of a class (from 0)
  ui.py wait TEXT [SECONDS]     wait until the text appears
  ui.py scrolltap TEXT          scroll down until found, then tap
"""
import os, re, subprocess, sys, time
ADB = os.path.expanduser("~/android/sdk/platform-tools/adb")

def adb(*a):
    return subprocess.run([ADB, *a], capture_output=True, text=True).stdout

def nodes():
    for _ in range(3):
        adb("shell", "uiautomator", "dump", "/sdcard/ui.xml")
        x = adb("shell", "cat", "/sdcard/ui.xml")
        if "<node" in x:
            break
        time.sleep(0.5)
    out = []
    for m in re.finditer(r"<node ([^>]*?)/?>", x):
        a = dict(re.findall(r"([\w-]+)=\"([^\"]*)\"", m.group(1)))
        b = re.findall(r"\d+", a.get("bounds", ""))
        if len(b) != 4:
            continue
        x1, y1, x2, y2 = map(int, b)
        out.append({"cls": a.get("class", "").split(".")[-1], "text": a.get("text", ""), "desc": a.get("content-desc", ""),
                    "click": a.get("clickable") == "true", "rect": (x1, y1, x2, y2), "res": a.get("resource-id", "").split("/")[-1]})
    return out

def find(label, contains):
    for n in nodes():
        for v in (n["text"], n["desc"]):
            if v and (label in v if contains else v == label):
                return n
    return None

DY = next((int(a.split("=")[1]) for a in sys.argv if a.startswith("--dy=")), 0)

def tap(n):
    # --dy=N: correct apps that report accessibility bounds with a vertical offset
    x1, y1, x2, y2 = n["rect"]
    adb("shell", "input", "tap", str((x1 + x2) // 2), str((y1 + y2) // 2 + DY))

cmd = sys.argv[1] if len(sys.argv) > 1 else "tree"
contains = "--contains" in sys.argv
args = [a for a in sys.argv[2:] if not a.startswith("--")]
if cmd == "tree":
    for n in nodes():
        if n["text"] or n["desc"] or n["click"]:
            print(n["cls"], repr(n["text"] or n["desc"]), "click" if n["click"] else "", n["rect"], n["res"])
elif cmd == "tap":
    n = find(args[0], contains)
    if not n:
        sys.exit(f"not found: {args[0]}")
    tap(n); print("tapped", repr(n["text"] or n["desc"]), n["rect"])
elif cmd == "tapclass":
    # tap the Nth (from 0) element of this class, e.g. tapclass EditText 0
    ms = [n for n in nodes() if n["cls"] == args[0]]
    if len(ms) <= int(args[1]):
        sys.exit(f"no {args[0]} #{args[1]}")
    tap(ms[int(args[1])]); print("tapped", args[0], args[1])
elif cmd == "wait":
    end = time.time() + float(args[1] if len(args) > 1 else 15)
    while time.time() < end:
        if find(args[0], True):
            print("found", args[0]); sys.exit(0)
        time.sleep(0.7)
    sys.exit(f"timeout: {args[0]}")
elif cmd == "scrolltap":
    for _ in range(12):
        n = find(args[0], contains)
        if n:
            tap(n); print("tapped", repr(n["text"] or n["desc"])); sys.exit(0)
        adb("shell", "input", "swipe", "540", "1800", "540", "700", "300"); time.sleep(0.8)
    sys.exit(f"not found after scrolling: {args[0]}")
