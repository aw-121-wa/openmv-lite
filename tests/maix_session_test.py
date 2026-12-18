"""Linux smoke test, no physical camera or SSH credentials required."""
import base64
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

source = Path(__file__).resolve().parents[1] / "src/maix_session.py"
program = base64.b64encode(source.read_bytes()).decode()
with tempfile.TemporaryDirectory() as temp:
    Path(temp, "maix.py").write_text("# dummy board")
    proc = subprocess.Popen([sys.executable, "-u", "-c",
        "import base64;exec(base64.b64decode('%s'))" % program],
        cwd=temp, env=dict(os.environ, HOME=temp), stdin=subprocess.PIPE,
        stdout=subprocess.PIPE, text=True)

    def send(action, **kw):
        print(json.dumps(dict(action=action, **kw)), file=proc.stdin, flush=True)

    def wait_for(prefix):
        for line in proc.stdout:
            if line.startswith(prefix):
                return line[len(prefix):].strip()
        raise AssertionError(prefix)

    def expect(key):
        while True:
            reply = json.loads(wait_for("@lite:event "))
            if key in reply:
                return reply[key]

    assert expect("ready")
    send("save", name="demo.py", script="print('测试')")
    assert expect("saved") == "demo.py"
    send("save", name="demo.py", script="no")
    assert expect("error")
    send("load", name="demo.py")
    assert "测试" in expect("script")
    send("load", name="../demo.py")
    assert expect("error")
    send("list")
    assert expect("files") == ["demo.py"]
    for action in ["stop", "eof"]:
        send("run", script="""
import os, time
class Mock:
    def to_jpeg(self, quality):
        return self
    def to_bytes(self):
        return b"preview" * 15000
print("pid", os.getpid())
lite_preview(Mock())
time.sleep(60)
""")
        pid = int(wait_for("pid "))
        assert base64.b64decode(wait_for("@lite:image ")) == b"preview" * 15000
        if action == "stop":
            send("stop")
            assert expect("running") is False
        else:
            proc.stdin.close()
            assert proc.wait(timeout=6) == 0
        assert not Path("/proc", str(pid)).exists()
    print("PASS: file roundtrip, logs, preview, explicit stop, disconnect cleanup")
