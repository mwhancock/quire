# DECISIONS.md

1. **Workspace Split (`quire-core`, `quire-sim-tests`, `x4-quire`):**
   - `quire-core` holds host-testable parsing, pagination, image scaling/dithering, cover grid/fallback generation, binary cache codecs, multipart upload parsing, and Hardcover GraphQL payloads.
   - `quire-sim-tests` runs end-to-end integration tests against a `tempfile` simulated SD card.
   - `x4-quire` connects `quire-core` to X4 hardware (`esp-hal`, `SSD1677`, shared SPI SD card, ADC resistor-ladder buttons, Wi-Fi).

2. **SD-First Caching (Inspired by CrossPoint / CrossInk):**
   - Because the ESP32-C3 has ~380-400 KB SRAM and no PSRAM, store cached artifacts per book under `.quire/cache/<content_hash>/`.
   - Include a `CACHE_VERSION: u8` header on cached binary records so schema changes invalidate cleanly without complex migration code.
   - Stream files, images, and HTTP uploads in small bounded chunks.

3. **Shared Image Pipeline & Pre-Rendered Covers:**
   - Reuse one scaling + dithering pipeline for both cover grid thumbnails and in-book images.
   - Pre-render cover thumbnails on ingest so grid navigation is fast and never decodes images on the fly.

4. **On-Demand Networking:**
   - Keep Wi-Fi off during normal reading to conserve battery and free RAM. Enable only in Transfer Mode or Hardcover Sync.
