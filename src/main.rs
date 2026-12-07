// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// Blitscope: an SR835's lock-in outputs and data stream, live, over USB or
// Ethernet.

mod font;
mod edit;
mod side;
mod view;
mod x11;

use edit::Edit;
use sr835::convert::Curves;
use sr835::stream::{Data, Spectrum, Stream, Waiting};
use sr835::menu::{Field, Item};
use sr835::{Marker, Reading, Sr835};
use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use view::{ADC_RATE, Analyzed, BACK, BAD, CAPTION, Canvas, DIM, WHITE, YELLOW, Rect, Scope, TEXT, Trace, View, WfSet, eng};
use x11::{Display, Event, Key, Keys};

const USAGE: &str = "usage: blitscope [-name instance] [-stream source] [host | usb]\n\
\n\
Shows an SR835's lock-in outputs and its data stream.  Given a host, or\n\
usb, it connects at once, and with -stream (BOTH, ADC or SPECTRA)\n\
starts the stream; the buttons do the same at any time.  Closing\n\
the window puts the stream settings back as it found them.";

#[derive(Clone)]
enum Link {
    /// The SR835 on USB with this serial number.
    Usb(String),
    Tcp(String),
}

/// How long a change of mode may take before the instrument answers.
const SWITCH: Duration = Duration::from_secs(20);
/// The stream buttons and what each streams: both demodulators in lock-in
/// mode, spectra in FFT mode, the ADC's conversions in either.
const SOURCES: [(&str, &str); 3] = [("Lock-in", "BOTH"), ("FFT", "SPECTRA"), ("ADC", "ADC")];

/// The stream buttons, each lit while its source streams; Lock-in and FFT
/// switch the instrument to their mode.  None before a connection.
fn controls(mode: &str, source: Option<&str>) -> Vec<(&'static str, &'static str, bool)> {
    if mode.is_empty() {
        return Vec::new();
    }
    SOURCES.iter().map(|&(name, s)| (name, s, source == Some(s))).collect()
}

/// The plots a stream source fills: demodulator 1, demodulator 2, the
/// ADC's conversions, spectra.
fn panes(source: &str) -> [bool; 4] {
    match source {
        "BOTH" => [true, true, false, false],
        "ADC" => [false, false, true, false],
        _ => [false, false, false, true],
    }
}

enum Cmd {
    Connect(Link),
    /// Makes the link again after the instrument closed it, as it does
    /// when its mode changes.
    Rejoin,
    Disconnect,
    Source(&'static str),
    Rate(i32),
    Stop,
    /// A setting, such as a marker's frequency; {header} in it stands for
    /// that header's answer.
    Set(String),
    /// The headers whose values the sidebar shows.
    Watch(Vec<String>),
    /// Reads the analyzer again: the spectra come from other settings.
    Reread,
}

enum Msg {
    X(Vec<u8>),
    XGone(io::Error),
    Status(String, bool),
    /// Records a second of each demodulator, and the divisor exponent.
    Rate([f64; 2], i32),
    Data(Vec<Data>),
    /// The bits a second that come in on the link, overhead and all; none
    /// while no stream is read.
    Wire(Option<f64>),
    StreamGone(String),
    /// The instrument refused the source picked.
    Refused,
    /// The instrument's mode, as SYSTem:MODE? names it.
    Mode(String),
    /// What the analyzer shows: its markers that are on, the unit, the
    /// frequencies from start to stop; and how many commands the control
    /// thread had handled when it read them.
    Analyzer(Analyzer, u64),
    /// FFT mode's menu; none in lock-in mode.
    Menu(Option<Vec<sr835::menu::Page>>),
    /// The headers the sidebar shows and their answers.
    Values(Vec<(String, String)>),
}

/// What the analyzer shows.
struct Analyzer {
    markers: Vec<Marker>,
    unit: String,
    /// The start and stop frequencies.
    range: (f64, f64),
    /// The measurement, as `ANALyzer:MEASure?` names it.
    meas: String,
    waterfall: WfSet,
    /// The lines above and under the plot.
    lines: Vec<Item>,
    /// The averaging's type and the number set.
    averaging: (String, f64),
    /// The plot's y range: its bottom and its top, in the unit shown;
    /// none while the instrument has no spectrum of the settings in force
    /// or a linear scale fits itself.
    scale: Option<(f64, f64)>,
    /// The settings the units read.
    units: sr835::convert::Units,
}

/// The thread that reads the stream until `stop` is set.
struct Reader {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

/// The instrument's SCPI link: it makes the settings blitscope changes,
/// reads back once what each change made of the analyzer, and runs the
/// stream's reader.  It never polls: a change made on the instrument's
/// panel shows here only after blitscope's next one.
struct Control {
    dev: Option<Sr835>,
    reader: Option<Reader>,
    streaming: bool,
    /// The stream settings as the instrument had them before the first
    /// change, which leaving it puts back.
    found: Option<Vec<String>>,
    /// Why the link was lost, until the next one is made.
    gone: Option<String>,
    /// The link last asked for, to make again after a change of mode.
    link: Option<Link>,
    /// The instrument's mode: the stream's divisor is lock-in mode's only.
    mode: String,
    /// The commands handled.
    done: u64,
    /// The headers the sidebar shows.
    watch: Vec<String>,
    out: Sender<Msg>,
}

impl Control {
    fn say(&self, s: String, ok: bool) {
        let _ = self.out.send(Msg::Status(s, ok));
    }

    fn dev(&mut self) -> &mut Sr835 {
        self.dev.as_mut().expect("connected")
    }

    /// Every error the instrument has queued, which a setting just made
    /// may have raised.
    fn errors(&mut self) -> io::Result<Vec<String>> {
        let mut found = Vec::new();
        for _ in 0..20 {
            let e = self.dev().query("SYSTem:ERRor?")?;
            if e.starts_with("0,") {
                break;
            }
            found.push(e);
        }
        Ok(found)
    }

    /// Sends `cmds`, says what the instrument made of them, and passes on
    /// the stream's rates.
    fn set(&mut self, cmds: &[String]) -> io::Result<bool> {
        for c in cmds {
            self.dev().send(c)?;
        }
        let errors = self.errors()?;
        if !errors.is_empty() {
            self.say(format!("{}: {}", cmds.join("; "), errors.join(" ")), false);
        }
        self.rates()?;
        Ok(errors.is_empty())
    }

    /// Passes on the stream's records a second and divisor exponent.
    fn rates(&mut self) -> io::Result<()> {
        if self.mode != "LOCKIN" {
            let _ = self.out.send(Msg::Rate([0.0; 2], -1));
            return Ok(());
        }
        let rates = self.dev().query("STReam:SRATe?")?;
        let rates: Vec<f64> = rates.split(',').map(|r| r.trim().parse().unwrap_or(f64::NAN)).collect();
        let n: i32 = self.dev().query("STReam:RATE?")?.trim().parse().unwrap_or(-1);
        let _ = self.out.send(Msg::Rate([rates[0], *rates.get(1).unwrap_or(&rates[0])], n));
        Ok(())
    }

    fn stop_reader(&mut self) {
        if let Some(r) = self.reader.take() {
            r.stop.store(true, Ordering::Relaxed);
            let _ = r.thread.join();
            let _ = self.out.send(Msg::Wire(None));
        }
    }

    fn start_reader(&mut self, mut stream: Stream) {
        let stop = Arc::new(AtomicBool::new(false));
        let (out, flag) = (self.out.clone(), stop.clone());
        let thread = thread::spawn(move || {
            let mut counted = (Instant::now(), stream.wire_bits().unwrap_or(0));
            while !flag.load(Ordering::Relaxed) {
                if counted.0.elapsed() >= Duration::from_secs(1) {
                    let now = (Instant::now(), stream.wire_bits().unwrap_or(counted.1));
                    let rate = (now.1 - counted.1) as f64 / (now.0 - counted.0).as_secs_f64();
                    if out.send(Msg::Wire(Some(rate))).is_err() {
                        return;
                    }
                    counted = now;
                }
                match stream.read() {
                    Ok(d) if d.is_empty() => {}
                    Ok(d) => {
                        if out.send(Msg::Data(d)).is_err() {
                            return;
                        }
                    }
                    // A stream stopped on purpose ends without a word.
                    Err(_) if flag.load(Ordering::Relaxed) => return,
                    Err(e) => {
                        let why = match e.kind() {
                            ErrorKind::UnexpectedEof => "the instrument closed the connection".to_string(),
                            _ => e.to_string(),
                        };
                        let _ = out.send(Msg::StreamGone(why));
                        return;
                    }
                }
            }
        });
        self.reader = Some(Reader { stop, thread });
    }

    fn command(&mut self, c: Cmd) -> io::Result<()> {
        match c {
            Cmd::Connect(link) => {
                self.leave()?;
                self.stop_reader();
                self.dev = None;
                self.link = Some(link.clone());
                match self.open(&link) {
                    Ok(()) => self.rates()?,
                    Err(e) => self.say(format!("{}: {e}", name(&link)), false),
                }
            }
            Cmd::Rejoin => {
                self.stop_reader();
                self.dev = None;
                // Disconnected meanwhile: nothing to make again.
                let Some(link) = self.link.clone() else { return Ok(()) };
                let was = self.mode.clone();
                let start = Instant::now();
                loop {
                    thread::sleep(Duration::from_millis(500));
                    match self.open(&link) {
                        Ok(()) => break,
                        Err(e) if start.elapsed() > SWITCH => {
                            let why = format!("the instrument closed the connection and has not answered for {} s: {e}", SWITCH.as_secs());
                            self.gone = Some(why.clone());
                            self.say(why, false);
                            return Ok(());
                        }
                        Err(_) => {}
                    }
                }
                // A program that closes its connections without a change
                // of mode stopped or was restarted: a fault.
                match was == self.mode {
                    true => self.say(format!("the instrument closed the connection with no change of mode ({was}); connected again"), false),
                    false => self.say(format!("the instrument switched from {was} to {} mode; connected again", self.mode), true),
                }
                self.rates()?;
            }
            Cmd::Reread => {}
            Cmd::Disconnect => {
                let left = self.leave();
                self.stop_reader();
                (self.dev, self.link, self.gone) = (None, None, None);
                self.mode.clear();
                match left {
                    Ok(()) => self.say("disconnected".into(), true),
                    Err(e) => self.say(format!("disconnected; the stream settings were not put back: {e}"), false),
                }
            }
            _ if self.dev.is_none() => match &self.gone {
                Some(why) => self.say(format!("not connected: the link was lost: {why}"), false),
                None => self.say("not connected".into(), false),
            },
            Cmd::Source(s) => {
                // Spectra come in FFT mode only, the demodulators' outputs
                // in lock-in mode only; the ADC's conversions in either.
                let mode = match s {
                    "SPECTRA" => Some("FFT"),
                    "ADC" => None,
                    _ => Some("LOCKIN"),
                };
                if let Some(m) = mode.filter(|&m| m != self.mode) {
                    self.switch(m)?;
                }
                self.remember()?;
                // The stream starts only once the instrument has taken the
                // source, so that it never runs one not picked.
                if !self.set(&[format!("STReam:SOURce {s}")])? {
                    let _ = self.out.send(Msg::Refused);
                    return Ok(());
                }
                if self.set(&["STReam:ENABle ON".into()])? {
                    self.streaming = true;
                    if self.reader.is_none() {
                        let s = Stream::usb(self.dev())?;
                        self.start_reader(s);
                    }
                    self.say(format!("streaming {s}"), true);
                }
            }
            Cmd::Rate(_) if self.mode != "LOCKIN" => {
                self.say(format!("the stream's divisor is lock-in mode's; the instrument is in {} mode", self.mode), false);
            }
            Cmd::Rate(step) => {
                self.remember()?;
                let n: i32 = self.dev().query("STReam:RATE?")?.trim().parse().unwrap_or(0);
                self.set(&[format!("STReam:RATE {}", (n + step).clamp(0, 30))])?;
            }
            Cmd::Set(mut c) => {
                while let Some((a, rest)) = c.split_once('{') {
                    let Some((h, b)) = rest.split_once('}') else { break };
                    c = format!("{a}{}{b}", self.dev().query(&format!("{h}?"))?);
                }
                self.set(&[c])?;
            }
            Cmd::Watch(h) => self.watch = h,
            Cmd::Stop => {
                if self.dev().is_usb() && self.reader.is_some() {
                    self.stop_reader();
                    Stream::stop_usb(self.dev())?;
                }
                self.streaming = false;
                self.set(&["STReam:ENABle OFF".into()])?;
                self.say("stream off".into(), true);
            }
        }
        Ok(())
    }

    /// Connects over `link`.  Over Ethernet the stream shares the SCPI
    /// connection, and its reader runs as long as the connection.
    fn open(&mut self, link: &Link) -> io::Result<()> {
        let (d, stream) = match link {
            Link::Usb(serial) => (Sr835::usb(serial)?, None),
            Link::Tcp(host) => Sr835::websocket(host).map(|(d, s)| (d, Some(s)))?,
        };
        self.dev = Some(d);
        self.gone = None;
        self.mode = self.dev().query("SYSTem:MODE?")?;
        let _ = self.out.send(Msg::Mode(self.mode.clone()));
        let menu = match self.mode.as_str() {
            "FFT" => match self.dev().menu() {
                Ok(m) => Some(m),
                Err(e) if e.kind() == ErrorKind::TimedOut => {
                    self.say(format!("no sidebar: {e}"), false);
                    None
                }
                Err(e) => return Err(e),
            },
            _ => None,
        };
        let _ = self.out.send(Msg::Menu(menu));
        if let Some(s) = stream {
            self.start_reader(s);
        }
        self.say(format!("connected to {}", name(link)), true);
        Ok(())
    }

    /// Switches the instrument to `mode`.  It starts that mode's program,
    /// which closes every connection, so the link is made again once the
    /// program answers.  The stream settings are each mode's own: this
    /// mode's are put back first.
    fn switch(&mut self, mode: &str) -> io::Result<()> {
        self.leave()?;
        self.stop_reader();
        self.say(format!("switching to {mode} mode"), true);
        let start = Instant::now();
        self.dev().send(&format!("SYSTem:MODE {mode}"))?;
        // Until the instrument closes this connection, the program it
        // switches from may still be the one that answers.
        self.dev().wait_closed(SWITCH)?;
        self.dev = None;
        let link = self.link.clone().expect("a link was made");
        loop {
            thread::sleep(Duration::from_millis(500));
            match self.open(&link) {
                Ok(()) => break,
                Err(e) if start.elapsed() > SWITCH => {
                    let why = format!("{mode} mode did not answer within {} s: {e}", SWITCH.as_secs());
                    return Err(io::Error::new(ErrorKind::NotConnected, why));
                }
                Err(_) => {}
            }
        }
        match self.mode == mode {
            true => Ok(()),
            false => Err(io::Error::other(format!("asked for {mode} mode, the instrument came back in {}", self.mode))),
        }
    }

    fn remember(&mut self) -> io::Result<()> {
        if self.found.is_none() {
            let mut f = Vec::new();
            // The divisor is lock-in mode's only.
            let lockin = self.mode == "LOCKIN";
            for q in ["STReam:SOURce", "STReam:RATE", "STReam:ENABle"].into_iter().filter(|&q| lockin || q != "STReam:RATE") {
                f.push(format!("{q} {}", self.dev().query(&format!("{q}?"))?));
            }
            self.found = Some(f);
        }
        Ok(())
    }

    /// Stops the stream and puts back the settings it found.
    fn leave(&mut self) -> io::Result<()> {
        if self.dev.is_none() {
            return Ok(());
        }
        if self.streaming {
            self.command(Cmd::Stop)?;
        }
        if let Some(f) = self.found.take() {
            self.set(&f)?;
        }
        Ok(())
    }

    /// Passes on the values of the headers the sidebar shows: all in one
    /// line, or where the instrument refuses one, each on its own.
    fn values(&mut self) {
        let Some(dev) = self.dev.as_mut().filter(|_| self.mode == "FFT" && !self.watch.is_empty()) else { return };
        let line: Vec<String> = self.watch.iter().map(|h| format!(":{h}?")).collect();
        let all = match dev.query(&line.join(";")) {
            Ok(a) => a.split(';').map(str::to_string).collect::<Vec<_>>(),
            Err(e) if e.kind() == ErrorKind::TimedOut => Vec::new(),
            Err(e) => return self.lost(e),
        };
        let mut found = Vec::new();
        if all.len() == self.watch.len() {
            // A refused query answers empty, its reason queued.
            let refused = all.iter().any(|a| a.trim().is_empty());
            found.extend(self.watch.iter().cloned().zip(all).filter(|(_, a)| !a.trim().is_empty()));
            // Each refused query queued its reason; all are read.
            if refused {
                match self.errors() {
                    Ok(why) => self.say(format!("the sidebar's {}: {}", line.join(";"), why.join("; ")), false),
                    Err(e) => return self.lost(e),
                }
            }
        } else {
            for h in self.watch.clone() {
                match dev.query(&format!("{h}?")) {
                    Ok(a) => found.push((h, a)),
                    Err(e) if e.kind() == ErrorKind::TimedOut => {}
                    Err(e) => return self.lost(e),
                }
            }
        }
        let _ = self.out.send(Msg::Values(found));
    }

    /// Passes on what the analyzer shows, in FFT mode.
    fn markers(&mut self) {
        let Some(dev) = self.dev.as_mut().filter(|_| self.mode == "FFT") else { return };
        let read = |dev: &mut Sr835| -> io::Result<Analyzer> {
            let markers = dev.markers()?;
            let unit = dev.query(":ANALyzer:UNIT?")?;
            let a = dev.query(":ANALyzer:STARt?;:ANALyzer:STOP?")?;
            let bad = || io::Error::new(ErrorKind::InvalidData, format!("start and stop answered {a:?}"));
            let (lo, hi) = a.split_once(';').ok_or_else(bad)?;
            let range = (lo.trim().parse().map_err(|_| bad())?, hi.trim().parse().map_err(|_| bad())?);
            let w = ":ANALyzer:WATerfall";
            let a = dev.query(&format!("{w}?;{w}:DEPTh?;{w}:ZRANge?;{w}:SKEW?;{w}:HEIGht?;{w}:BASeline?;:ANALyzer:MEASure?"))?;
            let bad = || io::Error::new(ErrorKind::InvalidData, format!("the waterfall's settings answered {a:?}"));
            let f: Vec<&str> = a.split(';').map(str::trim).collect();
            let [mode, depth, traces, skew, height, floor, meas] = f[..] else { return Err(bad()) };
            let n = |v: &str| v.parse::<f64>().map_err(|_| bad());
            let waterfall = WfSet {
                mode: mode.into(),
                depth: n(depth)? as usize,
                traces: n(traces)? as usize,
                skew: n(skew)?,
                height: n(height)? / 100.0,
                floor: n(floor)? / 100.0,
            };
            let lines = dev.lines()?;
            let a = dev.query(":ANALyzer:AVERage:TYPE?;:ANALyzer:AVERage:COUNt?")?;
            let bad = || io::Error::new(ErrorKind::InvalidData, format!("the averaging answered {a:?}"));
            let (kind, n) = a.split_once(';').ok_or_else(bad)?;
            let averaging = (kind.trim().to_string(), n.trim().parse().map_err(|_| bad())?);
            let a = dev.query(":ANALyzer:SCALe:BOTTom?;:ANALyzer:SCALe:TOP?")?;
            let bad = || io::Error::new(ErrorKind::InvalidData, format!("the scale answered {a:?}"));
            let (lo, hi) = a.split_once(';').ok_or_else(bad)?;
            // A refused query answers empty, its reason queued: both are
            // refused until a spectrum of the settings in force has come,
            // and the queue is emptied below.
            let scale = match lo.trim().is_empty() || hi.trim().is_empty() {
                true => None,
                false => Some((lo.trim().parse().map_err(|_| bad())?, hi.trim().parse().map_err(|_| bad())?)),
            };
            let units = dev.units()?;
            Ok(Analyzer { markers, unit, range, meas: meas.into(), waterfall, lines, averaging, scale, units })
        };
        match read(dev) {
            Ok(a) => _ = self.out.send(Msg::Analyzer(a, self.done)),
            Err(e) if e.kind() == ErrorKind::TimedOut => self.say(e.to_string(), false),
            Err(e) => return self.lost(e),
        }
        // The queue is left empty: the refusals of a spectrum not yet come
        // are expected, anything else is said.
        match self.errors() {
            Ok(e) => {
                let other: Vec<String> = e.into_iter().filter(|e| !e.starts_with("-230,")).collect();
                if !other.is_empty() {
                    self.say(format!("reading the analyzer: {}", other.join("; ")), false);
                }
            }
            Err(e) => self.lost(e),
        }
    }

    fn lost(&mut self, e: io::Error) {
        if let Some(r) = self.reader.take() {
            r.stop.store(true, Ordering::Relaxed);
            let _ = self.out.send(Msg::Wire(None));
        }
        self.dev = None;
        self.found = None;
        self.say(format!("link lost: {e}"), false);
        self.gone = Some(e.to_string());
    }

    /// Runs until the window closes, then leaves the stream as it was.
    fn run(mut self, cmds: Receiver<Cmd>) {
        while let Ok(c) = cmds.recv() {
            self.done += 1;
            // What a command may change of the analyzer is read back after
            // it; the sidebar's page is read when it opens, too.
            let (analyzer, page) = match &c {
                Cmd::Watch(_) => (false, true),
                Cmd::Rate(_) | Cmd::Stop | Cmd::Disconnect => (false, false),
                _ => (true, true),
            };
            match self.command(c) {
                // The instrument did not answer a query, and said why.
                Err(e) if e.kind() == ErrorKind::TimedOut => self.say(e.to_string(), false),
                Err(e) => self.lost(e),
                Ok(()) => {}
            }
            if analyzer {
                self.markers();
            }
            if page {
                self.values();
            }
        }
        if let Err(e) = self.leave() {
            eprintln!("blitscope: the stream settings were not put back: {e}");
        }
    }
}

struct Layout {
    usb: Rect,
    eth: Rect,
    field: Option<Rect>,
    disconnect: Rect,
    sources: Vec<Rect>,
    slower: Option<Rect>,
    faster: Option<Rect>,
    /// Stops the stream; FFT mode has none, its sidebar pauses the
    /// measurement.
    stop: Option<Rect>,
    /// Where the stream's rates are written.
    info: (i32, i32),
    status: (i32, i32),
    numbers: (i32, i32),
    plot: Rect,
}

/// Buttons, each wide enough for its characters, and then a text of
/// `info` characters, in rows that wrap at the window's width `w`; and
/// where the last row ends below.
fn row(w: i32, chars: &[i32], info: i32) -> (Vec<Rect>, (i32, i32), i32) {
    let (mut x, mut y) = (8, 8);
    let mut place = |width: i32| {
        if x > 8 && x + width > w - 8 {
            (x, y) = (8, y + 26 + 8);
        }
        let r = Rect { x, y, w: width, h: 26 };
        x += width + 8;
        r
    };
    let buttons = chars.iter().map(|c| place(c * 12 + 16)).collect();
    let text = place(info * 12 + 4);
    (buttons, (text.x + 4, text.y + 6), y + 26)
}

/// A number typed in `unit`, as the instrument takes it: a prefix such as
/// k or m may come before the unit, and the unit may be left out.
fn entered(typed: &str, unit: &str) -> Option<f64> {
    let t = typed.trim();
    let t = t.strip_suffix(unit).unwrap_or(t).trim_end();
    let (scale, t) = match t.chars().last() {
        Some(c @ ('p' | 'n' | 'u' | 'µ' | 'm' | 'k' | 'M' | 'G')) if !unit.is_empty() => {
            let e = match c { 'p' => -12, 'n' => -9, 'u' | 'µ' => -6, 'm' => -3, 'k' => 3, 'M' => 6, _ => 9 };
            (10f64.powi(e), &t[..t.len() - c.len_utf8()])
        }
        _ => (1.0, t),
    };
    t.trim().parse::<f64>().ok().map(|v| v * scale)
}

/// The window's parts, every control on the top line; `lockin` has the
/// Rate buttons, which only work on the demodulators' stream, and the
/// lock-in's numbers.  FFT mode has the panel's layout under the controls,
/// with no status line: its errors go under its plot.
fn layout(w: i32, h: i32, rate: bool, lockin: bool, fft: bool, info: &str, address: Option<&str>, buttons: &[(&str, &str, bool)]) -> Layout {
    // The address box, but over USB, holds the address and the cursor
    // after it.
    let mut chars = vec![3, 8];
    chars.extend(address.map(|a| (a.chars().count() as i32 + 1).max(15)));
    chars.push(10);
    chars.extend(buttons.iter().map(|(name, ..)| name.chars().count() as i32));
    if rate {
        chars.extend([5, 5]);
    }
    // Only lock-in mode has a Stop; FFT mode's sidebar pauses.
    let stops = lockin && !buttons.is_empty();
    if stops {
        chars.push(5);
    }
    let (mut b, info, bottom) = row(w, &chars, info.chars().count() as i32);
    let stop = if stops { b.pop() } else { None };
    let (faster, slower) = match rate {
        true => (b.pop(), b.pop()),
        false => (None, None),
    };
    let field = address.map(|_| b.remove(2));
    let (usb, eth, disconnect, sources) = (b[0], b[1], b[2], b.drain(3..).collect());
    let status = bottom + 8;
    let top = match fft {
        true => bottom + 8,
        false => status + 24 + if lockin { 2 * 26 + 8 } else { 0 },
    };
    Layout {
        usb,
        eth,
        field,
        disconnect,
        sources,
        slower,
        faster,
        stop,
        info,
        status: (8, status),
        numbers: (8, status + 22),
        plot: Rect { x: 8, y: top, w: w - 16, h: h - top - 8 },
    }
}

/// The left button held down on a plot: where the pointer was last, how
/// far it has gone, and once that is far enough to tell, whether it moves
/// the plot across or up and down.
struct Drag {
    plot: Plot,
    last: (i32, i32),
    moved: (i32, i32),
    across: Option<bool>,
}

#[derive(Clone, Copy, PartialEq)]
enum Plot {
    Demod(usize),
    Scope,
    Spectrum,
}

fn name(link: &Link) -> String {
    match link {
        Link::Usb(serial) => format!("USB {serial}"),
        Link::Tcp(host) => host.clone(),
    }
}

/// What the main thread shows.
struct App {
    address: Edit,
    link: Option<Link>,
    status: (String, bool),
    readings: [Option<Reading>; 2],
    fresh: bool,
    source: Option<&'static str>,
    rates: [f64; 2],
    rate_n: i32,
    traces: [Trace; 2],
    heard: [Option<Instant>; 2],
    scope: Scope,
    scope_heard: Option<Instant>,
    spectrum: Option<Spectrum>,
    /// What the spectrum's upper pane shows, or why it shows nothing; and
    /// the settings its units read.
    curves: Result<Curves, String>,
    units: Option<sr835::convert::Units>,
    /// Why no spectrum comes, as the instrument last said.
    waiting: Waiting,
    spectrum_heard: Option<Instant>,
    spectra_lost: u64,
    spectrum_view: View,
    markers: Vec<Marker>,
    unit: String,
    meas: String,
    /// FFT mode's lines above and under the plot, and where the last frame
    /// put the items a click opens a keypad for.
    lines: Vec<Item>,
    line_hits: Vec<(Rect, Field)>,
    /// The item of those lines being edited where it stands, and the text
    /// typed so far.
    editing: Option<(Field, Edit)>,
    /// Where the RBW's Auto key was drawn while the RBW is edited.
    auto_rbw: Option<Rect>,
    averaging: (String, f64),
    /// The plot's y range, bottom and top, as the instrument has it, and
    /// the one last sent with the command that sent it.
    scale: Option<(f64, f64)>,
    scaling: Option<(u64, (f32, f32))>,
    /// The settings' serial of the spectra the analyzer was last read for.
    read_for: Option<u32>,
    /// After new frequencies are sent, the serial of the spectra before
    /// them: until spectra of the new settings come, the instrument takes
    /// no scale.
    awaiting: Option<u32>,
    /// The y unit as the plot last wrote it.
    y_unit: String,
    /// The source Stop ended, which Start streams again.
    stopped: Option<&'static str>,
    /// The source streamed when the instrument closed the link, while it
    /// is made again.
    rejoining: Option<&'static str>,
    /// The SR835s on USB to pick from, by serial number.
    choosing: Vec<String>,
    /// FFT mode's sidebar, and the headers it last asked to be watched.
    side: Option<side::Side>,
    watched: Vec<String>,
    waterfall: view::Waterfall,
    wf_set: WfSet,
    /// Where the last spectrum put its x axis and its markers.
    placed: Option<view::Placed>,
    /// A marker dragged, and where to: until the instrument has it, the
    /// command's number.
    moved: Option<(usize, f64, Option<u64>)>,
    /// The commands sent.
    sent: u64,
    /// The frequencies the analyzer shows; the command that last sent it
    /// new ones and the view's range then, until the analyzer has them;
    /// and when the wheel last turned.
    range: Option<(f64, f64)>,
    tuning: Option<(u64, (f64, f64))>,
    turned: Instant,
    /// The plots the last frame showed.
    drawn: Vec<Plot>,
    drag: Option<Drag>,
    /// The link's bits a second.
    wire: Option<f64>,
    mode: String,
    cmds: Sender<Cmd>,
}

impl App {
    fn send(&mut self, c: Cmd) {
        self.sent += 1;
        self.cmds.send(c).expect("the control thread outlives the window");
    }

    /// Connects over USB or to the address typed, and streams there the
    /// source picked before.
    fn connect(&mut self, usb: bool) {
        self.choosing.clear();
        if !usb {
            return self.join(Link::Tcp(self.address.text.clone()));
        }
        // With more than one SR835 on USB, the user picks one.
        match sr835::usb_devices() {
            Ok(d) if d.is_empty() => self.status = ("no SR835 on USB".into(), false),
            Ok(d) if d.len() == 1 => self.join(Link::Usb(d[0].serial.clone())),
            Ok(d) => self.choosing = d.into_iter().map(|d| d.serial).collect(),
            Err(e) => self.status = (format!("the USB devices could not be listed: {e}"), false),
        }
    }

    fn join(&mut self, link: Link) {
        self.link = Some(link.clone());
        self.readings = [None; 2];
        self.status = ("connecting".into(), true);
        self.send(Cmd::Connect(link));
        if let Some(s) = self.source.take() {
            self.pick(s);
        }
    }

    /// Works out what the spectrum's upper pane shows, once the units'
    /// settings are known.
    fn convert(&mut self) {
        self.curves = match (&self.spectrum, &self.units) {
            (Some(s), Some(u)) => match s.shown.panes.first() {
                Some(p) => sr835::convert::curves(s, p, u),
                None => Err("the plot has no pane".into()),
            },
            _ => Err(String::new()),
        };
    }

    /// Sends the frequencies the spectrum's view shows for the analyzer to
    /// measure, as the panel sends a gesture's once the finger lifts: when
    /// no drag is held and the wheel has rested a moment.
    fn retune(&mut self) {
        let Some((lo, hi)) = self.spectrum_view.x_set() else { return };
        let record = self.spectrum.as_ref().is_none_or(|s| s.kind & sr835::stream::TIME != 0);
        let waiting = self.tuning.is_some_and(|(_, x)| x == (lo, hi));
        if record || waiting || self.drag.is_some() || self.turned.elapsed() < Duration::from_millis(300) || self.range == Some((lo, hi)) {
            return;
        }
        // A new start keeps the stop and a new stop the start, so the end
        // that moves away from the other goes first.
        let up = self.range.is_some_and(|(_, stop)| lo >= stop);
        let (start, stop) = (format!("ANALyzer:STARt {lo:.6}"), format!("ANALyzer:STOP {hi:.6}"));
        let line = if up { format!("{stop};:{start}") } else { format!("{start};:{stop}") };
        self.send(Cmd::Set(line));
        self.tuning = Some((self.sent, (lo, hi)));
        self.range = Some((lo, hi));
        self.awaiting = self.spectrum.as_ref().map(|s| s.shown.settings);
    }

    /// Sends the instrument the y range the wheel or a drag left on the
    /// spectrum, once they have been still for 300 ms: its bottom and top,
    /// as values on a log axis.
    fn rescale(&mut self) {
        let Some((lo, hi)) = self.spectrum_view.y_set() else { return };
        let log = self.spectrum.as_ref().and_then(|s| s.shown.panes.first()).is_some_and(sr835::convert::log_y);
        let waiting = self.scaling.is_some_and(|(_, y)| y == (lo, hi));
        if self.scale.is_none() || self.awaiting.is_some() || waiting || self.drag.is_some() || self.turned.elapsed() < Duration::from_millis(300) {
            return;
        }
        let v = |y: f32| if log { 10f64.powf(y as f64) } else { y as f64 };
        let (bottom, top) = (v(lo), v(hi));
        self.send(Cmd::Set(format!("ANALyzer:SCALe:TOP {top:.6e};:ANALyzer:SCALe:BOTTom {bottom:.6e}")));
        self.scaling = Some((self.sent, (lo, hi)));
        self.scale = Some((bottom, top));
    }

    /// Puts back the stream settings and lets go of the instrument.
    fn disconnect(&mut self) {
        self.link = None;
        self.source = None;
        self.readings = [None; 2];
        self.markers.clear();
        self.lines.clear();
        self.side = None;
        self.range = None;
        self.mode.clear();
        self.wire = None;
        self.send(Cmd::Disconnect);
    }

    /// The plot's area and, in FFT mode, the sidebar's beside it when it is
    /// shown, or the button that shows it.
    fn split(&self, plot: Rect) -> (Rect, Option<Rect>, Option<Rect>) {
        const W: i32 = 360;
        match &self.side {
            Some(s) if self.mode == "FFT" && s.shown => {
                let side = Rect { x: plot.x + plot.w - W, w: W, ..plot };
                (Rect { w: plot.w - W - 8, ..plot }, Some(side), None)
            }
            Some(_) if self.mode == "FFT" => (plot, None, Some(Rect { x: plot.x + plot.w - 46, y: plot.y, w: 46, h: 26 })),
            _ => (plot, None, None),
        }
    }

    /// FFT mode's lines above and under the plot, as the panel draws them:
    /// above, the scale's level and step and then the annunciators or a
    /// message; under, the items spread from the start at the left to the
    /// stop at the right.  Returns what is left of `p` for the plot.
    fn lines(&mut self, c: &mut Canvas, p: Rect, menu: i32) -> Rect {
        self.line_hits.clear();
        self.auto_rbw = None;
        if self.mode != "FFT" || self.lines.is_empty() {
            return p;
        }
        const H: i32 = 26;
        let chars = |s: &str| s.chars().count() as i32;
        // An item: its caption in grey and its value in white, or while it
        // is edited the text typed, in a box, with room for the cursor.
        let editing = self.editing.clone();
        let edited = |f: &Field| editing.as_ref().filter(|(e, _)| e.header == f.header).map(|(_, t)| t);
        let lead = |f: &Field| if f.caption.is_empty() { String::new() } else { format!("{} ", f.caption) };
        let width = |f: &Field| 12 * (chars(&lead(f)) + edited(f).map_or(chars(&f.value), |t| chars(&t.text) + 1)) + 8;
        let item = |c: &mut Canvas, x: i32, y: i32, f: &Field| {
            let lead = lead(f);
            let at = x + 4 + 12 * chars(&lead);
            match edited(f) {
                Some(t) => {
                    let r = Rect { x, y, w: width(f), h: H };
                    c.fill(r, DIM);
                    c.fill(Rect { x: r.x + 1, y: r.y + 1, w: r.w - 2, h: r.h - 2 }, BACK);
                    c.text(x + 4, y + 6, 2, &lead, CAPTION);
                    t.draw(c, at, y + 6, 2, WHITE);
                }
                None => {
                    c.text(x + 4, y + 6, 2, &lead, CAPTION);
                    c.text(at, y + 6, 2, &f.value, WHITE);
                }
            }
        };
        // Above: the scale's items, then the message in yellow, or the
        // notes spread evenly to the line's end.
        let mut x = p.x;
        for i in &self.lines {
            if let Item::Above(f) = i {
                item(c, x, p.y, f);
                if !f.header.is_empty() {
                    self.line_hits.push((Rect { x, y: p.y, w: width(f), h: H }, f.clone()));
                }
                x += width(f) + 6;
            }
        }
        let message = self.lines.iter().find_map(|i| if let Item::Message(m) = i { Some(m) } else { None });
        let notes: Vec<(&String, u32)> = self.lines.iter().filter_map(|i| if let Item::Note(n, col) = i { Some((n, *col)) } else { None }).collect();
        match message {
            Some(m) => c.text(x + 16, p.y + 6, 2, m, YELLOW),
            None if !notes.is_empty() => {
                let used: i32 = notes.iter().map(|(n, _)| 12 * chars(n)).sum();
                let gap = (p.x + p.w - 4 - menu - x - used) / notes.len() as i32;
                let mut x = x + gap;
                for (n, col) in notes {
                    c.text(x, p.y + 6, 2, n, col);
                    x += 12 * chars(n) + gap;
                }
            }
            None => {}
        }
        // Under: the items spread from the start at the left to the stop at
        // the right.
        let below: Vec<&Field> = self.lines.iter().filter_map(|i| if let Item::Below(f) = i { Some(f) } else { None }).collect();
        let y = p.y + p.h - H;
        for (i, f) in below.iter().enumerate() {
            let w = width(f);
            let at = match below.len() {
                1 => 0.0,
                n => i as f64 / (n - 1) as f64,
            };
            let x = p.x + ((p.w - w) as f64 * at) as i32;
            item(c, x, y, f);
            if !f.header.is_empty() {
                self.line_hits.push((Rect { x, y, w, h: H }, (*f).clone()));
            }
            // The RBW being edited has the panel's Auto key beside it.
            if f.header == "ANAL:RBW" && edited(f).is_some() {
                let auto = Rect { x: x + w + 6, y, w: 12 * 4 + 16, h: H };
                c.button(auto, "Auto", false);
                self.auto_rbw = Some(auto);
            }
        }
        Rect { y: p.y + H + 4, h: p.h - 2 * H - 8, ..p }
    }

    /// The address typed, shown in its box but while connected over USB.
    fn typed_address(&self) -> Option<&str> {
        (!matches!(self.link, Some(Link::Usb(_)))).then_some(self.address.text.as_str())
    }

    /// The line under the plot's Avg as the panel writes it, from a
    /// spectrum's count of the spectra averaged: Off without averaging;
    /// for RMS and vector averages the count and the number set while it
    /// runs (6/10); else the count.
    fn averaged(&mut self, have: u32) {
        let (kind, n) = &self.averaging;
        let text = match kind.as_str() {
            "" => return,
            "NONE" => "Off".to_string(),
            "RMS" | "VECTOR" if f64::from(have) < *n => format!("{have}/{n}"),
            _ => have.max(1).to_string(),
        };
        for i in &mut self.lines {
            if let Item::Below(f) = i {
                if f.header == "ANAL:AVER:COUN" {
                    f.value = text.clone();
                }
            }
        }
    }

    /// Tells the control thread the headers the sidebar shows, when they
    /// change.
    fn watch(&mut self) {
        let h = self.side.as_ref().filter(|s| s.shown && self.mode == "FFT").map_or(Vec::new(), |s| s.headers(&self.meas));
        if h != self.watched {
            self.watched = h.clone();
            self.send(Cmd::Watch(h));
        }
    }

    /// The records a second of what streams, and the link's bits.
    fn info(&self) -> String {
        // Each demodulator's output divided by 2^n, or the ADC's every
        // conversion; then the link's bits.
        let per_s = |v: f64| eng(v, "S").trim().trim_start_matches('+').to_string() + "/s";
        let mut rate = match (self.source, self.rate_n) {
            (Some("ADC"), _) => format!("every conversion: {}", per_s(ADC_RATE)),
            (Some("SPECTRA"), _) | (_, ..0) => String::new(),
            (_, n) => format!("every 2^{n}: {}", per_s(self.rates[0].max(self.rates[1]))),
        };
        if let Some(w) = self.wire {
            rate += &format!("{}{:.3} Mbit/s", if rate.is_empty() { "" } else { ", " }, w / 1e6);
        }
        if self.spectra_lost > 0 {
            rate += &format!(", {} spectra lost", self.spectra_lost);
        }
        rate
    }

    /// The Rate buttons change the divisor of the demodulators' stream,
    /// which only lock-in mode has.
    fn rate_works(&self) -> bool {
        self.lockin() && !matches!(self.source, Some("ADC" | "SPECTRA"))
    }

    /// The instrument is in lock-in mode, or not yet heard from.
    fn lockin(&self) -> bool {
        matches!(self.mode.as_str(), "" | "LOCKIN")
    }

    /// The plot shown at `x, y`, if one is.
    fn plot_at(&mut self, x: i32, y: i32) -> Option<Plot> {
        self.drawn.clone().into_iter().find(|&p| self.view(p).at.is_some_and(|r| r.has(x, y)))
    }

    fn view_at(&mut self, x: i32, y: i32) -> Option<&mut View> {
        let plot = self.plot_at(x, y)?;
        Some(self.view(plot))
    }

    /// The pointer moved to `x, y` (screen pixels, `z` to a drawing pixel)
    /// with the left button held.
    fn drag(&mut self, x: i32, y: i32, z: i32) {
        if let (Some((_, at, None)), Some(p)) = (&mut self.moved, &self.placed) {
            *at = p.at(x / z);
            return;
        }
        let Some(d) = &mut self.drag else { return };
        let (mut dx, mut dy) = (x - d.last.0, y - d.last.1);
        d.last = (x, y);
        d.moved = (d.moved.0 + dx, d.moved.1 + dy);
        // The first few pixels decide the direction.
        if d.across.is_none() && d.moved.0.abs().max(d.moved.1.abs()) >= 4 * z {
            d.across = Some(d.moved.0.abs() > d.moved.1.abs());
            (dx, dy) = d.moved;
        }
        let (plot, (dx, dy)) = match d.across {
            Some(true) => (d.plot, (dx, 0)),
            Some(false) => (d.plot, (0, dy)),
            None => return,
        };
        self.view(plot).pan(dx as f64 / z as f64, dy as f64 / z as f64);
    }

    fn view(&mut self, p: Plot) -> &mut View {
        match p {
            Plot::Demod(i) => &mut self.traces[i].view,
            Plot::Scope => &mut self.scope.view,
            Plot::Spectrum => &mut self.spectrum_view,
        }
    }

    /// Streams `source`, and forgets the plots it does not fill.
    fn pick(&mut self, source: &'static str) {
        if source == "ADC" && matches!(self.link, Some(Link::Tcp(_))) {
            self.status = ("the ADC stream is too fast for Ethernet: it goes out over USB only".into(), false);
            return;
        }
        let [a, b, adc, spectra] = panes(source);
        let forget = |t: &mut Option<Instant>, keep: bool| *t = t.filter(|_| keep);
        forget(&mut self.heard[0], a);
        forget(&mut self.heard[1], b);
        forget(&mut self.scope_heard, adc);
        forget(&mut self.spectrum_heard, spectra);
        self.source = Some(source);
        self.stopped = None;
        self.send(Cmd::Source(source));
    }

    /// Takes the stream's data in, but none the source picked does not
    /// carry: what came before the instrument switched.
    fn data(&mut self, d: Vec<Data>) {
        let now = Some(Instant::now());
        let fills = self.source.map_or([true; 4], panes);
        for d in d {
            let pane = match &d {
                Data::Chunk(k) => k.demod as usize - 1,
                Data::Conversions(_) => 2,
                Data::Spectrum(_) | Data::Waiting(_) => 3,
            };
            if !fills[pane] {
                continue;
            }
            match d {
                Data::Chunk(k) => {
                    let i = k.demod as usize - 1;
                    if let Some(&[x, y]) = k.records.last() {
                        let (x, y) = (x as f64, y as f64);
                        self.readings[i] = Some(Reading { x, y, r: x.hypot(y), theta: y.atan2(x).to_degrees() });
                        self.fresh = true;
                    }
                    self.traces[i].add(&k);
                    self.heard[i] = now;
                }
                Data::Conversions(k) => {
                    self.scope.add(&k);
                    self.scope_heard = now;
                }
                Data::Waiting(w) => self.waiting = w,
                Data::Spectrum(s) => {
                    self.spectra_lost += s.lost as u64;
                    self.averaged(s.averages);
                    // Spectra of other settings: what blitscope read of the
                    // analyzer, such as its scale, is read again, once.
                    let settings = s.shown.settings;
                    if self.awaiting.is_some_and(|a| a != settings) {
                        self.awaiting = None;
                    }
                    if self.read_for.replace(settings) != Some(settings) {
                        self.send(Cmd::Reread);
                    }
                    if let Some(p) = s.shown.panes.first() {
                        self.y_unit = p.y_unit.clone();
                    }
                    self.spectrum = Some(s);
                    self.convert();
                    if let (Ok(c), Some(s)) = (&self.curves, &self.spectrum) {
                        // The curve of the waterfall's input, where the
                        // pane shows it, else the pane's only curve.
                        if let Some(p) = s.shown.panes.first() {
                            let w = s.shown.waterfall.chars().next();
                            let at = w.and_then(|w| p.inputs.find(w)).unwrap_or(0);
                            self.waterfall.add(c, at, sr835::convert::log_y(p));
                        }
                    }
                    self.spectrum_heard = now;
                }
            }
        }
    }

    fn draw(&mut self, c: &mut Canvas) {
        let buttons = controls(&self.mode, self.source);
        let l = layout(c.w, c.h, self.rate_works(), self.lockin(), self.mode == "FFT", &self.info(), self.typed_address(), &buttons);
        let on = |usb: bool| match &self.link {
            Some(Link::Usb(_)) => usb,
            Some(Link::Tcp(_)) => !usb,
            None => false,
        };
        c.button(l.usb, "USB", on(true));
        c.button(l.eth, "Ethernet", on(false));
        c.button(l.disconnect, "Disconnect", false);
        if let Some(f) = l.field {
            c.fill(f, DIM);
            c.fill(Rect { x: f.x + 1, y: f.y + 1, w: f.w - 2, h: f.h - 2 }, BACK);
            self.address.draw(c, f.x + 8, f.y + 6, 2, TEXT);
        }
        for (r, (name, _, lit)) in l.sources.iter().zip(&buttons) {
            c.button(*r, name, *lit);
        }
        if let (Some(slower), Some(faster)) = (l.slower, l.faster) {
            c.button(slower, "Rate-", false);
            c.button(faster, "Rate+", false);
        }
        if let Some(stop) = l.stop {
            c.button(stop, if self.stopped.is_some() { "Start" } else { "Stop" }, false);
        }
        c.text(l.info.0, l.info.1, 2, &self.info(), DIM);
        if self.mode != "FFT" {
            c.text(l.status.0, l.status.1, 2, &self.status.0, if self.status.1 { DIM } else { BAD });
        }

        if self.lockin() {
            for (i, r) in self.readings.iter().enumerate() {
                let Some(r) = r else { continue };
                let s = format!("{}  X {}  Y {}  R {}  θ {:+9.3} °", i + 1, eng(r.x, "V"), eng(r.y, "V"), eng(r.r, "V"), r.theta);
                c.text(l.numbers.0, l.numbers.1 + 26 * i as i32, 3, &s, if self.fresh { TEXT } else { DIM });
            }
        }

        // The plots the source picked fills; with none picked, those of
        // what the stream brought last: data that came within two seconds
        // of the newest, which stays when the stream stops.
        let heard = [self.heard[0], self.heard[1], self.scope_heard, self.spectrum_heard];
        let newest = heard.into_iter().flatten().max();
        let recent = |t: Option<Instant>| t.zip(newest).is_some_and(|(t, n)| n - t < Duration::from_secs(2));
        let shown = self.source.map_or(heard.map(recent), panes);
        let demods: Vec<usize> = (0..2).filter(|&i| shown[i]).collect();
        let (p, side, menu) = self.split(l.plot);
        let p = self.lines(c, p, menu.map_or(0, |m| m.w + 8));
        if let Some(r) = side {
            let meas = self.meas.clone();
            self.side.as_mut().expect("split found it").draw(c, r, &meas);
        }
        // The panel's menu button: three bars.
        if let Some(b) = menu {
            for k in 0..3 {
                c.fill(Rect { x: b.x + 12, y: b.y + 6 + 6 * k, w: 22, h: 3 }, WHITE);
            }
        }
        self.drawn.clear();
        if !demods.is_empty() {
            let each = p.h / demods.len() as i32;
            for (k, &i) in demods.iter().enumerate() {
                let r = Rect { x: p.x, y: p.y + k as i32 * each, w: p.w, h: each - 8 };
                self.traces[i].draw(c, r, &format!("Demod {}", i + 1));
                self.drawn.push(Plot::Demod(i));
            }
        } else if shown[2] {
            self.scope.draw(c, p);
            self.drawn.push(Plot::Scope);
        } else if shown[3] || self.source == Some("SPECTRA") {
            match &self.spectrum {
                Some(s) => {
                    let mut marks = self.markers.clone();
                    if let Some((n, at, _)) = self.moved {
                        marks.iter_mut().filter(|m| m.n == n).for_each(|m| m.at = at);
                    }
                    let an = Analyzed { s, curves: &self.curves, marks: &marks, unit: &self.unit, shows: self.range, wf: &self.waterfall, set: &self.wf_set, scale: self.scale };
                    self.placed = Some(view::spectrum(c, p, &mut self.spectrum_view, &an));
                    self.drawn.push(Plot::Spectrum);
                }
                // With no spectrum yet the markers still read.
                None => {
                    c.grid(p, 10, 10);
                    let rows: Vec<_> = self.markers.iter().map(|m| view::reading(m, &self.y_unit, "Hz")).collect();
                    view::readings(c, p, &rows);
                }
            }
            view::waiting(c, p, &self.waiting);
            // An error, in a line at the plot's bottom.
            if !self.status.1 && !self.status.0.is_empty() {
                let r = Rect { x: p.x + 1, y: p.y + p.h - 26, w: p.w - 2, h: 25 };
                c.fill(r, BACK);
                c.text(r.x + 8, r.y + 5, 2, &self.status.0, BAD);
            }
        }
        // The SR835s on USB to pick from, under the USB button.
        for (i, serial) in self.choosing.iter().enumerate() {
            c.button(choice_at(&l, i), serial, false);
        }
    }
}

/// Where the `i`th SR835 to pick on USB is listed, under the USB button.
fn choice_at(l: &Layout, i: usize) -> Rect {
    Rect { x: l.usb.x, y: l.usb.y + (l.usb.h + 4) * (i as i32 + 1), w: 12 * 15 + 16, h: l.usb.h }
}

/// How many screen pixels wide and high a pixel of the drawing is: the
/// drawing is laid out for about 1200 by 800, and a larger window shows it
/// larger.
fn zoom(w: u16, h: u16) -> i32 {
    (w as i32 / 1200).min(h as i32 / 800).max(1)
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut instance = "blitscope".to_string();
    let mut address = String::new();
    let mut source = None;
    while let Some(a) = args.next() {
        match (a.as_str(), args.len()) {
            ("-name", 1..) => instance = args.next().expect("counted"),
            ("-stream", 1..) => {
                let a = args.next().expect("counted");
                let Some(&(_, s)) = SOURCES.iter().find(|(_, s)| s.eq_ignore_ascii_case(&a)) else {
                    eprintln!("{USAGE}");
                    std::process::exit(2);
                };
                source = Some(s);
            }
            (a, 0) if !a.starts_with('-') => address = a.to_string(),
            _ => {
                eprintln!("{USAGE}");
                std::process::exit(2);
            }
        }
    }

    let mut d = Display::open("Blitscope", &instance, 1200, 800)?;
    let (tx, rx) = mpsc::channel();
    let mut xs = d.reader()?;
    let to_main = tx.clone();
    thread::spawn(move || {
        let gone = loop {
            match x11::message(&mut xs) {
                Ok(e) => {
                    if to_main.send(Msg::X(e)).is_err() {
                        return;
                    }
                }
                Err(e) => break e,
            }
        };
        let _ = to_main.send(Msg::XGone(gone));
    });
    let (cmds, cmd_rx) = mpsc::channel();
    let control = Control { dev: None, reader: None, streaming: false, found: None, gone: None, link: None, mode: String::new(), done: 0, watch: Vec::new(), out: tx };
    let control = thread::spawn(move || control.run(cmd_rx));

    let start = match address.as_str() {
        "" => None,
        "usb" => Some(true),
        _ => Some(false),
    };
    if start == Some(true) {
        address.clear();
    }
    let mut app = App {
        address: Edit::new(&address),
        link: None,
        status: ("not connected".into(), true),
        readings: [None; 2],
        fresh: false,
        source: None,
        rates: [0.0; 2],
        rate_n: -1,
        traces: [Trace::new(), Trace::new()],
        heard: [None; 2],
        scope: Scope::new(),
        scope_heard: None,
        spectrum: None,
        curves: Err(String::new()),
        units: None,
        waiting: Waiting::default(),
        spectrum_heard: None,
        spectra_lost: 0,
        spectrum_view: View::default(),
        markers: Vec::new(),
        unit: String::new(),
        meas: String::new(),
        side: None,
        watched: Vec::new(),
        lines: Vec::new(),
        line_hits: Vec::new(),
        editing: None,
        auto_rbw: None,
        averaging: (String::new(), 0.0),
        scale: None,
        scaling: None,
        read_for: None,
        awaiting: None,
        y_unit: String::new(),
        stopped: None,
        rejoining: None,
        choosing: Vec::new(),
        waterfall: view::Waterfall::default(),
        wf_set: WfSet::default(),
        placed: None,
        moved: None,
        sent: 0,
        range: None,
        tuning: None,
        turned: Instant::now(),
        drawn: Vec::new(),
        drag: None,
        wire: None,
        mode: String::new(),
        cmds,
    };
    if let Some(usb) = start {
        app.connect(usb);
        if let Some(s) = source {
            app.pick(s);
        }
    }
    'run: loop {
        // A frame is drawn as soon as the last one has reached the screen,
        // to be shown at the next vertical blank: one for every refresh.
        app.retune();
        app.rescale();
        app.watch();
        if d.ready() {
            let z = zoom(d.w, d.h);
            let (px, w, h) = d.frame(1)?;
            app.draw(&mut Canvas::new(px, w, h, z));
            d.show()?;
        }
        // Every message that waits is handled before the next frame, so
        // that nothing queues behind the drawing.
        let first = rx.recv().expect("the X reader sends before it ends");
        for msg in std::iter::once(first).chain(rx.try_iter()) {
        match msg {
            Msg::X(e) => match d.event(&e)? {
                Some(Event::Close) => break 'run,
                Some(Event::Wheel(px, py, away, keys)) => {
                    let z = zoom(d.w, d.h);
                    let (x, y) = (px as i32 / z, py as i32 / z);
                    // The scope's time base goes in an oscilloscope's steps.
                    let plot = app.plot_at(x, y);
                    app.turned = Instant::now();
                    match (plot, keys.shift) {
                        // The time plots' time bases go in an oscilloscope's steps.
                        (Some(Plot::Scope), true) => app.scope.time_base(!away),
                        (Some(Plot::Demod(i)), true) => app.traces[i].time_base(!away),
                        _ => {
                            if let Some(v) = app.view_at(x, y) {
                                match keys {
                                    Keys { ctrl: true, .. } => v.step(away, true),
                                    Keys { alt: true, .. } => v.step(away, false),
                                    Keys { shift, .. } => v.wheel(px as f64, py as f64, away, shift),
                                }
                            }
                        }
                    }
                }
                Some(Event::Drag(x, y)) => app.drag(x as i32, y as i32, zoom(d.w, d.h)),
                Some(Event::Release) => {
                    app.drag = None;
                    // The marker goes where it was dropped; the plot shows it
                    // there until the instrument reads it there.
                    if let Some((n, at, None)) = app.moved {
                        let time = app.spectrum.as_ref().is_some_and(|s| s.kind & sr835::stream::TIME != 0);
                        let h = if time { "X" } else { "FREQuency" };
                        app.send(Cmd::Set(format!("ANALyzer:MARKer{n}:{h} {at}")));
                        app.moved = Some((n, at, Some(app.sent)));
                        if let Some(m) = app.markers.iter_mut().find(|m| m.n == n) {
                            m.at = at;
                        }
                    }
                }
                Some(Event::Middle(x, y)) => {
                    let z = zoom(d.w, d.h);
                    let on_spectrum = app.placed.as_ref().is_some_and(|p| p.r.has(x as i32 / z, y as i32 / z));
                    if let Some(v) = app.view_at(x as i32 / z, y as i32 / z) {
                        v.reset();
                    }
                    // On the spectrum, the instrument scales itself.
                    if on_spectrum && app.drawn.contains(&Plot::Spectrum) {
                        app.send(Cmd::Set("ANALyzer:AUTOscale".into()));
                    }
                }
                Some(Event::Click(x, y)) => {
                    let z = zoom(d.w, d.h);
                    let (x, y) = (x as i32 / z, y as i32 / z);
                    if app.auto_rbw.is_some_and(|r| r.has(x, y)) {
                        app.send(Cmd::Set("ANALyzer:RBW AUTO".into()));
                    }
                    // A click anywhere but on an item gives up its edit.
                    app.editing = None;
                    let buttons = controls(&app.mode, app.source);
                    let l = layout(d.w.div_ceil(z as u16) as i32, d.h.div_ceil(z as u16) as i32, app.rate_works(), app.lockin(), app.mode == "FFT", &app.info(), app.typed_address(), &buttons);
                    let choice = (0..app.choosing.len()).find(|&i| choice_at(&l, i).has(x, y));
                    if let Some(i) = choice {
                        let serial = app.choosing[i].clone();
                        app.choosing.clear();
                        app.join(Link::Usb(serial));
                    } else if l.usb.has(x, y) {
                        app.connect(true);
                    } else if l.eth.has(x, y) {
                        app.connect(false);
                    } else if l.disconnect.has(x, y) {
                        app.disconnect();
                    } else if let Some((_, f)) = app.line_hits.iter().find(|(r, _)| r.has(x, y)).cloned() {
                        // The item is edited where it stands, from its value.
                        let typed = Edit::new(&f.value);
                        app.editing = Some((f, typed));
                    } else if app.split(l.plot).1.is_some_and(|r| r.has(x, y)) {
                        let meas = app.meas.clone();
                        if let Some(line) = app.side.as_mut().and_then(|s| s.click(x, y, &meas)) {
                            app.send(Cmd::Set(line));
                        }
                    } else if app.split(l.plot).2.is_some_and(|b| b.has(x, y)) {
                        app.side.as_mut().expect("split found it").shown = true;
                    } else if let Some(i) = l.sources.iter().position(|r| r.has(x, y)) {
                        app.pick(buttons[i].1);
                    } else if l.slower.is_some_and(|r| r.has(x, y)) {
                        app.send(Cmd::Rate(1));
                    } else if l.faster.is_some_and(|r| r.has(x, y)) {
                        app.send(Cmd::Rate(-1));
                    } else if l.stop.is_some_and(|r| r.has(x, y)) {
                        match app.stopped.take() {
                            Some(s) => app.pick(s),
                            None => {
                                app.stopped = app.source.take();
                                app.send(Cmd::Stop);
                            }
                        }
                    } else if let Some(n) = app.placed.as_ref().filter(|_| app.drawn.contains(&Plot::Spectrum)).and_then(|p| p.marker(x, y, 16)) {
                        // A press on a marker's triangle drags the marker.
                        let at = app.markers.iter().find(|m| m.n == n).map_or(0.0, |m| m.at);
                        app.moved = Some((n, at, None));
                    } else if let Some(plot) = app.plot_at(x, y) {
                        let z = zoom(d.w, d.h);
                        app.drag = Some(Drag { plot, last: (x * z, y * z), moved: (0, 0), across: None });
                    }
                }
                Some(Event::Key(k)) if app.editing.is_some() => {
                    let (f, typed) = app.editing.as_mut().expect("editing");
                    match k {
                        Key::Escape => app.editing = None,
                        Key::Enter => match entered(&typed.text, &f.unit) {
                            Some(v) => {
                                let v = v.to_string();
                                let line = format!("{} {v}", f.header);
                                // Shown until the instrument's reading of it
                                // comes back, which may differ: an RBW finer
                                // than the span allows reads the finest.
                                let shown = typed.text.trim().to_string();
                                for i in &mut app.lines {
                                    if let Item::Above(g) | Item::Below(g) = i {
                                        if g.header == f.header {
                                            g.value = shown.clone();
                                        }
                                    }
                                }
                                app.editing = None;
                                app.send(Cmd::Set(line));
                            }
                            // A word, such as AUTO for the RBW, goes as it is;
                            // the instrument says if the item does not take it.
                            None if typed.text.trim().chars().all(|c| c.is_ascii_alphabetic()) && !typed.text.trim().is_empty() => {
                                let line = format!("{} {}", f.header, typed.text.trim().to_ascii_uppercase());
                                app.editing = None;
                                app.send(Cmd::Set(line));
                            }
                            None => app.status = (format!("{} takes a number in {}, or a word such as AUTO, not {:?}", f.title, f.unit, typed.text), false),
                        },
                        k => _ = typed.key(k),
                    }
                }
                Some(Event::Key(k)) if app.side.as_ref().is_some_and(|s| s.typing()) => {
                    if let Some(line) = app.side.as_mut().and_then(|s| s.key(k)) {
                        app.send(Cmd::Set(line));
                    }
                }
                Some(Event::Key(Key::Enter)) if app.typed_address().is_some() => app.connect(false),
                Some(Event::Key(k)) if app.typed_address().is_some() => _ = app.address.key(k),
                Some(Event::Key(_)) => {}
                Some(Event::Expose | Event::Resize | Event::Shown) | None => {}
            },
            Msg::XGone(e) => return Err(e),
            Msg::Mode(m) => {
                if let Some(was) = app.rejoining.take() {
                    let s = match (was, m.as_str()) {
                        ("ADC", _) => "ADC",
                        (_, "FFT") => "SPECTRA",
                        _ => "BOTH",
                    };
                    app.pick(s);
                }
                app.mode = m;
                app.readings = [None; 2];
            }
            Msg::Analyzer(a, done) => {
                if app.moved.is_some_and(|(_, _, sent)| sent.is_some_and(|s| done >= s)) {
                    app.moved = None;
                }
                // Once the analyzer has the frequencies sent, the plot shows
                // what it made of them, unless the view moved on since.
                if let Some((_, x)) = app.tuning.filter(|&(s, _)| done >= s) {
                    if app.spectrum_view.x_set() == Some(x) {
                        app.spectrum_view.reset_x();
                    }
                    app.tuning = None;
                }
                // A new measurement or unit starts the waterfall afresh.
                if (&a.meas, &a.unit) != (&app.meas, &app.unit) {
                    app.waterfall.clear();
                }
                app.markers = a.markers;
                app.unit = a.unit;
                app.range = Some(a.range);
                app.meas = a.meas;
                app.wf_set = a.waterfall;
                app.lines = a.lines;
                app.averaging = a.averaging;
                // Once the analyzer has the scale sent, the plot shows what
                // it made of it, unless the view moved on since.
                if let Some((_, y)) = app.scaling.filter(|&(s, _)| done >= s) {
                    if app.spectrum_view.y_set() == Some(y) {
                        app.spectrum_view.reset_y();
                    }
                    app.scaling = None;
                }
                app.scale = a.scale;
                app.units = Some(a.units);
                app.convert();
                if let Some(s) = &app.spectrum {
                    let have = s.averages;
                    app.averaged(have);
                }
            }
            Msg::Menu(m) => app.side = m.map(side::Side::new),
            Msg::Values(v) => {
                if let Some(s) = &mut app.side {
                    s.answered(v);
                }
            }
            Msg::Status(s, ok) => {
                app.fresh &= ok;
                app.status = (s, ok);
            }
            Msg::Rate(r, n) => {
                // A stream turned off keeps its records on the screen.
                if r != app.rates && r.iter().any(|&r| r > 0.0) {
                    for (t, &r) in app.traces.iter_mut().zip(&r) {
                        t.rate(r);
                    }
                }
                (app.rates, app.rate_n) = (r, n);
            }
            Msg::Data(d) => app.data(d),
            Msg::StreamGone(e) => {
                app.wire = None;
                app.status = (format!("stream ended: {e}"), false);
                // The link is made again, and the stream picked for the
                // mode the instrument is in then.
                app.rejoining = app.source.take();
                if app.rejoining.is_some() && app.link.is_some() {
                    app.status = (format!("{e}; connecting again"), true);
                    app.send(Cmd::Rejoin);
                }
            }
            Msg::Wire(w) => app.wire = w,
            Msg::Refused => app.source = None,
        }
        }
    }
    drop(app);
    let _ = control.join();
    Ok(())
}
