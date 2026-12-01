//! Host tests for the X4 button logic (VERIFICATION.md BTN-H*).
//!
//! Compiles the firmware's own `input.rs` (no esp-hal imports) so the exact
//! decode/debounce code that ships is what gets tested. Electrical behaviour,
//! such as real ladder voltages, ADC noise and contact bounce, is covered on
//! the device by the `diag` build (BTN-1..3).

#[path = "../../../firmware/x4-quire/src/input.rs"]
mod input;

use input::{
    decode_ladder, ladder_of, Button, Debounce, DEBOUNCE_SAMPLES, LADDER1_KEYS, LADDER2_KEYS,
    LADDER_IDLE_MIN, LADDER_TOLERANCE,
};

const ADC_MAX: u16 = 4095;

fn ladders() -> [&'static [(Button, u16)]; 2] {
    [&LADDER1_KEYS, &LADDER2_KEYS]
}

// ------------------------------------------------------- Calibration table

#[test]
fn every_ladder_key_is_mapped_exactly_once() {
    for b in Button::ALL {
        let hits = ladders()
            .iter()
            .flat_map(|k| k.iter())
            .filter(|(k, _)| *k == b)
            .count();
        let expected = usize::from(b != Button::Power);
        assert_eq!(hits, expected, "{b:?} mapped {hits} times");
        assert_eq!(ladder_of(b).is_some(), b != Button::Power);
    }
}

#[test]
fn key_windows_do_not_overlap_each_other_or_idle() {
    for keys in ladders() {
        for (i, &(a, ca)) in keys.iter().enumerate() {
            assert!(
                ca + LADDER_TOLERANCE < LADDER_IDLE_MIN,
                "{a:?} window reaches the idle threshold"
            );
            for &(b, cb) in &keys[i + 1..] {
                assert!(
                    ca.abs_diff(cb) > 2 * LADDER_TOLERANCE,
                    "{a:?}@{ca} and {b:?}@{cb} windows overlap (tolerance {LADDER_TOLERANCE})"
                );
            }
        }
    }
}

// ------------------------------------------------------------ Decoding

#[test]
fn centres_and_window_edges_decode_to_their_key() {
    for keys in ladders() {
        for &(b, c) in keys {
            assert_eq!(decode_ladder(c, keys), Some(b));
            assert_eq!(decode_ladder(c.saturating_sub(LADDER_TOLERANCE), keys), Some(b));
            assert_eq!(decode_ladder(c + LADDER_TOLERANCE, keys), Some(b));
        }
    }
}

#[test]
fn just_outside_a_window_is_not_that_key() {
    for keys in ladders() {
        for &(b, c) in keys {
            for raw in [c.checked_sub(LADDER_TOLERANCE + 1), Some(c + LADDER_TOLERANCE + 1)]
                .into_iter()
                .flatten()
            {
                assert_ne!(decode_ladder(raw, keys), Some(b), "raw {raw} decoded as {b:?}");
            }
        }
    }
}

#[test]
fn idle_and_saturated_readings_are_no_key() {
    for keys in ladders() {
        for raw in [LADDER_IDLE_MIN, LADDER_IDLE_MIN + 1, ADC_MAX, u16::MAX] {
            assert_eq!(decode_ladder(raw, keys), None, "raw {raw}");
        }
    }
}

#[test]
fn full_sweep_never_yields_a_key_from_the_other_ladder() {
    // Every raw value decodes to either nothing or a key from this ladder.
    for (keys, other) in [(&LADDER1_KEYS[..], &LADDER2_KEYS[..]), (&LADDER2_KEYS, &LADDER1_KEYS)] {
        for raw in 0..=ADC_MAX {
            if let Some(b) = decode_ladder(raw, keys) {
                assert!(keys.iter().any(|(k, _)| *k == b));
                assert!(!other.iter().any(|(k, _)| *k == b));
            }
        }
    }
}

#[test]
fn dead_bands_exist_between_every_pair_of_keys() {
    // A slow press/release sweeps through intermediate voltages; there must
    // be raw values between neighbouring keys that decode to nothing.
    for keys in ladders() {
        let mut centres: Vec<u16> = keys.iter().map(|&(_, c)| c).collect();
        centres.push(LADDER_IDLE_MIN);
        centres.sort_unstable();
        for w in centres.windows(2) {
            let gap = (w[0]..w[1]).filter(|&r| decode_ladder(r, keys).is_none()).count();
            assert!(gap > 0, "no dead band between {} and {}", w[0], w[1]);
        }
    }
}

// ------------------------------------------------------------ Debounce

fn run(samples: &[Option<Button>]) -> Vec<Button> {
    let mut d = Debounce::new();
    samples.iter().filter_map(|&s| d.update(s)).collect()
}

fn held(b: Option<Button>, n: usize) -> Vec<Option<Button>> {
    vec![b; n]
}

#[test]
fn press_fires_once_after_debounce_window() {
    let n = DEBOUNCE_SAMPLES as usize;
    let mut d = Debounce::new();
    for i in 0..n - 1 {
        assert_eq!(d.update(Some(Button::Left)), None, "fired early at sample {i}");
    }
    assert_eq!(d.update(Some(Button::Left)), Some(Button::Left));
    for _ in 0..500 {
        assert_eq!(d.update(Some(Button::Left)), None, "held key auto-repeated");
    }
    assert_eq!(d.stable(), Some(Button::Left));
}

#[test]
fn chatter_shorter_than_window_is_ignored() {
    let n = DEBOUNCE_SAMPLES as usize;
    let mut s = Vec::new();
    for _ in 0..50 {
        s.extend(held(Some(Button::Up), n - 1));
        s.push(None);
    }
    assert!(run(&s).is_empty());
}

#[test]
fn bounce_on_press_and_release_yields_one_event() {
    let mut s = held(None, 5);
    // contact bounce on press
    s.extend([Some(Button::Confirm), None, Some(Button::Confirm), None]);
    s.extend(held(Some(Button::Confirm), 20));
    // bounce on release
    s.extend([None, Some(Button::Confirm), None, Some(Button::Confirm)]);
    s.extend(held(None, 20));
    assert_eq!(run(&s), vec![Button::Confirm]);
}

#[test]
fn release_then_repress_fires_again() {
    let n = DEBOUNCE_SAMPLES as usize;
    let mut s = held(Some(Button::Down), n + 2);
    s.extend(held(None, n));
    s.extend(held(Some(Button::Down), n));
    assert_eq!(run(&s), vec![Button::Down, Button::Down]);
}

#[test]
fn release_shorter_than_window_does_not_refire() {
    let n = DEBOUNCE_SAMPLES as usize;
    let mut s = held(Some(Button::Down), n + 2);
    s.extend(held(None, n - 1));
    s.extend(held(Some(Button::Down), n + 2));
    assert_eq!(run(&s), vec![Button::Down]);
}

#[test]
fn rolling_between_keys_on_one_ladder_reports_the_new_key() {
    // Ladder keys are mutually exclusive per sample; a roll from one key to
    // another without a stable release still reports the second key.
    let n = DEBOUNCE_SAMPLES as usize;
    let mut s = held(Some(Button::Left), n);
    s.extend(held(Some(Button::Right), n));
    assert_eq!(run(&s), vec![Button::Left, Button::Right]);
}

#[test]
fn transient_through_other_key_window_is_suppressed() {
    // One sample landing in another key's window mid-sweep (press edge) must
    // not register as that key.
    let mut s = held(None, 5);
    s.push(Some(Button::Back)); // sweep passes Back's band
    s.push(Some(Button::Confirm)); // ...and Confirm's
    s.extend(held(Some(Button::Right), 10));
    assert_eq!(run(&s), vec![Button::Right]);
}
