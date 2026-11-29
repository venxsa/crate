// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The guest's screen: a copy of the latest frame, and the window it shows in.
//!
//! The copy is what makes a window usable at any time: a new surface gets the
//! picture at once, a window's back buffer can be brought up to date wherever
//! it is stale, and screenshots are taken without asking the guest.

use std::sync::{Mutex, MutexGuard};

use crate::window::Window;

/// A rectangle in pixels, its right and bottom edges excluded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Area {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

/// The latest frame: rows of RGBX pixels without padding.
#[derive(Default)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    /// Counts the frames taken, from 1.
    pub sequence: u64,
}

impl Picture {
    pub const fn empty() -> Self {
        Picture {
            width: 0,
            height: 0,
            pixels: Vec::new(),
            sequence: 0,
        }
    }

    /// Takes the part `dirty` of a frame whose rows are `stride` bytes apart,
    /// or all of it when its size is new; returns what changed here.
    pub fn update(
        &mut self,
        width: u32,
        height: u32,
        stride: usize,
        pixels: &[u8],
        dirty: Area,
    ) -> Option<Area> {
        let row = width as usize * 4;
        if width == 0
            || height == 0
            || stride < row
            || pixels.len() < stride * (height as usize - 1) + row
        {
            return None;
        }
        let whole = Area {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let area = if (self.width, self.height) != (width, height) {
            self.width = width;
            self.height = height;
            self.pixels = vec![0; row * height as usize];
            whole
        } else {
            Area {
                left: dirty.left.min(width),
                top: dirty.top.min(height),
                right: dirty.right.min(width),
                bottom: dirty.bottom.min(height),
            }
        };
        if area.left >= area.right || area.top >= area.bottom {
            return None;
        }
        let (from, to) = (area.left as usize * 4, area.right as usize * 4);
        for y in area.top as usize..area.bottom as usize {
            self.pixels[y * row + from..y * row + to]
                .copy_from_slice(&pixels[y * stride + from..y * stride + to]);
        }
        self.sequence += 1;
        Some(area)
    }
}

pub struct Screen {
    pub picture: Picture,
    pub window: Option<Window>,
}

static SCREEN: Mutex<Screen> = Mutex::new(Screen {
    picture: Picture::empty(),
    window: None,
});

pub fn lock() -> MutexGuard<'static, Screen> {
    SCREEN.lock().unwrap_or_else(|e| e.into_inner())
}

impl Screen {
    pub fn frame(&mut self, width: u32, height: u32, stride: usize, pixels: &[u8], dirty: Area) {
        if let Some(area) = self.picture.update(width, height, stride, pixels, dirty) {
            if let Some(window) = &mut self.window {
                window.present(&self.picture, area);
            }
        }
    }

    /// Shows the picture in `window` from now on; `None` for no window. On
    /// return the previous window is no longer used.
    pub fn set_window(&mut self, window: Option<Window>) {
        self.window = window;
        if let Some(window) = &mut self.window {
            if self.picture.sequence > 0 {
                let area = Area {
                    left: 0,
                    top: 0,
                    right: self.picture.width,
                    bottom: self.picture.height,
                };
                window.present(&self.picture, area);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_what_changed() {
        let mut picture = Picture::empty();
        // 2x2 with 4 bytes of padding a row.
        let first: Vec<u8> = (0..24).collect();
        let none = Area::default();
        let area = picture.update(2, 2, 12, &first, none).unwrap();
        assert_eq!((area.right, area.bottom), (2, 2), "a new size is whole");
        assert_eq!(picture.pixels[8..12], first[12..16]);
        let second = vec![99; 24];
        let dirty = Area {
            left: 1,
            top: 1,
            right: 9,
            bottom: 9,
        };
        picture.update(2, 2, 12, &second, dirty).unwrap();
        assert_eq!(picture.pixels[12..16], [99; 4]);
        assert_eq!(
            picture.pixels[..12],
            [0, 1, 2, 3, 4, 5, 6, 7, 12, 13, 14, 15]
        );
        assert_eq!(picture.update(2, 2, 12, &second, none), None);
        assert_eq!(picture.update(2, 2, 4, &second, dirty), None, "short rows");
        assert_eq!(
            picture.update(8, 8, 32, &second, dirty),
            None,
            "short frame"
        );
        assert_eq!(picture.sequence, 2);
    }
}
