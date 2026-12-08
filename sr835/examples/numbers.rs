// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// Prints both demodulators' outputs ten times a second, from the stream of
// an SR835 in lock-in mode: `numbers usb` for the first SR835 on USB,
// `numbers HOST` over Ethernet.

use sr835::Sr835;
use sr835::stream::{Data, Stream};
use std::io;
use std::time::{Duration, Instant};

fn main() -> io::Result<()> {
    let Some(at) = std::env::args().nth(1) else {
        eprintln!("usage: numbers usb | numbers HOST");
        std::process::exit(2);
    };
    let (mut dev, mut stream) = match at.as_str() {
        "usb" => {
            let first = sr835::usb_devices()?.into_iter().next().ok_or_else(|| io::Error::other("no SR835 on USB"))?;
            let mut dev = Sr835::usb(&first.serial)?;
            dev.send("STReam:SOURce BOTH;:STReam:ENABle ON")?;
            let stream = Stream::usb(&mut dev)?;
            (dev, stream)
        }
        host => {
            let (mut dev, stream) = Sr835::websocket(host)?;
            dev.send("STReam:SOURce BOTH;:STReam:ENABle ON")?;
            (dev, stream)
        }
    };
    println!("{}", dev.query("*IDN?")?);
    let mut last = [[f32::NAN; 2]; 2];
    let mut shown = Instant::now();
    loop {
        for d in stream.read()? {
            if let Data::Chunk(k) = d {
                if let Some(&r) = k.records.last() {
                    last[usize::from(k.demod) - 1] = r;
                }
            }
        }
        if shown.elapsed() >= Duration::from_millis(100) {
            shown = Instant::now();
            let [[x1, y1], [x2, y2]] = last;
            println!("X1 {x1:+.6e}  Y1 {y1:+.6e}  X2 {x2:+.6e}  Y2 {y2:+.6e} V");
        }
    }
}
