// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// FFT mode's menu as SYSTem:MENU? gives it: the pages of the front panel's
// sidebar and their tiles, each with the SCPI that shows and sets it; and
// the lines above and under the plot, as DISPlay:LINes? gives them.

use std::io;

/// One page of the sidebar: its id, its title (# for the marker's or
/// pane's number), and its tiles in the panel's order, each with the
/// conditions the panel shows it under.
#[derive(Clone, Debug)]
pub struct Page {
    pub id: String,
    pub title: String,
    pub tiles: Vec<(Tile, Vec<Cond>)>,
}

/// A condition: it holds while the header's query answers one of the
/// tokens.  With `only`, it does not hide the tile; while it holds, the
/// setting's choice offers only those tokens.
#[derive(Clone, Debug)]
pub struct Cond {
    pub header: String,
    pub tokens: Vec<String>,
    pub only: Option<Vec<String>>,
}

impl Cond {
    /// Whether the condition holds for the header's answer.
    pub fn holds(&self, answer: &str) -> bool {
        self.tokens.iter().any(|t| t.eq_ignore_ascii_case(answer.trim()))
    }
}

#[derive(Clone, Debug)]
pub enum Tile {
    /// Leads to the page `target`; to a marker's or a pane's page, with
    /// its number.
    Link { title: String, target: String, number: Option<u8> },
    /// A setting: its header and what it takes.
    Setting { title: String, header: String, kind: Kind },
    /// A value the header's query reads, in `unit`, and that the header
    /// sets unless it is only a reading.
    Value { title: String, header: String, unit: String, entered: bool },
    /// A command line, where {header} stands for that header's answer.
    Action { title: String, line: String },
    /// The instrument's Settings pages.
    Settings,
}

#[derive(Clone, Debug)]
pub enum Kind {
    Number { unit: String, lo: f64, hi: f64, res: f64 },
    /// Each choice's token and label.
    Choice(Vec<(String, String)>),
    Switch,
    Text,
}

impl Tile {
    pub fn title(&self) -> &str {
        match self {
            Tile::Link { title, .. } | Tile::Setting { title, .. } | Tile::Value { title, .. } | Tile::Action { title, .. } => title,
            Tile::Settings => "Settings",
        }
    }
}

/// The pages of a SYSTem:MENU? block's data, the menu's first.
pub fn parse(data: &[u8]) -> io::Result<Vec<Page>> {
    let text = std::str::from_utf8(data).map_err(|_| bad("the menu is not text"))?;
    let mut pages: Vec<Page> = Vec::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        let f: Vec<&str> = line.split('\t').collect();
        let own = |s: &str| s.to_string();
        match f[..] {
            ["page", id, title] => pages.push(Page { id: own(id), title: own(title), tiles: Vec::new() }),
            ["tile", page, ref rest @ ..] => {
                let p = pages.last_mut().filter(|p| p.id == page).ok_or_else(|| bad(&format!("a tile of {page} outside its page")))?;
                p.tiles.push(tile(rest).ok_or_else(|| bad(&format!("a tile the menu cannot hold: {line}")))?);
            }
            _ => return Err(bad(&format!("a record the menu cannot hold: {line}"))),
        }
    }
    Ok(pages)
}

fn tile(f: &[&str]) -> Option<(Tile, Vec<Cond>)> {
    let own = |s: &str| s.to_string();
    Some(match *f {
        ["link", title, target, number, when] => (Tile::Link { title: own(title), target: own(target), number: number.parse().ok() }, conds(when)?),
        ["setting", title, header, when, ref kind @ ..] => {
            let kind = match *kind {
                ["number", unit, lo, hi, res] => Kind::Number { unit: own(unit), lo: lo.parse().ok()?, hi: hi.parse().ok()?, res: res.parse().ok()? },
                ["choice", ref pairs @ ..] if pairs.len() % 2 == 0 => Kind::Choice(pairs.chunks(2).map(|p| (own(p[0]), own(p[1]))).collect()),
                ["switch"] => Kind::Switch,
                ["text"] => Kind::Text,
                _ => return None,
            };
            (Tile::Setting { title: own(title), header: own(header), kind }, conds(when)?)
        }
        ["value", title, header, unit, entered, when] => (Tile::Value { title: own(title), header: own(header), unit: own(unit), entered: entered == "1" }, conds(when)?),
        ["action", title, line, when] => (Tile::Action { title: own(title), line: own(line) }, conds(when)?),
        ["settings", when] => (Tile::Settings, conds(when)?),
        _ => return None,
    })
}

/// A tile's conditions: `header=tokens[:only]`, separated by `;`.
fn conds(f: &str) -> Option<Vec<Cond>> {
    let list = |s: &str| s.split(',').map(str::to_string).collect::<Vec<_>>();
    f.split(';')
        .filter(|c| !c.is_empty())
        .map(|c| {
            let (header, rest) = c.split_once('=')?;
            let (tokens, only) = match rest.split_once(':') {
                Some((t, o)) => (t, Some(list(o))),
                None => (rest, None),
            };
            Some(Cond { header: header.to_string(), tokens: list(tokens), only })
        })
        .collect()
}

/// An item of the lines above and under the plot: its caption, its value
/// as the panel writes it, and the keypad's title, header and unit; no
/// header, no keypad.
#[derive(Clone, Debug)]
pub struct Field {
    pub caption: String,
    pub value: String,
    pub title: String,
    pub header: String,
    pub unit: String,
}

#[derive(Clone, Debug)]
pub enum Item {
    Above(Field),
    Below(Field),
    /// A message, in the place of the annunciators.
    Message(String),
    /// A lit annunciator and its colour, 0xRRGGBB.
    Note(String, u32),
}

/// The items of a DISPlay:LINes? block's data, each line's from left to
/// right.
pub fn lines(data: &[u8]) -> io::Result<Vec<Item>> {
    let text = std::str::from_utf8(data).map_err(|_| bad("the lines are not text"))?;
    let own = |s: &str| s.to_string();
    let field = |f: &[&str]| Field { caption: own(f[0]), value: own(f[1]), title: own(f[2]), header: own(f[3]), unit: own(f[4]) };
    text.lines()
        .filter(|l| !l.is_empty())
        .map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            Ok(match f[..] {
                ["above", ref rest @ ..] if rest.len() == 5 => Item::Above(field(rest)),
                ["below", ref rest @ ..] if rest.len() == 5 => Item::Below(field(rest)),
                ["message", text] => Item::Message(own(text)),
                ["note", text, colour] => Item::Note(own(text), u32::from_str_radix(colour, 16).map_err(|_| bad(&format!("a note's colour: {line}")))?),
                _ => return Err(bad(&format!("a line's record the lines cannot hold: {line}"))),
            })
        })
        .collect()
}

fn bad(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_string())
}
