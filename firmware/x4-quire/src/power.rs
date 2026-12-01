//! Switching the device off.
//!
//! GPIO13 gates the battery MOSFET: driving it low is the battery power-off,
//! after which the power button powers the board up again (a cold boot). On
//! USB the chip stays powered, so it also enters deep sleep and wakes on the
//! power button. Same sequence as CrossPoint's `HalPowerManager`.

use esp_hal::{
    delay::Delay,
    gpio::{Event, Input, Output, WakeupConfig},
    peripherals::LPWR,
    rtc_cntl::sleep::{LowPower, RtcSleepConfig},
};
use esp_println::println;

/// Never returns: the next press of the power button starts from boot.
pub fn off(button: &mut Input<'static>, latch: &mut Output<'static>, lpwr: LPWR<'static>) -> ! {
    let delay = Delay::new();
    // The press that asked for sleep must not wake the device again.
    let mut released_ms = 0;
    while released_ms < 50 {
        released_ms = if button.is_high() { released_ms + 10 } else { 0 };
        delay.delay_millis(10);
    }
    println!("power: off");
    delay.delay_millis(20);

    // The power button pulls the pin low (the board's pull-up holds it high).
    // A pad without a low-power path would be a wiring mistake: GPIO3 has one.
    button
        .apply_wakeup_config(&WakeupConfig::default().with_low_power_path(true))
        .expect("GPIO3 can wake the chip");
    button.listen(Event::LowLevel);

    latch.set_low();
    latch.set_pad_hold(true);
    LowPower::new(lpwr).sleep_deep(RtcSleepConfig::deep())
}
