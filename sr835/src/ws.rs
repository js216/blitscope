// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// The WebSocket on port 9000, which carries SCPI as text messages and the
// data stream as binary ones.  A thread reads it and parts the two.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

pub(crate) const PORT: u16 = 9000;

/// The connection to write commands to, the responses, the stream's
/// bytes, and the reason the connection ended once it has.
pub(crate) type Parts = (TcpStream, Receiver<Vec<u8>>, Receiver<Vec<u8>>, Ended);

pub(crate) type Ended = Arc<Mutex<Option<(io::ErrorKind, String)>>>;

/// Why the connection ended, for whoever finds it gone.
pub(crate) fn ended(e: &Ended) -> io::Error {
    let (kind, why) = e.lock().expect("never poisoned").clone().unwrap_or((io::ErrorKind::ConnectionAborted, "the WebSocket closed".into()));
    io::Error::new(kind, why)
}

pub(crate) fn open(host: &str) -> io::Result<Parts> {
    let mut s = TcpStream::connect((host, PORT))?;
    s.set_nodelay(true)?;
    write!(
        s,
        "GET / HTTP/1.1\r\nHost: {host}:{PORT}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: c3I4MzUgYmxpdHNjb3BlIQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )?;
    let mut r = BufReader::new(s.try_clone()?);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if r.read_line(&mut head)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    if !head.starts_with("HTTP/1.1 101") {
        let first = head.lines().next().unwrap_or("");
        return Err(io::Error::other(format!("port {PORT} answered {first}")));
    }
    let (texts, answers) = mpsc::channel();
    let (bytes, data) = mpsc::channel();
    let pong = s.try_clone()?;
    let end = Ended::default();
    let why = end.clone();
    thread::spawn(move || {
        let e = read(r, pong, &texts, &bytes).expect_err("reading ends only with an error");
        *why.lock().expect("never poisoned") = Some((e.kind(), e.to_string()));
    });
    Ok((s, answers, data, end))
}

/// Reads messages until the connection ends, which dropping the `Sr835`
/// that owns it does.
fn read(mut r: BufReader<TcpStream>, mut w: TcpStream, answers: &Sender<Vec<u8>>, bytes: &Sender<Vec<u8>>) -> io::Result<()> {
    let mut message = Vec::new();
    loop {
        let mut h = [0u8; 2];
        r.read_exact(&mut h)?;
        let n = match h[1] & 0x7F {
            126 => {
                let mut l = [0u8; 2];
                r.read_exact(&mut l)?;
                u16::from_be_bytes(l) as usize
            }
            127 => {
                let mut l = [0u8; 8];
                r.read_exact(&mut l)?;
                u64::from_be_bytes(l) as usize
            }
            n => n as usize,
        };
        let mut payload = vec![0u8; n];
        r.read_exact(&mut payload)?;
        match h[0] & 0x0F {
            0 | 1 | 2 => {
                if h[0] & 0x0F != 0 {
                    message.clear();
                    message.push(h[0] & 0x0F);
                }
                message.extend(payload);
                if h[0] & 0x80 == 0 {
                    continue;
                }
                let (kind, body) = (message[0], &message[1..]);
                // A text message is a response, and so is a binary one that
                // starts with #; the stream's start with a block's magic
                // number.  A side nobody listens to any more misses nothing
                // it asked for.
                match kind == 1 || body.first() == Some(&b'#') {
                    true => _ = answers.send(body.to_vec()),
                    false => _ = bytes.send(body.to_vec()),
                }
            }
            8 => {
                let code = payload.get(..2).map_or(0, |c| u16::from_be_bytes([c[0], c[1]]));
                let why = String::from_utf8_lossy(payload.get(2..).unwrap_or(&[])).into_owned();
                // The instrument refuses a client with 1008, the stream
                // too fast for TCP, or 1013, all its connections in use.
                let kind = match code {
                    1008 => io::ErrorKind::PermissionDenied,
                    1013 => io::ErrorKind::ResourceBusy,
                    _ => io::ErrorKind::ConnectionAborted,
                };
                return Err(io::Error::new(kind, format!("the WebSocket closed ({code}) {why}")));
            }
            9 => w.write_all(&frame(0x8A, &payload))?,
            _ => {}
        }
    }
}

/// A client's frame: the payload masked with a zero key, as a client's
/// frames must be masked.
fn frame(head: u8, payload: &[u8]) -> Vec<u8> {
    let n = payload.len();
    let mut f = vec![head];
    match n {
        0..=125 => f.push(0x80 | n as u8),
        126..=0xFFFF => {
            f.push(0x80 | 126);
            f.extend((n as u16).to_be_bytes());
        }
        _ => {
            f.push(0x80 | 127);
            f.extend((n as u64).to_be_bytes());
        }
    }
    f.extend([0; 4]);
    f.extend(payload);
    f
}

/// One command as a text message.
pub(crate) fn send(w: &mut TcpStream, cmd: &str) -> io::Result<()> {
    w.write_all(&frame(0x81, cmd.as_bytes()))
}
