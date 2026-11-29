"""Fit the final warp (homography plus quadratic correction) for every scale and curve in matches.json and print
it as the Rust table of scanner/src/curve.rs. Usage: python -I gen_curve_table.py <capture dir>
"""
import json
import os
import sys

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from fit_curve import apply, fit
from models_curve import quad_terms

SCALES = ("0.75", "1.00", "1.25")
CURVES = [f"{c / 10:.2f}" for c in range(11)]


def final(src, dst):
    keep = np.ones(len(src), bool)
    for _ in range(4):
        h, _, _, _ = fit(src[keep], dst[keep])
        coef, *_ = np.linalg.lstsq(quad_terms(src[keep]), dst[keep] - apply(h, src[keep]), rcond=None)
        err = np.linalg.norm(apply(h, src) + quad_terms(src) @ coef - dst, axis=1)
        keep = err < max(3.0 * np.sqrt((err[keep] ** 2).mean()), 1.0)
    return h, coef, float(np.sqrt((err[keep] ** 2).mean())), int(keep.sum())


def main(d):
    m = json.load(open(os.path.join(d, "matches.json")))
    rows = []
    for s in SCALES:
        row = []
        for c in CURVES:
            if c == "0.00":
                h, coef = np.eye(3), np.zeros((6, 2))
            else:
                v = m[f"{s}/{c}"]
                h, coef, r, n = final(np.array(v["src"]), np.array(v["dst"]))
                print(f"// {s}/{c}: rms {r:.2f} px over {n} matches", file=sys.stderr)
            hs = ", ".join(f"{x:.9e}" for x in (h / h[2, 2]).ravel()[:8])
            qs = ", ".join(f"[{a:.6e}, {b:.6e}]" for a, b in coef)
            row.append(f"        Model {{ h: [{hs}], q: [{qs}] }},")
        rows.append("    [\n" + "\n".join(row) + "\n    ],")
    print("pub(crate) const TABLE: [[Model; 11]; 3] = [\n" + "\n".join(rows) + "\n];")


if __name__ == "__main__":
    main(sys.argv[1])
