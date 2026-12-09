import sys

import csvparse

cases = [
    ("a,b,c\n1,2,3\n", [["a", "b", "c"], ["1", "2", "3"]]),
    ('x,"hello, world",y\n', [["x", "hello, world", "y"]]),
    ('"she said ""hi""",2\n', [['she said "hi"', "2"]]),
    ("a,,c", [["a", "", "c"]]),
    ('"line1\nline2",z\r\nq,r\r\n', [["line1\nline2", "z"], ["q", "r"]]),
]
for text, want in cases:
    try:
        got = csvparse.parse_csv(text)
    except Exception as e:
        sys.exit(f"parse_csv({text!r}) raised {e!r}")
    if got != want:
        sys.exit(f"parse_csv({text!r}) = {got!r}, expected {want!r}")
