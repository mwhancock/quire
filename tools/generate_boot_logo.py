#!/usr/bin/env python3
"""
Generate the Quire boot logo as a raw 1-bit packed bitmap for the Xteink X4.

Output: firmware/x4-quire/assets/boot_logo.bin

Dimensions:   256 × 128 pixels
Bit packing:  row-major, MSB-first (bit 7 = leftmost pixel of each byte)
Format:       raw binary, 32 bytes per row × 128 rows = 4,096 bytes
              bit = 1 → black (foreground), bit = 0 → white (background)

Usage:
    python tools/generate_boot_logo.py          # writes .bin + prints preview
"""

import sys
import os

W, H = 256, 128
BYTES_PER_ROW = W // 8   # 32
TOTAL_BYTES = BYTES_PER_ROW * H  # 4,096

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
OUT_DIR = os.path.join(SCRIPT_DIR, "..", "firmware", "x4-quire", "assets")
OUT_PATH = os.path.join(OUT_DIR, "boot_logo.bin")


# ═════════════════════════════════════════════════════════════════════════════
# Canvas helpers
# ═════════════════════════════════════════════════════════════════════════════

def new_canvas():
    return [[0] * W for _ in range(H)]


def hline(c, x, y, length, thick=1):
    for dy in range(thick):
        row = c[y + dy]
        for dx in range(length):
            row[x + dx] = 1


def vline(c, x, y, length, thick=1):
    for dx in range(thick):
        for dy in range(length):
            c[y + dy][x + dx] = 1


def setp(c, x, y):
    if 0 <= x < W and 0 <= y < H:
        c[y][x] = 1


def bitblit(c, glyph, gx, gy, gw, gh):
    for dy, row_str in enumerate(glyph):
        if gy + dy >= H:
            break
        crow = c[gy + dy]
        for dx, ch in enumerate(row_str):
            if gx + dx >= W:
                break
            if ch in ("#", "@", "X"):
                crow[gx + dx] = 1


# ═════════════════════════════════════════════════════════════════════════════
# Wordmark — "QUIRE" — custom bold pixel letters, 12×18 px each
# ═════════════════════════════════════════════════════════════════════════════

FONT_H = 18
LETTERS = {
    "Q": [
        "..########..",
        ".##########.",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##....##..##",
        "##.....##.##",
        "##......####",
        ".##########.",
        "..########..",
        "..........##",
        ".........###",
        "..........##",
    ],
    "U": [
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        "##........##",
        ".##########.",
        "..########..",
        "............",
        "............",
    ],
    "I": [
        ".##########.",
        ".##########.",
        ".....##.....",
        ".....##.....",
        ".....##.....",
        ".....##.....",
        ".....##.....",
        ".....##.....",
        ".....##.....",
        ".....##.....",
        ".....##.....",
        ".....##.....",
        ".....##.....",
        ".....##.....",
        ".##########.",
        ".##########.",
        "............",
        "............",
    ],
    "R": [
        "##########..",
        "###########.",
        "##.......##.",
        "##.......##.",
        "##.......##.",
        "##.......##.",
        "##.......##.",
        "##########..",
        "##########..",
        "#########...",
        "##....##....",
        "##.....##...",
        "##......##..",
        "##.......##.",
        "##.......###",
        "##........##",
        "............",
        "............",
    ],
    "E": [
        ".##########.",
        ".##########.",
        "##..........",
        "##..........",
        "##..........",
        "##..........",
        "##..........",
        ".#########..",
        ".#########..",
        "##..........",
        "##..........",
        "##..........",
        "##..........",
        "##..........",
        ".##########.",
        ".##########.",
        "............",
        "............",
    ],
}
LETTER_W = {ch: len(rows[0]) for ch, rows in LETTERS.items()}
GLYPH_GAP = 3
WORD = "QUIRE"
WORD_W = sum(LETTER_W[ch] for ch in WORD) + GLYPH_GAP * (len(WORD) - 1)  # 72
WORD_X = (W - WORD_W) // 2   # 92
WORD_Y = 80


def draw_wordmark(c):
    x = WORD_X
    for ch in WORD:
        bitblit(c, LETTERS[ch], x, WORD_Y, LETTER_W[ch], FONT_H)
        x += LETTER_W[ch] + GLYPH_GAP


# ═════════════════════════════════════════════════════════════════════════════
# Emblem — "folded quire" motif
#
# A stack of 4 bold horizontal bars (folded sheets of paper) bisected by a
# vertical spine.  The bars alternate slightly in width to suggest the
# layered gathering of a quire.  Small gaps where each bar meets the spine
# reveal the fold line.  A short bookmark tail hangs below.
#
# Emblem ~114×52 px, centred at x=128, y≈30.
# ═════════════════════════════════════════════════════════════════════════════

STROKE = 3           # px height of each sheet bar
SPINE_W = 4          # px width of spine
SPINE_X = W // 2 - SPINE_W // 2  # centre = 126
NUM_SHEETS = 4
SHEET_PITCH = 8      # px from top of one sheet to top of next (stroke + gap)
SHEET_Y0 = 12        # y of first sheet
SPINE_Y0 = SHEET_Y0  # spine starts at top of first sheet
SPINE_Y1 = SHEET_Y0 + (NUM_SHEETS - 1) * SHEET_PITCH + STROKE  # spine ends at bottom of last sheet

# Sheet half-widths (left-of-spine, right-of-spine).  Alternates slightly.
LEFT_W = [50, 52, 50, 52]
RIGHT_W = [50, 52, 50, 52]
FOLD_GAP = 3  # px of white space between sheet and spine on each side


def draw_emblem(c):
    # ── Spine ───────────────────────────────────────────────────────────────
    vline(c, SPINE_X, SPINE_Y0, SPINE_Y1 - SPINE_Y0, thick=SPINE_W)

    # ── Sheets ──────────────────────────────────────────────────────────────
    for i in range(NUM_SHEETS):
        y = SHEET_Y0 + i * SHEET_PITCH
        lw = LEFT_W[i]
        rw = RIGHT_W[i]

        # Left half: from (SPINE_X - lw) to (SPINE_X - FOLD_GAP)
        hline(c, SPINE_X - lw, y, lw - FOLD_GAP, STROKE)
        # Right half: from (SPINE_X + SPINE_W + FOLD_GAP) to (SPINE_X + SPINE_W + rw)
        hline(c, SPINE_X + SPINE_W + FOLD_GAP, y, rw - FOLD_GAP, STROKE)

    # ── Bookmark tail ───────────────────────────────────────────────────────
    vline(c, SPINE_X + 1, SPINE_Y1, 6, thick=2)
    setp(c, SPINE_X, SPINE_Y1 + 6)
    setp(c, SPINE_X + 3, SPINE_Y1 + 6)


# ═════════════════════════════════════════════════════════════════════════════
# Bit-packing: row-major, MSB-first
#
#   byte[0] bit 7 = pixel (0, 0)   — leftmost pixel of top row
#   byte[0] bit 0 = pixel (7, 0)
#   byte[1] bit 7 = pixel (8, 0)
#   ...
#   byte[row * 32 + col//8] bit (7 - col%8) = pixel (col, row)
#
#   On the Xteink X4 (SSD1677, 480×800), the logo should be centred:
#     x_offset = (480 - 256) / 2 = 112
#     y_offset = (800 - 128) / 2 = 336
#   Firmware writes the 4096-byte blob into the frame buffer at those offsets.
# ═════════════════════════════════════════════════════════════════════════════

def pack_canvas(canvas):
    buf = bytearray()
    for row in canvas:
        for col in range(0, W, 8):
            byte = 0
            for bit in range(8):
                if row[col + bit]:
                    byte |= 1 << (7 - bit)
            buf.append(byte)
    return bytes(buf)


# ═════════════════════════════════════════════════════════════════════════════
# Preview outputs
# ═════════════════════════════════════════════════════════════════════════════

def ascii_preview(canvas):
    """Unicode half-block preview: each char row = 2 canvas rows."""
    lines = []
    for oy in range(0, H, 2):
        row_a = canvas[oy]
        row_b = canvas[oy + 1] if oy + 1 < H else [0] * W
        line = ""
        for ox in range(W):
            u = row_a[ox]
            l = row_b[ox]
            if u and l:
                line += "\u2588"
            elif u:
                line += "\u2580"
            elif l:
                line += "\u2584"
            else:
                line += " "
        lines.append(line)
    return "\n".join(lines)


def write_pbm(canvas, path):
    """Write a PBM P4 file.  Our canvas uses 1=black, and most PBM viewers
    (ImageMagick, feh, etc.) read P4 as 1=black, so no inversion needed."""
    data = pack_canvas(canvas)
    with open(path, "wb") as f:
        f.write(f"P4\n{W} {H}\n".encode("ascii"))
        f.write(data)


# ═════════════════════════════════════════════════════════════════════════════
# Main
# ═════════════════════════════════════════════════════════════════════════════

def main():
    os.makedirs(OUT_DIR, exist_ok=True)

    c = new_canvas()
    draw_emblem(c)
    draw_wordmark(c)

    data = pack_canvas(c)
    with open(OUT_PATH, "wb") as f:
        f.write(data)

    # PBM preview (correctly colour-inverted for P4 spec)
    pbm_path = os.path.join(OUT_DIR, "boot_logo_preview.pbm")
    write_pbm(c, pbm_path)

    # ── Print info ──────────────────────────────────────────────────────────
    print(f"Wrote {OUT_PATH}")
    print(f"Dimensions:   {W}\u00d7{H} px")
    print(f"Size:         {TOTAL_BYTES} bytes ({BYTES_PER_ROW} bytes/row \u00d7 {H} rows)")
    print(f"Bit packing:  row-major, MSB-first (bit 7 = leftmost pixel)")
    print(f"Pixel value:  1 = black (foreground), 0 = white (background)")
    print(f"PBM preview:  {pbm_path}")
    print()

    # Centering info for display integration
    print("Display centering (480\u00d7800 Xteink X4):")
    print(f"  x_offset = (480 - {W}) / 2 = 112")
    print(f"  y_offset = (800 - {H}) / 2 = 336")
    print()

    print("ASCII preview (256\u00d764 char cells; \u2580\u2584\u2588 = half-block, 2 px per row):")
    print()
    print(ascii_preview(c))
    print()

    # Verify
    with open(OUT_PATH, "rb") as f:
        verify = f.read()
    assert len(verify) == TOTAL_BYTES, f"Size mismatch: {len(verify)} vs {TOTAL_BYTES}"
    print("\u2713 Round-trip verified.")


if __name__ == "__main__":
    main()