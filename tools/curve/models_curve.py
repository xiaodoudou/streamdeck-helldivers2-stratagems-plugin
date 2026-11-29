"""Compare warp models on the saved matches: the homography alone, and the homography plus a quadratic correction.
Each is fitted on the top 70% of the panel and scored on the bottom 30% too, to see how it extrapolates down.
Usage: python -I models_curve.py <capture dir>
"""
import json
import os
import sys

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from fit_curve import apply, fit, homography

H = 1440.0


def quad_terms(p):
    x, y = p[:, 0] / H, p[:, 1] / H
    return np.c_[np.ones_like(x), x, y, x * x, x * y, y * y]


def fit_quad(src, dst):
    h, _, _, _ = fit(src, dst)
    base = apply(h, src)
    a = quad_terms(src)
    coef, *_ = np.linalg.lstsq(a, dst - base, rcond=None)
    return h, coef


def apply_quad(model, src):
    h, coef = model
    return apply(h, src) + quad_terms(src) @ coef


def rms(a, b):
    e = np.linalg.norm(a - b, axis=1)
    return float(np.sqrt((e ** 2).mean())), float(e.max())


def main(d):
    m = json.load(open(os.path.join(d, "matches.json")))
    print("scale/curve   homography: all  | holdout  ||  +quadratic: all | holdout   (rms/worst px)")
    for key, v in m.items():
        src, dst = np.array(v["src"]), np.array(v["dst"])
        cut = np.percentile(src[:, 1], 70)
        top, low = src[:, 1] <= cut, src[:, 1] > cut
        h_all, _, _, _ = fit(src, dst)
        h_top, _, _, _ = fit(src[top], dst[top])
        q_all = fit_quad(src, dst)
        q_top = fit_quad(src[top], dst[top])
        r = [rms(apply(h_all, src), dst), rms(apply(h_top, src[low]), dst[low]),
             rms(apply_quad(q_all, src), dst), rms(apply_quad(q_top, src[low]), dst[low])]
        print(f"{key:12s}  " + "  ".join(f"{a:4.2f}/{b:4.1f}" for a, b in r))


if __name__ == "__main__":
    main(sys.argv[1])
