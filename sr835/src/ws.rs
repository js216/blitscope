// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// The WebSocket on port 9000, which carries SCPI as text messages and the
// data stream as binary ones.  A thread reads it and parts the two; another
// pings it each second, and ends a connection that has gone silent.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const PORT: u16 = 9000;

/// How often the instrument is pinged.
const PING: Duration = Duration::from_secs(1);
/// How long a connection may bring nothing at all, not even an answer to a
/// ping, before it is taken for dead: the instrument lets a client go that
/// has taken nothing for as long.
const DEAD: Duration = Duration::from_secs(5);

/// The connection's writing side, which commands, pings and answers to
/// pings share, a frame at a time.
pub(crate) type Writer = Arc<Mutex<TcpStream>>;

/// When the connection last brought anything.
pub(crate) type Heard = Arc<Mutex<Instant>>;

/// The connection to write commands to, the responses, the stream's
/// bytes, the reason the connection ended once it has, and when it last
/// brought anything.
pub(crate) type Parts = (Writer, Receiver<Vec<u8>>, Receiver<Vec<u8>>, Ended, Heard);

pub(crate) type Ended = Arc<Mutex<Option<(io::ErrorKind, String)>>>;

/// Keeps the first reason the connection ended: the others follow from it.
fn end(e: &Ended, kind: io::ErrorKind, why: String) {
    e.lock().expect("never poisoned").get_or_insert((kind, why));
}

/// Why the connection ended, for whoever finds it gone.
pub(crate) fn ended(e: &Ended) -> io::Error {
    let (kind, why) = e.lock().expect("never poisoned").clone().unwrap_or((io::ErrorKind::ConnectionAborted, "the WebSocket closed".into()));
    io::Error::new(kind, why)
}

pub(crate) fn open(host: &str) -> io::Result<Parts> {
    let addr = (host, PORT).to_socket_addrs()?.next().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no address for {host}")))?;
    let mut s = TcpStream::connect_timeout(&addr, DEAD)?;
    s.set_nodelay(true)?;
    // A write that cannot go out, and the upgrade's answer, wait no longer
    // than a silent connection is allowed.
    s.set_write_timeout(Some(DEAD))?;
    s.set_read_timeout(Some(DEAD))?;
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
    s.set_read_timeout(None)?;
    let (texts, answers) = mpsc::channel();
    let (bytes, data) = mpsc::channel();
    let w = Writer::new(Mutex::new(s));
    let ended = Ended::default();
    let heard = Heard::new(Mutex::new(Instant::now()));
    let (pong, why, last) = (w.clone(), ended.clone(), heard.clone());
    thread::spawn(move || {
        let e = read(r, &pong, &last, &texts, &bytes).expect_err("reading ends only with an error");
        end(&why, e.kind(), e.to_string());
    });
    let (ping, why, last) = (w.clone(), ended.clone(), heard.clone());
    thread::spawn(move || watch(&ping, &last, &why));
    Ok((w, answers, data, ended, heard))
}

/// Pings the instrument each second until the connection ends, and ends
/// it when nothing at all has come for DEAD: a link that went down brings
/// no error until the instrument's next packet, which may never come.
fn watch(w: &Writer, heard: &Mutex<Instant>, ended: &Ended) {
    while ended.lock().expect("never poisoned").is_none() {
        thread::sleep(PING);
        let quiet = heard.lock().expect("never poisoned").elapsed();
        let sent = match quiet >= DEAD {
            true => Err(io::Error::new(io::ErrorKind::ConnectionAborted, format!("nothing came from the instrument for {} s, not even an answer to a ping", quiet.as_secs()))),
            false => w.lock().expect("never poisoned").write_all(&frame(0x89, &[])),
        };
        if let Err(e) = sent {
            end(ended, e.kind(), e.to_string());
            let _ = w.lock().expect("never poisoned").shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Reads messages until the connection ends, which dropping the `Sr835`
/// that owns it does, noting when each frame came.
fn read(mut r: BufReader<TcpStream>, w: &Writer, heard: &Mutex<Instant>, answers: &Sender<Vec<u8>>, bytes: &Sender<Vec<u8>>) -> io::Result<()> {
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
        *heard.lock().expect("never poisoned") = Instant::now();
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
            9 => w.lock().expect("never poisoned").write_all(&frame(0x8A, &payload))?,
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
pub(crate) fn send(w: &Writer, cmd: &str) -> io::Result<()> {
    w.lock().expect("never poisoned").write_all(&frame(0x81, cmd.as_bytes()))
}
