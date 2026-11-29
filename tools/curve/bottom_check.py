"""Match the bottom-left HUD (weapon panel) between each flat and curved capture and score the fitted warp there,
far below the stratagem panel it was fitted on. Usage: python -I bottom_check.py <capture dir>"""
import glob, os, sys
import numpy as np
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from fit_curve import PATCH, MIN_STD, MIN_NCC, gray, ncc_search
from gen_curve_table import final
import json

REGION = (40, 1150, 660, 1420)
def main(d):
    m = json.load(open(os.path.join(d, "matches.json")))
    for scale in ("0.75", "1.00", "1.25"):
        files = sorted(glob.glob(os.path.join(d, f"c*_s{scale}_*.png")))
        flat = gray(files[0])
        x0, y0, x1, y1 = REGION
        pts = [(x, y) for y in range(y0, y1 - PATCH, 12) for x in range(x0, x1 - PATCH, 12) if flat[y:y + PATCH, x:x + PATCH].std() >= MIN_STD]
        for path in files[1:]:
            curve = os.path.basename(path)[1:5]
            if curve not in ("0.30", "0.60", "1.00"):
                continue
            v = m[f"{scale}/{curve}"]
            h, coef, _, _ = final(np.array(v["src"]), np.array(v["dst"]))
            from fit_curve import apply
            from models_curve import quad_terms
            img = gray(path)
            src, dst = [], []
            for x, y in pts:
                c = np.array([[x + PATCH / 2, y + PATCH / 2]])
                g = apply(h, c) + quad_terms(c) @ coef - PATCH / 2
                u, vv, best, second = ncc_search(img, flat[y:y + PATCH, x:x + PATCH], int(round(g[0][0])), int(round(g[0][1])), 40)
                if best >= MIN_NCC and best - second >= 0.03:
                    src.append(c[0]); dst.append((u + PATCH / 2, vv + PATCH / 2))
            src, dst = np.array(src), np.array(dst)
            if len(src) == 0:
                print(f"{scale}/{curve}: no bottom matches"); continue
            pred = apply(h, src) + quad_terms(src) @ coef
            err = np.linalg.norm(pred - dst, axis=1)
            med = np.median(pred - dst, axis=0)
            print(f"{scale}/{curve}: {len(src)} bottom matches, error median {np.median(err):.1f} px, p90 {np.percentile(err, 90):.1f} px, offset ({med[0]:.1f}, {med[1]:.1f})", flush=True)
main(sys.argv[1])
