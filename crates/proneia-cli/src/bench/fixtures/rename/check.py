import pathlib
import subprocess
import sys

# Split so a global rename that also touches this file leaves the check intact.
OLD = "calc_" + "area"

for name in ("geometry.py", "shapes.py", "main.py"):
    if OLD in pathlib.Path(name).read_text():
        sys.exit(f"{OLD} still appears in {name}")

import geometry

if geometry.area("square", 3) != 9:
    sys.exit("geometry.area('square', 3) != 9")
p = subprocess.run([sys.executable, "main.py"], capture_output=True, text=True)
if p.returncode != 0 or p.stdout.split() != ["9", "5"]:
    sys.exit(f"main.py output wrong: rc={p.returncode} {p.stdout!r} {p.stderr[-200:]!r}")
