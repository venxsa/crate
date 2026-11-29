// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Android's key codes (`android.view.KeyEvent.KEYCODE_*`) as Linux input
//! event codes (`input-event-codes.h`), which virtio-input speaks.

/// KEYCODE_A to KEYCODE_Z (29 to 54).
const LETTERS: [u16; 26] = [
    30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45,
    21, 44,
];
/// KEYCODE_NUMPAD_0 to KEYCODE_NUMPAD_9 (144 to 153).
const KEYPAD: [u16; 10] = [82, 79, 80, 81, 75, 76, 77, 71, 72, 73];

/// The Linux code for an Android key code, or `None` for a key the guest has
/// no use for (Back, Home, the volume and power keys stay the phone's).
pub fn linux_code(android: i32) -> Option<u16> {
    let code = match android {
        7 => 11,
        // KEYCODE_1 to KEYCODE_9.
        8..=16 => (android - 6) as u16,
        19 => 103,
        20 => 108,
        21 => 105,
        22 => 106,
        29..=54 => LETTERS[(android - 29) as usize],
        55 => 51,
        56 => 52,
        57 => 56,
        58 => 100,
        59 => 42,
        60 => 54,
        61 => 15,
        62 => 57,
        66 => 28,
        67 => 14,
        68 => 41,
        69 => 12,
        70 => 13,
        71 => 26,
        72 => 27,
        73 => 43,
        74 => 39,
        75 => 40,
        76 => 53,
        // KEYCODE_MENU is the keyboard's menu (compose) key.
        82 => 127,
        92 => 104,
        93 => 109,
        111 => 1,
        112 => 111,
        113 => 29,
        114 => 97,
        115 => 58,
        116 => 70,
        117 => 125,
        118 => 126,
        120 => 99,
        121 => 119,
        122 => 102,
        123 => 107,
        124 => 110,
        // KEYCODE_F1 to KEYCODE_F10, then F11 and F12.
        131..=140 => (android - 131 + 59) as u16,
        141 => 87,
        142 => 88,
        143 => 69,
        144..=153 => KEYPAD[(android - 144) as usize],
        154 => 98,
        155 => 55,
        156 => 74,
        157 => 78,
        158 => 83,
        159 => 121,
        160 => 96,
        161 => 117,
        _ => return None,
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_the_keys_of_a_keyboard() {
        for (android, linux) in [
            (7, 11),
            (8, 2),
            (16, 10),
            (29, 30),
            (54, 44),
            (66, 28),
            (111, 1),
            (131, 59),
            (140, 68),
            (142, 88),
            (144, 82),
            (153, 73),
        ] {
            assert_eq!(linux_code(android), Some(linux), "key {android}");
        }
        for phone in [3, 4, 24, 25, 26] {
            assert_eq!(linux_code(phone), None);
        }
    }

    #[test]
    fn no_two_keys_share_a_code() {
        let mut seen = std::collections::HashSet::new();
        for android in 0..300 {
            if let Some(code) = linux_code(android) {
                assert!(seen.insert(code), "key {android} repeats {code}");
            }
        }
    }
}
