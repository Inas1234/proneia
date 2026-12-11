import subprocess
import sys


def run(*args):
    p = subprocess.run([sys.executable, "greet.py", *args], capture_output=True, text=True)
    return p.returncode, p.stdout.strip()


code, out = run("Ada")
if (code, out) != (0, "Hello, Ada!"):
    sys.exit(f"plain greeting broke: {code} {out!r}")
code, out = run("Ada", "--shout")
if (code, out) != (0, "HELLO, ADA!"):
    sys.exit(f"--shout gave {code} {out!r}, expected 'HELLO, ADA!'")
