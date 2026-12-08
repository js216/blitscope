// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// FFT mode's sidebar, as the instrument's front panel has it: the pages
// SYSTem:MENU? describes, each a grid of tiles that show their settings'
// values and set them.

use crate::edit::Edit;
use crate::view::{Canvas, DIM, Rect, TEXT, eng};
use crate::x11::Key;
use sr835::menu::{Kind, Page, Tile};
use sr835::stream::PaneType;
use std::collections::HashMap;

const TILE: u32 = 0x22_22_22;
const TILE_H: i32 = 46;
const HEAD_H: i32 = 30;
const ROW_H: i32 = 28;

/// A choice list or a value being typed, over the page's tiles.
enum Open {
    Choice { header: String, choices: Vec<(String, String)> },
    Entry { header: String, title: String, unit: String, text: Edit, quoted: bool },
}

pub struct Side {
    pub pages: Vec<Page>,
    pub shown: bool,
    /// The page shown and its marker's number, and those above it.
    page: (String, u8),
    trail: Vec<(String, u8)>,
    /// Each header's last answer.
    values: HashMap<String, String>,
    open: Option<Open>,
    /// Where the last frame put each thing a click acts on.
    hits: Vec<(Rect, Hit)>,
    /// The panes the plot shows, as the panel's pages follow them.
    pub panes: Vec<PaneType>,
}

#[derive(Clone, Copy)]
enum Hit {
    Title,
    Back,
    Tile(usize),
    Choice(usize),
    Enter,
    Cancel,
}

/// The marker's number in place of #.
fn numbered(s: &str, n: u8) -> String {
    s.replace('#', &n.to_string())
}

/// A number in its unit: engineering notation for the units that take a
/// prefix, the plain number otherwise.
fn number(a: &str, unit: &str) -> String {
    let Ok(v) = a.trim().parse::<f64>() else { return a.to_string() };
    match unit {
        "Hz" | "s" | "V" | "S/s" => eng(v, unit).trim().trim_start_matches('+').to_string(),
        _ => {
            let s = format!("{v:.6}");
            let s = s.trim_end_matches('0').trim_end_matches('.');
            format!("{s} {unit}").trim_end().to_string()
        }
    }
}

impl Side {
    pub fn new(pages: Vec<Page>) -> Side {
        let first = pages.first().map_or(String::new(), |p| p.id.clone());
        Side { pages, shown: true, page: (first, 1), trail: Vec::new(), values: HashMap::new(), open: None, hits: Vec::new(), panes: Vec::new() }
    }

    /// Shows page `id` for pane or marker `n`, one step down from the
    /// first page, as a double tap on a pane opens its page.
    pub fn show(&mut self, id: &str, n: u8) {
        let first = self.pages.first().map_or(String::new(), |p| p.id.clone());
        self.trail = vec![(first, 1)];
        self.page = (id.to_string(), n);
        self.open = None;
        self.shown = true;
    }

    /// Shows pane `n`'s page in place of another pane's, or the same page
    /// under it, while one is open; whether one was.
    pub fn follow(&mut self, n: u8) -> bool {
        if !self.shown {
            return false;
        }
        let all: Vec<&mut (String, u8)> = self.trail.iter_mut().chain(std::iter::once(&mut self.page)).collect();
        let Some(at) = all.iter().position(|p| p.0 == "Pane") else { return false };
        let old = all[at].1;
        for p in all.into_iter().skip(at).filter(|p| p.1 == old) {
            p.1 = n;
        }
        self.open = None;
        true
    }

    fn page(&self) -> Option<&Page> {
        self.pages.iter().find(|p| p.id == self.page.0)
    }

    /// The page's tiles shown for the measurement `meas`.
    fn tiles(&self, meas: &str) -> Vec<&Tile> {
        // As on the panel, the pages of panes not shown are not offered.
        let shown = |t: &&Tile| match t {
            Tile::Setting { meas: m, .. } => m.is_empty() || m.iter().any(|m| m == meas),
            Tile::Link { target, marker: Some(m), .. } if target == "Pane" => usize::from(*m) <= self.panes.len(),
            _ => true,
        };
        self.page().map_or(Vec::new(), |p| p.tiles.iter().filter(shown).collect())
    }

    /// The headers whose values the page shows, to be asked for.
    pub fn headers(&self, meas: &str) -> Vec<String> {
        let n = self.page.1;
        self.tiles(meas)
            .into_iter()
            .filter_map(|t| match t {
                Tile::Setting { header, .. } | Tile::Value { header, .. } => Some(numbered(header, n)),
                _ => None,
            })
            .collect()
    }

    pub fn answered(&mut self, values: Vec<(String, String)>) {
        self.values.extend(values);
    }

    /// The tile's value as the panel shows it.
    fn value(&self, t: &Tile) -> String {
        let n = self.page.1;
        let a = |h: &str| self.values.get(&numbered(h, n)).map(|s| s.trim().to_string());
        match t {
            Tile::Setting { header, kind, .. } => {
                let Some(a) = a(header) else { return String::new() };
                match kind {
                    Kind::Choice(c) => c.iter().find(|(t, _)| t.eq_ignore_ascii_case(&a)).map_or(a, |(_, l)| l.clone()),
                    Kind::Switch => if a == "1" { "On" } else { "Off" }.into(),
                    Kind::Number { unit, .. } => number(&a, unit),
                    Kind::Text => a.trim_matches('"').to_string(),
                }
            }
            Tile::Value { header, unit, .. } => a(header).map_or(String::new(), |a| number(&a, unit)),
            _ => String::new(),
        }
    }

    pub fn draw(&mut self, c: &mut Canvas, r: Rect, meas: &str) {
        self.hits.clear();
        c.fill(r, 0x11_11_11);
        let n = self.page.1;
        let title = self.page().map_or("Menu".into(), |p| numbered(&p.title, n));
        let head = Rect { h: HEAD_H, ..r };
        c.text(r.x + 8, r.y + 8, 2, &title, TEXT);
        self.hits.push((Rect { w: r.w - 48, ..head }, Hit::Title));
        let back = Rect { x: r.x + r.w - 44, y: r.y + 2, w: 40, h: HEAD_H - 4 };
        c.button(back, if self.trail.is_empty() { "x" } else { "<" }, false);
        self.hits.push((back, Hit::Back));
        let top = r.y + HEAD_H + 6;
        match &self.open {
            Some(Open::Choice { choices, .. }) => {
                for (i, (_, label)) in choices.iter().enumerate() {
                    let row = Rect { x: r.x + 4, y: top + i as i32 * (ROW_H + 4), w: r.w - 8, h: ROW_H };
                    c.button(row, label, false);
                    self.hits.push((row, Hit::Choice(i)));
                }
            }
            Some(Open::Entry { title, unit, text, .. }) => {
                c.text(r.x + 8, top, 2, title, DIM);
                let field = Rect { x: r.x + 4, y: top + 24, w: r.w - 8, h: ROW_H };
                c.fill(field, DIM);
                c.fill(Rect { x: field.x + 1, y: field.y + 1, w: field.w - 2, h: field.h - 2 }, 0);
                text.draw(c, field.x + 6, field.y + 7, 2, TEXT);
                c.text(field.x + 6 + 12 * (text.text.chars().count() as i32 + 1), field.y + 7, 2, unit, DIM);
                let w = (r.w - 12) / 2;
                let enter = Rect { x: r.x + 4, y: field.y + ROW_H + 8, w, h: ROW_H };
                let cancel = Rect { x: r.x + 8 + w, ..enter };
                c.button(enter, "Enter", false);
                c.button(cancel, "Cancel", false);
                self.hits.push((enter, Hit::Enter));
                self.hits.push((cancel, Hit::Cancel));
            }
            None => {
                let w = (r.w - 12) / 2;
                let tiles: Vec<(String, String, bool)> = self
                    .tiles(meas)
                    .into_iter()
                    .map(|t| match t {
                        Tile::Link { title, .. } => (format!("{} >", numbered(title, n)), String::new(), true),
                        Tile::Action { title, .. } => (numbered(title, n), String::new(), true),
                        Tile::Settings => ("Settings".into(), "on the panel".into(), false),
                        t => (numbered(t.title(), n), self.value(t), false),
                    })
                    .collect();
                for (i, (title, value, centered)) in tiles.iter().enumerate() {
                    let tile = Rect { x: r.x + 4 + (i as i32 % 2) * (w + 4), y: top + (i as i32 / 2) * (TILE_H + 4), w, h: TILE_H };
                    c.fill(tile, TILE);
                    if *centered {
                        c.text(tile.x + 6, tile.y + (TILE_H - 14) / 2, 2, title, TEXT);
                    } else {
                        c.text(tile.x + 6, tile.y + 5, 1, title, DIM);
                        c.text(tile.x + 6, tile.y + 20, 2, value, TEXT);
                    }
                    self.hits.push((tile, Hit::Tile(i)));
                }
            }
        }
    }

    /// A click at `x, y`: the command line it sends, if any.
    pub fn click(&mut self, x: i32, y: i32, meas: &str) -> Option<String> {
        let (_, hit) = *self.hits.iter().find(|(r, _)| r.has(x, y))?;
        let n = self.page.1;
        match hit {
            Hit::Title => self.shown = false,
            Hit::Back if self.open.is_some() => self.open = None,
            Hit::Back => match self.trail.pop() {
                Some(p) => self.page = p,
                None => self.shown = false,
            },
            Hit::Cancel => self.open = None,
            Hit::Enter => return self.enter(),
            Hit::Choice(i) => {
                let Some(Open::Choice { header, choices }) = self.open.take() else { return None };
                return Some(self.sets(header, choices[i].0.clone()));
            }
            Hit::Tile(i) => {
                let t = self.tiles(meas).get(i).map(|&t| t.clone())?;
                match t {
                    Tile::Link { target, marker, .. } => {
                        self.trail.push(self.page.clone());
                        self.page = (target.clone(), marker.unwrap_or(n));
                        // A pane's page acts on the active pane, which the
                        // panel makes the pane opened.
                        if target == "Pane" {
                            return Some(format!("DISPlay:ACTive {}", self.page.1));
                        }
                    }
                    Tile::Action { line, .. } => return Some(numbered(&line, n)),
                    Tile::Settings => {}
                    Tile::Setting { header, kind, title, .. } => {
                        // A waterfall or a 3-D view shows one input, as the
                        // panel offers it.
                        let one = header == "DISPlay:PANE#:INPut" && self.panes.get(usize::from(n) - 1).is_some_and(|&k| k != PaneType::Curve);
                        let header = numbered(&header, n);
                        match kind {
                            Kind::Choice(mut choices) => {
                                choices.retain(|(t, _)| !(one && t == "AB"));
                                self.open = Some(Open::Choice { header, choices });
                            }
                            Kind::Switch => {
                                let on = self.values.get(&header).is_some_and(|v| v.trim() == "1");
                                let line = format!("{header} {}", if on { "OFF" } else { "ON" });
                                self.values.insert(header, if on { "0" } else { "1" }.into());
                                return Some(line);
                            }
                            Kind::Number { unit, .. } => self.entry(header, &title, unit, false),
                            Kind::Text => self.entry(header, &title, String::new(), true),
                        }
                    }
                    Tile::Value { header, unit, entered: true, title } => self.entry(numbered(&header, n), &title, unit, false),
                    Tile::Value { .. } => {}
                }
            }
        }
        None
    }

    fn entry(&mut self, header: String, title: &str, unit: String, quoted: bool) {
        let text = self.values.get(&header).map_or(Edit::default(), |v| Edit::new(v.trim().trim_matches('"')));
        self.open = Some(Open::Entry { header, title: numbered(title, self.page.1), unit, text, quoted });
    }

    fn enter(&mut self) -> Option<String> {
        let Some(Open::Entry { header, text, quoted, .. }) = self.open.take() else { return None };
        let text = text.text;
        Some(if quoted { self.sets(header, format!("\"{text}\"")) } else { self.sets(header, text) })
    }

    /// The command line that sets `header` to `value`, which the tile
    /// shows from now on.
    fn sets(&mut self, header: String, value: String) -> String {
        let line = format!("{header} {value}");
        self.values.insert(header, value);
        line
    }

    /// Whether a value is being typed, which takes the keyboard.
    pub fn typing(&self) -> bool {
        matches!(self.open, Some(Open::Entry { .. }))
    }

    /// A key while a value is being typed: the command line Enter sends.
    pub fn key(&mut self, k: Key) -> Option<String> {
        let Some(Open::Entry { text, .. }) = &mut self.open else { return None };
        match k {
            Key::Enter => return self.enter(),
            Key::Escape => self.open = None,
            k => _ = text.key(k),
        }
        None
    }
}
