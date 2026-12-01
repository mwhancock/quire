# boot_logo.bin — Quire Boot Logo

## Dimensions & Format

| Property           | Value                              |
|--------------------|------------------------------------|
| Pixel size         | 256 × 128 px                       |
| Raw size           | 4,096 bytes (32 bytes/row × 128 rows) |
| Bit packing        | **row-major, MSB-first**           |
| Bit 7 of byte 0    | Pixel (0, 0) — top-left            |
| Bit 0 of byte 0    | Pixel (7, 0)                       |
| Bit 7 of byte 1    | Pixel (8, 0)                       |
| byte[row*32 + col/8] bit (7 - col%8) | Pixel (col, row)     |
| Pixel value        | **1 = black** (foreground), **0 = white** (background) |

## Display Centering (Xteink X4, 480×800 SSD1677)

```
x_offset = (480 - 256) / 2 = 112
y_offset = (800 - 128) / 2 = 336
```

Write the 4,096-byte blob into the frame buffer at `(112, 336)`.

## Design

A stack of 4 bold horizontal bars (folded sheets of paper) bisected by a
vertical spine — the literal visual representation of a "quire" (a set of
folded sheets forming a booklet).  The bars alternate slightly in width
(100 px and 104 px) to suggest the layered gathering.  Small gaps where
each bar meets the spine reveal the fold line.  A short bookmark tail
hangs below.

Below the emblem, the wordmark "QUIRE" is set in a custom 12×18 px bold
pixel typeface.

## Generation

```sh
python tools/generate_boot_logo.py
```

This writes `firmware/x4-quire/assets/boot_logo.bin` and a PBM preview.
The script is **standalone** (Python 3 stdlib only) and is not compiled
into the firmware — it is a one-off build-helper step.

Convert the PBM to PNG for inspection:

```sh
magick firmware/x4-quire/assets/boot_logo_preview.pbm -scale 400% preview.png
```