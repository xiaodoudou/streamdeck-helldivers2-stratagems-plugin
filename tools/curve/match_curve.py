"""Match textured patches of each scale's flat panel (curve 0) in every curved capture of that scale, and save
the correspondences (flat point -> curved point, screen pixels at 2560x1440) per scale and curve.

Curves are walked in order and each search is centred on where the previous curve's fit puts the patch, so the
search window stays small. Usage: python -I match_curve.py <capture dir>
"""
import glob
import json
import os
import sys

import numpy as np
from PIL import Image

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from fit_curve import PANEL, PATCH, MIN_STD, MIN_NCC, apply, fit, gray, ncc_search

STEP = 16
NEAR = 14  # search radius around the predicted spot


def main(d):
    out = {}
    for scale in ("0.75", "1.00", "1.25"):
        files = sorted(glob.glob(os.path.join(d, f"c*_s{scale}_*.png")))
        flat = gray(files[0])
        k = float(scale)
        x0, y0, x1, y1 = (int(v * k) for v in PANEL)
        pts = [(x, y) for y in range(y0, y1 - PATCH, STEP) for x in range(x0, x1 - PATCH, STEP)
               if flat[y:y + PATCH, x:x + PATCH].std() >= MIN_STD]
        h = np.eye(3)
        for path in files[1:]:
            curve = os.path.basename(path)[1:5]
            img = gray(path)
            src = np.array([(x + PATCH / 2, y + PATCH / 2) for x, y in pts])
            guess = apply(h, src) - PATCH / 2
            s, t = [], []
            for (x, y), (gx, gy) in zip(pts, guess):
                u, v, best, second = ncc_search(img, flat[y:y + PATCH, x:x + PATCH], int(round(gx)), int(round(gy)), NEAR)
                if best >= MIN_NCC and best - second >= 0.03:
                    s.append((x + PATCH / 2, y + PATCH / 2))
                    t.append((u + PATCH / 2, v + PATCH / 2))
            s, t = np.asarray(s), np.asarray(t)
            h, n, rms, worst = fit(s, t)
            print(f"scale {scale} curve {curve}: {len(s)} matches, {n} kept, homography rms {rms:.2f} px, worst {worst:.2f} px", flush=True)
            out[f"{scale}/{curve}"] = {"src": s.tolist(), "dst": t.tolist()}
    with open(os.path.join(d, "matches.json"), "w") as f:
        json.dump(out, f)


if __name__ == "__main__":
    main(sys.argv[1])
