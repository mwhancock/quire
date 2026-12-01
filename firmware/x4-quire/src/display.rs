//! SSD1677 e-ink driver for the X4's 480x800 portrait panel.
//!
//! The controller is natively 800 (source/X) x 480 (gate/Y). The framebuffer
//! is stored in that native layout (1 bpp, MSB = leftmost, 1 = white) so full
//! frames stream to RAM in one write; drawing APIs take portrait coordinates.
//!
//! Refresh model:
//! - RAM 0x24 holds the new image, RAM 0x26 the previously displayed one.
//! - Full refresh (0x22=0xF7) ignores 0x26 and runs the full OTP waveform.
//! - Partial refresh (0x22=0xFC, display mode 2) drives only pixels that differ
//!   between 0x24 and 0x26, then 0x26 is re-synced with the new content.

use embedded_graphics::{
    pixelcolor::BinaryColor,
    prelude::{Dimensions, DrawTarget, OriginDimensions, Point, Size},
    primitives::Rectangle,
    Pixel,
};
use embedded_hal::{
    delay::DelayNs,
    digital::{InputPin, OutputPin},
    spi::SpiDevice,
};

use crate::gray_lut::FACTORY_GRAY;

/// Portrait size exposed to the rest of the firmware.
pub const WIDTH: u32 = 480;
pub const HEIGHT: u32 = 800;

/// Native controller geometry.
const NATIVE_W: u32 = 800;
const NATIVE_H: u32 = 480;
const ROW_BYTES: usize = (NATIVE_W / 8) as usize;
pub const BUFFER_LEN: usize = ROW_BYTES * NATIVE_H as usize; // 48_000 bytes

const FULL_REFRESH_TIMEOUT_MS: u32 = 10_000;
const PARTIAL_REFRESH_TIMEOUT_MS: u32 = 3_000;
const RESET_TIMEOUT_MS: u32 = 1_000;

mod cmd {
    pub const DRIVER_OUTPUT: u8 = 0x01;
    pub const BOOSTER_SOFT_START: u8 = 0x0C;
    #[allow(dead_code)]
    pub const DEEP_SLEEP: u8 = 0x10;
    pub const DATA_ENTRY_MODE: u8 = 0x11;
    pub const SW_RESET: u8 = 0x12;
    pub const TEMP_SENSOR: u8 = 0x18;
    pub const WRITE_TEMP: u8 = 0x1A;
    pub const MASTER_ACTIVATION: u8 = 0x20;
    pub const UPDATE_CTRL1: u8 = 0x21;
    pub const UPDATE_CTRL2: u8 = 0x22;
    pub const WRITE_RAM_BW: u8 = 0x24;
    pub const WRITE_RAM_PREV: u8 = 0x26;
    pub const WRITE_LUT: u8 = 0x32;
    pub const GATE_VOLTAGE: u8 = 0x03;
    pub const SOURCE_VOLTAGE: u8 = 0x04;
    pub const WRITE_VCOM: u8 = 0x2C;
    pub const BORDER_WAVEFORM: u8 = 0x3C;
    pub const RAM_X_RANGE: u8 = 0x44;
    pub const RAM_Y_RANGE: u8 = 0x45;
    pub const RAM_X_COUNTER: u8 = 0x4E;
    pub const RAM_Y_COUNTER: u8 = 0x4F;
}

/// Payloads are surfaced through `Debug` in logs.
#[derive(Debug)]
#[allow(dead_code)]
pub enum Error<E> {
    Spi(E),
    /// Toggling DC/RST or reading BUSY failed.
    Pin,
    /// BUSY stayed high past the timeout for the named operation.
    BusyTimeout(&'static str),
}

/// A native-coordinate rectangle, X aligned to whole bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NativeWindow {
    x: u32, // multiple of 8
    y: u32,
    w: u32, // multiple of 8
    h: u32,
}

impl NativeWindow {
    const FULL: Self = Self {
        x: 0,
        y: 0,
        w: NATIVE_W,
        h: NATIVE_H,
    };

    /// Convert a portrait rectangle into the native window that covers it.
    fn from_portrait(r: &Rectangle) -> Option<Self> {
        let r = r.intersection(&Rectangle::new(Point::zero(), Size::new(WIDTH, HEIGHT)));
        let br = r.bottom_right()?;
        // Two corners -> native, then normalise.
        let (ax, ay) = to_native(r.top_left.x as u32, r.top_left.y as u32);
        let (bx, by) = to_native(br.x as u32, br.y as u32);
        let (x0, x1) = (ax.min(bx), ax.max(bx));
        let (y0, y1) = (ay.min(by), ay.max(by));
        let x0 = x0 & !7;
        let x1 = (x1 | 7).min(NATIVE_W - 1);
        Some(Self {
            x: x0,
            y: y0,
            w: x1 - x0 + 1,
            h: y1 - y0 + 1,
        })
    }
}

/// Portrait (x, y) -> native (x, y). Portrait is the native panel rotated
/// 90°. HARDWARE CHECK: if the splash appears mirrored or upside down, change
/// this mapping only; everything else derives from it.
#[inline]
fn to_native(px: u32, py: u32) -> (u32, u32) {
    (py, NATIVE_H - 1 - px)
}

/// A panel operation that has been started and not yet finished. Do not draw
/// or send anything else to the panel until it is passed to `finish`.
#[must_use]
pub struct Pending {
    /// Window to copy into the "previous" RAM once the panel is idle.
    sync_prev: Option<NativeWindow>,
    timeout_ms: u32,
    what: &'static str,
}

impl Pending {
    #[allow(dead_code)] // the diag build only uses the blocking calls
    pub fn timeout_ms(&self) -> u32 {
        self.timeout_ms
    }
}

pub struct Ssd1677<'a, SPI, DC, RST, BUSY, D> {
    spi: SPI,
    dc: DC,
    rst: RST,
    busy: BUSY,
    delay: D,
    buf: &'a mut [u8; BUFFER_LEN],
    asleep: bool,
    /// The panel shows a gray image, which a differential update can't follow.
    gray_on_panel: bool,
}

impl<'a, SPI, DC, RST, BUSY, D> Ssd1677<'a, SPI, DC, RST, BUSY, D>
where
    SPI: SpiDevice,
    DC: OutputPin,
    RST: OutputPin,
    BUSY: InputPin,
    D: DelayNs,
{
    pub fn new(
        spi: SPI,
        dc: DC,
        rst: RST,
        busy: BUSY,
        delay: D,
        buf: &'a mut [u8; BUFFER_LEN],
    ) -> Self {
        Self {
            spi,
            dc,
            rst,
            busy,
            delay,
            buf,
            asleep: true,
            gray_on_panel: false,
        }
    }

    /// Hardware reset + controller configuration. Call before any refresh
    /// and again after `sleep()`.
    pub fn init(&mut self) -> Result<(), Error<SPI::Error>> {
        self.rst.set_low().map_err(|_| Error::Pin)?;
        self.delay.delay_ms(10);
        self.rst.set_high().map_err(|_| Error::Pin)?;
        self.delay.delay_ms(10);

        self.command(cmd::SW_RESET, &[])?;
        self.wait_idle(RESET_TIMEOUT_MS, "sw reset")?;

        self.command(cmd::TEMP_SENSOR, &[0x80])?; // internal sensor
        self.command(cmd::BOOSTER_SOFT_START, &[0xAE, 0xC7, 0xC3, 0xC0, 0x80])?;
        let gates = (NATIVE_H - 1) as u16;
        // Gate count, then SM=1 (interlaced gate scan) for this panel.
        self.command(cmd::DRIVER_OUTPUT, &[gates as u8, (gates >> 8) as u8, 0x02])?;
        self.command(cmd::BORDER_WAVEFORM, &[0x01])?;
        self.asleep = false;
        Ok(())
    }

    // ── Drawing (portrait coordinates) ─────────────────────────────────────

    pub fn clear_buffer(&mut self, color: BinaryColor) {
        self.buf.fill(if color.is_on() { 0x00 } else { 0xFF });
    }

    /// `On` = black ink, `Off` = white paper.
    #[inline]
    pub fn set_pixel(&mut self, x: u32, y: u32, color: BinaryColor) {
        if x >= WIDTH || y >= HEIGHT {
            return;
        }
        let (nx, ny) = to_native(x, y);
        let idx = ny as usize * ROW_BYTES + (nx / 8) as usize;
        let bit = 0x80u8 >> (nx % 8);
        if color.is_on() {
            self.buf[idx] &= !bit;
        } else {
            self.buf[idx] |= bit;
        }
    }

    // ── Refresh ─────────────────────────────────────────────────────────────

    /// Full-waveform refresh of the whole panel (clears ghosting, ~4 s).
    #[allow(dead_code)] // blocking form, used by the diag build
    pub fn refresh_full(&mut self) -> Result<(), Error<SPI::Error>> {
        let pending = self.start_full()?;
        self.finish(pending)
    }

    /// `refresh_full` without waiting for the panel.
    pub fn start_full(&mut self) -> Result<Pending, Error<SPI::Error>> {
        self.ensure_awake()?;
        self.gray_on_panel = false;
        let win = NativeWindow::FULL;
        self.write_window(cmd::WRITE_RAM_BW, win)?;
        // Seed the "previous" RAM so the next partial refresh diffs correctly.
        self.write_window(cmd::WRITE_RAM_PREV, win)?;
        // Bypass RAM 0x26 (treat as 0) so the full waveform ignores it.
        self.command(cmd::UPDATE_CTRL1, &[0x40, 0x00])?;
        // Clock+analog on, load temp+LUT, display mode 1, then power down.
        self.command(cmd::UPDATE_CTRL2, &[0xF7])?;
        self.command(cmd::MASTER_ACTIVATION, &[])?;
        Ok(Pending {
            sync_prev: None,
            timeout_ms: FULL_REFRESH_TIMEOUT_MS,
            what: "full refresh",
        })
    }

    /// Whole-panel clean in about half the time of `start_full`: telling the
    /// controller the panel is hot (90 C) selects a shorter waveform. Sequence
    /// as used by CrossPoint on the X4 (freeink-sdk `Ssd1677Driver`).
    #[allow(dead_code)] // the diag build measures the full waveform only
    pub fn start_half(&mut self) -> Result<Pending, Error<SPI::Error>> {
        self.ensure_awake()?;
        self.gray_on_panel = false;
        let win = NativeWindow::FULL;
        self.write_window(cmd::WRITE_RAM_BW, win)?;
        self.write_window(cmd::WRITE_RAM_PREV, win)?;
        self.command(cmd::UPDATE_CTRL1, &[0x40, 0x00])?;
        self.command(cmd::BORDER_WAVEFORM, &[0xC0])?;
        self.command(cmd::WRITE_TEMP, &[0x5A])?;
        // Like the full sequence, but without reading the temperature sensor.
        self.command(cmd::UPDATE_CTRL2, &[0xD7])?;
        self.command(cmd::MASTER_ACTIVATION, &[])?;
        Ok(Pending {
            sync_prev: None,
            timeout_ms: FULL_REFRESH_TIMEOUT_MS,
            what: "half refresh",
        })
    }

    /// Fast partial refresh of the portrait `area` (whole-byte aligned on the
    /// native X axis). Leaves the analog supply on for quick follow-ups; call
    /// `power_off()` once the screen is idle.
    #[allow(dead_code)] // blocking form, used by the diag build
    pub fn refresh_partial(&mut self, area: &Rectangle) -> Result<(), Error<SPI::Error>> {
        match self.start_partial(area)? {
            Some(pending) => self.finish(pending),
            None => Ok(()),
        }
    }

    /// `refresh_partial` without waiting. `None`: `area` is off screen.
    pub fn start_partial(
        &mut self,
        area: &Rectangle,
    ) -> Result<Option<Pending>, Error<SPI::Error>> {
        let Some(win) = NativeWindow::from_portrait(area) else {
            return Ok(None);
        };
        // Only a whole-panel clean can replace a gray image.
        if self.gray_on_panel {
            return self.start_half().map(Some);
        }
        self.ensure_awake()?;
        self.write_window(cmd::WRITE_RAM_BW, win)?;
        // Use RAM 0x26 normally (as the previous image).
        self.command(cmd::UPDATE_CTRL1, &[0x00, 0x00])?;
        // Clock+analog on, load temp+LUT, display mode 2, keep power on.
        self.command(cmd::UPDATE_CTRL2, &[0xFC])?;
        self.command(cmd::MASTER_ACTIVATION, &[])?;
        Ok(Some(Pending {
            sync_prev: Some(win),
            timeout_ms: PARTIAL_REFRESH_TIMEOUT_MS,
            what: "partial refresh",
        }))
    }

    // ── Four-level gray ─────────────────────────────────────────────────────
    //
    // Draw the frame twice, giving each pixel bit 0 and then bit 1 of its
    // level (0 = black .. 3 = white), and send each as a plane before calling
    // `start_gray`. Black-and-white content is the same in both.

    /// Send the framebuffer as the low (`false`) or high (`true`) bit plane.
    #[allow(dead_code)] // not used by the diag build
    pub fn write_gray_plane(&mut self, high: bool) -> Result<(), Error<SPI::Error>> {
        self.ensure_awake()?;
        let ram = if high {
            cmd::WRITE_RAM_PREV
        } else {
            cmd::WRITE_RAM_BW
        };
        self.set_ram_window(NativeWindow::FULL)?;
        self.command(ram, &[])?;
        self.dc.set_high().map_err(|_| Error::Pin)?;
        // The waveform takes 11 as black, the inverse of the level bits.
        let mut chunk = [0u8; 128];
        for part in self.buf.chunks(chunk.len()) {
            for (out, &byte) in chunk.iter_mut().zip(part) {
                *out = !byte;
            }
            self.spi.write(&chunk[..part.len()]).map_err(Error::Spi)?;
        }
        Ok(())
    }

    /// Show the two planes. Sequence and waveform as CrossPoint's X4 driver
    /// (`Ssd1677Driver::displayGray`, factory mode).
    #[allow(dead_code)] // not used by the diag build
    pub fn start_gray(&mut self) -> Result<Pending, Error<SPI::Error>> {
        let (waveform, volts) = FACTORY_GRAY.split_at(105);
        self.command(cmd::WRITE_LUT, waveform)?;
        self.command(cmd::GATE_VOLTAGE, &volts[..1])?;
        self.command(cmd::SOURCE_VOLTAGE, &volts[1..4])?;
        self.command(cmd::WRITE_VCOM, &volts[4..])?;
        self.command(cmd::BORDER_WAVEFORM, &[0xC0])?;
        // Use both RAMs (undo a clean's bypass of RAM 0x26).
        self.command(cmd::UPDATE_CTRL1, &[0x00, 0x00])?;
        // Clock and analog on, display with the waveform just loaded.
        self.command(cmd::UPDATE_CTRL2, &[0xCC])?;
        self.command(cmd::MASTER_ACTIVATION, &[])?;
        self.gray_on_panel = true;
        Ok(Pending {
            sync_prev: None,
            timeout_ms: FULL_REFRESH_TIMEOUT_MS,
            what: "gray refresh",
        })
    }

    /// Turn off the clock and analog supply left on by `refresh_partial`.
    pub fn power_off(&mut self) -> Result<(), Error<SPI::Error>> {
        match self.start_power_off()? {
            Some(pending) => self.finish(pending),
            None => Ok(()),
        }
    }

    /// `power_off` without waiting. `None`: the panel is in deep sleep.
    pub fn start_power_off(&mut self) -> Result<Option<Pending>, Error<SPI::Error>> {
        if self.asleep {
            return Ok(None);
        }
        self.command(cmd::UPDATE_CTRL2, &[0x83])?;
        self.command(cmd::MASTER_ACTIVATION, &[])?;
        Ok(Some(Pending {
            sync_prev: None,
            timeout_ms: RESET_TIMEOUT_MS,
            what: "power off",
        }))
    }

    /// Whether the panel is still working on a started operation.
    pub fn is_busy(&mut self) -> Result<bool, Error<SPI::Error>> {
        self.busy.is_high().map_err(|_| Error::Pin)
    }

    /// Wait (if still needed) for a started operation and complete it.
    pub fn finish(&mut self, pending: Pending) -> Result<(), Error<SPI::Error>> {
        self.wait_idle(pending.timeout_ms, pending.what)?;
        match pending.sync_prev {
            Some(win) => self.write_window(cmd::WRITE_RAM_PREV, win),
            None => Ok(()),
        }
    }

    /// Deep sleep (RAM retained only by our framebuffer). Needs `init()` to wake.
    #[allow(dead_code)] // for power-button handling
    pub fn sleep(&mut self) -> Result<(), Error<SPI::Error>> {
        self.power_off()?;
        self.command(cmd::DEEP_SLEEP, &[0x01])?;
        self.asleep = true;
        Ok(())
    }

    // ── Low level ───────────────────────────────────────────────────────────

    fn ensure_awake(&mut self) -> Result<(), Error<SPI::Error>> {
        if self.asleep {
            self.init()?;
        }
        Ok(())
    }

    fn command(&mut self, c: u8, data: &[u8]) -> Result<(), Error<SPI::Error>> {
        self.dc.set_low().map_err(|_| Error::Pin)?;
        self.spi.write(&[c]).map_err(Error::Spi)?;
        if !data.is_empty() {
            self.dc.set_high().map_err(|_| Error::Pin)?;
            self.spi.write(data).map_err(Error::Spi)?;
        }
        Ok(())
    }

    /// Set the RAM window and stream that region of the framebuffer into `ram`.
    fn write_window(&mut self, ram: u8, win: NativeWindow) -> Result<(), Error<SPI::Error>> {
        self.set_ram_window(win)?;
        self.command(ram, &[])?;
        self.dc.set_high().map_err(|_| Error::Pin)?;
        let (b0, b1) = ((win.x / 8) as usize, ((win.x + win.w) / 8) as usize);
        if win == NativeWindow::FULL {
            return self.spi.write(&self.buf[..]).map_err(Error::Spi);
        }
        for row in win.y..win.y + win.h {
            let start = row as usize * ROW_BYTES;
            self.spi
                .write(&self.buf[start + b0..start + b1])
                .map_err(Error::Spi)?;
        }
        Ok(())
    }

    /// The gate scan is reversed on this panel, so RAM Y runs high -> low
    /// (data entry mode X+, Y-) and buffer row `y` lands on RAM row `H-1-y`.
    fn set_ram_window(&mut self, win: NativeWindow) -> Result<(), Error<SPI::Error>> {
        let x_end = (win.x + win.w - 1) as u16;
        let x = win.x as u16;
        let y_lo = (NATIVE_H - win.y - win.h) as u16;
        let y_hi = y_lo + win.h as u16 - 1;
        self.command(cmd::DATA_ENTRY_MODE, &[0x01])?;
        self.command(
            cmd::RAM_X_RANGE,
            &[x as u8, (x >> 8) as u8, x_end as u8, (x_end >> 8) as u8],
        )?;
        self.command(
            cmd::RAM_Y_RANGE,
            &[y_hi as u8, (y_hi >> 8) as u8, y_lo as u8, (y_lo >> 8) as u8],
        )?;
        self.command(cmd::RAM_X_COUNTER, &[x as u8, (x >> 8) as u8])?;
        self.command(cmd::RAM_Y_COUNTER, &[y_hi as u8, (y_hi >> 8) as u8])
    }

    fn wait_idle(&mut self, timeout_ms: u32, what: &'static str) -> Result<(), Error<SPI::Error>> {
        for _ in 0..timeout_ms {
            if !self.busy.is_high().map_err(|_| Error::Pin)? {
                return Ok(());
            }
            self.delay.delay_ms(1);
        }
        Err(Error::BusyTimeout(what))
    }
}

impl<SPI, DC, RST, BUSY, D> OriginDimensions for Ssd1677<'_, SPI, DC, RST, BUSY, D> {
    fn size(&self) -> Size {
        Size::new(WIDTH, HEIGHT)
    }
}

impl<SPI, DC, RST, BUSY, D> DrawTarget for Ssd1677<'_, SPI, DC, RST, BUSY, D>
where
    SPI: SpiDevice,
    DC: OutputPin,
    RST: OutputPin,
    BUSY: InputPin,
    D: DelayNs,
{
    type Color = BinaryColor;
    type Error = core::convert::Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        for Pixel(p, c) in pixels {
            if p.x >= 0 && p.y >= 0 {
                self.set_pixel(p.x as u32, p.y as u32, c);
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Self::Color) -> Result<(), Self::Error> {
        let area = area.intersection(&self.bounding_box());
        let Some(br) = area.bottom_right() else {
            return Ok(());
        };
        for y in area.top_left.y..=br.y {
            for x in area.top_left.x..=br.x {
                self.set_pixel(x as u32, y as u32, color);
            }
        }
        Ok(())
    }
}
