// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// What a pane of the analyzer's plot shows, worked out from a spectrum's
// arrays as the instrument works it out: each measurement's values in its
// unit.

use crate::stream::{CROSS, POWER_A, POWER_B, Pane, Spectrum, TIME, ZOOM};
use std::f64::consts::{SQRT_2, TAU};

/// The settings a unit reads beyond the pane's tokens, as
/// `Sr835::units` reads them.
#[derive(Clone, Copy, Debug)]
pub struct Units {
    /// The EU for each volt, with g converted 9.80665 m/s² for each g.
    pub eu_scale: f64,
    /// ANALyzer:UNIT:LOAD, the dBm's load in ohms.
    pub load: f64,
    /// ANALyzer:UNIT:DBREFerence, in EU.
    pub db_ref: f64,
    /// ANALyzer:INPut:REFerence B: B the transfer function's reference.
    pub ref_b: bool,
}

/// A pane's values: its traces, against x evenly spaced from `x0` by
/// `step` (Hz, or seconds for a record and a correlation), or against
/// `xs`.
pub struct Curves {
    pub x0: f64,
    pub step: f64,
    pub xs: Option<Vec<f64>>,
    pub y: Vec<Vec<f32>>,
}

/// The values pane `p` shows of `s`, or why there are none.
pub fn curves(s: &Spectrum, p: &Pane, u: &Units) -> Result<Curves, String> {
    let n = s.points;
    let array = |bit: u32| -> Option<&[f32]> {
        if s.kind & TIME != 0 || s.kind & bit == 0 {
            return None;
        }
        let at = (s.kind & (bit - 1) & (POWER_A | POWER_B)).count_ones() as usize;
        s.arrays.get(at).map(|a| &a[..])
    };
    let missing = |what: &str| format!("the spectrum carries no {what}");
    let power = |c: usize| array([POWER_A, POWER_B][c]).ok_or_else(|| missing(["power of A", "power of B"][c]));
    let cross = || -> Result<Vec<(f64, f64)>, String> {
        let at = (s.kind & (POWER_A | POWER_B)).count_ones() as usize;
        let (re, im) = (s.arrays.get(at), s.arrays.get(at + 1));
        match (s.kind & CROSS != 0, re, im) {
            (true, Some(re), Some(im)) => Ok(re.iter().zip(im).map(|(&a, &b)| (f64::from(a), f64::from(b))).collect()),
            _ => Err(missing("cross spectrum")),
        }
    };
    // Each point's RBW and the block's length, which densities and
    // energies take.
    let rbw: Vec<f64> = match &s.segments {
        Some((_, r)) => r.clone(),
        None => vec![f64::from(s.enbw) * s.step; n],
    };
    let t = 1.0 / s.step;
    let level = |v: &[f64]| v.iter().zip(&rbw).map(|(&v, &bw)| unit(v, &p.unit, bw, t, u) as f32).collect::<Vec<_>>();
    let wide = |a: &[f32]| a.iter().map(|&v| f64::from(v)).collect::<Vec<f64>>();
    let radians = p.y_unit.contains("rad");
    let angle = |z: (f64, f64)| {
        let a = z.1.atan2(z.0);
        (if radians { a } else { a.to_degrees() }) as f32
    };
    let spectrum = |y: Vec<Vec<f32>>| {
        let (x0, xs) = match &s.segments {
            Some((f, _)) => (s.f0, Some(f.clone())),
            None => (s.f0, None),
        };
        Ok(Curves { x0, step: s.step, xs, y })
    };
    let record = |y: Vec<Vec<f32>>, x0: f64, step: f64| Ok(Curves { x0, step, xs: None, y });
    // The pane's inputs, A as 0 and B as 1, in the order of its curves.
    let inputs: Vec<usize> = p.inputs.chars().filter_map(|c| "AB".find(c)).collect();
    match p.meas.as_str() {
        "SPECTRUM" if p.part != "MAGNITUDE" => Err("the stream carries the spectra's powers, not their phases".into()),
        "SPECTRUM" => spectrum(inputs.iter().map(|&c| Ok(level(&wide(power(c)?)))).collect::<Result<_, String>>()?),
        "CROSS" | "TRANSFER" => {
            let x = cross()?;
            let transfer = p.meas == "TRANSFER";
            let z: Vec<(f64, f64)> = match transfer {
                true => {
                    let r = power(usize::from(u.ref_b))?;
                    x.iter().zip(r).map(|(&(a, b), &r)| if r > 0.0 { (a / f64::from(r), b / f64::from(r)) } else { (f64::NAN, f64::NAN) }).collect()
                }
                false => x,
            };
            let by = if transfer { 10.0 } else { 5.0 };
            let y = match p.display.as_str() {
                "LOGMAG" => z.iter().map(|z| (by * (z.0 * z.0 + z.1 * z.1).max(1e-60).log10()) as f32).collect(),
                "LINMAG" if transfer => z.iter().map(|z| z.0.hypot(z.1) as f32).collect(),
                "LINMAG" => z.iter().map(|z| z.0.hypot(z.1).sqrt() as f32).collect(),
                "REAL" => z.iter().map(|z| z.0 as f32).collect(),
                "IMAGINARY" => z.iter().map(|z| z.1 as f32).collect(),
                "PHASE" => z.iter().map(|&z| angle(z)).collect(),
                d => return Err(format!("blitscope does not draw the {d} display yet")),
            };
            spectrum(vec![y])
        }
        "COHERENCE" | "SN" | "COHPOWER" => {
            let (a, b, x) = (power(0)?, power(1)?, cross()?);
            // Without an average that estimates it, the coherence is 1.
            let estimates = matches!(s.shown.average_type.as_str(), "RMS" | "EXPONENTIAL" | "FAST" | "SLOW");
            let gamma: Vec<f64> = (0..n)
                .map(|k| {
                    let q = f64::from(a[k]) * f64::from(b[k]);
                    let xx = x[k].0 * x[k].0 + x[k].1 * x[k].1;
                    match (estimates, q > 0.0) {
                        (false, _) => 1.0,
                        (true, true) => (xx / q).min(1.0),
                        (true, false) => f64::NAN,
                    }
                })
                .collect();
            let y = match p.meas.as_str() {
                "COHERENCE" => gamma.iter().map(|&g| g as f32).collect(),
                "SN" => gamma.iter().map(|g| (10.0 * (g / (1.0 - g)).clamp(1e-30, f64::INFINITY).log10()) as f32).collect(),
                _ => {
                    let r = if u.ref_b { a } else { b };
                    level(&gamma.iter().zip(r).map(|(g, &r)| g * f64::from(r)).collect::<Vec<_>>())
                }
            };
            spectrum(vec![y])
        }
        "TIME" | "LIVE" => {
            if s.kind & TIME == 0 || s.arrays.len() < 2 {
                return Err(missing("time record"));
            }
            record(inputs.iter().map(|&c| s.arrays[c].clone()).collect(), 0.0, s.step)
        }
        "ACORR" | "XCORR" => {
            let xs: Vec<Vec<(f64, f64)>> = match p.meas.as_str() {
                "ACORR" => inputs.iter().map(|&c| Ok(wide(power(c)?).into_iter().map(|p| (p, 0.0)).collect())).collect::<Result<_, String>>()?,
                _ => vec![cross()?],
            };
            let zoom = s.kind & ZOOM != 0;
            let points = if zoom { n } else { 2 * n };
            let m = points.next_power_of_two();
            let e = f64::from(s.enbw);
            let correlation = |x: &[(f64, f64)]| -> Vec<f32> {
                let (mut re, mut im) = (vec![0.0; m], vec![0.0; m]);
                for (k, &(a, b)) in x.iter().enumerate() {
                    let (a, b) = if a.is_finite() && b.is_finite() { (a / e, b / e) } else { (0.0, 0.0) };
                    let j = (k + m - n / 2) % m;
                    match (zoom, k) {
                        (true, _) => (re[j], im[j]) = (a, b),
                        (false, 0) => re[0] = a,
                        _ => (re[k], im[k], re[m - k], im[m - k]) = (a / 2.0, b / 2.0, a / 2.0, -b / 2.0),
                    }
                }
                inverse_fft(&mut re, &mut im);
                (0..m).map(|i| re[(i + m / 2) % m] as f32).collect()
            };
            let lag = 1.0 / (m as f64 * s.step);
            record(xs.iter().map(|x| correlation(x)).collect(), -((m / 2) as f64) * lag, lag)
        }
        m => Err(format!("blitscope does not draw the {m} measurement yet")),
    }
}

/// Whether the pane's values are drawn on a log axis: a magnitude not in
/// dB with ANALyzer:YAXis LOG.
pub fn log_y(p: &Pane) -> bool {
    let magnitude = match p.meas.as_str() {
        "SPECTRUM" => p.part == "MAGNITUDE",
        "CROSS" | "TRANSFER" => p.display == "LINMAG",
        "COHPOWER" => true,
        _ => false,
    };
    p.y_axis == "LOG" && magnitude && !p.y_unit.starts_with("dB")
}

/// A power `p` in V² in `unit`, a density over `bw` Hz, `t` the block's
/// length, as ANALyzer:UNIT names it.
fn unit(p: f64, unit: &str, bw: f64, t: f64, u: &Units) -> f64 {
    let density = matches!(unit, "DBVRTHZ" | "VRMSRTHZ" | "DBMHZ" | "V2HZ" | "V2SHZ" | "EURTHZ" | "DBREHZ");
    let p = if density { p / bw } else { p };
    let rms = p.max(0.0).sqrt();
    let db = |x: f64| 10.0 * x.max(1e-30).log10();
    match unit {
        _ if p.is_nan() => f64::NAN,
        "DBV" | "DBVRTHZ" => db(p),
        "VRMS" | "VRMSRTHZ" => rms,
        "DBM" | "DBMHZ" => db(p / u.load / 1e-3),
        "VPK" => SQRT_2 * rms,
        "VPP" => 2.0 * SQRT_2 * rms,
        "V2" | "V2HZ" => p,
        "V2SHZ" => p * t,
        "DBRE" | "DBREHZ" => 20.0 * (rms * u.eu_scale / u.db_ref).max(1e-15).log10(),
        "DBVPK" => db(2.0 * p),
        _ => rms * u.eu_scale,
    }
}

/// The sum over k of x[k] e^(i 2 pi j k / n) at each j, in place; n a
/// power of two.
fn inverse_fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let bits = n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> (usize::BITS - bits);
        if j > i {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let (c, s) = ((TAU / len as f64).cos(), (TAU / len as f64).sin());
        for start in (0..n).step_by(len) {
            let (mut wr, mut wi) = (1.0, 0.0);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let (tr, ti) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                (re[b], im[b]) = (re[a] - tr, im[a] - ti);
                (re[a], im[a]) = (re[a] + tr, im[a] + ti);
                (wr, wi) = (wr * c - wi * s, wr * s + wi * c);
            }
        }
        len *= 2;
    }
}
