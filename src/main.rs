// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// Blitscope: an SR835's lock-in outputs and data stream, live, over USB or
// Ethernet.

mod font;
mod rows;
mod edit;
mod side;
mod view;
mod x11;

use edit::Edit;
use sr835::convert::Curves;
use sr835::stream::{Data, Pane, PaneType, Spectrum, Stream, Waiting};
use sr835::menu::{Field, Item};
use sr835::{Reading, Sr835};
use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use view::{ADC_RATE, Analyzed, BACK, BAD, CAPTION, Canvas, DIM, WHITE, YELLOW, Rect, Scope, TEXT, Trace, View, eng};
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
    /// The stream of connection `link_no` ended, and why.
    Gone(u64, io::Error),
    Disconnect,
    Source(&'static str),
    Rate(i32),
    Stop,
    /// A setting, such as a marker's frequency; {header} in it stands for
    /// that header's answer.
    Set(String),
    /// A dB scale for pane `p` from a drag or the wheel, its top and
    /// bottom, kept as the panel keeps a gesture within the settings'
    /// ranges: its divisions, and the ranges of its reference level and
    /// of its dB a division.
    Scale { p: usize, top: f64, bottom: f64, divs: f64, reference: (f64, f64), per_div: (f64, f64) },
    /// The headers whose values the sidebar shows.
    Watch(Vec<String>),
    /// Reads the analyzer again: the spectra come from other settings.
    Reread,
}

enum Msg {
    /// The instrument took a command: an earlier refusal no longer holds.
    Accepted,
    X(Vec<u8>),
    XGone(io::Error),
    Status(String, bool),
    /// Records a second of each demodulator, and the divisor exponent.
    Rate([f64; 2], i32),
    Data(Vec<Data>),
    /// The bits a second that come in on the link, overhead and all; none
    /// while no stream is read.
    Wire(Option<f64>),
    /// The stream of connection `link_no` ended, and why.
    StreamGone(u64, io::Error),
    /// The link was lost at a time of day, why, whether it is being made
    /// again, and whether it had been made at all.
    Lost(String, String, bool, bool),
    /// The link lost was made again, at a time of day.
    Back(String),
    /// The instrument refused the source picked.
    Refused,
    /// The instrument's mode, as SYSTem:MODE? names it.
    Mode(String),
    /// What the analyzer shows: its markers that are on, the unit, the
    /// frequencies from start to stop; and how many commands the control
    /// thread had handled when it read them.
    /// What the analyzer shows, the commands done, and whether the
    /// instrument refused any.
    Analyzer(Analyzer, u64, bool),
    /// FFT mode's menu; none in lock-in mode.
    Menu(Option<Vec<sr835::menu::Page>>),
    /// The headers the sidebar shows and their answers.
    Values(Vec<(String, String)>),
}

/// What the analyzer shows that the stream does not carry.
struct Analyzer {
    /// The lines above and under the plot.
    lines: Vec<Item>,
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
    /// The connection's number, which a stream's end names: one that ends
    /// after the next connection was made has nothing left to end.
    link_no: u64,
    /// While a link lost is made again: when the next try is due, and the
    /// wait after it if it fails.
    retry: Option<(Instant, Duration)>,
    out: Sender<Msg>,
}

/// The first wait before a lost link is made again, and the longest, to
/// which it doubles while the link stays down.
const RETRY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(8));
/// The wait while all of the instrument's connections are in use: one may
/// come free.
const BUSY: Duration = Duration::from_secs(10);

/// The wait before the next try to make a link that ended with `e`:
/// `usual`, longer while all of the instrument's connections are in use,
/// none when it refused the stream as too fast for TCP.
fn wait(e: &io::Error, usual: Duration) -> Option<Duration> {
    match e.kind() {
        ErrorKind::PermissionDenied => None,
        ErrorKind::ResourceBusy => Some(BUSY),
        _ => Some(usual),
    }
}

/// The time of day `ago` before now, hh:mm:ss, local.
fn clock(ago: Duration) -> String {
    let t = (std::time::SystemTime::now() - ago).duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    // struct tm starts with tm_sec, tm_min, tm_hour; 64 bytes hold it.
    let mut tm = [0i32; 16];
    unsafe { localtime_r(&t, tm.as_mut_ptr()) };
    format!("{:02}:{:02}:{:02}", tm[2], tm[1], tm[0])
}

unsafe extern "C" {
    fn localtime_r(t: *const i64, tm: *mut i32) -> *mut i32;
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
        match errors.is_empty() {
            true => _ = self.out.send(Msg::Accepted),
            false => self.say(format!("{}: {}", cmds.join("; "), errors.join(" ")), false),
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
        let (out, flag, link_no) = (self.out.clone(), stop.clone(), self.link_no);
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
                        let e = match e.kind() {
                            ErrorKind::UnexpectedEof => io::Error::new(e.kind(), "the instrument closed the connection"),
                            _ => e,
                        };
                        let _ = out.send(Msg::StreamGone(link_no, e));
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
                self.retry = None;
                self.leave()?;
                self.stop_reader();
                self.dev = None;
                self.link = Some(link.clone());
                match self.open(&link) {
                    Ok(()) => self.rates()?,
                    // All of the instrument's connections in use: one may
                    // come free.
                    Err(e) if e.kind() == ErrorKind::ResourceBusy => self.lost(e),
                    Err(e) => self.say(format!("{}: {e}", name(&link)), false),
                }
            }
            // A stream that ended on a connection since replaced ended
            // with it.
            Cmd::Gone(link_no, e) if link_no == self.link_no && self.dev.is_some() => self.lost(e),
            Cmd::Gone(..) => {}
            Cmd::Reread => {}
            Cmd::Disconnect => {
                self.retry = None;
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
            Cmd::Scale { p, top, bottom, divs, reference, per_div } => {
                // The reference line's divisions down from the top.
                let below = match self.dev().query(&format!("DISPlay:PANE{p}:REFLevel:POSition?"))?.trim() {
                    "TOP" => 0.0,
                    "CENTER" => divs / 2.0,
                    _ => divs,
                };
                let div = ((top - bottom) / divs).clamp(per_div.0, per_div.1);
                let level = (top - below * div).clamp(reference.0, reference.1);
                let top = level + below * div;
                self.set(&[format!("DISPlay:PANE{p}:SCALe:RANGe {top:.6e},{:.6e}", top - divs * div)])?;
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

    /// Connects over `link`, or is left unconnected, and why.
    fn open(&mut self, link: &Link) -> io::Result<()> {
        let r = self.try_open(link);
        if let Err(e) = &r {
            self.dev = None;
            self.gone = Some(e.to_string());
        }
        r
    }

    /// Connects over `link`.  Over Ethernet the stream shares the SCPI
    /// connection, and its reader runs as long as the connection.
    fn try_open(&mut self, link: &Link) -> io::Result<()> {
        self.link_no += 1;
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
                Err(e) if sr835::refused(&e) => return Err(e),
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

    /// Passes on what the analyzer shows that the stream does not carry,
    /// in FFT mode, and says what the instrument queued against it.
    fn analyzer(&mut self) {
        let Some(dev) = self.dev.as_mut().filter(|_| self.mode == "FFT") else { return };
        let read = |dev: &mut Sr835| -> io::Result<Analyzer> { Ok(Analyzer { lines: dev.lines()?, units: dev.units()? }) };
        let a = match read(dev) {
            Ok(a) => Some(a),
            Err(e) if e.kind() == ErrorKind::TimedOut => (self.say(e.to_string(), false), None).1,
            Err(e) => return self.lost(e),
        };
        let refused = match self.errors() {
            Ok(e) => e,
            Err(e) => return self.lost(e),
        };
        if let Some(a) = a {
            let _ = self.out.send(Msg::Analyzer(a, self.done, !refused.is_empty()));
        }
        if !refused.is_empty() {
            self.say(refused.join("; "), false);
        }
    }

    /// Drops a link lost, and makes it again unless the instrument
    /// refused it: the stream too fast for TCP would be refused again.
    /// The stream settings found stay, to be put back on leaving.
    fn lost(&mut self, e: io::Error) {
        if let Some(r) = self.reader.take() {
            r.stop.store(true, Ordering::Relaxed);
            let _ = self.out.send(Msg::Wire(None));
        }
        // The link was lost when it last brought anything.
        let quiet = self.dev.as_ref().and_then(|d| d.quiet()).unwrap_or_default();
        let made = self.dev.is_some();
        self.dev = None;
        self.streaming = false;
        self.gone = Some(e.to_string());
        self.retry = wait(&e, RETRY.0).filter(|_| self.link.is_some()).map(|w| (Instant::now() + w, w));
        let _ = self.out.send(Msg::Lost(clock(quiet), e.to_string(), self.retry.is_some(), made));
    }

    /// Tries again to make the link lost; a failed try waits longer before
    /// the next.
    fn reconnect(&mut self) {
        let (Some(link), Some((_, wait_was))) = (self.link.clone(), self.retry) else { return };
        let was = self.mode.clone();
        match self.open(&link) {
            Ok(()) => {
                self.retry = None;
                let _ = self.out.send(Msg::Back(clock(Duration::ZERO)));
                match was == self.mode {
                    true => self.say("connected again".into(), true),
                    false => self.say(format!("the instrument switched from {was} to {} mode; connected again", self.mode), true),
                }
                if let Err(e) = self.rates() {
                    self.lost(e);
                }
            }
            Err(e) => {
                self.retry = wait(&e, (wait_was * 2).min(RETRY.1)).map(|w| (Instant::now() + w, w));
                match self.retry {
                    Some((_, w)) => self.say(format!("connecting again failed: {e}; next try in {} s", w.as_secs()), false),
                    None => self.say(e.to_string(), false),
                }
            }
        }
    }

    /// Runs until the window closes, then leaves the stream as it was.
    fn run(mut self, cmds: Receiver<Cmd>) {
        loop {
            let c = match self.retry {
                None => cmds.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some((due, _)) => cmds.recv_timeout(due.saturating_duration_since(Instant::now())),
            };
            let c = match c {
                Ok(c) => c,
                Err(RecvTimeoutError::Timeout) => {
                    self.reconnect();
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            };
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
                self.analyzer();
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
    /// A pane of the analyzer's plot, from 0.
    Pane(usize),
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
    /// The rates the charts were laid out for, which only a stream at
    /// other rates starts again: not one turned off a moment, as a change
    /// of link does.
    charted: [f64; 2],
    rate_n: i32,
    traces: [Trace; 2],
    heard: [Option<Instant>; 2],
    scope: Scope,
    scope_heard: Option<Instant>,
    spectrum: Option<Spectrum>,
    /// What each pane shows, or why it shows nothing, and its markers'
    /// readings; and the settings the units read.
    curves: Vec<Result<Curves, String>>,
    marks: Vec<Vec<sr835::convert::Reading>>,
    units: Option<sr835::convert::Units>,
    /// Why no spectrum comes, as the instrument last said.
    waiting: Waiting,
    spectrum_heard: Option<Instant>,
    spectra_lost: u64,
    views: [View; 3],
    /// FFT mode's lines above and under the plot, and where the last frame
    /// put the items a click opens a keypad for.
    lines: Vec<Item>,
    line_hits: Vec<(Rect, Field)>,
    /// The item of those lines being edited where it stands, and the text
    /// typed so far.
    editing: Option<(Field, Edit)>,
    /// Where the RBW's Auto key was drawn while the RBW is edited.
    auto_rbw: Option<Rect>,
    /// The command that last sent a pane's y range, the pane, the range,
    /// the pane's scale before, and whether the instrument has done the
    /// command.
    scaling: Option<(u64, usize, (f32, f32), Option<(f64, f64)>, bool)>,
    /// The settings' serial of the spectra the analyzer was last read for.
    read_for: Option<u32>,
    /// After new frequencies are sent, the serial of the spectra before
    /// them: until spectra of the new settings come, the instrument takes
    /// no scale.
    awaiting: Option<u32>,
    /// The source Stop ended, which Start streams again.
    stopped: Option<&'static str>,
    /// The source streamed when the instrument closed the link, while it
    /// is made again.
    rejoining: Option<&'static str>,
    /// The last time the link was lost: from and, once it was made again,
    /// to, as times of day; and how many times it was lost.
    outage: Option<(String, Option<String>)>,
    outages: u32,
    /// The SR835s on USB to pick from, by serial number.
    choosing: Vec<String>,
    /// FFT mode's sidebar, and the headers it last asked to be watched.
    side: Option<side::Side>,
    watched: Vec<String>,
    /// When a pane was last clicked, and which: a second click on it soon
    /// after opens its page in the sidebar.
    clicked: Option<(Instant, usize)>,
    /// When a marker was last pressed, and which, pane and number: a
    /// second press on it soon after opens its page.
    marker_clicked: Option<(Instant, usize, usize)>,
    /// Each pane's scale as the instrument last laid it out.
    laid: [Option<(f64, f64)>; 3],
    /// Each pane's waterfall, and what it shows, which starts it afresh
    /// when it changes.
    waterfalls: [view::Waterfall; 3],
    /// The rows under way of each pane with a row time.
    rows: [rows::Rows; 3],
    wf_keys: [String; 3],
    /// Where the last frame put each pane, its x axis and its markers.
    placed: Vec<view::Placed>,
    /// A marker dragged: its pane, its number and where to; once dropped,
    /// the command that sent it, and whether the instrument has done it,
    /// after which the next spectrum shows it.
    moved: Option<(usize, usize, f64, Option<u64>, bool)>,
    /// A divider between panes dragged: the pane above it and the sizes
    /// shown; once dropped, the same as for a marker.
    sizing: Option<(usize, Vec<f64>, Option<u64>, bool)>,
    /// The commands sent.
    sent: u64,
    /// The command that last sent the analyzer new frequencies, the pane
    /// zoomed, its view's range then, the settings' serial before, and
    /// whether the instrument has done the command; and when the wheel
    /// last turned.
    tuning: Option<(u64, usize, (f64, f64), u32, bool)>,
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

    /// Works out what each pane shows and its markers' readings, once the
    /// units' settings are known.
    fn convert(&mut self) {
        let (Some(s), Some(u)) = (&self.spectrum, &self.units) else {
            self.curves.clear();
            self.marks.clear();
            return;
        };
        self.curves = s.shown.panes.iter().map(|p| sr835::convert::curves(s, p, u)).collect();
        self.marks = s.shown.panes.iter().zip(&self.curves).map(|(p, c)| match (c, p.kind) {
            (Ok(c), PaneType::Curve) => sr835::convert::readings(c, p, s, u),
            _ => Vec::new(),
        }).collect();
    }

    fn pane(&self, i: usize) -> Option<&Pane> {
        self.spectrum.as_ref()?.shown.panes.get(i)
    }

    /// The panes' sizes: as a divider dragged leaves them, until the
    /// instrument has them.
    fn sizes(&self) -> Vec<f64> {
        match (&self.sizing, &self.spectrum) {
            (Some((_, sizes, _, _)), _) => sizes.clone(),
            (None, Some(s)) => s.shown.panes.iter().map(|p| p.size).collect(),
            (None, None) => Vec::new(),
        }
    }

    /// Lets the views show the frequencies and the scale the analyzer has,
    /// once it has done the commands that sent them: when the spectrum
    /// shows the change, or at once where it refused them.
    fn settled(&mut self, refused: bool) {
        let Some(s) = &self.spectrum else { return };
        if let Some((_, i, x, serial, true)) = self.tuning {
            // New frequencies step the settings' serial.
            if refused || s.shown.settings != serial {
                if self.views[i].x_set() == Some(x) {
                    self.views[i].reset_x();
                }
                self.tuning = None;
            }
        }
        if let Some((_, i, y, before, true)) = self.scaling {
            if refused || s.shown.panes.get(i).is_some_and(|p| p.scale != before) {
                if self.views[i].y_set() == Some(y) {
                    self.views[i].reset_y();
                }
                self.scaling = None;
            }
        }
    }

    /// Makes pane `i` the active one, as a touch on it does on the panel.
    fn activate(&mut self, i: usize) {
        let Some(s) = self.spectrum.as_mut().filter(|s| s.shown.active != i) else { return };
        s.shown.active = i;
        self.send(Cmd::Set(format!("DISPlay:ACTive {}", i + 1)));
    }

    /// The divider between two panes at `x, y`: the pane above it.
    fn divider(&self, x: i32, y: i32) -> Option<usize> {
        let drawn = |i: usize| self.drawn.contains(&Plot::Pane(i));
        self.placed.windows(2).enumerate().find(|(i, w)| {
            let (a, b) = (w[0].r, w[1].r);
            drawn(*i) && x >= a.x && x < a.x + a.w && y >= a.y + a.h - 4 && y < b.y + 4
        }).map(|(i, _)| i)
    }

    /// Sends the frequencies a pane's view shows for the analyzer to
    /// measure, as the panel sends a gesture's once the finger lifts: when
    /// no drag is held and the wheel has rested a moment.
    fn retune(&mut self) {
        let Some((i, (lo, hi))) = (0..3).find_map(|i| Some((i, self.views[i].x_set()?))) else { return };
        let Some(p) = self.pane(i) else { return };
        let shown = p.x_shown;
        let waiting = self.tuning.is_some_and(|t| t.2 == (lo, hi));
        if sr835::convert::record(p) || waiting || self.drag.is_some() || self.turned.elapsed() < Duration::from_millis(300) || shown == (lo, hi) {
            return;
        }
        // A new start keeps the stop and a new stop the start, so the end
        // that moves away from the other goes first.
        let (start, stop) = (format!("ANALyzer:STARt {lo:.6}"), format!("ANALyzer:STOP {hi:.6}"));
        let line = if lo >= shown.1 { format!("{stop};:{start}") } else { format!("{start};:{stop}") };
        self.send(Cmd::Set(line));
        let serial = self.spectrum.as_ref().map_or(0, |s| s.shown.settings);
        self.tuning = Some((self.sent, i, (lo, hi), serial, false));
        self.awaiting = Some(serial);
    }

    /// Sends the instrument the y range the wheel or a drag left on a pane,
    /// once they have been still for 300 ms: its bottom and top, as values
    /// on a log axis.
    fn rescale(&mut self) {
        let Some((i, (lo, hi))) = (0..3).find_map(|i| Some((i, self.views[i].y_set()?))) else { return };
        let Some(p) = self.pane(i) else { return };
        let log = sr835::convert::log_y(p);
        let waiting = self.scaling.is_some_and(|t| t.2 == (lo, hi));
        if p.scale.is_none() || self.awaiting.is_some() || waiting || self.drag.is_some() || self.turned.elapsed() < Duration::from_millis(300) {
            return;
        }
        let v = |y: f32| if log { 10f64.powf(y as f64) } else { y as f64 };
        let (bottom, top) = (v(lo), v(hi));
        let before = p.scale;
        let range = |h: &str| self.side.as_ref().and_then(|s| s.range(h));
        let ranges = (range("DISPlay:PANE#:REFLevel"), range("DISPlay:PANE#:SCALe"));
        self.send(match (p.y_unit.starts_with("dB"), ranges) {
            (true, (Some(reference), Some(per_div))) => Cmd::Scale { p: i + 1, top, bottom, divs: p.divisions as f64, reference, per_div },
            _ => Cmd::Set(format!("DISPlay:PANE{0}:SCALe:TOP {top:.6e};:DISPlay:PANE{0}:SCALe:BOTTom {bottom:.6e}", i + 1)),
        });
        self.scaling = Some((self.sent, i, (lo, hi), before, false));
    }

    /// Puts back the stream settings and lets go of the instrument.
    fn disconnect(&mut self) {
        self.link = None;
        self.source = None;
        self.readings = [None; 2];
        self.laid = [None; 3];
        self.lines.clear();
        self.side = None;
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
        // Under: the items from the start at the left to the stop at the
        // right, the same space between each two.
        let below: Vec<&Field> = self.lines.iter().filter_map(|i| if let Item::Below(f) = i { Some(f) } else { None }).collect();
        let y = p.y + p.h - H;
        let used: i32 = below.iter().map(|f| width(f)).sum();
        let gap = (p.w - used) / (below.len() as i32 - 1).max(1);
        let mut x = p.x;
        for f in &below {
            let w = width(f);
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
            x += w + gap;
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
    fn averaged(&mut self, have: u32, kind: &str, n: u32) {
        let text = match kind {
            "" => return,
            "NONE" => "Off".to_string(),
            "RMS" | "VECTOR" if have < n => format!("{have}/{n}"),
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
        let h = self.side.as_ref().filter(|s| s.shown && self.mode == "FFT").map_or(Vec::new(), |s| s.headers());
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
        if let Some((from, to)) = &self.outage {
            let times = match (self.outages, to) {
                (1, Some(to)) => format!("link lost {from}–{to}"),
                (1, None) => format!("link lost since {from}"),
                (n, Some(to)) => format!("link lost {n} times, last {from}–{to}"),
                (n, None) => format!("link lost {n} times, now since {from}"),
            };
            rate += &format!("{}{times}", if rate.is_empty() { "" } else { ", " });
        }
        rate
    }

    /// The Rate buttons change the divisor of the demodulators' stream,
    /// which only lock-in mode has.
    fn rate_works(&self) -> bool {
        self.mode == "LOCKIN" && !matches!(self.source, Some("ADC" | "SPECTRA"))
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
        if let Some((pane, _, at, None, _)) = &mut self.moved {
            if let Some(p) = self.placed.get(*pane) {
                *at = p.at(x / z);
            }
            return;
        }
        // A divider keeps the sum of its two panes' sizes, each 20 to 100.
        if let Some((i, sizes, None, _)) = &mut self.sizing {
            if let (Some(a), Some(b)) = (self.placed.get(*i), self.placed.get(*i + 1)) {
                let (a, b) = (a.r, b.r);
                let share = f64::from(y / z - a.y) / f64::from(b.y + b.h - a.y).max(1.0);
                let sum = sizes[*i] + sizes[*i + 1];
                let upper = (sum * share).round().clamp(20f64.max(sum - 100.0), 100f64.min(sum - 20.0));
                (sizes[*i], sizes[*i + 1]) = (upper, sum - upper);
            }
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
            Plot::Scope => self.scope.view(),
            Plot::Pane(i) => &mut self.views[i],
        }
    }

    /// Streams `source`, and forgets the plots it does not fill.
    fn pick(&mut self, source: &'static str) {
        if source == "ADC" && matches!(self.link, Some(Link::Tcp(_))) {
            self.status = ("the ADC stream is too fast for Ethernet: it goes out over USB only".into(), false);
            return;
        }
        let [a, b, adc, spectra] = panes(source);
        if adc {
            self.scope.view().reset();
            self.scope.fit();
        }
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
        for d in d {
            let pane = match &d {
                Data::Chunk(k) => k.demod as usize - 1,
                Data::Conversions(_) => 2,
                Data::Spectrum(_) | Data::Waiting(_) => 3,
            };
            // Joined a stream that another program started: its records
            // say what it streams.
            if self.source.is_none() {
                self.source = Some(match pane { 0 | 1 => "BOTH", 2 => "ADC", _ => "SPECTRA" });
            }
            if !self.source.map_or([true; 4], panes)[pane] {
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
                    self.averaged(s.averages, &s.shown.average_type, s.shown.averages_set);
                    // A marker or divider dropped shows where the instrument
                    // put it, once it has done the command.
                    if self.moved.is_some_and(|m| m.4) {
                        self.moved = None;
                    }
                    if self.sizing.as_ref().is_some_and(|m| m.3) {
                        self.sizing = None;
                    }
                    // A pane that shows something else starts its waterfall
                    // afresh.
                    for (i, p) in s.shown.panes.iter().enumerate() {
                        let key = format!("{:?} {} {} {} {} {}", p.kind, p.meas, p.display, p.part, p.unit, p.inputs);
                        if self.wf_keys[i] != key {
                            self.waterfalls[i].clear();
                            self.rows[i] = Default::default();
                            self.wf_keys[i] = key;
                        }
                    }
                    // Spectra of other settings: what blitscope read of the
                    // analyzer, such as its scale, is read again, once.
                    let settings = s.shown.settings;
                    if self.awaiting.is_some_and(|a| a != settings) {
                        self.awaiting = None;
                    }
                    if self.read_for.replace(settings) != Some(settings) {
                        self.send(Cmd::Reread);
                    }
                    // Until the instrument has laid a pane out for new
                    // settings, it shows the scale it last laid out, and so
                    // does blitscope.
                    let mut s = s;
                    for (p, laid) in s.shown.panes.iter_mut().zip(&mut self.laid) {
                        match p.scale {
                            Some(sc) => *laid = Some(sc),
                            None => p.scale = *laid,
                        }
                    }
                    // The spectrum shown, sent again to a client that joins
                    // or enables the stream, is no new row.
                    let again = self.spectrum.as_ref().is_some_and(|o| o.shown.settings == s.shown.settings && o.arrays == s.arrays);
                    self.spectrum = Some(s);
                    self.settled(false);
                    self.convert();
                    if let (Some(s), false) = (&self.spectrum, again) {
                        let at = Instant::now();
                        for (i, p) in s.shown.panes.iter().enumerate().filter(|(_, p)| p.kind != PaneType::Curve) {
                            let log = sr835::convert::log_y(p);
                            match (p.row_time > 0.0, &self.units, self.curves.get(i)) {
                                (true, Some(u), _) => {
                                    for row in self.rows[i].take(s, p.row_time, at) {
                                        if let Ok(c) = sr835::convert::curves(&row, p, u) {
                                            self.waterfalls[i].add(&c, 0, log);
                                        }
                                    }
                                }
                                (false, _, Some(Ok(c))) => self.waterfalls[i].add(c, 0, log),
                                _ => {}
                            }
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
            let active = self.spectrum.as_ref().map_or(1, |s| s.shown.active as u8 + 1);
            let side = self.side.as_mut().expect("split found it");
            side.active = active;
            side.draw(c, r);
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
            let sizes = self.sizes();
            let none = Err(String::new());
            self.placed.clear();
            match &self.spectrum {
                Some(s) => {
                    for (i, (r, pane)) in view::stack(p, &sizes).into_iter().zip(&s.shown.panes).enumerate() {
                        let mut marks = self.marks.get(i).cloned().unwrap_or_default();
                        if let Some((_, n, at, _, _)) = self.moved.filter(|m| m.0 == i) {
                            marks.iter_mut().filter(|m| m.n == n).for_each(|m| m.at = at);
                        }
                        let curves = self.curves.get(i).unwrap_or(&none);
                        let an = Analyzed { s, pane, curves, readings: &marks, wf: &self.waterfalls[i] };
                        self.placed.push(view::pane(c, r, &mut self.views[i], &an));
                        self.drawn.push(Plot::Pane(i));
                        // The pane's title, dim on a pane not active, and
                        // after it such a pane's scale, the active one's
                        // being above the plot.
                        let lit = i == s.shown.active || s.shown.panes.len() == 1;
                        let colour = if lit { view::TEXT } else { view::DIM };
                        let mut x = r.x + 60;
                        let mut put = |c: &mut Canvas, gap: i32, t: &str, colour: u32| {
                            c.text(x + gap, r.y + 6, 2, t, colour);
                            x += gap + 12 * t.chars().count() as i32;
                        };
                        put(c, 0, &pane.title, colour);
                        if !lit {
                            let [cap, level, step] = &pane.scale_text;
                            put(c, 14, cap, CAPTION);
                            put(c, 4, level, colour);
                            put(c, 10, step, colour);
                        }
                    }
                    if let Some(&view::Placed { r, .. }) = self.placed.get(s.shown.active).filter(|_| s.shown.panes.len() > 1) {
                        for edge in [Rect { h: 2, ..r }, Rect { y: r.y + r.h - 2, h: 2, ..r }, Rect { w: 2, ..r }, Rect { x: r.x + r.w - 2, w: 2, ..r }] {
                            c.fill(edge, view::ACTIVE);
                        }
                    }
                }
                None => c.grid(p, 10, 10),
            }
            view::waiting(c, p, &self.waiting);
        }
        // An error, in a line at the plot's bottom.
        if !self.status.1 && !self.status.0.is_empty() {
            let r = Rect { x: p.x + 1, y: p.y + p.h - 26, w: p.w - 2, h: 25 };
            c.fill(r, BACK);
            c.text(r.x + 8, r.y + 5, 2, &self.status.0, BAD);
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
    let control = Control { dev: None, reader: None, streaming: false, found: None, gone: None, link: None, mode: String::new(), done: 0, watch: Vec::new(), link_no: 0, retry: None, out: tx };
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
        charted: [0.0; 2],
        rate_n: -1,
        traces: [Trace::new(), Trace::new()],
        heard: [None; 2],
        scope: Scope::new(),
        scope_heard: None,
        spectrum: None,
        curves: Vec::new(),
        marks: Vec::new(),
        units: None,
        waiting: Waiting::default(),
        spectrum_heard: None,
        spectra_lost: 0,
        views: Default::default(),
        side: None,
        watched: Vec::new(),
        lines: Vec::new(),
        line_hits: Vec::new(),
        editing: None,
        auto_rbw: None,
        scaling: None,
        read_for: None,
        awaiting: None,
        stopped: None,
        rejoining: None,
        outage: None,
        outages: 0,
        choosing: Vec::new(),
        clicked: None,
        marker_clicked: None,
        laid: [None; 3],
        waterfalls: Default::default(),
        rows: Default::default(),
        wf_keys: Default::default(),
        placed: Vec::new(),
        moved: None,
        sizing: None,
        sent: 0,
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
                    if let Some((i, n, at, None, _)) = app.moved {
                        let h = if app.pane(i).is_some_and(sr835::convert::record) { "X" } else { "FREQuency" };
                        app.send(Cmd::Set(format!("DISPlay:PANE{}:MARKer{n}:{h} {at}", i + 1)));
                        app.moved = Some((i, n, at, Some(app.sent), false));
                    }
                    if let Some((i, sizes, None, _)) = app.sizing.clone() {
                        let (a, b) = (sizes[i], sizes[i + 1]);
                        app.send(Cmd::Set(format!("DISPlay:PANE{}:SIZE {a};:DISPlay:PANE{}:SIZE {b}", i + 1, i + 2)));
                        app.sizing = Some((i, sizes, Some(app.sent), false));
                    }
                }
                Some(Event::Middle(x, y)) => {
                    let z = zoom(d.w, d.h);
                    let plot = app.plot_at(x as i32 / z, y as i32 / z);
                    if let Some(v) = app.view_at(x as i32 / z, y as i32 / z) {
                        v.reset();
                    }
                    if plot == Some(Plot::Scope) {
                        app.scope.fit();
                    }
                    // On a pane, the instrument scales it itself.
                    if let Some(Plot::Pane(i)) = plot {
                        app.send(Cmd::Set(format!("DISPlay:PANE{}:AUTOscale", i + 1)));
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
                        if let Some(line) = app.side.as_mut().and_then(|s| s.click(x, y)) {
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
                    } else if let Some(i) = app.divider(x, y) {
                        app.sizing = Some((i, app.sizes(), None, false));
                    } else if let Some((i, n)) = (0..app.placed.len()).filter(|&i| app.drawn.contains(&Plot::Pane(i))).find_map(|i| Some((i, app.placed[i].marker(x, y, 16)?))) {
                        // A press on a marker's triangle drags the marker.
                        let at = app.marks.get(i).and_then(|m| m.iter().find(|m| m.n == n)).map_or(0.0, |m| m.at);
                        app.moved = Some((i, n, at, None, false));
                        app.activate(i);
                        let again = app.marker_clicked.is_some_and(|(at, p, m)| (p, m) == (i, n) && at.elapsed() <= Duration::from_millis(400));
                        app.marker_clicked = (!again).then(|| (Instant::now(), i, n));
                        if again {
                            if let Some(side) = &mut app.side {
                                side.show("Mk", n as u8);
                            }
                        }
                    } else if let Some(plot) = app.plot_at(x, y) {
                        if let Plot::Pane(i) = plot {
                            app.activate(i);
                            // With a pane's page open, the click shows this
                            // pane's; else a second click soon after opens it.
                            let followed = app.side.as_mut().is_some_and(|s| s.follow(i as u8 + 1));
                            let again = !followed && app.clicked.is_some_and(|(at, p)| p == i && at.elapsed() <= Duration::from_millis(400));
                            app.clicked = (!again).then(|| (Instant::now(), i));
                            if again {
                                if let Some(side) = &mut app.side {
                                    side.show("Pane", i as u8 + 1);
                                }
                            }
                        }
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
            Msg::Analyzer(a, done, refused) => {
                if let Some((_, _, _, Some(sent), acked)) = &mut app.moved {
                    *acked |= done >= *sent;
                }
                if let Some((_, _, Some(sent), acked)) = &mut app.sizing {
                    *acked |= done >= *sent;
                }
                // The frequencies or the scale sent are shown as the view has
                // them until a spectrum shows what the analyzer made of them;
                // refused, at once as the analyzer has them.
                if let Some(t) = &mut app.tuning {
                    t.4 |= done >= t.0;
                }
                if let Some(t) = &mut app.scaling {
                    t.4 |= done >= t.0;
                }
                if refused {
                    app.settled(true);
                }
                app.lines = a.lines;
                app.units = Some(a.units);
                app.convert();
                if let Some(s) = &app.spectrum {
                    let (have, kind, n) = (s.averages, s.shown.average_type.clone(), s.shown.averages_set);
                    app.averaged(have, &kind, n);
                }
            }
            Msg::Menu(m) => app.side = m.map(side::Side::new),
            Msg::Accepted if !app.status.1 => app.status = (String::new(), true),
            Msg::Accepted => {}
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
                if r != app.charted && r.iter().any(|&r| r > 0.0) {
                    for (t, &r) in app.traces.iter_mut().zip(&r) {
                        t.rate(r);
                    }
                    app.charted = r;
                }
                (app.rates, app.rate_n) = (r, n);
            }
            Msg::Data(d) => app.data(d),
            Msg::StreamGone(link_no, e) => {
                app.wire = None;
                app.send(Cmd::Gone(link_no, e));
            }
            Msg::Lost(at, why, again, made) => {
                // The stream picked again once the link is back, for the
                // mode the instrument is in then.
                app.rejoining = app.source.take().filter(|_| again);
                let next = if again { "; connecting again" } else { "" };
                app.status = match made {
                    true => {
                        app.outage = Some((at.clone(), None));
                        app.outages += 1;
                        (format!("link lost at {at}: {why}{next}"), false)
                    }
                    false => (format!("{why}{next}"), false),
                };
            }
            Msg::Back(at) => {
                if let Some(o) = &mut app.outage {
                    o.1 = Some(at);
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
