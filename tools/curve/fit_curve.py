"""Fit, per HUD curve value, the screen-space homography that maps the flat HUD (curve 0) onto the curved one.

Small textured patches of the flat stratagem panel are found again in each curved frame by normalised
cross-correlation; a homography is fitted to the matches by least squares with outliers trimmed.
Usage: python -I fit_curve.py <capture dir>
"""
import glob
import json
import os
import sys

import numpy as np
from PIL import Image

PANEL = (30, 60, 560, 700)  # x0, y0, x1, y1 of the stratagem panel at 2560x1440, scale 1
PATCH = 28
STEP = 20
SEARCH = 90
MIN_STD = 18.0
MIN_NCC = 0.90


def gray(path):
    return np.asarray(Image.open(path).convert("L"), dtype=np.float32)


def ncc_search(img, patch, cx, cy, r):
    ph, pw = patch.shape
    p = patch - patch.mean()
    pn = np.sqrt((p * p).sum())
    x0, y0 = max(cx - r, 0), max(cy - r, 0)
    x1, y1 = min(cx + r, img.shape[1] - pw), min(cy + r, img.shape[0] - ph)
    win = img[y0:y1 + ph, x0:x1 + pw]
    # sliding windows via stride tricks
    sw = np.lib.stride_tricks.sliding_window_view(win, (ph, pw))
    m = sw.mean(axis=(2, 3), keepdims=True)
    d = sw - m
    num = (d * p).sum(axis=(2, 3))
    den = np.sqrt((d * d).sum(axis=(2, 3))) * pn
    score = num / np.maximum(den, 1e-6)
    j, i = np.unravel_index(np.argmax(score), score.shape)
    best = score[j, i]
    score[max(j - 3, 0):j + 4, max(i - 3, 0):i + 4] = -1
    second = score.max()
    return x0 + i, y0 + j, best, second


def normalizer(pts):
    c = pts.mean(axis=0)
    k = np.sqrt(2) / max(np.linalg.norm(pts - c, axis=1).mean(), 1e-9)
    return np.array([[k, 0, -k * c[0]], [0, k, -k * c[1]], [0, 0, 1]])


def homography(src, dst):
    ts, td = normalizer(src), normalizer(dst)
    h = dlt(apply(ts, src), apply(td, dst))
    h = np.linalg.inv(td) @ h @ ts
    return h / h[2, 2]


def dlt(src, dst):
    a = []
    for (x, y), (u, v) in zip(src, dst):
        a.append([-x, -y, -1, 0, 0, 0, u * x, u * y, u])
        a.append([0, 0, 0, -x, -y, -1, v * x, v * y, v])
    _, _, vt = np.linalg.svd(np.asarray(a, dtype=np.float64))
    return vt[-1].reshape(3, 3)


def apply(h, pts):
    p = np.c_[pts, np.ones(len(pts))] @ h.T
    return p[:, :2] / p[:, 2:3]


def fit(src, dst):
    keep = np.ones(len(src), bool)
    for _ in range(6):
        h = homography(src[keep], dst[keep])
        err = np.linalg.norm(apply(h, src) - dst, axis=1)
        cut = max(np.percentile(err[keep], 90) * 2.0, 1.0)
        keep = err < cut
    err = np.linalg.norm(apply(h, src) - dst, axis=1)[keep]
    return h, keep.sum(), float(np.sqrt((err ** 2).mean())), float(err.max())


def main(d):
    out = {}
    for scale in ("0.75", "1.00", "1.25"):
        fit_scale(d, scale, out)
    with open(os.path.join(d, "homographies.json"), "w") as f:
        json.dump(out, f, indent=1)


def fit_scale(d, scale, out):
    flat_path = sorted(glob.glob(os.path.join(d, f"c0.00_s{scale}_*.png")))[0]
    flat = gray(flat_path)
    k = float(scale)
    x0, y0, x1, y1 = (int(v * k) for v in PANEL)
    pts = []
    for y in range(y0, y1 - PATCH, STEP):
        for x in range(x0, x1 - PATCH, STEP):
            p = flat[y:y + PATCH, x:x + PATCH]
            if p.std() >= MIN_STD:
                pts.append((x, y))
    print(f"flat {os.path.basename(flat_path)}: {len(pts)} textured patches", flush=True)
    for path in sorted(glob.glob(os.path.join(d, f"c*_s{scale}_*.png"))):
        curve = os.path.basename(path)[1:5]
        img = gray(path)
        src, dst = [], []
        for x, y in pts:
            patch = flat[y:y + PATCH, x:x + PATCH]
            u, v, best, second = ncc_search(img, patch, x, y, SEARCH)
            if best >= MIN_NCC and best - second >= 0.03:
                src.append((x + PATCH / 2, y + PATCH / 2))
                dst.append((u + PATCH / 2, v + PATCH / 2))
        src, dst = np.asarray(src), np.asarray(dst)
        if len(src) < 8:
            print(f"scale {scale} curve {curve}: only {len(src)} matches", flush=True)
            continue
        h, n, rms, worst = fit(src, dst)
        corners = apply(h, np.array([[70.0, 108.0], [70.0, 108.0 + 70 * 6], [520.0, 108.0]]))
        print(f"scale {scale} curve {curve}: {len(src)} matches, {n} kept, rms {rms:.2f} px, worst {worst:.2f} px; "
              f"reinforce -> ({corners[0][0]:.1f}, {corners[0][1]:.1f}), row 7 -> ({corners[1][0]:.1f}, {corners[1][1]:.1f}), "
              f"right -> ({corners[2][0]:.1f}, {corners[2][1]:.1f})", flush=True)
        out[f"{scale}/{curve}"] = {"h": h.tolist(), "src": src.tolist(), "dst": dst.tolist()}


if __name__ == "__main__":
    main(sys.argv[1])
