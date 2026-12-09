import sys

import stats

cases = [([3, 1, 2], 2), ([4, 1, 3, 2], 2.5), ([5], 5), ([1, 2], 1.5)]
for values, want in cases:
    try:
        got = stats.median(values)
    except Exception as e:
        sys.exit(f"median({values}) raised {e!r}")
    if got != want:
        sys.exit(f"median({values}) = {got}, expected {want}")
