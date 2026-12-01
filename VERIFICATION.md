# VERIFICATION.md — Quire v1 System Verification & Integration Test Plan

Quire v1 is ready only when every check below passes, or carries a written
waiver, on **two physical X4 units** and in `cargo test`.

## 0. How to run

| Where | Command | Output |
|---|---|---|
| Host (CI) | `cargo test` | all HOST checks; known v1 blockers show as `ignored, F<n>: …` |
| Host, blockers | `cargo test -- --ignored` | the F-tests; **must all pass before v1** |
| Host, memory table | `cargo test -p quire-sim-tests --test memory_budget -- --nocapture --test-threads=1` | `MEM-H*` peak/budget lines |
| Device suite | `cd firmware/x4-quire && cargo run --release --features diag \| tee diag.log` | `DIAG …` / `MEM …` lines |
| Device suite + SD write | `cargo run --release --features diag-sd-write` | adds SPI-3. **Scratch card only.** |
| Firmware | `cargo run --release` | book list; logs each press (used by BTN-M*) |
| Static RAM | `size -A target/riscv32imc-unknown-none-elf/release/x4-quire` | `.data`/`.bss`/`.stack` |

Triage a device log:

```sh
grep -E '^(DIAG|MEM)' diag.log            # everything the suite reported
grep -E '^DIAG \S+ FAIL' diag.log          # must be empty
grep -E '^DIAG SUMMARY' diag.log           # pass/fail/manual/skip counts
```

> Toolchain note (F13, resolved): the flake devshell now provides the
> `riscv32imc-unknown-none-elf` target and `espflash`. After pulling this change run
> `direnv reload`; check with `rustc --print target-list | grep riscv32imc` /
> `which espflash`. Flash from `firmware/x4-quire`:
> `cargo run --release --features diag 2>&1 | tee ../../diag.log`.

### Where each check runs

| Tag | Meaning |
|---|---|
| **HOST** | Automated in `cargo test`; no hardware. |
| **DEV-AUTO** | `diag` build decides PASS/FAIL itself from timings and readings. |
| **DEV-OP** | `diag` build asks the operator: **Confirm** = OK, **Back** = defect, 20 s timeout = `MANUAL`. |
| **DEV-MAN** | Manual procedure with external equipment or physical action; record the result by hand. |
| **BLOCKED** | Needs firmware that doesn't exist yet (`storage.rs`, `net.rs`, heap). The procedure is defined here so it is ready to run. |

`diag` runs in this order: PWR-1 → BTN-1..3 → DSP-1..4 → SPI-1..3 → PWR-2,
logging a `MEM` line after each phase. Buttons come first so the verdict keys
are known to work. If BTN-2 fails for Confirm or Back, every DEV-OP check
falls back to `MANUAL`: fill in those verdicts from the screen.

---

## 1. Hardware bring-up & peripheral sanity (`x4-quire`)

### 1a. SSD1677 display (480×800)

| ID | Tag | Check | Pass criteria |
|---|---|---|---|
| DSP-0 | DEV-AUTO | `init()`: HW reset, SW reset, BUSY release | `PASS ssd1677 init` |
| DSP-1 | DEV-AUTO | Full refresh of white, black, 8 px checker and text screens, each timed | Every `ms` within **300–6000**. Below 300 ms means BUSY never asserted (wiring/polarity), not a fast panel. |
| DSP-1 | DEV-OP | Text screen: block in **top-left**, text upright and not mirrored, even border, no stripes or speckles | Confirm. Wrong orientation → fix `display::to_native` only. |
| DSP-2 | DEV-AUTO | 20 partial refreshes of a 200×80 counter | min and max within **50–1500 ms**, `errors=0` |
| DSP-2 | DEV-OP | Only the counter changes; the rest of the screen does not flash | Confirm |
| DSP-3 | DEV-OP | Ghosting: a 240×240 box flips black/white 10× by partial refresh, then shows a checker | Ghosting acceptable after 21 partials. The verdict sets `UPDATES_PER_CLEAN` in `library_screen.rs` (currently 15, using a half refresh): lower it if ghosting is bad in normal use. |
| DSP-3 | DEV-OP | Full refresh afterwards | No residual ghost image |
| DSP-4 | DEV-AUTO | 3× `sleep()` → 1 s → full refresh (the driver re-inits on wake) | Each `wake cycle` within the full-refresh window |
| DSP-4 | DEV-OP | Partial refresh **straight after** wake | No garbage or inverted region. **Unverified hardware behaviour** (F11): `init()` pulses RST; if RAM 0x26 is not retained, this fails, and the driver must force a full refresh after wake. |
| DSP-4 | DEV-AUTO | `init()` while awake (an MCU reset with the panel mid-state), then full refresh | Within window |
| DSP-4 | DEV-AUTO | `power_off()` twice | `ok=true` |
| DSP-M1 | DEV-MAN | Pull battery and USB **during** a full refresh, 5×; restore power | Every next boot: DSP-0 PASS, first full refresh is clean |
| DSP-M2 | DEV-MAN | Leave the device on the summary screen for 8 h with the panel powered off | Image retained, no fading or bleed |

### 1b. Shared SPI bus (SCLK=GPIO8, MOSI=GPIO10, MISO=GPIO7; EPD_CS=GPIO21, SD_CS=GPIO12)

`sdprobe.rs` drives SD_CS by hand: SD needs clocks with CS high, which a
`SpiDevice` can't produce. It speaks just enough of SD SPI mode (CMD0/8/55/41/58/16/13/17/24) to exercise the bus.

| ID | Tag | Check | Pass criteria |
|---|---|---|---|
| SPI-1 | DEV-AUTO | SD init at 400 kHz → back to 20 MHz; read LBA 0 | `sd init` PASS (logs `v2`, `sdhc`); LBA 0 signature `55AA` |
| SPI-1 | DEV-OP | Full-screen render immediately after SD init re-clocked the bus | Clean screen. This proves `board::spi_config` is restored; `RefCellDevice` has no per-device clock (F12). |
| SPI-2 | DEV-AUTO | 60 iterations of: read one of LBA 0–7 (every 5th at 400 kHz, then restore 20 MHz) → hash against reference → partial refresh of the progress bar (a full refresh every 20th) → CMD13 status | `mismatches=0 sd_errors=0 display_errors=0 status_errors=0` |
| SPI-2 | DEV-OP | Progress bar filled left to right without corruption | Confirm |
| SPI-3 | DEV-AUTO | *(`diag-sd-write` only)* 10 rounds on LBA 1: write pattern → partial refresh → read back → compare; then restore the original block | `verify_failures=0 restored=true`. Self-skips unless LBA 0 is a classic MBR (not a VBR or GPT) whose first partition starts after LBA 1. |
| SPI-M1 | DEV-MAN | Logic analyser on both CS lines, SCLK, MISO during SPI-2 | CS lines never low together; SD releases MISO within one byte after CS rises |
| SPI-M2 | DEV-MAN | Repeat SPI-1/2 with ≥3 cards: SDSC ≤2 GB, SDHC, SDXC (exFAT reformatted FAT32) | All PASS. Record brand/size in the sign-off. |
| SPI-B1 | BLOCKED (`storage.rs`) | Interleave FAT file reads/writes with page-turn refreshes for 500 turns | No FS errors, file hashes stable, no BusyTimeout |

### 1c. Buttons (GPIO3 power; ADC ladders on GPIO1/GPIO2) and power sense (GPIO0 battery ADC, GPIO20 USB detect)

The ladder centre values in `firmware/x4-quire/src/input.rs` come from CrossPoint's
real-device averages and assume zero-calibrated ADC readings (`AdcCalBasic`).
Confirm them on each unit with BTN-2, adjust `LADDER1_KEYS` / `LADDER2_KEYS` if
needed, then re-run all BTN checks.

| ID | Tag | Check | Pass criteria |
|---|---|---|---|
| BTN-H1 | HOST | `input_logic`: each key mapped once; key windows don't overlap each other or idle | pass |
| BTN-H2 | HOST | Centres and window edges decode correctly; ±1 outside a window does not; idle/saturated/`u16::MAX` = no key | pass |
| BTN-H3 | HOST | Full 0–4095 sweep never yields a key from the other ladder; a dead band exists between every pair of neighbouring keys | pass |
| BTN-H4 | HOST | Debounce: fires after exactly 3 samples (30 ms), no auto-repeat on hold, chatter/bounce ignored, re-press after a full release fires again, sub-window release doesn't, a single-sample transient through another key's band is suppressed | pass |
| BTN-1 | DEV-AUTO | 2 s hands-off sampling | Both ladders ≥ `LADDER_IDLE_MIN` (3900) on every sample; `power_low_samples=0` |
| BTN-2 | DEV-AUTO | Guided press/release of each of the 7 keys | `got=<that key>` exactly once. Logs `raw=lo..hi`, `centre`, `margin` and `transitions`. |
| BTN-2 | — | Calibration quality | `margin` ≥ 100 counts for every key (gap to the nearest other window or idle). `transitions` > 2 means bounce that the debounce absorbed. |
| BTN-2 | DEV-AUTO | Power key | Confirms the **unverified** active-low + pull-up assumption for GPIO3 |
| BTN-3 | DEV-AUTO | Hold Left+Right together (same ladder) | No phantom third key (`phantom=false`). A resistor ladder can't report chords; anything other than Left or Right is a FAIL. |
| BTN-M1 | DEV-MAN | Normal firmware: 10 rapid taps in 3 s on each key, including while the screen is refreshing | 10 `press:` serial lines per key |
| BTN-M2 | DEV-MAN | Hold a key for 5 s | Exactly one press |
| PWR-1 | DEV-AUTO | Battery ADC (32-sample average) and USB-detect level | FAIL if any sample is 0 or 4095 (floating, shorted or saturating divider); otherwise INFO |
| PWR-2 | DEV-AUTO | Unplug USB and re-plug within 30 s. Serial drops while unplugged, so the result is also shown on screen. | ≥2 edges, ends at the starting level. Logs the battery raw value on USB vs unplugged. |
| PWR-M1 | DEV-MAN | Multimeter on the cell at full / ~3.7 V / ~3.4 V; record `battery_raw` from PWR-1 | Derive the divider ratio and calibration curve; replace `pin_mv~` (uncalibrated 11 dB linear) |
| PWR-M2 | DEV-MAN | Boot on battery only (no USB) | Boots; diag summary screen shows results |

---

## 2. End-to-end book & cache flow

> **Out of date (DECISIONS 5-7):** the layout and rename-based writes below,
> and in `support/mod.rs`, predate whole-card scanning, 8.3 names, two-slot
> writes and the new book ID. Update both with the firmware storage layer.

The firmware has no storage layer yet. `crates/quire-sim-tests/tests/support/mod.rs`
is therefore the **executable contract** for `storage.rs`: SD layout, upload
staging, index/rebuild rules and atomic progress writes. It is built only
from `quire-core` and runs against a `tempfile` SD card.

```text
books/<name>.epub            books/.upload.part (deleted on error and at boot)
.quire/sync_queue.bin        .quire/cache/<hash>/{meta.bin, cover.bin, progress.bin, chNNNN.lay}
```

### 2a. Simulated SD (`cargo test -p quire-sim-tests --test system_e2e`)

| ID | Tag | Check |
|---|---|---|
| E2E-1 | HOST | Fresh card boots empty → stream-upload an EPUB with text, cover and inline image → index into `.quire/cache/<hash>/` → cover thumbnail is dithered from the image (not the fallback) → grid shows 1 book → open at ch0 p0 → page forward to the inline image: its box fits the content area and it renders through `scale_and_dither` → cross a chapter boundary, then page **back**: the exact (chapter, page, offset) trail retraces → park mid-book → **3 power cycles**: same progress and page content, cached layout reused (`layout_builds=0`), no rebuilds → both book edges stop cleanly, 100 % at the end |
| E2E-2 | HOST | No cover declared, or an undecodable cover (PNG, F1) → bordered title/author fallback |
| E2E-3 | HOST | Change the font after reading → layout rebuilt → resume at the page containing the saved text offset |
| E2E-4 | HOST | Torn `progress.bin` (power cut without atomic replace) → resets to start, no panic |
| E2E-5 | HOST | {meta, cover, layout, progress} × {truncate, empty, version+1, byte flip, all-0xFF}: book still listed and opens; each artifact detected and rebuilt (except an in-record byte flip, F5); all artifacts decode afterwards |
| E2E-6 | HOST | `CACHE_VERSION` mismatch on meta, cover or layout forces a rebuild |
| E2E-7 | HOST | `meta.bin` copied from another book is rejected (hash field mismatch) |
| E2E-8 | HOST | Cache path occupied by a plain file is recovered |
| E2E-9 | HOST | 300 deterministic random mutations of cache files: never panics, always opens |
| E2E-10 | HOST | Garbage, truncated and empty `.epub` files are skipped; other books still index |
| — | HOST | Existing `cache_invalidation.rs` (47 record-level decode tests) and `full_book_lifecycle.rs` (12) |

### 2b. Real SD on the X4 — BLOCKED (`storage.rs`, image decoder F1)

Test corpus, copied to `books/` by a PC: (a) a real EPUB with a JPEG cover and
inline JPEGs, (b) PNG cover, (c) no cover, (d) 200+ spine items, (e) a
5 MB+ book, (f) a CJK-text book, (g) one non-EPUB renamed `.epub`.

| ID | Tag | Procedure | Pass criteria |
|---|---|---|---|
| E2E-D1 | BLOCKED | Boot with the corpus → grid → open each book → 20 pages forward, 20 back, across ≥1 chapter boundary | No panic; (g) skipped; covers are real images for (a) and (b) and the fallback for (c). Proposed latency targets: page turn ≤ 600 ms from key press to partial-refresh complete; grid page ≤ 1.5 s. |
| E2E-D2 | BLOCKED | Read to mid-book, then pull the battery; repeat 10× at random moments, including during a page turn | Resumes on the same page or the one before; never a corrupt-cache crash |
| E2E-D3 | BLOCKED | Pull the SD card while indexing; reinsert and reboot | Index completes; at most that book is rebuilt |
| E2E-D4 | BLOCKED | Flash a build with `CACHE_VERSION` bumped over an existing card | Every book rebuilds once; the second boot rebuilds nothing |
| E2E-D5 | BLOCKED | Same card read on a PC: `.quire/` and `books/` intact, FAT clean (`fsck.vfat -n`) | Clean |

---

## 3. On-demand Wi-Fi transfer & Hardcover sync

### 3a. Host (`system_e2e`)

| ID | Tag | Check |
|---|---|---|
| XFER-H1 | HOST | Upload 10 books → grid shows 2 pages (9 + 1) → delete a page-0 book → book file and cache dir removed, grid reflows to 1 page, out-of-range page clamps; orphaned cache dirs removed on index |
| XFER-H2 | HOST | `.txt` and `.EPUB` rejected (F4); a part with no filename rejected by the firmware rule; **no file left on SD** |
| XFER-H3 | HOST | Connection drops mid-body → no book appears; a stale `.upload.part` from power loss is deleted at boot |
| XFER-H4 | HOST | Hostile filenames (`../../.quire/evil.epub`, `C:\…\Book.epub`, `/abs/x.epub`) are stored inside `books/` |
| XFER-H5 | HOST | Uploaded bytes are identical to the source; the same content under two names is listed once |
| XFER-H6 | HOST, `ignored` F3 | Sink writes average ≥ 512 B. **Today: 1 B per write** (44,146 writes for a 44 KB book). |
| SYNC-H1 | HOST | Reading queues progress and never sends: `Reader` has no transport at all. 2 books plus a re-read → 2 deduped entries, oldest first → offline sync errors with nothing lost → **power cycle** → queue survives → online flush sends `[7, 42]` in order → queue persists empty |
| SYNC-H2 | HOST | Transport fails on the 2nd of 3 → the 1st is removed and the last 2 persist in order; the retry sends 2 |
| SYNC-H3 | HOST | Finished book → `Read`, 100 % |
| SYNC-H4 | HOST | Queue capped at 16 (`MAX_QUEUE_ENTRIES`), dropping the oldest |
| SYNC-H5 | HOST | Corrupt `sync_queue.bin` doesn't block reading or sync. Old entries are lost; acceptable, but noted. |
| SYNC-H6 | HOST | A page turn marks `progress.dirty_sync` |

### 3b. Device — BLOCKED (`net.rs`, heap allocator F10)

HTTP endpoints, taken from `crates/quire-core/assets/transfer.html`:

```sh
curl http://<ip>/                                   # transfer page
curl http://<ip>/api/books                          # listing
curl -F "file=@book.epub" http://<ip>/api/upload    # multipart upload
curl -X POST -H 'Content-Type: application/json' \
     -d '{"hash":"<hex>"}' http://<ip>/api/books/delete
```

| ID | Procedure | Pass criteria |
|---|---|---|
| XFER-D1 | Enter Transfer Mode; record `MEM phase=wifi_on` | Screen shows the IP; the page loads in a desktop and a phone browser |
| XFER-D2 | Upload a 5 MB book with `curl`; time it | Completes; SD file hash matches the PC (`sha256sum`); throughput ≥ 100 KB/s (proposed; see F3); `MEM` heap peak independent of file size |
| XFER-D3 | Upload 3 books concurrently from 2 clients | Each either succeeds or is cleanly rejected; no partial books |
| XFER-D4 | Kill `curl` mid-upload, and separately power off mid-upload | No partial book; `.upload.part` gone after reboot |
| XFER-D5 | Delete a book from the web page | Listing and, after exit, the grid update; cache dir removed |
| XFER-D6 | Exit Transfer Mode | Log line confirming Wi-Fi and radio stopped; USB power meter shows current drops to the reading baseline within 2 s; `MEM phase=wifi_off` heap free within 1 KB of the pre-`wifi_on` value (no leak) |
| XFER-D7 | Enter/exit Transfer Mode 20× | No heap drift (> 1 KB), no crash |
| SYNC-D1 | Valid token on SD, online: read 10 pages, run sync | The Hardcover web UI shows the new progress and status |
| SYNC-D2 | No Wi-Fi reachable: read in 3 books, power cycle, then make Wi-Fi reachable and sync | All 3 arrive, oldest first; queue file empties |
| SYNC-D3 | Invalid token / HTTP 401 / GraphQL error | Error shown once; queue retained; reading unaffected |
| SYNC-D4 | Page-turn latency in the 30 s after a sync and while the queue is non-empty | Same as E2E-D1 (sync never runs inside the page-turn path) |
| SYNC-D5 | TLS heap during sync, `MEM phase=sync` | Within the Wi-Fi budget in §4; heap returns to baseline afterwards |

Persisting a Hardcover book id per book is a prerequisite for SYNC-D1 (F9).

---

## 4. Memory & stability on the ESP32-C3 (no PSRAM)

### 4a. Static budget (measured, `diag-sd-write` release build)

| Region | Bytes | Note |
|---|---|---|
| DRAM usable (esp-hal `memory.x`) | 320,512 (313 K) | |
| `.data` | 49,852 | includes the **48,000 B framebuffer**, placed in `.data` because it's initialised to 0xFF |
| `.bss` | 476 | |
| `.stack` | 267,256 | everything left over: there is no heap yet |

### 4b. Device log checks (`MEM` lines)

Format (`firmware/x4-quire/src/mem.rs`; extend it, don't change it, when the heap lands):

```text
MEM phase=<name> static=<B> stack_total=<B> stack_hwm=<B> stack_free=<B> heap=n/a
```

| ID | Tag | Check | Pass criteria |
|---|---|---|---|
| MEM-D1 | DEV-AUTO | `phase=boot` | `static` ≤ 56 KB |
| MEM-D2 | DEV-AUTO | `stack_hwm` at `buttons`, `display`, `spi`, `end` | Record. It must stay ≤ 16 KB so the future heap can take the rest. Stack painting runs at boot; `hwm` is the deepest use since then. |
| MEM-D3 | BLOCKED (heap) | Add `heap_used`, `heap_free` and `heap_min_free` (from the allocator's stats) to the same line, and log at phases `grid_render`, `cover_ingest`, `image_page`, `page_turn×50`, `wifi_on`, `upload`, `sync`, `wifi_off` | `heap_min_free` ≥ 16 KB at every phase; 50 page turns cause no growth (> 256 B); after `wifi_off`, free heap is within 1 KB of before `wifi_on` |
| MEM-D4 | DEV-MAN | 2 h soak: auto page-turn every 5 s (a test build pressing "Right") | No panic or reset; `MEM` lines flat |

### 4c. Host peak-heap budgets (`memory_budget.rs`, measured)

Thread-local counting allocator; inputs are allocated outside the measured
region. Host pointers are 64-bit, so struct- and String-heavy figures
over-estimate the device; pixel buffers are 1:1. Budgets: **64 KB** for one
reading-path operation (Wi-Fi off), **8 KB** for Wi-Fi-session paths (the
radio stack owns most of the heap then).

| ID | Hotspot | Peak | Budget | Status |
|---|---|---|---|---|
| MEM-H1 | Cover 600×900 → 136×204, Threshold / Bayer (excl. source) | 31,212 B | 48 KB | pass |
| MEM-H1 | Same, Floyd–Steinberg | **86,700 B** | 48 KB | `ignored` F6 |
| MEM-H1b | Decoded 600×900 source that must exist *before* scaling | **540,000 B** | — | documents F2 |
| MEM-H2 | Inline 1200×1600 → full content box | **777,600 B** | 64 KB | `ignored` F2 |
| MEM-H2b | Inline 800×600 → 432×324, Bayer | **157,464 B** | 64 KB | `ignored` F2 |
| MEM-H3 | `fallback_cover` | 3,724 B | 8 KB | pass |
| MEM-H4 | Grid page, 9 thumbnails decoded one at a time | 3,468 B | 8 KB | pass |
| MEM-H5 | EPUB open + paginate 3 chapters | 47,028 B | 64 KB | pass |
| MEM-H5b | Paginate a 2000-paragraph chapter (174 pages) vs 5 pages | 46,692 vs 46,278 B | flat | pass (bounded) |
| MEM-H6 | `Epub::open`, 100-item spine | see test output | 64 KB | pass |
| MEM-H6b | `Epub::open`, 300-item spine | **73,557 B** | 64 KB | `ignored` F7 |
| MEM-H7 | Multipart stream, 64 KB and 1 MB uploads | 296 B both | 8 KB | pass (size-independent) |
| MEM-H8 | Hardcover request + parse + 16-entry queue | 1,681 B | 8 KB | pass |

---

## 5. Findings to resolve before v1

| # | Severity | Finding | Evidence | Suggested resolution |
|---|---|---|---|---|
| F1 | **Blocker** | No JPEG/PNG decoder in `quire-core`: every real cover falls back, and inline images can't render (SPEC features 2 and 3) | E2E-2; tests use a PGM stand-in | Add a streaming no_std decoder, proposed per AGENT rule 1 |
| F2 | **Blocker** | `scale_and_dither` needs the whole decoded source **and** allocates the whole scaled gray frame | MEM-H1b/H2/H2b | Row-streaming decode → scale → dither into packed output (2–3 row buffers) |
| F3 | High | `MpParser` calls `sink.write` once per body byte; `feed()` also collapses NotEpub/HeaderTooLong into `BadRequest`, so the UI can't say why an upload failed | XFER-H6 (1 B × 44,146) | Emit body slices; preserve the inner error. Meanwhile, buffer ≥ 512 B in the firmware sink. |
| F4 | High | `MpParser` accepts a part with no filename, doesn't sanitize paths, and rejects `.EPUB` | XFER-H2/H4 | Firmware applies `support::sanitize_filename`, or move that rule into core |
| F5 | Medium | Cache records carry no checksum: an in-record byte flip decodes as different text | E2E-5 `FlipMiddle` | CRC32 per record in `CACHE_VERSION` 2 |
| F6 | Medium | Floyd–Steinberg keeps a full-frame `i16` error buffer | MEM-H1 FS | Two-row error buffer, or Bayer for covers |
| F7 | Medium | `Epub::open` holds every spine path as an owned String (the manifest is no longer kept) | MEM-H6b; worst real book 79 KB host peak, was 380 KB | Store spine as zip-entry indices |
| F8 | Low | EPUB metadata keeps up to 256 B, but `BookMeta` rejects > 96 B (`TooLong`) | — | Indexer truncates, as `support` does |
| F9 | Medium | No persisted mapping from book hash to Hardcover id | SYNC-D1 | Cache record for the lookup result |
| F10 | **Blocker** | Firmware has no heap allocator, storage or net layer; `quire-core` needs `alloc` | `storage.rs`/`net.rs` are empty | Heap allocator + `storage.rs` + `net.rs`; unblocks every BLOCKED row |
| F11 | Unverified HW | Whether SSD1677 RAM 0x26 survives `init()` after deep sleep | DSP-4 OP | If FAIL: force a full refresh on the first update after wake |
| F12 | Note | One SPI config shared by two devices; any re-clock must restore `board::spi_config(DISPLAY_SPI_HZ)` | SPI-1/2 | Keep all bus re-clocking inside the SD driver's init |
| F13 | Note | The devshell lacks the RISC-V target and `espflash` | — | `targets = [ "riscv32imc-unknown-none-elf" ]` in `flake.nix` |

## 6. Hardware vs `cargo test` boundary

Only observable on a physical X4: refresh timing and BUSY behaviour,
ghosting, orientation, RAM retention across sleep (F11), SPI signal
integrity and card compatibility, real ladder voltages, ADC noise and contact
bounce, power-key polarity, battery divider ratio, USB-detect polarity, stack
depth, heap behaviour, Wi-Fi power-down, TLS memory, and real throughput.

Covered by `cargo test`: ladder decode/debounce logic (the firmware's own
`input.rs`), EPUB parsing, pagination, cache codecs and recovery rules,
upload streaming, the delete/index/grid flow, the offline sync queue, and
peak-heap budgets for every quire-core hotspot.

## 7. v1 sign-off

- [ ] `cargo test`: 0 failures
- [ ] `cargo test -- --ignored`: 0 failures (F2, F3, F6, F7 fixed or waived)
- [ ] F1 and F10 resolved; every BLOCKED row executed
- [ ] `diag` on 2 units × 3 runs: no `FAIL`; every DEV-OP verdict `PASS`
- [ ] Ladder centres in `input.rs` replaced with measured values (BTN-2 margin ≥ 100)
- [ ] DEV-MAN rows recorded (cards, multimeter readings, soak result)
