// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// A waterfall's rows with a row time (DISPlay:PANE<p>:WATerfall:ROWTime),
// each the mean of the spectra that came in its time, as the panel
// gathers them.

use sr835::stream::Spectrum;
use std::time::Instant;

/// The row time; when the last row ended and the last spectrum came; the
/// row under way: its arrays' sums, their count and its newest spectrum.
#[derive(Default)]
pub struct Rows {
    every: f64,
    end: Option<Instant>,
    prev: Option<Instant>,
    sum: Vec<Vec<f64>>,
    n: u32,
    newest: Option<Spectrum>,
}

impl Rows {
    /// Takes spectrum `s`, come `at`, with a row time of `every` seconds;
    /// gives the rows it ends.  A row ends with the first spectrum that
    /// comes no more than half the last spectrum interval short of the
    /// row time after the last row ended; the first spectrum is a row of
    /// its own, and one of other points ends the row under way first.
    pub fn take(&mut self, s: &Spectrum, every: f64, at: Instant) -> Vec<Spectrum> {
        if self.every != every {
            *self = Rows { every, ..Rows::default() };
        }
        let points = |s: &Spectrum| (s.kind, s.points, s.f0, s.step);
        let mut rows = Vec::new();
        if let Some(o) = self.newest.take_if(|o| points(o) != points(s)) {
            rows.push(self.close(o));
        }
        match self.n {
            0 => self.sum = s.arrays.iter().map(|a| a.iter().map(|&v| f64::from(v)).collect()).collect(),
            _ => {
                for (sum, a) in self.sum.iter_mut().zip(&s.arrays) {
                    sum.iter_mut().zip(a).for_each(|(sum, &v)| *sum += f64::from(v));
                }
            }
        }
        self.n += 1;
        let since = |t: Option<Instant>| t.map_or(0.0, |t| at.duration_since(t).as_secs_f64());
        let ends = self.end.is_none() || since(self.end) >= every - 0.5 * since(self.prev);
        self.prev = Some(at);
        match ends {
            true => {
                self.end = Some(at);
                rows.push(self.close(s.clone()));
            }
            false => self.newest = Some(s.clone()),
        }
        rows
    }

    /// The row under way, whose newest spectrum is `last`: last with the
    /// spectra's mean.
    fn close(&mut self, mut last: Spectrum) -> Spectrum {
        if self.n > 1 {
            let n = f64::from(self.n);
            last.arrays = self.sum.iter().map(|s| s.iter().map(|&x| (x / n) as f32).collect()).collect();
        }
        self.n = 0;
        last
    }
}
