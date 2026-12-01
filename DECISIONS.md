# DECISIONS.md

1. **Workspace Split (`quire-core`, `quire-sim-tests`, `x4-quire`):**
   - `quire-core` holds host-testable parsing, pagination, the reader window, picture drawing, thumbnails, cover grid/fallback generation, the on-card record formats, multipart upload parsing, and Hardcover GraphQL payloads.
   - `quire-sim-tests` runs end-to-end integration tests against a `tempfile` simulated SD card.
   - `x4-quire` connects `quire-core` to X4 hardware (`esp-hal`, `SSD1677`, shared SPI SD card, ADC resistor-ladder buttons, Wi-Fi).

2. **SD-First Caching (Inspired by CrossPoint / CrossInk):**
   - Because the ESP32-C3 has ~380-400 KB SRAM and no PSRAM, store cached artifacts per book under `QUIRE/CACHE/<book_id>/` (see 6).
   - Include a `CACHE_VERSION: u8` header on cached binary records so schema changes invalidate cleanly without complex migration code.
   - Stream files, images, and HTTP uploads in small bounded chunks.

3. **Shared Image Pipeline & Pre-Rendered Covers:**
   - Reuse one scaling + dithering pipeline for both cover grid thumbnails and in-book images.
   - Cache cover thumbnails (made in the background, see 12) so grid navigation never decodes images on the fly.

4. **On-Demand Networking:**
   - Keep Wi-Fi off during normal reading to conserve battery and free RAM. Enable only in Transfer Mode or Hardcover Sync.

5. **Library = Whole Card:**
   - Index every `.epub` on the card, in any folder, skipping dot folders and `System Volume Information` (max depth 4).

6. **8.3 Names & Two-Slot Writes:**
   - `embedded-sdmmc` cannot create long file names or rename, so everything Quire writes uses 8.3 names, and records that must survive power loss alternate between two checksummed files (`quire-core/src/store.rs`).
   - Books uploaded over Wi-Fi get 8.3 file names; titles come from EPUB metadata.

7. **Book ID From Size + Both Ends:**
   - Hash the file size plus the first and last 64 KB, so indexing never reads whole books. An edit that changes neither is not detected.

8. **Saving the Reading Position:**
   - `firmware/x4-quire/src/progress.rs` is the only code that writes to the card, and only inside `QUIRE/CACHE/<book>/`.
   - Saved after 2 s without a page turn and on Back, so quick turning is never delayed by card writes.
   - A power cut during first-time folder creation can leave a broken folder. It is detected (no `.` entry) and never written through.

9. **Sliding Page Window:**
   - Keep 5 pages behind and 10 ahead, across chapter breaks. The chapter being laid out stays open (decompressor included) so forward reading never re-reads it; it is topped up between button polls.
   - Paging back past the window re-paginates that chapter.
   - Heap is 192 KB: the worst book peaked at 117 KB in host tests, on top of the book list.

10. **Pictures:**
    - JPEG only, decoded by a vendored `tjpgd-rs` 0.1.0 (`third_party/tjpgd-rs/QUIRE.md`), shrunk and Floyd-Steinberg dithered row by row straight into the framebuffer, in four gray levels on pages with pictures (waveform in `firmware/x4-quire/src/gray_lut.rs`, copied from FreeInk/CrossPoint; the following update is a half refresh) (`quire-core/src/picture.rs`). Nothing is cached on the card yet.
    - Page slots are sized from the JPEG header. Other formats show a placeholder.

11. **Power:**
    - Hold Power 0.6 s, or 10 minutes without a press, to switch off. The position is saved, the last-read book's cover is drawn in gray, then GPIO13 (battery latch) is driven low and the chip enters deep sleep for the USB case (`firmware/x4-quire/src/power.rs`, as CrossPoint does).
    - Waking is a fresh boot into the book list.

12. **Cover Grid:**
    - The default library view; Back switches between it and the list.
    - 1-bit thumbnails (so moving the selection stays a fast partial refresh), Atkinson dithered as CrossPoint does, made in the background for the whole library while it is on screen (the visible page first) and cached as `QUIRE/THUMB/<hash of path and size>.BIN`, without reading the book to look them up.
