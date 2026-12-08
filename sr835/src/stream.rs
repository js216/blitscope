// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// The SR835's data stream: 1024-byte blocks of demodulator records, raw
// ADC conversions or spectra, read from the WebSocket on port 9000
// (`Sr835::websocket`) or the USB vendor interface's bulk endpoint.  `STReam:SOURce` chooses what the
// stream carries and `STReam:ENABle ON` starts it.

use crate::Sr835;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::net::TcpStream;
use std::path::Path;
use std::os::fd::AsRawFd;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

const BLOCK: usize = 1024;
const ADC: u16 = 0x5A3C;
const DEMOD: u16 = 0x5A3D;
const SPECTRUM: u16 = 0x5A3E;

/// How long `read` waits for data before it returns with none.
const WAIT: Duration = Duration::from_millis(500);

/// One demodulator's records from one block.
pub struct Chunk {
    /// 1 or 2.
    pub demod: u8,
    /// The filter or the stream started again before the first record, so
    /// the records before and after do not join.
    pub restart: bool,
    /// The first record's index among the demodulator's records.
    pub index: u32,
    /// Records lost between the chunk before and this one.
    pub lost: u32,
    /// X and Y, volts rms.
    pub records: Vec<[f32; 2]>,
}

/// 254 conversions of both ADC channels from one block.
pub struct Conversions {
    /// The first conversion's index since the ADC started.
    pub index: u32,
    /// Conversions lost between the block before and this one.
    pub lost: u32,
    /// The stream started again before this block.
    pub restart: bool,
    /// Channel A and channel B, 16-bit two's complement codes.
    pub ab: Vec<[i16; 2]>,
}

/// One of the analyzer's spectra, in FFT mode: its arrays as the analyzer
/// computed them, and how the plot shows them (`convert` works out the
/// values shown).
#[derive(Clone, Debug)]
pub struct Spectrum {
    /// Which arrays `arrays` holds (POWER_A, POWER_B, CROSS or TIME), and
    /// SEGMENTS and ZOOM.
    pub kind: u32,
    /// The points in each array.
    pub points: usize,
    /// The first point's frequency, Hz; 0 for a time record.
    pub f0: f64,
    /// The spacing of the points: Hz, or for a time record seconds.
    pub step: f64,
    pub averages: u32,
    /// The window's equivalent noise bandwidth, in bins.
    pub enbw: f32,
    /// Spectra lost since the one before, as far as the block numbers
    /// tell.
    pub lost: u32,
    /// The spectrum's serial number: a spectrum sent again, when a client
    /// joins or the stream is enabled, keeps the one it had.
    pub serial: u32,
    /// How the plot shows it.
    pub shown: Shown,
    /// In the order of `kind`'s bits: A's power and B's, V² a bin; the
    /// cross spectrum's real parts and then its imaginary parts, V²; or a
    /// record's samples of A and of B, V, and once zoomed their imaginary
    /// parts after them.
    pub arrays: Vec<Vec<f32>>,
    /// With SEGMENTS, each point's frequency and each point's RBW, Hz.
    pub segments: Option<(Vec<f64>, Vec<f64>)>,
}

/// The plot as the instrument draws a spectrum: the settings' serial, the
/// averaging, and the panes, the upper one first.
#[derive(Clone, Debug)]
pub struct Shown {
    /// Steps when the analysis starts afresh or the values read otherwise;
    /// markers, sizes and scales do not step it.
    pub settings: u32,
    /// `ANALyzer:AVERage:COUNt` and `ANALyzer:AVERage:TYPE`'s token.
    pub averages_set: u32,
    pub average_type: String,
    /// The active pane, from 0 (`DISPlay:ACTive` less 1).
    pub active: usize,
    pub panes: Vec<Pane>,
}

/// What a pane draws (`DISPlay:PANE<n>:TYPE`).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PaneType {
    Curve,
    Waterfall,
    Perspective,
}

/// One of the plot's panes: what it shows and how.
#[derive(Clone, Debug)]
pub struct Pane {
    pub kind: PaneType,
    /// The x unit for each Hz: 1 for Hz, 60 for CPM.
    pub x_per_hz: f64,
    /// The lowest and the highest frequency the plot shows, Hz.
    pub x_shown: (f64, f64),
    /// `DISPlay:PANE<n>:SIZE`: the panes share the plot's height in the
    /// ratio of their sizes.
    pub size: f64,
    /// The bottom and top of the pane's scale in its y unit, as the plot
    /// last laid it out; none before it has, for the settings in force.
    pub scale: Option<(f64, f64)>,
    /// The pane's waterfall settings: `DISPlay:PANE<p>:WATerfall:DEPTh`,
    /// `:ZRANge`, `:SKEW`, `:HEIGht` and `:BASeline`.
    pub waterfall: [f64; 5],
    /// `DISPlay:PANE<p>:WATerfall:STAMp`: the waterfall writes the age of
    /// its oldest row.
    pub stamp: bool,
    /// `DISPlay:PANE<p>:WATerfall:ROWTime`, seconds: each row is the mean
    /// of the spectra in that time; 0 for a row each spectrum.
    pub row_time: f64,
    /// The pane's eight markers' settings.
    pub markers: [MarkerSet; 8],
    /// The marker offset point, x and y.
    pub offset: (f64, f64),
    /// The first point of the arrays a marker's search takes: past the
    /// window's lobe about 0 Hz, which holds the inputs' offset.
    pub first: usize,
    /// The pane's title as the plot writes it; empty for none.
    pub title: String,
    /// The divisions down the pane's scale: 8 with
    /// `DISPlay:PANE<p>:GRID 8`, else 10.
    pub divisions: u32,
    /// The pane's scale as the plot writes it after the title of a pane
    /// not active: caption, level and step, such as `Ref`, `−80.0 dBV`
    /// and `5 dB/div`; empty for a waterfall or 3-D pane.
    pub scale_text: [String; 3],
    /// The tokens of DISPlay:PANE<p>:MEASure, :DISPlay, :SPECtrum:PART and
    /// :UNIT.
    pub meas: String,
    pub display: String,
    pub part: String,
    pub unit: String,
    /// The y unit as the plot writes it, such as dBV.
    pub y_unit: String,
    /// The tokens of DISPlay:PANE<p>:YAXis and :XAXis.
    pub y_axis: String,
    pub x_axis: String,
    /// The x unit over frequencies as the plot writes it, such as Hz.
    pub x_unit: String,
    /// The pane's message, such as why it has no points.
    pub message: String,
    /// The inputs the pane shows, A, B or AB; empty for a measurement of
    /// both inputs, such as CROSS.
    pub inputs: String,
}

/// A marker's settings (`ANALyzer:MARKer<n>:*`); not its reading, which
/// `convert::reading` works out from the arrays.
#[derive(Clone, Copy, Debug, Default)]
pub struct MarkerSet {
    pub on: bool,
    /// On the peak shown, wherever it is set.
    pub track: bool,
    /// `WIDTh`: 0 NORMAL, 1 SPOT, 2 WIDE.
    pub width: u8,
    /// `SOURce`: 0 A, 1 B, 2 BOTH.
    pub source: u8,
    /// `SEEK`, of a wide marker: 0 MAXIMUM, 1 MINIMUM, 2 MEAN.
    pub seek: u8,
    /// `BAND`, a wide marker's width: 0 to 3 for 0.5, 1, 2 and 5 divisions.
    pub band: u8,
    /// `RELative`: 0 off, 1 to 8 that marker, 9 the offset point.
    pub relative: u8,
    /// `FREQuency` in Hz, where it stands over frequencies; `X` in
    /// seconds, on a time record or a correlation.
    pub frequency: f64,
    pub x: f64,
}

/// The format of the spectrum and the state records this parser reads,
/// version 0.1.
const FORMAT: u32 = 0x0000_0001;

pub const POWER_A: u32 = 1;
pub const POWER_B: u32 = 2;
pub const CROSS: u32 = 4;
pub const TIME: u32 = 8;
pub const SEGMENTS: u32 = 16;
pub const ZOOM: u32 = 32;
/// A state record in place of a spectrum.
pub const STATE: u32 = 128;

/// The words of a spectrum or a state record, read in order.
struct Words<'a> {
    w: &'a [u32],
    at: usize,
}

impl Words<'_> {
    fn u32(&mut self) -> Option<u32> {
        let v = *self.w.get(self.at)?;
        self.at += 1;
        Some(v)
    }

    fn f64(&mut self) -> Option<f64> {
        let lo = self.u32()? as u64;
        Some(f64::from_bits(lo | (self.u32()? as u64) << 32))
    }

    fn f32s(&mut self, n: usize) -> Option<Vec<f32>> {
        let v = self.w.get(self.at..self.at + n)?.iter().map(|&x| f32::from_bits(x)).collect();
        self.at += n;
        Some(v)
    }

    /// A text: its length in bytes, then its UTF-8 bytes up to a whole
    /// word.
    fn text(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        let words = self.w.get(self.at..self.at + n.div_ceil(4))?;
        self.at += n.div_ceil(4);
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(n).collect();
        String::from_utf8(bytes).ok()
    }

    fn pane(&mut self) -> Option<Pane> {
        let kind = [PaneType::Curve, PaneType::Waterfall, PaneType::Perspective].get(self.u32()? as usize).copied()?;
        let [x_per_hz, lo, hi, size, top, bottom, w0, w1, w2, w3, w4, stamp, row_time] = <[f64; 13]>::try_from(self.f64s(13)?).ok()?;
        let mut t = Vec::new();
        for _ in 0..10 {
            t.push(self.text()?);
        }
        let [meas, display, part, unit, y_unit, y_axis, x_axis, x_unit, message, inputs] = <[String; 10]>::try_from(t).ok()?;
        let mut markers = [MarkerSet::default(); 8];
        for m in &mut markers {
            let (b, frequency, x) = (self.u32()?, self.f64()?, self.f64()?);
            let field = |shift: u32, bits: u32| (b >> shift & ((1 << bits) - 1)) as u8;
            *m = MarkerSet { on: b & 1 != 0, track: b & 2 != 0, width: field(2, 2), source: field(4, 2), seek: field(6, 2), band: field(8, 2), relative: field(12, 4), frequency, x };
        }
        let offset = (self.f64()?, self.f64()?);
        let (first, title, divisions) = (self.u32()? as usize, self.text()?, self.u32()?);
        let scale_text = [self.text()?, self.text()?, self.text()?];
        let scale = (top.is_finite() && bottom.is_finite()).then_some((bottom, top));
        Some(Pane { kind, x_per_hz, x_shown: (lo, hi), size, scale, waterfall: [w0, w1, w2, w3, w4], stamp: stamp != 0.0, row_time, markers, offset, first, title, divisions, scale_text, meas, display, part, unit, y_unit, y_axis, x_axis, x_unit, message, inputs })
    }

    fn f64s(&mut self, n: usize) -> Option<Vec<f64>> {
        (0..n).map(|_| self.f64()).collect()
    }

    fn shown(&mut self) -> Option<Shown> {
        (self.u32()? == FORMAT).then_some(())?;
        let (settings, averages_set, average_type) = (self.u32()?, self.u32()?, self.text()?);
        let active = (self.u32()? as usize).checked_sub(1)?;
        let panes = (0..self.u32()?).map(|_| self.pane()).collect::<Option<Vec<_>>>()?;
        Some(Shown { settings, averages_set, average_type, active, panes })
    }

    /// A state record's words after its kind and its 0 points.
    fn waiting(&mut self) -> Option<Waiting> {
        (self.u32()? == FORMAT).then_some(())?;
        let state = self.u32()?;
        let n = self.u32()?;
        let (share, block) = (self.f64()?, self.f64()?);
        let messages = (0..n).map(|_| self.text()).collect::<Option<Vec<_>>>()?;
        Some(Waiting { state, messages, gather: (share > 0.0).then_some((share, block)) })
    }
}

/// What the plot says about the analyzer: its state (0 idle, 1 waiting
/// for the trigger, 2 gathering a block, 3 waiting for the arm, 4 waiting
/// for a block to be accepted or rejected, 5 paused, 6 waiting the
/// trigger's delay, 7 held), the messages the plot shows, and while a block of a
/// second or longer is gathered the share gathered and the block's length
/// in seconds, which the plot counts down in place of a message that it
/// waits.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Waiting {
    pub state: u32,
    pub messages: Vec<String>,
    pub gather: Option<(f64, f64)>,
}

pub enum Data {
    Chunk(Chunk),
    Conversions(Conversions),
    Spectrum(Spectrum),
    Waiting(Waiting),
}

enum Link {
    /// The stream's bytes, why the connection ended, and the socket, for
    /// the kernel's count of what came in on it.
    Ws(Receiver<Vec<u8>>, crate::ws::Ended, TcpStream),
    Usb(Usb),
}

pub struct Stream {
    link: Link,
    bytes: Vec<u8>,
    seq: Option<u16>,
    next: [Option<u32>; 3],
    parts: Vec<u32>,
    serial: Option<u32>,
    lost_spectra: u32,
    /// Bytes skipped to find the blocks' grid, which only the start of a
    /// USB stream should need.
    pub skipped: u64,
}

impl Stream {
    pub(crate) fn websocket(data: Receiver<Vec<u8>>, end: crate::ws::Ended, socket: TcpStream) -> Stream {
        Stream::new(Link::Ws(data, end, socket))
    }

    /// The bulk endpoint of the first SR835 on USB.  `dev` is its USBTMC
    /// link, which starts the endpoint once what an earlier reader left
    /// queued is read away; `stop_usb` stops it.
    pub fn usb(dev: &mut Sr835) -> io::Result<Stream> {
        if !dev.is_usb() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the USB stream starts over USBTMC"));
        }
        let dir = dev.usb_device().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the SR835's USB device is gone"))?;
        let mut u = Usb::open(&dir)?;
        dev.send("$STReam:STOP")?;
        u.drain()?;
        dev.send("$STReam:STARt")?;
        u.start()?;
        Ok(Stream::new(Link::Usb(u)))
    }

    pub fn stop_usb(dev: &mut Sr835) -> io::Result<()> {
        dev.send("$STReam:STOP")
    }

    fn new(link: Link) -> Stream {
        Stream { link, bytes: Vec::new(), seq: None, next: [None; 3], parts: Vec::new(), serial: None, lost_spectra: 0, skipped: 0 }
    }

    /// What the next transfer brings, which is nothing if no data came
    /// for WAIT.  A silent stream is no fault: spectra stop when an
    /// average is done, while paused and while a trigger is awaited.
    pub fn read(&mut self) -> io::Result<Vec<Data>> {
        let got = match &mut self.link {
            Link::Ws(data, end, _) => match data.recv_timeout(WAIT) {
                Ok(b) => {
                    self.bytes.extend(b);
                    true
                }
                Err(RecvTimeoutError::Timeout) => false,
                Err(RecvTimeoutError::Disconnected) => return Err(crate::ws::ended(end)),
            },
            Link::Usb(u) => u.read(&mut self.bytes)?,
        };
        if !got {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut at = 0;
        while self.bytes.len() - at >= BLOCK {
            let b = &self.bytes[at..at + BLOCK];
            if ![ADC, DEMOD, SPECTRUM].contains(&le16(b, 0)) {
                at += 1;
                self.skipped += 1;
                self.seq = None;
                continue;
            }
            let b: [u8; BLOCK] = b.try_into().expect("a block's length");
            at += BLOCK;
            self.block(&b, &mut out)?;
        }
        self.bytes.drain(..at);
        Ok(out)
    }

    /// The bits that have come in on the link so far, with every
    /// protocol's overhead.  Over Ethernet that is all that arrived on the
    /// connection, the SCPI answers that share it included: each TCP
    /// segment's payload, its TCP, IP and Ethernet headers, the frame
    /// check, preamble and gap between frames.  Over USB it is the stream's
    /// bulk packets, each with its IN token, CRC and handshake; the bits
    /// USB stuffs into long runs of ones and the bus's idle time between
    /// packets are not counted.
    pub fn wire_bits(&self) -> io::Result<u64> {
        match &self.link {
            Link::Ws(_, _, socket) => {
                let mut info = [0u8; 232];
                let mut len = info.len() as u32;
                if unsafe { getsockopt(socket.as_raw_fd(), 6, 11, info.as_mut_ptr(), &mut len) } != 0 {
                    return Err(io::Error::last_os_error()); // IPPROTO_TCP, TCP_INFO
                }
                // struct tcp_info: tcpi_options, tcpi_bytes_received, tcpi_segs_in.
                let timestamps = info[5] & 1 != 0;
                let bytes = u64::from_le_bytes(info[128..136].try_into().expect("8 bytes"));
                let segments = le32(&info, 140) as u64;
                let ip = if socket.peer_addr()?.is_ipv4() { 20 } else { 40 };
                // TCP, its timestamp option, IP; then Ethernet's header,
                // frame check, preamble and start delimiter, and gap.
                let head = 20 + if timestamps { 12 } else { 0 } + ip + 14 + 4 + 8 + 12;
                Ok(8 * (bytes + segments * head))
            }
            Link::Usb(u) => Ok(u.bits),
        }
    }

    fn block(&mut self, b: &[u8; BLOCK], out: &mut Vec<Data>) -> io::Result<()> {
        let seq = le16(b, 2);
        let gap = self.seq.is_some_and(|s| seq != s.wrapping_add(1));
        self.seq = Some(seq);
        let word = |i: usize| le32(b, 4 + 4 * i);
        // How far `index` is past where the record stream `which` stood.
        // An index behind it means the stream started again, after a new
        // `STReam:SOURce` or `STReam:ENABle ON`: nothing was lost, but the
        // records before do not join the ones after.
        let mut lost = |which: usize, index: u32, count: u32| {
            let step = self.next[which].map_or(0, |n| index.wrapping_sub(n));
            self.next[which] = Some(index.wrapping_add(count));
            if step >= 1 << 31 { (0, true) } else { (step, false) }
        };
        match le16(b, 0) {
            ADC => {
                let index = le32(b, BLOCK - 4);
                let ab = (0..254).map(|i| [le16(b, 4 + 4 * i) as i16, le16(b, 6 + 4 * i) as i16]).collect();
                let (lost, restart) = lost(0, index, 254);
                out.push(Data::Conversions(Conversions { index, lost, restart, ab }));
            }
            DEMOD => {
                let head = word(0);
                let count = head & 0x1FFF;
                if count == 0 {
                    return Ok(());
                }
                let demod = ((head >> 19) & 1) as u8 + 1;
                let index = word(1);
                let records =
                    (0..count as usize).map(|i| [f32::from_bits(word(2 + 2 * i)), f32::from_bits(word(3 + 2 * i))]).collect();
                let (lost, again) = lost(demod as usize, index, count);
                out.push(Data::Chunk(Chunk { demod, restart: again || (head >> 20) & 1 == 1, index, lost, records }));
            }
            _ => return self.spectrum_part(b, gap, out),
        }
        Ok(())
    }

    /// A spectrum's block; a whole spectrum or state record that its
    /// format cannot hold is an error.
    fn spectrum_part(&mut self, b: &[u8; BLOCK], gap: bool, out: &mut Vec<Data>) -> io::Result<()> {
        let (serial, place) = (le32(b, 4), le32(b, 8));
        let (part, parts) = (place >> 16, place & 0xFFFF);
        if gap || self.serial != Some(serial) || part as usize * 253 != self.parts.len() {
            if !self.parts.is_empty() || gap {
                self.lost_spectra += 1;
            }
            self.parts.clear();
            self.serial = None;
            if part != 0 {
                return Ok(());
            }
            self.serial = Some(serial);
        }
        self.parts.extend((0..253).map(|i| le32(b, 12 + 4 * i)));
        if part + 1 < parts {
            return Ok(());
        }
        let w = std::mem::take(&mut self.parts);
        self.serial = None;
        let (kind, points) = (w[0], w[1] as usize);
        let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("a {what} its format cannot hold: kind {kind:#x}, {} words", w.len()));
        let mut r = Words { w: &w, at: 2 };
        if kind & STATE != 0 {
            out.push(Data::Waiting(r.waiting().ok_or_else(|| bad("state record"))?));
            return Ok(());
        }
        // A record's two arrays, four once zoomed; else one for each power
        // and two for the cross spectrum.
        let arrays = match kind & TIME != 0 {
            true => 2 + 2 * usize::from(kind & ZOOM != 0),
            false => (kind & (POWER_A | POWER_B)).count_ones() as usize + 2 * usize::from(kind & CROSS != 0),
        };
        let mut spectrum = || {
            let (f0, step, averages, enbw) = (r.f64()?, r.f64()?, r.u32()?, f32::from_bits(r.u32()?));
            let shown = r.shown()?;
            let arrays = (0..arrays).map(|_| r.f32s(points)).collect::<Option<Vec<_>>>()?;
            let segments = match kind & SEGMENTS != 0 {
                true => Some((r.f64s(points)?, r.f64s(points)?)),
                false => None,
            };
            Some(Spectrum { kind, points, f0, step, averages, enbw, lost: 0, serial, shown, arrays, segments })
        };
        let s = spectrum().ok_or_else(|| bad("spectrum"))?;
        out.push(Data::Spectrum(Spectrum { lost: std::mem::take(&mut self.lost_spectra), ..s }));
        Ok(())
    }
}

fn le16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// The USB vendor interface's bulk IN endpoint, through usbfs.
struct Usb {
    f: File,
    ep: u8,
    /// The endpoint's largest packet, bytes.
    packet: usize,
    urbs: Vec<Box<Urb>>,
    bufs: Vec<Vec<u8>>,
    /// The bits on the bus so far; see `Stream::wire_bits`.
    bits: u64,
}

// The transfers point into the buffers the reader owns, wherever it goes.
unsafe impl Send for Usb {}

/// Linux's struct usbdevfs_urb.
#[repr(C)]
struct Urb {
    kind: u8,
    endpoint: u8,
    status: i32,
    flags: u32,
    buffer: *mut u8,
    buffer_length: i32,
    actual_length: i32,
    start_frame: i32,
    packets: i32,
    error_count: i32,
    signr: u32,
    context: usize,
}

const URBS: usize = 8;
const URB_BYTES: usize = 256 * 1024;
const SUBMIT: u64 = 0x8038_550A;
const REAP: u64 = 0x4008_550C;
const REAP_NOW: u64 = 0x4008_550D;
const DISCARD: u64 = 0x550B;
const CLAIM: u64 = 0x8004_550F;
const INTERFACE: u32 = 1;

impl Usb {
    /// The stream's interface of the SR835 whose USB device in sysfs is
    /// `dir`: the one its USBTMC commands go to.
    fn open(dir: &Path) -> io::Result<Usb> {
        let id = |f: &str| fs::read_to_string(dir.join(f)).unwrap_or_default().trim().to_string();
        let node = format!("/dev/bus/usb/{:0>3}/{:0>3}", id("busnum"), id("devnum"));
        let f = OpenOptions::new().read(true).write(true).open(&node).map_err(|e| io::Error::new(e.kind(), format!("{node}: {e}")))?;
        // The endpoint's number is the gadget's, so it is looked up.
        let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let ep = fs::read_dir(dir.join(format!("{name}:1.{INTERFACE}")))?
            .filter_map(|e| e.ok()?.file_name().to_str()?.strip_prefix("ep_").and_then(|h| u8::from_str_radix(h, 16).ok()))
            .find(|a| a & 0x80 != 0)
            .ok_or_else(|| io::Error::other("the SR835's stream interface has no IN endpoint"))?;
        let size = dir.join(format!("{name}:1.{INTERFACE}/ep_{ep:02x}/wMaxPacketSize"));
        let packet = usize::from_str_radix(fs::read_to_string(&size)?.trim(), 16).map_err(|e| io::Error::other(format!("{}: {e}", size.display())))?;
        if unsafe { crate::ioctl(f.as_raw_fd(), CLAIM, &INTERFACE) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let bufs = (0..URBS).map(|_| vec![0u8; URB_BYTES]).collect();
        let urbs = (0..URBS).map(|_| Box::new(Urb::new(ep))).collect();
        Ok(Usb { f, ep, packet, urbs, bufs, bits: 0 })
    }

    fn submit(&mut self, i: usize) -> io::Result<()> {
        *self.urbs[i] = Urb::new(self.ep);
        self.urbs[i].buffer = self.bufs[i].as_mut_ptr();
        self.urbs[i].context = i;
        let u: *mut Urb = &mut *self.urbs[i];
        match unsafe { crate::ioctl(self.f.as_raw_fd(), SUBMIT, u) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// The finished transfer, or none before `wait` runs out.
    fn reap(&mut self, wait: Duration) -> io::Result<Option<usize>> {
        let mut p = PollFd { fd: self.f.as_raw_fd(), events: 4, revents: 0 }; // POLLOUT: a transfer is done
        if unsafe { poll(&mut p, 1, wait.as_millis() as i32) } == 0 {
            return Ok(None);
        }
        let mut u: *mut Urb = std::ptr::null_mut();
        if unsafe { crate::ioctl(self.f.as_raw_fd(), REAP, &mut u) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let u = unsafe { &*u };
        match u.status {
            0 => Ok(Some(u.context)),
            s => Err(io::Error::other(format!("USB transfer status {s}"))),
        }
    }

    /// Reads until the endpoint has been silent 200 ms, so that nothing an
    /// earlier reader left is taken for the new stream.
    fn drain(&mut self) -> io::Result<()> {
        loop {
            self.submit(0)?;
            if self.reap(Duration::from_millis(200))?.is_none() {
                let u: *mut Urb = &mut *self.urbs[0];
                unsafe { crate::ioctl(self.f.as_raw_fd(), DISCARD, u) };
                let mut got: *mut Urb = std::ptr::null_mut();
                unsafe { crate::ioctl(self.f.as_raw_fd(), REAP_NOW, &mut got) };
                return Ok(());
            }
        }
    }

    fn start(&mut self) -> io::Result<()> {
        (0..URBS).try_for_each(|i| self.submit(i))
    }

    /// Appends the next finished transfer to `bytes`; false if none
    /// finished within WAIT.
    fn read(&mut self, bytes: &mut Vec<u8>) -> io::Result<bool> {
        let Some(i) = self.reap(WAIT)? else { return Ok(false) };
        let n = self.urbs[i].actual_length as usize;
        bytes.extend(&self.bufs[i][..n]);
        // Full packets, and unless the buffer filled, the short or empty
        // one that ended the transfer.  Each packet costs its IN token
        // (sync, PID, address, endpoint, CRC5, end: 64 bits), its own sync,
        // PID, CRC16 and end (64) and the handshake (48).
        let packets = n / self.packet + (n % self.packet != 0 || n < URB_BYTES) as usize;
        self.bits += 8 * n as u64 + 176 * packets as u64;
        self.submit(i)?;
        Ok(n > 0)
    }
}

impl Urb {
    fn new(endpoint: u8) -> Urb {
        Urb {
            kind: 3, // bulk
            endpoint,
            status: 0,
            flags: 0,
            buffer: std::ptr::null_mut(),
            buffer_length: URB_BYTES as i32,
            actual_length: 0,
            start_frame: 0,
            packets: 0,
            error_count: 0,
            signr: 0,
            context: 0,
        }
    }
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

unsafe extern "C" {
    fn poll(fds: *mut PollFd, n: u64, timeout: i32) -> i32;
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut u8, len: *mut u32) -> i32;
}
