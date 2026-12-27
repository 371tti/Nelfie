#!/usr/bin/env python3
import sys

from matplotlib.font_manager import FontProperties
from matplotlib.mathtext import MathTextParser
from PIL import Image, ImageOps


def render(source: str) -> Image.Image:
    for start, end in (("$$", "$$"), ("$", "$"), (r"\(", r"\)"), (r"\[", r"\]")):
        if source.startswith(start) and source.endswith(end):
            source = source[len(start):-len(end)].strip()
            break
    if not source or "$" in source:
        raise ValueError("Expected one math expression")

    expression = f"${source}$"
    font = FontProperties(size=24, math_fontfamily="cm")
    # Measure before allocating the bitmap, including spacing from \hspace.
    width, height, *_ = MathTextParser("path").parse(expression, dpi=144, prop=font)
    if not (0 < width <= 4096 and 0 < height <= 2048):
        raise ValueError("Invalid formula dimensions")

    raster = MathTextParser("agg").parse(expression, dpi=144, prop=font)
    mask = Image.fromarray(raster.image)
    bounds = mask.getbbox()
    if bounds is None:
        raise ValueError("Empty formula")
    formula = mask.crop(bounds).point(lambda coverage: coverage * 0xCC / 255)
    return ImageOps.expand(formula, 20, fill=0)


if __name__ == "__main__":
    try:
        image = render(sys.stdin.buffer.read().decode("utf-8").strip())
    except ValueError as error:
        sys.exit(str(error))
    image.save(sys.stdout.buffer, format="PNG")
