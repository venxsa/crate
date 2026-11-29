// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The guest's absolute pointer as the app drives it.

/// The largest pointer coordinate: 0 to this spans the screen.
const MAX: f32 = 32767.0;

/// `android.view.MotionEvent`'s actions.
pub const ACTION_DOWN: i32 = 0;
pub const ACTION_UP: i32 = 1;
pub const ACTION_MOVE: i32 = 2;
pub const ACTION_CANCEL: i32 = 3;

const LEFT: u32 = 1;

/// A position across the screen, 0 to 1, as the tablet's coordinate.
pub fn coordinate(fraction: f32) -> u32 {
    if fraction.is_nan() {
        return 0;
    }
    (fraction.clamp(0.0, 1.0) * MAX).round() as u32
}

/// The buttons held after a touch event, which presses the left button while
/// the finger is down. `None` for an action that is not one of the four.
pub fn after_touch(buttons: u32, action: i32) -> Option<u32> {
    match action {
        ACTION_DOWN => Some(buttons | LEFT),
        ACTION_UP | ACTION_CANCEL => Some(buttons & !LEFT),
        ACTION_MOVE => Some(buttons),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touches_press_the_left_button() {
        assert_eq!(after_touch(0, ACTION_DOWN), Some(1));
        assert_eq!(after_touch(3, ACTION_MOVE), Some(3));
        assert_eq!(after_touch(3, ACTION_UP), Some(2));
        assert_eq!(after_touch(1, ACTION_CANCEL), Some(0));
        assert_eq!(after_touch(0, 9), None);
    }

    #[test]
    fn coordinates_stay_on_the_screen() {
        assert_eq!(coordinate(-1.0), 0);
        assert_eq!(coordinate(0.5), 16384);
        assert_eq!(coordinate(2.0), 32767);
        assert_eq!(coordinate(f32::NAN), 0);
    }
}
