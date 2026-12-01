//! Hardware-independent button logic: resistor-ladder decoding and debounce.
//!
//! Kept free of `esp-hal` imports so `quire-sim-tests/tests/input_logic.rs`
//! can compile this exact file on the host (`#[path]` include) and test it
//! with `cargo test`. Only the ADC sampling itself lives in `board.rs`.

// Items are used by firmware, diag builds, or the host tests - not all three.
#![allow(dead_code)]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Back,
    Confirm,
    Left,
    Right,
    Up,
    Down,
    Power,
}

impl Button {
    pub const ALL: [Button; 7] = [
        Button::Back,
        Button::Confirm,
        Button::Left,
        Button::Right,
        Button::Up,
        Button::Down,
        Button::Power,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Button::Back => "Back",
            Button::Confirm => "Confirm",
            Button::Left => "Left",
            Button::Right => "Right",
            Button::Up => "Up",
            Button::Down => "Down",
            Button::Power => "Power",
        }
    }
}

// Ladder values for zero-calibrated ADC readings (see `AdcCal` in board.rs).
// Centres are CrossPoint's averages from real X4 units (freeink-sdk
// InputManager.cpp); confirm on this unit with BTN-2.
/// Readings at or above this are "no key pressed" on either ladder (idle is
/// near 4095).
pub const LADDER_IDLE_MIN: u16 = 3900;
/// Max distance from a key's centre value that still counts as that key.
pub const LADDER_TOLERANCE: u16 = 250;
pub const LADDER1_KEYS: [(Button, u16); 4] = [
    (Button::Back, 3512),
    (Button::Confirm, 2694),
    (Button::Left, 1493),
    (Button::Right, 5),
];
pub const LADDER2_KEYS: [(Button, u16); 2] = [(Button::Up, 2242), (Button::Down, 5)];

/// Which ladder (1 or 2) a key sits on and its calibrated centre value.
/// `None` for `Power`, which is a plain GPIO.
pub fn ladder_of(button: Button) -> Option<(u8, u16)> {
    let find = |keys: &[(Button, u16)]| keys.iter().find(|(b, _)| *b == button).map(|&(_, c)| c);
    find(&LADDER1_KEYS)
        .map(|c| (1, c))
        .or_else(|| find(&LADDER2_KEYS).map(|c| (2, c)))
}

/// Map a raw 12-bit ladder reading to the nearest key, if any.
pub fn decode_ladder(raw: u16, keys: &[(Button, u16)]) -> Option<Button> {
    if raw >= LADDER_IDLE_MIN {
        return None;
    }
    keys.iter()
        .map(|&(b, centre)| (b, raw.abs_diff(centre)))
        .filter(|&(_, d)| d <= LADDER_TOLERANCE)
        .min_by_key(|&(_, d)| d)
        .map(|(b, _)| b)
}

/// Consecutive identical samples required before a state change is accepted.
/// At the 10 ms poll interval this is a 30 ms debounce window.
pub const DEBOUNCE_SAMPLES: u8 = 3;

#[derive(Clone, Copy, Debug)]
pub struct Debounce {
    stable: Option<Button>,
    candidate: Option<Button>,
    count: u8,
}

impl Debounce {
    pub const fn new() -> Self {
        Self {
            stable: None,
            candidate: None,
            count: 0,
        }
    }

    /// Feed one sample; returns `Some(button)` on a debounced press edge.
    pub fn update(&mut self, sample: Option<Button>) -> Option<Button> {
        if sample != self.candidate {
            self.candidate = sample;
            self.count = 1;
            return None;
        }
        if self.count < DEBOUNCE_SAMPLES {
            self.count += 1;
        }
        if self.count == DEBOUNCE_SAMPLES && self.stable != sample {
            self.stable = sample;
            return sample;
        }
        None
    }

    /// Current debounced state (`None` = released).
    pub fn stable(&self) -> Option<Button> {
        self.stable
    }
}
