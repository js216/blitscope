// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// The SR835 lock-in amplifier's remote interface, over Ethernet (SCPI on
// TCP port 5025, or SCPI and the data stream on the WebSocket on port
// 9000) or USB (the Linux usbtmc driver's /dev/usbtmcN), with nothing but
// the standard library.

pub mod convert;
pub mod menu;
pub mod stream;
mod ws;

use stream::Stream;
use std::sync::mpsc::{Receiver, RecvTimeoutError};

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const VENDOR: &str = "06b5";
const PRODUCT: &str = "5835";
const PORT: u16 = 5025;

/// Whether the instrument refused the connection or its stream, with a
/// WebSocket Close: the stream is too fast for TCP, or all four of its
/// connections are in use.  Connecting again meets the same refusal.
pub fn refused(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::ResourceBusy)
}

/// The highest frequency FFT mode's analyzer shows, in Hz.
pub const FFT_TOP: f64 = 1_855_468.75;

/// How long a query waits for its answer before asking the error queue
/// why.  The instrument answers a query it refuses with an empty line, and
/// its reason goes to the error queue.
const TIMEOUT: Duration = Duration::from_secs(1);
/// How many TIMEOUTs a query's answer, late, or the error queue's may take
/// before the instrument is taken to have stopped answering.
const LATEST: u32 = 20;

/// One demodulator's outputs: X, Y and R in volts, theta in degrees.
#[derive(Clone, Copy, Debug, Default)]
pub struct Reading {
    pub x: f64,
    pub y: f64,
    pub r: f64,
    pub theta: f64,
}

enum Port {
    Tcp(BufReader<TcpStream>),
    /// The device node, and the node's path, which goes when the
    /// instrument disconnects.
    Usb(File, PathBuf),
    Ws(ws::Writer, Receiver<Vec<u8>>, ws::Ended, ws::Heard),
}

pub struct Sr835 {
    port: Port,
}

impl Sr835 {
    /// Connects to `host`, or `host:port` for a port other than 5025.
    pub fn tcp(host: &str) -> io::Result<Sr835> {
        let addr = match host.contains(':') {
            true => host.to_socket_addrs(),
            false => (host, PORT).to_socket_addrs(),
        }?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no address for {host}")))?;
        let s = TcpStream::connect_timeout(&addr, TIMEOUT)?;
        s.set_read_timeout(Some(TIMEOUT))?;
        s.set_nodelay(true)?;
        Ok(Sr835 { port: Port::Tcp(BufReader::new(s)) })
    }

    /// The WebSocket on port 9000 of `host`: its SCPI, and its stream.
    pub fn websocket(host: &str) -> io::Result<(Sr835, Stream)> {
        let (w, answers, data, end, heard) = ws::open(host)?;
        let stats = w.lock().expect("never poisoned").try_clone()?;
        Ok((Sr835 { port: Port::Ws(w, answers, end.clone(), heard) }, Stream::websocket(data, end, stats)))
    }

    /// Opens the first SR835 the usbtmc driver has bound.
    /// The SR835 on USB whose serial number is `serial`, as `usb_devices`
    /// lists it.
    pub fn usb(serial: &str) -> io::Result<Sr835> {
        let path = usb_devices()?.into_iter().find(|d| d.serial == serial).map(|d| d.node).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("no {serial} on USB"))
        })?;
        let f = OpenOptions::new().read(true).write(true).open(&path)?;
        // USBTMC_IOCTL_SET_TIMEOUT, in milliseconds.
        let ms = TIMEOUT.as_millis() as u32;
        if unsafe { ioctl(f.as_raw_fd(), 0x4004_5B0A, &ms) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Sr835 { port: Port::Usb(f, path) })
    }

    /// Sends one command, which has no answer.
    pub fn send(&mut self, cmd: &str) -> io::Result<()> {
        let line = format!("{cmd}\n");
        match &mut self.port {
            Port::Tcp(s) => s.get_mut().write_all(line.as_bytes()),
            Port::Usb(f, _) => f.write_all(line.as_bytes()),
            Port::Ws(w, ..) => ws::send(w, cmd),
        }
    }

    /// How long the WebSocket has brought nothing at all; none over USB.
    pub fn quiet(&self) -> Option<std::time::Duration> {
        match &self.port {
            Port::Ws(.., heard) => Some(heard.lock().expect("never poisoned").elapsed()),
            _ => None,
        }
    }

    pub fn is_usb(&self) -> bool {
        matches!(self.port, Port::Usb(..))
    }

    /// Over USB, the instrument's device in sysfs, which its stream's
    /// interface belongs to.
    fn usb_device(&self) -> Option<PathBuf> {
        let Port::Usb(_, node) = &self.port else { return None };
        fs::canonicalize(Path::new("/sys/class/usbmisc").join(node.file_name()?).join("device/..")).ok()
    }

    /// Sends a query and returns its answer without the newline.  When
    /// the instrument refuses it, which it does with an empty answer, or
    /// no answer comes, the error is the instrument's own reason.
    pub fn query(&mut self, cmd: &str) -> io::Result<String> {
        let a = self.response(cmd)?;
        Ok(String::from_utf8_lossy(&a).trim_end().to_string())
    }

    /// Sends a query whose answer is an IEEE 488.2 definite-length block,
    /// and returns the block's data.
    pub fn query_block(&mut self, cmd: &str) -> io::Result<Vec<u8>> {
        let a = self.response(cmd)?;
        let bad = || io::Error::new(io::ErrorKind::InvalidData, format!("{cmd} answered no block"));
        let (len, at) = block_len(&a).ok_or_else(bad)?;
        a.get(at..at + len).map(<[u8]>::to_vec).ok_or_else(bad)
    }

    /// The whole response to the query `cmd`, or the instrument's reason
    /// for refusing it.
    fn response(&mut self, cmd: &str) -> io::Result<Vec<u8>> {
        self.send(cmd)?;
        match self.answer() {
            Ok(a) if !a.trim_ascii().is_empty() => return Ok(a),
            Err(e) if !is_timeout(&e) => return Err(e),
            _ => {}
        }
        // The answers come in the order asked: an answer before the error
        // queue's is the query's own, late.  The error queue's own answer
        // is one asked again.
        let own = cmd.trim().eq_ignore_ascii_case("SYSTem:ERRor?");
        if !own {
            self.send("SYSTem:ERRor?")?;
        }
        let mut late: Option<Vec<u8>> = None;
        for _ in 0..LATEST {
            let a = match self.answer() {
                Err(e) if is_timeout(&e) => continue,
                a => a?,
            };
            if !own && !is_error_entry(&a) {
                late = Some(a);
                continue;
            }
            return match late.filter(|l| !l.trim_ascii().is_empty()) {
                Some(l) => Ok(l),
                None if own => Ok(a),
                None => Err(io::Error::new(io::ErrorKind::TimedOut, format!("{cmd} {}", String::from_utf8_lossy(&a).trim_end()))),
            };
        }
        let secs = LATEST * TIMEOUT.as_secs() as u32;
        Err(io::Error::new(io::ErrorKind::TimedOut, format!("{cmd} had no answer, nor SYSTem:ERRor?, in {secs} s")))
    }

    /// One response: a line, or a block and the newline after it.
    fn answer(&mut self) -> io::Result<Vec<u8>> {
        match &mut self.port {
            Port::Tcp(s) => {
                let mut a = Vec::new();
                if s.read_until(b'\n', &mut a)? == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                // A block's data may hold newlines: read on to its end.
                if let Some((len, at)) = block_len(&a) {
                    let mut rest = vec![0; (at + len + 1).saturating_sub(a.len())];
                    s.read_exact(&mut rest)?;
                    a.extend(rest);
                }
                Ok(a)
            }
            // The driver hands over at most a buffer's worth per read.
            Port::Usb(f, _) => {
                let mut a = Vec::new();
                let mut b = vec![0u8; 1 << 16];
                loop {
                    let n = f.read(&mut b)?;
                    a.extend_from_slice(&b[..n]);
                    let whole = block_len(&a).map_or(a.len(), |(len, at)| at + len);
                    if n < b.len() && a.len() >= whole {
                        return Ok(a);
                    }
                }
            }
            Port::Ws(_, answers, end, _) => answers.recv_timeout(TIMEOUT).map_err(|e| match e {
                RecvTimeoutError::Timeout => io::Error::from(io::ErrorKind::TimedOut),
                RecvTimeoutError::Disconnected => ws::ended(end),
            }),
        }
    }

    /// Waits up to `within` for the instrument to end the connection, as
    /// it does when `SYSTem:MODE` starts another program.  What it still
    /// sends is dropped.
    pub fn wait_closed(&mut self, within: Duration) -> io::Result<()> {
        let end = Instant::now() + within;
        let late = || io::Error::new(io::ErrorKind::TimedOut, format!("the instrument kept the connection {} s", within.as_secs()));
        match &mut self.port {
            Port::Tcp(s) => {
                let mut b = [0u8; 4096];
                loop {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(late());
                    }
                    s.get_mut().set_read_timeout(Some(left))?;
                    match s.read(&mut b) {
                        Ok(0) => return Ok(()),
                        Ok(_) => {}
                        Err(e) if is_timeout(&e) => return Err(late()),
                        Err(_) => return Ok(()),
                    }
                }
            }
            Port::Ws(_, answers, ..) => loop {
                match answers.recv_timeout(end.saturating_duration_since(Instant::now())) {
                    Ok(_) => {}
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                    Err(RecvTimeoutError::Timeout) => return Err(late()),
                }
            },
            Port::Usb(_, path) => {
                while path.exists() {
                    if Instant::now() >= end {
                        return Err(late());
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(())
            }
        }
    }

    /// FFT mode's menu, as the front panel's sidebar shows it.
    pub fn menu(&mut self) -> io::Result<Vec<menu::Page>> {
        menu::parse(&self.query_block("SYSTem:MENU?")?)
    }

    /// FFT mode's lines above and under the plot, as the panel last drew
    /// them.
    pub fn lines(&mut self) -> io::Result<Vec<menu::Item>> {
        menu::lines(&self.query_block("DISPlay:LINes?")?)
    }

    /// The settings the analyzer's units read beyond a pane's tokens.
    pub fn units(&mut self) -> io::Result<convert::Units> {
        let a = self.query(":ANALyzer:EU:SCALe?;:ANALyzer:EU:LABel?;:ANALyzer:EU:CONVersion?;:ANALyzer:UNIT:LOAD?;:ANALyzer:UNIT:DBREFerence?;:ANALyzer:INPut:REFerence?")?;
        let f: Vec<&str> = a.split(';').map(str::trim).collect();
        let num = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("the units' settings: {a}")));
        // A label of g, converted, counts g in m/s².
        let g = f.get(1).is_some_and(|l| l.trim_matches('"') == "g") && f.get(2).is_some_and(|c| *c != "OFF");
        Ok(convert::Units { eu_scale: num(0)? * if g { 9.806_65 } else { 1.0 }, load: num(3)?, db_ref: num(4)?, ref_b: f.get(5) == Some(&"B") })
    }

    /// Both demodulators' outputs, from one `SNAP?`.
    pub fn snap(&mut self) -> io::Result<[Reading; 2]> {
        let a = self.query("SNAP?")?;
        let bad = || io::Error::new(io::ErrorKind::InvalidData, format!("SNAP? answered {a:?}"));
        let v: Vec<f64> = a.split(',').map(|s| s.trim().parse()).collect::<Result<_, _>>().map_err(|_| bad())?;
        match v[..] {
            [x1, y1, r1, t1, x2, y2, r2, t2] => Ok([
                Reading { x: x1, y: y1, r: r1, theta: t1 },
                Reading { x: x2, y: y2, r: r2, theta: t2 },
            ]),
            _ => Err(bad()),
        }
    }
}

impl Drop for Sr835 {
    /// Ends the thread that reads a WebSocket.
    fn drop(&mut self) {
        if let Port::Ws(w, ..) = &self.port {
            let _ = w.lock().expect("never poisoned").shutdown(std::net::Shutdown::Both);
        }
    }
}

/// An SR835 on USB: its serial number, such as SR835-00012345, which its
/// mDNS name is too, and its /dev/usbtmcN node.
#[derive(Clone, Debug)]
pub struct UsbSr835 {
    pub serial: String,
    pub node: PathBuf,
}

/// The SR835s on USB, by serial number.  Other USBTMC instruments on the
/// same computer must never be sent an SR835's commands.
pub fn usb_devices() -> io::Result<Vec<UsbSr835>> {
    let mut found = Vec::new();
    // The class appears once the usbtmc driver binds its first device.
    let dir = match fs::read_dir("/sys/class/usbmisc") {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(found),
        d => d?,
    };
    for e in dir {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with("usbtmc") {
            continue;
        }
        let dev = e.path().join("device/..");
        let id = |f: &str| fs::read_to_string(dev.join(f)).map(|s| s.trim().to_string());
        if id("idVendor")? == VENDOR && id("idProduct")? == PRODUCT {
            found.push(UsbSr835 { serial: id("serial")?, node: PathBuf::from("/dev").join(name) });
        }
    }
    found.sort_by(|a, b| a.serial.cmp(&b.serial));
    Ok(found)
}

/// A definite-length block's data length and where its data start, once
/// `a` holds the block's header: `#`, a digit, and that many digits.
fn block_len(a: &[u8]) -> Option<(usize, usize)> {
    let digits = (*a.get(1)? as char).to_digit(10)? as usize;
    let len = std::str::from_utf8(a.get(2..2 + digits)?).ok()?.parse().ok()?;
    (a[0] == b'#' && digits > 0).then_some((len, 2 + digits))
}

/// Whether `a` is an answer of SYSTem:ERRor?: a number, a comma and a
/// quoted text.
fn is_error_entry(a: &[u8]) -> bool {
    let a = String::from_utf8_lossy(a);
    let Some((n, text)) = a.trim_end().split_once(',') else { return false };
    n.parse::<i32>().is_ok() && text.len() >= 2 && text.starts_with('"') && text.ends_with('"')
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)
}

unsafe extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}
