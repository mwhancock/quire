# Quire — SPEC.md

## Product Goal

Ground-up Rust eReader firmware for the **Xteink X4** (ESP32-C3, ~380-400 KB SRAM, no PSRAM, 480x800 SSD1677 E-Ink, SPI microSD) focused on fast page turns, low RAM usage, clean minimalism, and zero feature bloat.

## Core Features (In Scope)

1. **EPUB-Only Reader:** Parse `.epub` files (OPF metadata, reading spine, chapter XHTML text, embedded images).
2. **Scaled & Dithered In-Book Images:** Decode embedded images, scale cleanly within page bounds, and dither to native e-ink bit depth.
3. **Cover Grid Library:** Paginated grid view of book covers (pre-rendered thumbnails cached to SD, with a crisp bordered title/author fallback cover when no cover exists).
4. **SD-First Caching (`.quire/cache/<book_hash>/`):** Cache metadata, cover thumbnail, paginated layouts, dithered images, and reading progress on the SD card to keep RAM low.
5. **On-Demand Wi-Fi Web Transfer:** Dedicated transfer screen starts Wi-Fi + embedded `transfer.html` HTTP server, streams `.epub` uploads in fixed chunks to SD, supports deleting books, triggers indexing, and powers Wi-Fi down on exit.
6. **Lightweight Hardcover.app Sync:** Minimal GraphQL sync for reading status/progress using an API token on SD, backed by an offline queue so reading never blocks on network access.

## Explicit Non-Goals

- No PDF, CBZ/CBR, MOBI, TXT, or other non-EPUB formats.
- No heavy CSS layout engine, web fonts, annotations/highlights, or background network daemons.
- Never buffer full EPUBs, full uncompressed images, or full HTTP uploads in RAM.
