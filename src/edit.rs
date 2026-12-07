// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// A line of text being typed, with a cursor the arrow keys move.

use crate::view::{Canvas, Rect, TEXT};
use crate::x11::Key;

#[derive(Clone, Debug, Default)]
pub struct Edit {
    pub text: String,
    /// The cursor, in characters from the start.
    at: usize,
}

impl Edit {
    /// `text`, with the cursor after it.
    pub fn new(text: &str) -> Edit {
        Edit { text: text.into(), at: text.chars().count() }
    }

    fn byte(&self, at: usize) -> usize {
        self.text.char_indices().nth(at).map_or(self.text.len(), |(i, _)| i)
    }

    /// Takes a key that edits the text, and says whether it took it.
    pub fn key(&mut self, k: Key) -> bool {
        let n = self.text.chars().count();
        match k {
            Key::Char(c) => {
                let i = self.byte(self.at);
                self.text.insert(i, c);
                self.at += 1;
            }
            Key::Backspace if self.at > 0 => {
                self.at -= 1;
                let i = self.byte(self.at);
                self.text.remove(i);
            }
            Key::Delete if self.at < n => {
                let i = self.byte(self.at);
                self.text.remove(i);
            }
            Key::Left => self.at = self.at.saturating_sub(1),
            Key::Right => self.at = (self.at + 1).min(n),
            Key::Home => self.at = 0,
            Key::End => self.at = n,
            Key::Backspace | Key::Delete => {}
            Key::Enter | Key::Escape => return false,
        }
        true
    }

    /// The text at `x, y` in characters of `size`, and the cursor in it.
    pub fn draw(&self, c: &mut Canvas, x: i32, y: i32, size: i32, color: u32) {
        c.text(x, y, size, &self.text, color);
        c.fill(Rect { x: x + self.at as i32 * 6 * size - 1, y: y - size, w: size.max(2) / 2 + 1, h: 9 * size }, TEXT);
    }
}
