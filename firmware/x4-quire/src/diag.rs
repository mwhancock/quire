//! On-device verification suite: `cargo run --release --features diag`.
//!
//! Runs the DEVICE checks from VERIFICATION.md in order and prints one
//! machine-greppable line per result:
//!
//! ```text
//! DIAG <ID> <PASS|FAIL|MANUAL|SKIP|INFO> key=value ...
//! MEM phase=<name> static=... stack_total=... stack_hwm=... stack_free=... heap=n/a
//! DIAG SUMMARY pass=N fail=N manual=N skip=N
//! ```
//!
//! Visual checks ask the operator for a verdict on screen: Confirm = OK,
//! Back = defect, no answer within 20 s = MANUAL (fill in the checklist by
//! hand). Buttons are tested first so the verdict keys are known to work.

use core::fmt::{self, Write as _};

use embedded_graphics::{
    mono_font::{ascii::FONT_10X20, MonoTextStyle},
    pixelcolor::BinaryColor,
    prelude::{Point, Primitive, Size},
    primitives::{PrimitiveStyle, Rectangle},
    text::{Alignment, Text},
    Drawable,
};
use esp_hal::{
    delay::Delay,
    gpio::Input,
    time::{Duration, Instant},
};
use esp_println::println;

use crate::board::{Board, Button, Buttons, DISPLAY_SPI_HZ};
use crate::display::{Ssd1677, BUFFER_LEN, HEIGHT, WIDTH};
use crate::input::{
    decode_ladder, ladder_of, LADDER1_KEYS, LADDER2_KEYS, LADDER_IDLE_MIN, LADDER_TOLERANCE,
};
use crate::sdprobe::{SdProbe, BLOCK};
use crate::{mem, Epd, LineBuf};

const POLL: Duration = Duration::from_millis(10);
const VERDICT_TIMEOUT: Duration = Duration::from_secs(20);
const KEY_TIMEOUT: Duration = Duration::from_secs(15);

// Refresh-time sanity windows. A refresh far below the minimum means BUSY
// never asserted (pin miswired / waveform not run), not a fast panel.
const FULL_MIN_MS: u64 = 300;
const FULL_MAX_MS: u64 = 6000;
const PARTIAL_MIN_MS: u64 = 50;
const PARTIAL_MAX_MS: u64 = 1500;

/// Operator prompt strip at the bottom of the portrait screen.
const PROMPT: Rectangle = Rectangle::new(Point::new(0, 680), Size::new(WIDTH, 120));
const BAR: Rectangle = Rectangle::new(Point::new(40, 400), Size::new(400, 40));

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Pass,
    Fail,
    Manual,
    Skip,
    Info,
}

impl Verdict {
    fn tag(self) -> &'static str {
        match self {
            Verdict::Pass => "PASS",
            Verdict::Fail => "FAIL",
            Verdict::Manual => "MANUAL",
            Verdict::Skip => "SKIP",
            Verdict::Info => "INFO",
        }
    }

    fn worst(self, other: Verdict) -> Verdict {
        if self == Verdict::Fail || other == Verdict::Fail {
            Verdict::Fail
        } else {
            self
        }
    }
}

fn timing(ms: u64, lo: u64, hi: u64) -> Verdict {
    if (lo..=hi).contains(&ms) {
        Verdict::Pass
    } else {
        Verdict::Fail
    }
}

macro_rules! log {
    ($d:expr, $id:expr, $v:expr, $($arg:tt)*) => {
        $d.log($id, $v, format_args!($($arg)*))
    };
}

/// What the buttons did during one guided capture window.
struct Capture {
    presses: [Option<Button>; 4],
    count: usize,
    /// Raw extrema on the watched ladder while it was below idle.
    lo: u16,
    hi: u16,
    /// Pre-debounce decode changes (2 = one clean press + release).
    transitions: u16,
}

impl Capture {
    fn names(&self) -> LineBuf {
        let mut s = LineBuf::new();
        for (i, b) in self.presses.iter().flatten().enumerate() {
            let _ = write!(s, "{}{}", if i > 0 { "," } else { "" }, b.name());
        }
        if self.count == 0 {
            let _ = s.write_str("none");
        }
        s
    }
}

struct Diag {
    epd: Epd,
    keys: Buttons,
    usb: Input<'static>,
    delay: Delay,
    pass: u16,
    fail: u16,
    manual: u16,
    skip: u16,
}

pub fn run(board: Board, fb: &'static mut [u8; BUFFER_LEN]) -> ! {
    mem::paint_stack();
    let Board {
        spi_bus,
        display_spi,
        display_pins,
        mut sd_cs,
        usb_detect,
        buttons,
        delay,
        // Held so the battery stays connected.
        power_latch: _power_latch,
        ..
    } = board;
    let epd = Ssd1677::new(
        display_spi,
        display_pins.dc,
        display_pins.rst,
        display_pins.busy,
        delay,
        fb,
    );
    let mut d = Diag {
        epd,
        keys: buttons,
        usb: usb_detect,
        delay,
        pass: 0,
        fail: 0,
        manual: 0,
        skip: 0,
    };

    println!("DIAG BEGIN quire x4 verification suite");
    mem::report("boot");
    match d.epd.init() {
        Ok(()) => log!(d, "DSP-0", Verdict::Pass, "ssd1677 init"),
        Err(e) => log!(d, "DSP-0", Verdict::Fail, "ssd1677 init error={e:?}"),
    }
    d.screen(
        "QUIRE DIAG",
        &[
            "Follow the prompts at the",
            "bottom of the screen.",
            "",
            "Confirm = looks right",
            "Back    = defect",
            "",
            "Serial: grep '^DIAG|^MEM'",
        ],
    );

    d.pwr1_sense();
    d.btn1_idle();
    for b in Button::ALL {
        d.btn2_key(b);
    }
    d.btn3_chord();
    mem::report("buttons");

    d.dsp1_full();
    d.dsp2_partial();
    d.dsp3_ghosting();
    d.dsp4_sleep_reset();
    mem::report("display");

    d.spi_suite(spi_bus, &mut sd_cs);
    mem::report("spi");

    d.pwr2_usb();
    mem::report("end");

    println!(
        "DIAG SUMMARY pass={} fail={} manual={} skip={}",
        d.pass, d.fail, d.manual, d.skip
    );
    let mut l1 = LineBuf::new();
    let _ = write!(l1, "pass {}  fail {}", d.pass, d.fail);
    let mut l2 = LineBuf::new();
    let _ = write!(l2, "manual {}  skip {}", d.manual, d.skip);
    d.screen(
        "DIAG DONE",
        &[l1.as_str(), l2.as_str(), "", "See serial log for detail."],
    );
    let _ = d.epd.power_off();
    loop {
        d.delay.delay_millis(1000);
    }
}

impl Diag {
    fn log(&mut self, id: &str, v: Verdict, args: fmt::Arguments) {
        match v {
            Verdict::Pass => self.pass += 1,
            Verdict::Fail => self.fail += 1,
            Verdict::Manual => self.manual += 1,
            Verdict::Skip => self.skip += 1,
            Verdict::Info => {}
        }
        println!("DIAG {id} {} {args}", v.tag());
    }

    // ── Screen helpers ──────────────────────────────────────────────────────

    fn text(&mut self, s: &str, y: i32) {
        let ink = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
        let _ = Text::with_alignment(s, Point::new(WIDTH as i32 / 2, y), ink, Alignment::Center)
            .draw(&mut self.epd);
    }

    fn fill(&mut self, r: Rectangle, black: bool) {
        let c = if black {
            BinaryColor::On
        } else {
            BinaryColor::Off
        };
        let _ = r
            .into_styled(PrimitiveStyle::with_fill(c))
            .draw(&mut self.epd);
    }

    fn checker(&mut self, r: Rectangle, cell: u32) {
        let (x0, y0) = (r.top_left.x as u32, r.top_left.y as u32);
        for y in y0..y0 + r.size.height {
            for x in x0..x0 + r.size.width {
                let black = ((x - x0) / cell + (y - y0) / cell).is_multiple_of(2);
                self.epd.set_pixel(
                    x,
                    y,
                    if black {
                        BinaryColor::On
                    } else {
                        BinaryColor::Off
                    },
                );
            }
        }
    }

    /// Bordered page with a title and body lines; no refresh.
    fn draw_screen(&mut self, title: &str, body: &[&str]) {
        self.epd.clear_buffer(BinaryColor::Off);
        let frame = PrimitiveStyle::with_stroke(BinaryColor::On, 3);
        let _ = Rectangle::new(Point::new(8, 8), Size::new(WIDTH - 16, HEIGHT - 16))
            .into_styled(frame)
            .draw(&mut self.epd);
        // Orientation marker: a solid block in the top-left corner.
        self.fill(Rectangle::new(Point::new(16, 16), Size::new(24, 24)), true);
        self.text(title, 80);
        for (i, line) in body.iter().enumerate() {
            self.text(line, 140 + 30 * i as i32);
        }
    }

    fn screen(&mut self, title: &str, body: &[&str]) {
        self.draw_screen(title, body);
        let _ = self.full();
    }

    fn prompt(&mut self, lines: &[&str]) {
        self.fill(
            Rectangle::new(
                Point::new(16, PROMPT.top_left.y),
                Size::new(WIDTH - 32, PROMPT.size.height - 16),
            ),
            false,
        );
        for (i, line) in lines.iter().enumerate() {
            self.text(line, PROMPT.top_left.y + 25 + 28 * i as i32);
        }
        if let Err(e) = self.epd.refresh_partial(&PROMPT) {
            println!("  prompt refresh error: {e:?}");
        }
    }

    fn full(&mut self) -> Result<u64, ()> {
        let t = Instant::now();
        self.epd
            .refresh_full()
            .map_err(|e| println!("  refresh_full error: {e:?}"))?;
        Ok(t.elapsed().as_millis())
    }

    fn partial(&mut self, r: &Rectangle) -> Result<u64, ()> {
        let t = Instant::now();
        self.epd
            .refresh_partial(r)
            .map_err(|e| println!("  refresh_partial error: {e:?}"))?;
        Ok(t.elapsed().as_millis())
    }

    fn wait_press(&mut self, timeout: Duration) -> Option<Button> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            let t = Instant::now();
            if let Some(b) = self.keys.poll().into_iter().flatten().next() {
                return Some(b);
            }
            while t.elapsed() < POLL {}
        }
        None
    }

    /// Operator verdict for a visual check.
    fn ask(&mut self, id: &str, question: &str) -> Verdict {
        self.prompt(&[question, "Confirm=OK  Back=defect (20s)"]);
        let v = match self.wait_press(VERDICT_TIMEOUT) {
            Some(Button::Confirm) => Verdict::Pass,
            Some(Button::Back) => Verdict::Fail,
            _ => Verdict::Manual,
        };
        log!(self, id, v, "operator q=\"{question}\"");
        v
    }

    // ── Buttons ─────────────────────────────────────────────────────────────

    /// Watch inputs until a press has been released for 300 ms, or timeout.
    /// `ladder`: 1 or 2 to record raw extrema on that ladder, 0 = power key.
    fn capture(&mut self, ladder: u8, timeout: Duration) -> Capture {
        let mut c = Capture {
            presses: [None; 4],
            count: 0,
            lo: u16::MAX,
            hi: 0,
            transitions: 0,
        };
        let mut last = None;
        let mut released_at: Option<Instant> = None;
        let start = Instant::now();
        while start.elapsed() < timeout {
            let t = Instant::now();
            for b in self.keys.poll().into_iter().flatten() {
                if c.count < c.presses.len() {
                    c.presses[c.count] = Some(b);
                }
                c.count += 1;
            }
            let raw = self.keys.raw();
            let (watched, decoded) = match ladder {
                1 => (Some(raw.ladder1), decode_ladder(raw.ladder1, &LADDER1_KEYS)),
                2 => (Some(raw.ladder2), decode_ladder(raw.ladder2, &LADDER2_KEYS)),
                _ => (None, (!raw.power_level_high).then_some(Button::Power)),
            };
            if let Some(r) = watched.filter(|&r| r < LADDER_IDLE_MIN) {
                c.lo = c.lo.min(r);
                c.hi = c.hi.max(r);
            }
            if decoded != last {
                c.transitions += 1;
                last = decoded;
            }
            let active = raw.ladder1 < LADDER_IDLE_MIN
                || raw.ladder2 < LADDER_IDLE_MIN
                || !raw.power_level_high;
            if c.count > 0 && !active {
                let since = *released_at.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_millis(300) {
                    break;
                }
            } else {
                released_at = None;
            }
            while t.elapsed() < POLL {}
        }
        c
    }

    fn btn1_idle(&mut self) {
        self.prompt(&["BTN-1: hands off all buttons", "sampling idle noise (2 s)"]);
        let (mut lo1, mut hi1, mut lo2, mut hi2) = (u16::MAX, 0, u16::MAX, 0);
        let mut power_low = 0u16;
        for _ in 0..200 {
            let t = Instant::now();
            let _ = self.keys.poll();
            let r = self.keys.raw();
            lo1 = lo1.min(r.ladder1);
            hi1 = hi1.max(r.ladder1);
            lo2 = lo2.min(r.ladder2);
            hi2 = hi2.max(r.ladder2);
            power_low += u16::from(!r.power_level_high);
            while t.elapsed() < POLL {}
        }
        let ok = lo1 >= LADDER_IDLE_MIN && lo2 >= LADDER_IDLE_MIN && power_low == 0;
        log!(
            self,
            "BTN-1",
            if ok { Verdict::Pass } else { Verdict::Fail },
            "idle ladder1={lo1}..{hi1} ladder2={lo2}..{hi2} power_low_samples={power_low} idle_min={LADDER_IDLE_MIN}"
        );
    }

    fn btn2_key(&mut self, want: Button) {
        let mut l = LineBuf::new();
        let _ = write!(l, ">> {} <<", want.name());
        self.prompt(&["BTN-2: press + release once:", l.as_str()]);
        let ladder = ladder_of(want);
        let c = self.capture(ladder.map_or(0, |(n, _)| n), KEY_TIMEOUT);
        let ok = c.count == 1 && c.presses[0] == Some(want);

        // Margin: gap between the observed raw range and the nearest
        // neighbouring key window (or idle). <= 0 means it can mis-decode.
        let (mut centre, mut margin) = (0u16, i32::MAX);
        if let Some((n, ctr)) = ladder {
            centre = ctr;
            let keys: &[(Button, u16)] = if n == 1 { &LADDER1_KEYS } else { &LADDER2_KEYS };
            if c.lo <= c.hi {
                margin = LADDER_IDLE_MIN as i32 - c.hi as i32;
                for &(_, oc) in keys.iter().filter(|(b, _)| *b != want) {
                    let (wlo, whi) = (
                        oc as i32 - LADDER_TOLERANCE as i32,
                        (oc + LADDER_TOLERANCE) as i32,
                    );
                    let gap = if (c.hi as i32) < wlo {
                        wlo - c.hi as i32
                    } else if c.lo as i32 > whi {
                        c.lo as i32 - whi
                    } else {
                        0
                    };
                    margin = margin.min(gap);
                }
            }
        }
        let v = if ok { Verdict::Pass } else { Verdict::Fail };
        log!(
            self,
            "BTN-2",
            v,
            "key={} got={} raw={}..{} centre={centre} margin={} transitions={}",
            want.name(),
            c.names().as_str(),
            c.lo,
            c.hi,
            if margin == i32::MAX { -1 } else { margin },
            c.transitions
        );
    }

    fn btn3_chord(&mut self) {
        self.prompt(&["BTN-3: hold Left + Right", "together, then release"]);
        let c = self.capture(1, KEY_TIMEOUT);
        let phantom = c
            .presses
            .iter()
            .flatten()
            .any(|&b| b != Button::Left && b != Button::Right);
        let v = if phantom {
            Verdict::Fail
        } else if c.count == 0 {
            Verdict::Manual
        } else {
            Verdict::Pass
        };
        log!(
            self,
            "BTN-3",
            v,
            "chord=Left+Right got={} ladder1={}..{} phantom={phantom}",
            c.names().as_str(),
            c.lo,
            c.hi
        );
    }

    // ── Power sense ─────────────────────────────────────────────────────────

    fn battery_avg(&mut self, n: u32) -> (u32, u16, u16) {
        let (mut sum, mut lo, mut hi) = (0u32, u16::MAX, 0u16);
        for _ in 0..n {
            let r = self.keys.battery_raw();
            sum += r as u32;
            lo = lo.min(r);
            hi = hi.max(r);
        }
        (sum / n, lo, hi)
    }

    fn pwr1_sense(&mut self) {
        let (avg, lo, hi) = self.battery_avg(32);
        // Uncalibrated linear estimate of the *pin* voltage at 11 dB.
        let pin_mv = avg * 2500 / 4095;
        let usb = self.usb.is_high();
        let v = if lo == 0 || hi >= 4095 {
            Verdict::Fail // floating, shorted, or divider saturating the ADC
        } else {
            Verdict::Info
        };
        log!(
            self,
            "PWR-1",
            v,
            "battery_raw avg={avg} range={lo}..{hi} pin_mv~{pin_mv} divider=UNVERIFIED usb_detect_high={usb}"
        );
    }

    fn pwr2_usb(&mut self) {
        self.screen(
            "PWR-2 USB detect",
            &[
                "Unplug USB now, wait 3 s,",
                "then plug it back in.",
                "Serial drops while",
                "unplugged: result is",
                "shown here and logged",
                "after reconnect. (30 s)",
            ],
        );
        let start_level = self.usb.is_high();
        let (on_usb, _, _) = self.battery_avg(16);
        let mut last = start_level;
        let mut transitions = 0u16;
        let mut off_usb = None;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            let level = self.usb.is_high();
            if level != last {
                transitions += 1;
                last = level;
                if level != start_level && off_usb.is_none() {
                    off_usb = Some(self.battery_avg(16).0);
                }
            }
            if transitions >= 2 && last == start_level {
                break;
            }
            self.delay.delay_millis(10);
        }
        let v = if transitions >= 2 && last == start_level {
            Verdict::Pass
        } else if transitions == 1 {
            Verdict::Manual
        } else {
            Verdict::Fail
        };
        let off = off_usb.unwrap_or(0);
        log!(
            self,
            "PWR-2",
            v,
            "usb_detect start_high={start_level} transitions={transitions} battery_raw_usb={on_usb} battery_raw_unplugged={off}"
        );
        let mut l1 = LineBuf::new();
        let _ = write!(l1, "PWR-2 {} edges={transitions}", v.tag());
        let mut l2 = LineBuf::new();
        let _ = write!(l2, "batt raw usb={on_usb} off={off}");
        self.prompt(&[l1.as_str(), l2.as_str()]);
    }

    // ── Display ─────────────────────────────────────────────────────────────

    fn dsp1_full(&mut self) {
        let full_screen = Rectangle::new(Point::zero(), Size::new(WIDTH, HEIGHT));
        for pattern in ["white", "black", "checker8", "text"] {
            match pattern {
                "white" => self.epd.clear_buffer(BinaryColor::Off),
                "black" => self.epd.clear_buffer(BinaryColor::On),
                "checker8" => self.checker(full_screen, 8),
                _ => self.draw_screen(
                    "DSP-1 full refresh",
                    &[
                        "The quick brown fox jumps",
                        "over the lazy dog 0123456789",
                        "",
                        "Block in TOP-LEFT corner,",
                        "text upright, border even,",
                        "no stripes or speckles.",
                    ],
                ),
            }
            match self.full() {
                Ok(ms) => log!(
                    self,
                    "DSP-1",
                    timing(ms, FULL_MIN_MS, FULL_MAX_MS),
                    "full pattern={pattern} ms={ms} window={FULL_MIN_MS}..{FULL_MAX_MS}"
                ),
                Err(()) => log!(self, "DSP-1", Verdict::Fail, "full pattern={pattern} error"),
            }
            self.delay.delay_millis(1500);
        }
        self.ask("DSP-1", "Crisp, upright, no stripes?");
    }

    fn dsp2_partial(&mut self) {
        self.screen(
            "DSP-2 partial refresh",
            &[
                "The counter below updates",
                "20x using partial refresh;",
                "the rest must not flash.",
            ],
        );
        let area = Rectangle::new(Point::new(140, 300), Size::new(200, 80));
        let (mut lo, mut hi, mut sum, mut errors) = (u64::MAX, 0u64, 0u64, 0u32);
        for i in 1..=20u32 {
            self.fill(area, false);
            let mut l = LineBuf::new();
            let _ = write!(l, "partial #{i:02}");
            self.text(l.as_str(), 345);
            match self.partial(&area) {
                Ok(ms) => {
                    lo = lo.min(ms);
                    hi = hi.max(ms);
                    sum += ms;
                }
                Err(()) => errors += 1,
            }
        }
        let n = 20 - errors as u64;
        let avg = sum.checked_div(n).unwrap_or(0);
        let v = if errors > 0 || n == 0 {
            Verdict::Fail
        } else {
            timing(lo, PARTIAL_MIN_MS, PARTIAL_MAX_MS).worst(timing(
                hi,
                PARTIAL_MIN_MS,
                PARTIAL_MAX_MS,
            ))
        };
        log!(
            self,
            "DSP-2",
            v,
            "partial n=20 min_ms={lo} avg_ms={avg} max_ms={hi} errors={errors} window={PARTIAL_MIN_MS}..{PARTIAL_MAX_MS}"
        );
        self.ask("DSP-2", "Counter clean, no full flash?");
    }

    fn dsp3_ghosting(&mut self) {
        self.screen(
            "DSP-3 ghosting",
            &[
                "Box flips black/white 10x",
                "by partial refresh, then",
                "shows a checker. Look for",
                "ghost edges / grey haze.",
            ],
        );
        let area = Rectangle::new(Point::new(120, 300), Size::new(240, 240));
        let mut errors = 0u32;
        for _ in 0..10 {
            for black in [true, false] {
                self.fill(area, black);
                errors += u32::from(self.partial(&area).is_err());
            }
        }
        self.checker(area, 16);
        errors += u32::from(self.partial(&area).is_err());
        log!(
            self,
            "DSP-3",
            if errors == 0 {
                Verdict::Info
            } else {
                Verdict::Fail
            },
            "ghost stress partials=21 errors={errors}"
        );
        self.ask("DSP-3", "Ghosting acceptable now?");
        match self.full() {
            Ok(ms) => log!(self, "DSP-3", Verdict::Info, "cleanup full ms={ms}"),
            Err(()) => log!(self, "DSP-3", Verdict::Fail, "cleanup full error"),
        }
        self.ask("DSP-3", "Ghosts gone after full?");
    }

    fn dsp4_sleep_reset(&mut self) {
        for cycle in 1..=3u32 {
            if let Err(e) = self.epd.sleep() {
                log!(
                    self,
                    "DSP-4",
                    Verdict::Fail,
                    "sleep cycle={cycle} error={e:?}"
                );
                continue;
            }
            self.delay.delay_millis(1000);
            let mut l = LineBuf::new();
            let _ = write!(l, "woke from deep sleep {cycle}/3");
            self.draw_screen("DSP-4 sleep/wake", &[l.as_str()]);
            // `refresh_full` re-runs init() because the driver is asleep.
            match self.full() {
                Ok(ms) => log!(
                    self,
                    "DSP-4",
                    timing(ms, FULL_MIN_MS, FULL_MAX_MS),
                    "wake cycle={cycle} full_ms={ms}"
                ),
                Err(()) => log!(
                    self,
                    "DSP-4",
                    Verdict::Fail,
                    "wake cycle={cycle} full error"
                ),
            }
        }

        // Partial straight after wake: init() pulses RST, and whether the
        // SSD1677 keeps RAM 0x26 (the diff base) across that is unverified.
        let area = Rectangle::new(Point::new(40, 300), Size::new(400, 60));
        match self.epd.sleep() {
            Ok(()) => {
                self.delay.delay_millis(1000);
                self.fill(area, false);
                self.text("partial right after wake", 335);
                match self.partial(&area) {
                    Ok(ms) => log!(self, "DSP-4", Verdict::Info, "partial-after-wake ms={ms}"),
                    Err(()) => log!(self, "DSP-4", Verdict::Fail, "partial-after-wake error"),
                }
                self.ask("DSP-4", "Wake partial: no garbage?");
            }
            Err(e) => log!(self, "DSP-4", Verdict::Fail, "sleep error={e:?}"),
        }

        // Explicit re-init with the panel mid-session, as after an MCU reset.
        match self.epd.init() {
            Ok(()) => {
                self.draw_screen(
                    "DSP-4 re-init",
                    &["Controller reset + init", "while awake."],
                );
                match self.full() {
                    Ok(ms) => log!(
                        self,
                        "DSP-4",
                        timing(ms, FULL_MIN_MS, FULL_MAX_MS),
                        "reinit full_ms={ms}"
                    ),
                    Err(()) => log!(self, "DSP-4", Verdict::Fail, "reinit full error"),
                }
            }
            Err(e) => log!(self, "DSP-4", Verdict::Fail, "reinit error={e:?}"),
        }

        let twice = self.epd.power_off().and_then(|()| self.epd.power_off());
        log!(
            self,
            "DSP-4",
            if twice.is_ok() {
                Verdict::Pass
            } else {
                Verdict::Fail
            },
            "power_off x2 ok={}",
            twice.is_ok()
        );
    }

    // ── Shared SPI bus ──────────────────────────────────────────────────────

    fn spi_suite(
        &mut self,
        bus: &'static core::cell::RefCell<crate::board::SpiBus>,
        cs: &mut esp_hal::gpio::Output<'static>,
    ) {
        let mut sd = SdProbe::new(bus, cs);
        let t = Instant::now();
        match sd.init() {
            Ok(info) => log!(
                self,
                "SPI-1",
                Verdict::Pass,
                "sd init v2={} sdhc={} ms={}",
                info.v2,
                info.high_capacity,
                t.elapsed().as_millis()
            ),
            Err(e) => {
                log!(
                    self,
                    "SPI-1",
                    Verdict::Fail,
                    "sd init error={e:?} (card inserted?)"
                );
                log!(self, "SPI-2", Verdict::Skip, "no card");
                log!(self, "SPI-3", Verdict::Skip, "no card");
                return;
            }
        }
        let mut block0 = [0u8; BLOCK];
        match sd.read_block(0, &mut block0) {
            Ok(()) => {
                let sig = block0[510] == 0x55 && block0[511] == 0xAA;
                log!(
                    self,
                    "SPI-1",
                    if sig { Verdict::Pass } else { Verdict::Fail },
                    "read lba=0 sig={:02X}{:02X} fnv={:08X}",
                    block0[510],
                    block0[511],
                    fnv(&block0)
                );
            }
            Err(e) => log!(self, "SPI-1", Verdict::Fail, "read lba=0 error={e:?}"),
        }
        // The display must still work after SD init re-clocked the bus.
        self.screen(
            "SPI-1 after SD init",
            &["SD init + block 0 read done.", "This must render cleanly."],
        );
        self.ask("SPI-1", "Screen clean after SD?");

        self.spi2_interleave(&mut sd);

        #[cfg(feature = "diag-sd-write")]
        self.spi3_write(&mut sd, &block0);
        #[cfg(not(feature = "diag-sd-write"))]
        log!(
            self,
            "SPI-3",
            Verdict::Skip,
            "write test needs --features diag-sd-write (scratch card only)"
        );
    }

    fn spi2_interleave(&mut self, sd: &mut SdProbe) {
        const REFS: usize = 8;
        const ITER: u32 = 60;
        let mut blk = [0u8; BLOCK];
        let mut refs = [0u32; REFS];
        for (lba, r) in refs.iter_mut().enumerate() {
            if let Err(e) = sd.read_block(lba as u32, &mut blk) {
                log!(
                    self,
                    "SPI-2",
                    Verdict::Fail,
                    "reference read lba={lba} error={e:?}"
                );
                return;
            }
            *r = fnv(&blk);
        }

        self.draw_screen(
            "SPI-2 bus stress",
            &[
                "SD block reads alternate",
                "with display refreshes.",
                "Bar fills left to right.",
            ],
        );
        let _ = BAR
            .into_styled(PrimitiveStyle::with_stroke(BinaryColor::On, 2))
            .draw(&mut self.epd);
        let _ = self.full();

        let (mut mismatches, mut sd_errors, mut dsp_errors, mut status_errors) =
            (0u32, 0u32, 0u32, 0u32);
        let mut max_read_us = 0u64;
        for i in 0..ITER {
            let lba = (i as usize) % REFS;
            // Every 5th read at the SD init clock: proves re-clocking the
            // shared bus is always restored before the display uses it.
            let slow = i % 5 == 4;
            if slow && sd.set_clock(400_000).is_err() {
                sd_errors += 1;
            }
            let t = Instant::now();
            let r = sd.read_block(lba as u32, &mut blk);
            let us = t.elapsed().as_micros();
            if slow && sd.set_clock(DISPLAY_SPI_HZ).is_err() {
                sd_errors += 1;
            }
            match r {
                Ok(()) if fnv(&blk) != refs[lba] => mismatches += 1,
                Ok(()) => max_read_us = max_read_us.max(if slow { 0 } else { us }),
                Err(e) => {
                    sd_errors += 1;
                    println!("  read i={i} lba={lba} error={e:?}");
                }
            }

            let w = (BAR.size.width - 8) * (i + 1) / ITER;
            self.fill(
                Rectangle::new(
                    BAR.top_left + Point::new(4, 4),
                    Size::new(w, BAR.size.height - 8),
                ),
                true,
            );
            let res = if i % 20 == 19 {
                self.epd.refresh_full()
            } else {
                self.epd.refresh_partial(&BAR)
            };
            if let Err(e) = res {
                dsp_errors += 1;
                println!("  refresh i={i} error={e:?}");
            }

            match sd.status() {
                Ok((0, 0)) => {}
                other => {
                    status_errors += 1;
                    println!("  status i={i} {other:?}");
                }
            }
        }
        let clean = mismatches == 0 && sd_errors == 0 && dsp_errors == 0 && status_errors == 0;
        log!(
            self,
            "SPI-2",
            if clean { Verdict::Pass } else { Verdict::Fail },
            "iterations={ITER} mismatches={mismatches} sd_errors={sd_errors} display_errors={dsp_errors} status_errors={status_errors} max_read_us={max_read_us}"
        );
        self.ask("SPI-2", "Bar intact, no corruption?");
    }

    /// Read-modify-verify-restore on LBA 1, only when block 0 is a classic
    /// MBR whose first partition starts after it (the usual 1 MiB gap).
    #[cfg(feature = "diag-sd-write")]
    fn spi3_write(&mut self, sd: &mut SdProbe, mbr: &[u8; BLOCK]) {
        const LBA: u32 = 1;
        const ROUNDS: u8 = 10;
        let sig = mbr[510] == 0x55 && mbr[511] == 0xAA;
        let vbr = mbr[0] == 0xEB || mbr[0] == 0xE9; // FAT boot sector at LBA 0
        let ptype = mbr[446 + 4];
        let start = u32::from_le_bytes([mbr[454], mbr[455], mbr[456], mbr[457]]);
        if !sig || vbr || ptype == 0x00 || ptype == 0xEE || start <= LBA {
            log!(
                self,
                "SPI-3",
                Verdict::Skip,
                "unsafe layout sig={sig} vbr={vbr} ptype={ptype:02X} part_start={start}"
            );
            return;
        }
        let mut orig = [0u8; BLOCK];
        if let Err(e) = sd.read_block(LBA, &mut orig) {
            log!(self, "SPI-3", Verdict::Fail, "backup read error={e:?}");
            return;
        }
        let (mut bad, mut pat, mut back) = (0u32, [0u8; BLOCK], [0u8; BLOCK]);
        for round in 0..ROUNDS {
            for (j, b) in pat.iter_mut().enumerate() {
                *b = (j as u8) ^ round.wrapping_mul(37);
            }
            let w = sd.write_block(LBA, &pat);
            // Display traffic between the write and its read-back.
            let _ = self.epd.refresh_partial(&BAR);
            let r = sd.read_block(LBA, &mut back);
            if w.is_err() || r.is_err() || back != pat {
                bad += 1;
                println!("  round={round} write={w:?} read={r:?}");
            }
        }
        let restored = sd.write_block(LBA, &orig).is_ok()
            && sd.read_block(LBA, &mut back).is_ok()
            && back == orig;
        log!(
            self,
            "SPI-3",
            if bad == 0 && restored {
                Verdict::Pass
            } else {
                Verdict::Fail
            },
            "lba={LBA} rounds={ROUNDS} verify_failures={bad} restored={restored}"
        );
    }
}

/// FNV-1a over a block, for compact equality checks in the log.
fn fnv(data: &[u8]) -> u32 {
    data.iter().fold(0x811c_9dc5u32, |h, &b| {
        (h ^ b as u32).wrapping_mul(0x0100_0193)
    })
}
