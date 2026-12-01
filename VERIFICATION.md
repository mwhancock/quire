# VERIFICATION.md — Quire v1 System Verification & Integration Test Plan

Quire v1 is ready only when every check below passes, or carries a written
waiver, on **two physical X4 units** and in `cargo test`.

## 0. How to run

| Where | Command | Output |
|---|---|---|
| Host (CI) | `cargo test` | all HOST checks; open findings show as `ignored, F<n>: …`. Needs `mkfs.fat`/`fsck.fat` (in the devshell) |
| Host, blockers | `cargo test -- --ignored` | the F-tests; **must all pass before v1** |
| Host, memory table | `cargo test -p quire-sim-tests --test memory_budget -- --nocapture --test-threads=1` | `MEM-H*` peak/budget lines |
| Device suite | `cd firmware/x4-quire && cargo run --release --features diag \| tee diag.log` | `DIAG …` / `MEM …` lines |
| Device suite + SD write | `cargo run --release --features diag-sd-write` | adds SPI-3. **Scratch card only.** |
| Firmware | `cargo run --release` | the reader; logs presses and timings (used by BTN-M*, §2, §3) |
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
> `which espflash`. Flash from `firmware/x4-quire`, naming the port because
> espflash cannot prompt when its output is piped:
> `ESPFLASH_PORT=/dev/ttyACM0 cargo run --release --features diag 2>&1 | tee ../../diag.log`.
> A device that is switched off does not appear over USB: press Power first.

### Where each check runs

| Tag | Meaning |
|---|---|
| **HOST** | Automated in `cargo test`; no hardware. |
| **DEV-AUTO** | `diag` build decides PASS/FAIL itself from timings and readings. |
| **DEV-OP** | `diag` build asks the operator: **Confirm** = OK, **Back** = defect, 20 s timeout = `MANUAL`. |
| **DEV-MAN** | Manual procedure with external equipment or physical action; record the result by hand. |
| **BLOCKED** | Needs firmware that doesn't exist yet (`net.rs`, Hardcover sync). The procedure is defined here so it is ready to run. |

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
| SPI-B1 | DEV-MAN | Normal firmware: read for 500 page turns, so card reads and position saves interleave with refreshes | No `save failed`/`display refresh failed` lines; books unchanged on a PC; `fsck.vfat -n` clean |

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

## 2. Library, reading and power

### 2a. Card layout (DECISIONS 5-7)

Books are any `.epub` on the card, outside dot folders. Everything Quire
writes is under `QUIRE/`, with 8.3 names:

```text
QUIRE/CACHE/<book id>/PROGA.BIN, PROGB.BIN   reading position (two slots)
QUIRE/LASTA.BIN, LASTB.BIN                   last-read book
QUIRE/THUMB/<hash>.BIN, BUSY.BIN             cover thumbnails, work marker
```

### 2b. Host

| ID | Test file | Check |
|---|---|---|
| LIB-H1 | `library_scan` | Whole-card scan: finds books in any folder, skips hidden ones, depth limit |
| READ-H1 | `reader` | Sliding window: pages match plain pagination, forward reading never reloads, wandering back and forth stays consistent, empty chapters skipped, saved positions resume |
| STORE-H1 | `progress_fat` | The firmware's `progress.rs` on a real FAT32 image: positions, last-read book and thumbnails survive remounts and `fsck.fat` is clean |
| STORE-H2 | `progress_fat` | Power cut after every block write keeps the old or new record; nothing is created outside `QUIRE/` |
| PIC-H1 | `quire-core` `picture`, `reader` | JPEG fit, dithering and drawing; damaged data errors without panicking; slots sized from the picture |
| THUMB-H1 | `thumbs` | Cover or title thumbnail; stopping at any read yields nothing; a record only matches its own book |
| — | `cache_invalidation`, `full_book_lifecycle` | Record codecs in `quire-core`. Several (`BookMeta`, layout records) are not yet used by the firmware |

### 2c. Device (normal firmware)

| ID | Procedure | Pass criteria |
|---|---|---|
| LIB-D1 | Boot with the library | Grid appears; `scan` line reports the expected count with `skipped_dirs: 0` |
| LIB-D2 | Leave the grid until caching finishes, then page through it | `covers: all N cached`; cached pages appear quickly; presses register while caching |
| LIB-D3 | Back, then Back again | List and grid swap, keeping the selection |
| READ-D1 | Read across several chapter breaks, then page back 10+ pages | No lost or repeated pages; no crash; `heap free` stays well above 0 |
| READ-D2 | Open the largest books (long spine, heavy illustration) | Each opens and turns |
| PIC-D1 | A map and a full-page illustration | Four distinct grays; nothing left behind on the next page |
| STORE-D1 | Turn pages, wait 3 s, power-cycle; repeat leaving with Back | Same page both times |
| STORE-D2 | Pull power during reading, 10 times | Resumes at the same page or one saved just before; never fails to boot |
| PWR-D1 | Hold Power from the grid and from a book, on battery and on USB | Cover (or title) shown; stays off; a short press wakes it on battery |
| PWR-D2 | Wake after switching off | Last-read book reopens at the saved page |
| PWR-D3 | Leave it 10 minutes (after covers are cached) | Switches itself off |

Informally confirmed on one unit (2026-12-01): LIB-D1/D2/D3, READ-D1, PIC-D1,
STORE-D1, PWR-D1, PWR-D2. Not recorded as sign-off runs.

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

### 3b. Device — BLOCKED (`net.rs`, F10)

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

### 4a. Static budget (measured, release builds)

| Region | Normal | `diag-sd-write` | Note |
|---|---|---|---|
| `.data` | 49,952 | 49,852 | includes the **48,000 B framebuffer** (initialised to 0xFF) |
| `.bss` | 197,288 | 476 | normal build: the **192 KB heap** |
| `.stack` | 67,704 | 267,256 | everything left over |

### 4b. Device log checks (`MEM` lines)

Format (`firmware/x4-quire/src/mem.rs`; extend it, don't change it, when the heap lands):

```text
MEM phase=<name> static=<B> stack_total=<B> stack_hwm=<B> stack_free=<B> heap=n/a
```

| ID | Tag | Check | Pass criteria |
|---|---|---|---|
| MEM-D1 | DEV-AUTO | `phase=boot` | `static` ≤ 56 KB |
| MEM-D2 | DEV-AUTO | `stack_hwm` at `buttons`, `display`, `spi`, `end` | Record. It must stay ≤ 16 KB so the future heap can take the rest. Stack painting runs at boot; `hwm` is the deepest use since then. |
| MEM-D3 | DEV-MAN / BLOCKED (Wi-Fi) | Normal firmware logs `heap free` on `open`, `turn` and `cover` lines. Add phases `wifi_on`, `upload`, `sync`, `wifi_off` with the transfer screen | Free heap never below 16 KB; 50 page turns cause no growth; after `wifi_off`, within 1 KB of before `wifi_on` |
| MEM-D5 | BLOCKED | Measure stack high-water mark in the normal firmware (diag only covers its own paths) | ≤ 48 KB of the ~66 KB available |
| MEM-D4 | DEV-MAN | 2 h soak: auto page-turn every 5 s (a test build pressing "Right") | No panic or reset; `MEM` lines flat |

### 4c. Host peak-heap budgets (`memory_budget.rs`, measured)

Thread-local counting allocator; inputs are allocated outside the measured
region. Host pointers are 64-bit, so struct- and String-heavy figures
over-estimate the device; pixel buffers are 1:1.

| ID | Hotspot | Peak | Budget | Status |
|---|---|---|---|---|
| MEM-H1 | 480×800 JPEG drawn full screen / text area / thumbnail | 16,004 / 15,524 / 8,584 B | 24 KB | pass |
| MEM-H3 | `fallback_cover` | 3,724 B | 8 KB | pass |
| MEM-H4 | Grid page, 9 thumbnails decoded one at a time | 3,468 B | 8 KB | pass |
| MEM-H5 | EPUB open + paginate 3 chapters | 46,869 B | 64 KB | pass |
| MEM-H5b | 2000-paragraph chapter (174 pages) vs 5 pages | 46,575 vs 46,161 B | flat | pass (bounded) |
| MEM-H6 | `Epub::open`, 100-item spine | 52,940 B | 64 KB | pass |
| MEM-H6b | `Epub::open`, 300-item spine | 73,557 B | 64 KB | `ignored` F7 |
| MEM-H7 | Multipart stream, 64 KB and 1 MB uploads | 296 B both | 8 KB | pass (size-independent) |
| MEM-H8 | Hardcover request + parse + 16-entry queue | 1,681 B | 8 KB | pass |

---

## 5. Findings

### Open

| # | Severity | Finding | Suggested resolution |
|---|---|---|---|
| F3 | High | `MpParser` calls `sink.write` once per body byte; `feed()` also collapses NotEpub/HeaderTooLong into `BadRequest` (XFER-H6) | Emit body slices; preserve the inner error |
| F4 | High | `MpParser` accepts a part with no filename, doesn't sanitize paths, and rejects `.EPUB` | Move the rule into core; uploads also need 8.3 names (DECISIONS 6) |
| F7 | Low | `Epub::open` holds every spine path as an owned String. The manifest is no longer kept (worst real book 79 KB host peak, was 380 KB) | Store spine as zip-entry indices |
| F9 | Medium | No persisted mapping from book to Hardcover id | Cache record for the lookup result |
| F10 | **Blocker** | No network layer (`net.rs`); heap and storage are done | Wi-Fi transfer, then sync |
| F14 | Medium | Intermittent heavy ghosting/artifacts seen on device, not tied to the clean interval. Cause unknown | Photograph and note screen, power source and last action when it happens |
| F15 | Low | Rapid presses can be missed during blocking work | Compare with CrossPoint (back burner) |
| F16 | Low | SVG, PNG and progressive JPEG pictures show a placeholder (none but SVG in the surveyed library) | Decoders when needed |
| F17 | Low | SPI-3 (card writes interleaved with refreshes) has never been run | `diag-sd-write` on a scratch card |

### Resolved or superseded

| # | Outcome |
|---|---|
| F1, F2, F6 | JPEG drawn row by row in ~16 KB (`picture.rs`); `image_ops` is no longer used by the firmware |
| F5 | Position, last-book and thumbnail records are CRC-checked; the codecs without checksums are unused by the firmware |
| F8 | `BookMeta` is not used by the firmware |
| F11 | Waking is a fresh boot that begins with a full refresh |
| F12 | Note stands: keep bus re-clocking inside SD init |
| F13 | The devshell provides the RISC-V target, `espflash` and `dosfstools` |

---

## 6. Hardware vs `cargo test` boundary

Only observable on a physical X4: refresh timing and BUSY behaviour,
ghosting, orientation, RAM retention across sleep (F11), SPI signal
integrity and card compatibility, real ladder voltages, ADC noise and contact
bounce, power-key polarity, battery divider ratio, USB-detect polarity, stack
depth, heap behaviour, Wi-Fi power-down, TLS memory, and real throughput.

Covered by `cargo test`: ladder decode/debounce logic (the firmware's own
`input.rs`), EPUB parsing, pagination, cache codecs and recovery rules,
page window, card writes against FAT32, picture drawing, upload streaming,
the offline sync queue, and
peak-heap budgets for every quire-core hotspot.

## 7. v1 sign-off

- [ ] `cargo test`: 0 failures
- [ ] `cargo test -- --ignored`: 0 failures (F3, F7 fixed or waived)
- [ ] F10 resolved; every BLOCKED row executed
- [ ] §2c device rows recorded as passes
- [ ] `diag` on 2 units × 3 runs: no `FAIL`; every DEV-OP verdict `PASS`
- [ ] Ladder centres in `input.rs` confirmed on each unit (BTN-2 margin ≥ 100; one unit passed with margins ≥ 381)
- [ ] DEV-MAN rows recorded (cards, multimeter readings, soak result)
