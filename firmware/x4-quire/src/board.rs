//! Xteink X4 board bring-up: shared SPI bus, SSD1677 control pins, buttons.
//!
//! Pin map (AGENT.md, verified):
//! - SPI: SCLK=GPIO8, MOSI=GPIO10, MISO=GPIO7 (shared by SSD1677 and microSD)
//! - EPD:  CS=GPIO21, DC=GPIO4, RST=GPIO5, BUSY=GPIO6
//! - SD:   CS=GPIO12
//! - Buttons: resistor ladders on ADC1 GPIO1 / GPIO2, power on GPIO3
//! - Battery power latch: GPIO13 (see `power.rs`)
//! - Power sense: battery divider on ADC1 GPIO0, USB detect on GPIO20

use core::cell::RefCell;

use embedded_hal_bus::spi::RefCellDevice;
use esp_hal::{
    analog::adc::{Adc, AdcCalBasic, AdcConfig, AdcPin, Attenuation},
    delay::Delay,
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    peripherals::{Peripherals, ADC1, GPIO0, GPIO1, GPIO2, LPWR},
    spi::{
        master::{Config as SpiConfig, Spi},
        Mode,
    },
    time::Rate,
    Blocking,
};
use static_cell::StaticCell;

/// SSD1677 serial write clock. 20 MHz = the controller's 50 ns minimum write
/// cycle; lower this if the panel shows corrupted data on long ribbon runs.
pub const DISPLAY_SPI_HZ: u32 = 20_000_000;

pub type SpiBus = Spi<'static, Blocking>;

/// The one SPI configuration both devices use. Anything that re-clocks the
/// shared bus (SD init runs at 400 kHz) must restore exactly this afterwards:
/// `RefCellDevice` does not carry a per-device config, so the display would
/// otherwise silently inherit the SD clock.
pub fn spi_config(hz: u32) -> SpiConfig {
    SpiConfig::default()
        .with_frequency(Rate::from_hz(hz))
        .with_mode(Mode::_0)
}

/// One `SpiDevice` per chip-select on the shared bus.
pub type SharedSpiDevice = RefCellDevice<'static, SpiBus, Output<'static>, Delay>;

static SPI_BUS: StaticCell<RefCell<SpiBus>> = StaticCell::new();

/// SSD1677 non-SPI control lines.
pub struct DisplayPins {
    pub dc: Output<'static>,
    pub rst: Output<'static>,
    pub busy: Input<'static>,
}

pub struct Board {
    /// Shared bus handle, kept so the SD driver can re-clock it (400 kHz init).
    #[allow(dead_code)] // used by storage.rs once SD is wired
    pub spi_bus: &'static RefCell<SpiBus>,
    pub display_spi: SharedSpiDevice,
    pub display_pins: DisplayPins,
    /// SD chip-select, driven high (deselected) from boot. Handed out raw, not
    /// wrapped in a `RefCellDevice`, because SD init needs >=74 clocks with CS
    /// *high*, which a `SpiDevice` cannot express. Keep it bound for the whole
    /// program; wrap it with `RefCellDevice::new(spi_bus, sd_cs, delay)` after
    /// card init.
    pub sd_cs: Output<'static>,
    /// USB VBUS detect. UNVERIFIED: polarity and whether the board has its own
    /// pull resistor; see VERIFICATION.md PWR-2.
    #[allow(dead_code)] // read by the diag build until power management lands
    pub usb_detect: Input<'static>,
    pub buttons: Buttons,
    pub delay: Delay,
    /// Keeps the battery connected while high.
    #[allow(dead_code)] // the diag build never powers off
    pub power_latch: Output<'static>,
    #[allow(dead_code)]
    pub lpwr: LPWR<'static>,
}

impl Board {
    pub fn new(p: Peripherals) -> Self {
        let delay = Delay::new();

        // First, so a short press of the power button is enough to stay on.
        // A hold left over from sleeping on USB must be released to drive it.
        let mut power_latch = Output::new(p.GPIO13, Level::High, OutputConfig::default());
        power_latch.set_pad_hold(false);

        let spi = Spi::new(p.SPI2, spi_config(DISPLAY_SPI_HZ))
            .expect("SPI2 config")
            .with_sck(p.GPIO8)
            .with_mosi(p.GPIO10)
            .with_miso(p.GPIO7);
        let spi_bus: &'static RefCell<SpiBus> = SPI_BUS.init(RefCell::new(spi));

        // Both CS lines start high so neither device is selected during setup.
        let out = OutputConfig::default();
        let epd_cs = Output::new(p.GPIO21, Level::High, out);
        let sd_cs = Output::new(p.GPIO12, Level::High, out);

        // `Output`'s pin error type is `Infallible`, so this cannot fail.
        let display_spi = RefCellDevice::new(spi_bus, epd_cs, delay).unwrap();

        let display_pins = DisplayPins {
            dc: Output::new(p.GPIO4, Level::High, out),
            rst: Output::new(p.GPIO5, Level::High, out),
            busy: Input::new(p.GPIO6, InputConfig::default()),
        };

        let mut adc_cfg = AdcConfig::new();
        // 11 dB: full ~0-2.5 V range so the whole ladder is measurable.
        let ladder1 =
            adc_cfg.enable_pin_with_cal::<_, AdcCal>(p.GPIO1, Attenuation::_11dB);
        let ladder2 =
            adc_cfg.enable_pin_with_cal::<_, AdcCal>(p.GPIO2, Attenuation::_11dB);
        // UNVERIFIED: battery divider ratio; 11 dB keeps the pin in range.
        let battery =
            adc_cfg.enable_pin_with_cal::<_, AdcCal>(p.GPIO0, Attenuation::_11dB);
        let adc = Adc::new(p.ADC1, adc_cfg);

        // UNVERIFIED: power key assumed active-low with internal pull-up.
        let power = Input::new(p.GPIO3, InputConfig::default().with_pull(Pull::Up));
        // No internal pull: assumes an on-board VBUS divider sets the level.
        let usb_detect = Input::new(p.GPIO20, InputConfig::default());

        Self {
            spi_bus,
            display_spi,
            display_pins,
            sd_cs,
            usb_detect,
            buttons: Buttons::new(adc, ladder1, ladder2, battery, power),
            delay,
            power_latch,
            lpwr: p.LPWR,
        }
    }
}

// ── Buttons & power sense ───────────────────────────────────────────────────

/// Zero-offset correction from eFuse. Without it every reading is ~1650 counts
/// high, which clips the Back and Confirm voltages into the idle value (4095).
type AdcCal = AdcCalBasic<ADC1<'static>>;

pub use crate::input::Button;
use crate::input::{decode_ladder, Debounce, LADDER1_KEYS, LADDER2_KEYS};

/// Raw readings from the last poll, for calibration readouts.
#[derive(Clone, Copy, Debug, Default)]
pub struct RawButtons {
    pub ladder1: u16,
    pub ladder2: u16,
    pub power_level_high: bool,
}

pub struct Buttons {
    adc: Adc<'static, ADC1<'static>, Blocking>,
    ladder1: AdcPin<GPIO1<'static>, ADC1<'static>, AdcCal>,
    ladder2: AdcPin<GPIO2<'static>, ADC1<'static>, AdcCal>,
    /// Lives here because the buttons own the single ADC1 driver.
    battery: AdcPin<GPIO0<'static>, ADC1<'static>, AdcCal>,
    power: Input<'static>,
    state: [Debounce; 3],
    raw: RawButtons,
}

impl Buttons {
    fn new(
        adc: Adc<'static, ADC1<'static>, Blocking>,
        ladder1: AdcPin<GPIO1<'static>, ADC1<'static>, AdcCal>,
        ladder2: AdcPin<GPIO2<'static>, ADC1<'static>, AdcCal>,
        battery: AdcPin<GPIO0<'static>, ADC1<'static>, AdcCal>,
        power: Input<'static>,
    ) -> Self {
        Self {
            adc,
            ladder1,
            ladder2,
            battery,
            power,
            state: [Debounce::new(); 3],
            raw: RawButtons::default(),
        }
    }

    /// Sample all inputs once (call every ~10 ms). Returns new presses per
    /// source: `[ladder1, ladder2, power]`.
    pub fn poll(&mut self) -> [Option<Button>; 3] {
        // `read_oneshot` only errors with `WouldBlock`; treat anything else as idle.
        let l1 = nb::block!(self.adc.read_oneshot(&mut self.ladder1)).unwrap_or(u16::MAX);
        let l2 = nb::block!(self.adc.read_oneshot(&mut self.ladder2)).unwrap_or(u16::MAX);
        let power_high = self.power.is_high();
        self.raw = RawButtons {
            ladder1: l1,
            ladder2: l2,
            power_level_high: power_high,
        };

        let power = (!power_high).then_some(Button::Power);
        [
            self.state[0].update(decode_ladder(l1, &LADDER1_KEYS)),
            self.state[1].update(decode_ladder(l2, &LADDER2_KEYS)),
            self.state[2].update(power),
        ]
    }

    /// The power button's pin, for arming it to wake from sleep.
    #[allow(dead_code)] // the diag build never powers off
    pub fn power_pin(&mut self) -> &mut Input<'static> {
        &mut self.power
    }

    pub fn raw(&self) -> RawButtons {
        self.raw
    }

    /// One raw 12-bit battery-divider sample (0 on ADC error).
    #[allow(dead_code)] // read by the diag build until power management lands
    pub fn battery_raw(&mut self) -> u16 {
        nb::block!(self.adc.read_oneshot(&mut self.battery)).unwrap_or(0)
    }
}
