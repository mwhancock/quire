# AGENT.md — Coding Rules for Quire

## Verified Xteink X4 Hardware Constraints (Do Not Guess or Override)

- **MCU:** ESP32-C3 (RISC-V, 160 MHz, ~380-400 KB SRAM, NO PSRAM, 16 MB Flash)
- **Display:** 480x800 portrait E-Ink, controller `SSD1677`
- **Shared SPI Bus:** `SCLK=GPIO8`, `MOSI=GPIO10`, `MISO=GPIO7`
- **Display Control:** `EPD_CS=GPIO21`, `EPD_DC=GPIO4`, `EPD_RST=GPIO5`, `EPD_BUSY=GPIO6`
- **SD Card:** `SD_CS=GPIO12` (shares SPI bus with SSD1677)
- **Buttons:** Power = `GPIO3`; 6 directional/action buttons = resistor ladder on ADC `GPIO1` and `GPIO2`
- **Battery / USB:** Battery ADC = `GPIO0`, USB detect = `GPIO20`

## Mandatory Rules

1. **No Hallucinated APIs:** Use only crates already in `Cargo.toml` or propose minimal additions with a 1-line reason first.
2. **Bounded Memory:** Never allocate buffers proportional to whole-file/upload sizes; stream in small chunks.
3. **Host-First Logic & Tests:** Put hardware-independent code in `quire-core`. Include `#[cfg(test)]` unit tests in every module and integration tests using `tempfile` for multi-module workflows.
4. **Minimal Scope:** Edit only the files requested for the current task. Keep explanations concise.
