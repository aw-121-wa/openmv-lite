"""Ephemeral MaixCam session. Launched from memory by Lite over SSH."""
import base64
import importlib.util
import json
import os
import signal
import subprocess
import sys
import threading

# The user program has a private process group. No other camera process is stopped.
child = None
output_lock = threading.Lock()
folder = os.path.expanduser("~/openmv-lite")
runner = """
import base64, os, sys, time
last_preview = 0.0
def lite_preview(img):
    global last_preview
    now = time.monotonic()
    if now - last_preview < 0.08:
        return
    last_preview = now
    jpeg = img.to_jpeg(quality=83).to_bytes()
    print("\\n@lite:image " + base64.b64encode(jpeg).decode("ascii"), flush=True)
code = sys.stdin.buffer.read()
exec(compile(code, "<Lite editor>", "exec"), {"__name__":"__main__", "lite_preview":lite_preview})
"""

def stop():
    global child
    if child and child.poll() is None:
        try:
            os.killpg(child.pid, signal.SIGINT)
            try:
                child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait()
        except ProcessLookupError:
            pass
    child = None

import glob
import time

desktop = None

def processes():
    for path in glob.glob('/proc/[0-9]*'):
        try:
            with open(path + '/comm') as f:
                yield path, f.read().strip()
        except OSError:
            continue

def owners():
    busy = []
    for path, name in processes():
        for fd in glob.glob(path + '/fd/*'):
            try:
                if os.readlink(fd) == '/dev/cvi-vi':
                    busy.append((path, name))
                    break
            except OSError:
                pass
    return busy

def pause_desktop():
    global desktop
    busy = owners()
    if not busy:
        return
    if len(busy) != 1 or busy[0][1] != 'launcher':
        raise RuntimeError('Camera busy: ' + str(busy))
    daemon, = [p for p, n in processes() if n == 'launcher_daemon']
    launcher = busy[0][0]
    with open(daemon + '/cmdline', 'rb') as f:
        args = f.read().rstrip(b'\0').split(b'\0')
    with open(daemon + '/environ', 'rb') as f:
        env = dict(v.split(b'=', 1) for v in f.read().split(b'\0') if b'=' in v)
    cwd = os.readlink(daemon + '/cwd')
    binary = os.readlink(daemon + '/exe')
    if (binary != '/maixapp/apps/launcher/launcher_daemon' or
            os.readlink(launcher + '/exe') != '/maixapp/apps/launcher/launcher' or
            not os.path.isfile(binary) or not os.path.isdir(cwd)):
        raise RuntimeError('Cannot restore launcher')
    desktop = binary, args, cwd, env
    os.kill(int(daemon.split('/')[-1]), signal.SIGTERM)
    for _ in range(30):
        if not os.path.exists(daemon):
            break
        time.sleep(0.1)
    if not os.path.exists(daemon) and (launcher, 'launcher') in owners():
        os.kill(int(launcher.split('/')[-1]), signal.SIGTERM)
    for _ in range(40):
        if not owners():
            time.sleep(0.6)
            return
        time.sleep(0.1)
    raise RuntimeError('Launcher still busy')

def restore():
    global desktop
    if desktop is None:
        return
    binary, args, cwd, env = desktop
    if not any(n == 'launcher_daemon' for _, n in processes()):
        subprocess.Popen(args, executable=binary, cwd=cwd, env=env, start_new_session=True,
                         stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(50):
        current = list(processes())
        names = {n for _, n in current}
        if {'launcher_daemon','launcher'} <= names:
            desktop = None
            event({'desktop_restored': True})
            return
        for daemon, name in current:
            if name != 'launcher_daemon':
                continue
            for path, _ in current:
                try:
                    with open(path + '/stat') as f:
                        parent = f.read().split()[3]
                    if parent == daemon.rsplit('/', 1)[1]:
                        with open(path + '/cmdline', 'rb') as f:
                            if b'auto_start' in f.read().split(b'\0'):
                                desktop = None
                                event({'auto_start': True})
                                return
                except OSError:
                    pass
        time.sleep(0.1)
    event({'error': 'Check desktop on device'})

def script_path(name):
    if not isinstance(name, str) or os.path.basename(name) != name or not name.endswith(".py"):
        raise ValueError("Expected a .py filename")
    return os.path.join(folder, name)

def event(data):
    with output_lock:
        print("@lite:event " + json.dumps(data), flush=True)

def forward(pipe):
    # Serialize long JPEG records with control replies even under backpressure.
    with pipe:
        while True:
            line = pipe.readline(4 * 1024 * 1024)
            if not line:
                return
            if line.startswith(b"@lite:event "):
                line = b"log: " + line
            with output_lock:
                sys.stdout.buffer.write(line.rstrip(b"\r\n") + b"\n")
                sys.stdout.buffer.flush()

def shutdown(signum, frame):
    raise SystemExit(0)

signal.signal(signal.SIGHUP, shutdown)
signal.signal(signal.SIGTERM, shutdown)

if importlib.util.find_spec("maix") is None:
    sys.exit("MaixPy not available in python3")
event({"ready": True, "python": sys.version.split()[0]})
try:
    for line in sys.stdin:
        try:
            req = json.loads(line)
            action = req["action"]
            if action == "run":
                data = req["script"].encode("utf-8")
                stop()
                if req.get("pause_desktop"):
                    pause_desktop()
                if b"camera" in data and owners():
                    raise RuntimeError("Camera busy: " + str(owners()))
                child = subprocess.Popen([sys.executable, "-u", "-c", runner],
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT, start_new_session=True)
                event({"started": True})
                threading.Thread(target=forward, args=(child.stdout,), daemon=True).start()
                child.stdin.write(data)
                child.stdin.close()
                event({"running": True})
            elif action == "stop":
                stop()
                restore()
                event({"running": False})
            elif action == "status":
                running = child is not None and child.poll() is None
                if not running:
                    restore()
                event({"running": running})
            elif action == "list":
                names = os.listdir(folder) if os.path.isdir(folder) else []
                event({"files": sorted(n for n in names if n.endswith(".py"))[:256]})
            elif action == "save":
                path = script_path(req["name"])
                os.makedirs(folder, exist_ok=True)
                with open(path, "x", encoding="utf-8") as f:
                    f.write(req["script"])
                event({"saved": req["name"]})
            elif action == "load":
                path = script_path(req["name"])
                if os.path.islink(path) or os.path.getsize(path) > 262144:
                    raise ValueError("Invalid script file")
                with open(path, encoding="utf-8") as f:
                    event({"loaded": req["name"], "script": f.read(262144)})
        except Exception as exc:
            if child is None:
                restore()
            event({"error": str(exc)})
finally:
    stop()
    restore()
