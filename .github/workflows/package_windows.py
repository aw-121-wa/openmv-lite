"""Bundle each Windows workspace from the same tested executable."""
from pathlib import Path
from zipfile import ZipFile, ZIP_DEFLATED
import hashlib
import sys

dist = Path(sys.argv[1])
binary = dist / "visionlink-windows-x64.exe"
guide = Path("examples/TESTING_CN.md").read_text("utf-8")
for device in ("OpenMV", "K230", "MaixCam"):
    name = "VisionLink-" + device
    sections = [part for part in guide.split("\n## ")[1:]
                if part.startswith((device, "离线", "重点"))]
    assert len(sections) >= 3
    text = (f"VisionLink / {device} / Windows x64\n\n"
            f"解压到可写目录，双击 {name}.exe。保留文件名即可默认打开 {device} 页。\n\n"
            + "\n".join(sections))
    path = dist / (name + "-windows-x64.zip")
    with ZipFile(path, "w", ZIP_DEFLATED) as z:
        z.write(binary, name + ".exe")
        z.write("LICENSE")
        z.writestr("START_HERE.txt", text.replace(chr(96), "").replace("**", "").encode("utf-8-sig"))
        if device == "MaixCam":
            for script in ("maixcam_live.py", "maixcam_stream.py"):
                z.write(Path("examples") / script, script)
    with ZipFile(path) as z:
        assert z.testzip() is None and z.read(name + ".exe") == binary.read_bytes()

sums = [f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.name}\n"
        for p in sorted(dist.iterdir()) if p.is_file() and p.name != "SHA256SUMS.txt"]
(dist / "SHA256SUMS.txt").write_text("".join(sums), encoding="ascii")
