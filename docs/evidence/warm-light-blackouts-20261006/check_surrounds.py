"""Check the reported lamp surrounds in rendered _DSC1190/1219 PNGs.

Usage: python3 docs/evidence/warm-light-blackouts-20261006/check_surrounds.py DIR
Requires Pillow and NumPy. DIR contains _DSC1190_auto.png and _DSC1219_auto.png.
The synthetic Rust test is the portable regression; this is the real-image gate.
"""

import json
import sys
from pathlib import Path

import numpy as np
from PIL import Image, ImageFilter


def measure(directory):
    results = {}
    for name, box in [
        ("1190", (430, 220, 1170, 1000)),
        ("1219", (480, 500, 1200, 810)),
    ]:
        with Image.open(directory / f"_DSC{name}_auto.png") as source:
            image = source.convert("RGB").resize((1600, 1067), Image.Resampling.LANCZOS)
        # Suppress isolated sensor speckle; the defect is a broad coherent patch.
        image = image.filter(ImageFilter.GaussianBlur(2)).crop(box)
        red, green, blue = np.asarray(image, dtype=float).transpose(2, 0, 1)
        cyan = (blue > 1.3 * red) & (green > 1.2 * red) & (blue > 20) & (blue < 150)
        results[name] = {"dark_cyan_pixels": int(cyan.sum()), "crop_pixels": cyan.size}
    return results


if __name__ == "__main__":
    results = measure(Path(sys.argv[1]))
    print(json.dumps(results, indent=2))
    # Both camera JPEGs measure zero. Allow residual low-light colour noise,
    # but reject the thousands of coherent inverted pixels in the old renderer.
    assert all(r["dark_cyan_pixels"] < 1500 for r in results.values()), "lamp-surround blackout"
