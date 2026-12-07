// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// The X Window System protocol, as little of it as one window, a mouse and
// a keyboard need.  The program draws each frame itself, at a fraction of
// the window's size, into memory it shares with the X server (MIT-SHM).
// The server enlarges it to the window's size on the graphics card
// (RENDER) and shows it at a vertical blank (Present), so frames come at
// the display's rate, evenly and whole, and the server copies only the
// small drawing to the card.

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;

pub enum Event {
    Expose,
    Resize,
    Click(i16, i16),
    /// The pointer moved to x, y with the left button held.
    Drag(i16, i16),
    /// The left button let go.
    Release,
    /// The middle button pressed at x, y.
    Middle(i16, i16),
    /// The wheel turned at x, y: away from the user or toward, and the
    /// keys held.
    Wheel(i16, i16, bool, Keys),
    Key(Key),
    Close,
    /// A frame reached the screen: the next one can be drawn.
    Shown,
}

/// Shift, Control and Alt, held or not.
pub struct Keys {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

pub enum Key {
    Char(char),
    Backspace,
    Enter,
    Escape,
    Delete,
    Left,
    Right,
    Home,
    End,
}

pub struct Display {
    s: UnixStream,
    out: Vec<u8>,
    ids: (u32, u32, u32),
    root: u32,
    win: u32,
    gc: u32,
    depth: u8,
    pub w: u16,
    pub h: u16,
    min_key: u8,
    per_key: usize,
    keysyms: Vec<u32>,
    wm_delete: u32,
    shm_op: u8,
    present_op: u8,
    render_op: u8,
    /// RENDER's picture format for the screen's 24-bit true colour.
    format: u32,
    bufs: [Option<Buf>; 3],
    back: usize,
    /// Frames given to the server that have not reached the screen.
    queued: u32,
    /// The refresh the newest frame is for, and the last one shown, once
    /// one has been: the display's counter of vertical blanks.
    target: u64,
    shown: Option<u64>,
    serial: u32,
}

/// A frame buffer: the drawing, in a shared memory segment that is also a
/// pixmap; a pixmap of its size on the card to copy it to, since the card
/// enlarges only what it holds; and the pixmap the window's size that it
/// enlarges it into and presents.  The two on the card have their pictures
/// for RENDER.
struct Buf {
    seg: u32,
    shm: u32,
    small: (u32, u32),
    big: (u32, u32),
    px: *mut u32,
    /// The window's size and how many times smaller the drawing is.
    size: (u16, u16, u16),
    /// The server no longer needs the buffer.
    idle: bool,
}

fn fail(why: String) -> io::Error {
    io::Error::other(why)
}

fn pad(v: &mut Vec<u8>) {
    while v.len() % 4 != 0 {
        v.push(0);
    }
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// The display number of $DISPLAY, which must be on this computer.
fn display_number() -> io::Result<String> {
    let d = env::var("DISPLAY").map_err(|_| fail("DISPLAY is not set".into()))?;
    let (host, rest) = d.rsplit_once(':').ok_or_else(|| fail(format!("bad DISPLAY {d}")))?;
    if !host.is_empty() && host != "unix" {
        return Err(fail(format!("DISPLAY {d} is not on this computer")));
    }
    Ok(rest.split('.').next().unwrap_or(rest).to_string())
}

/// The MIT-MAGIC-COOKIE-1 for display `num` from the X authority file, or
/// none if the file has none and the server lets anyone in.
fn cookie(num: &str) -> Vec<u8> {
    let path = env::var("XAUTHORITY").unwrap_or_else(|_| format!("{}/.Xauthority", env::var("HOME").unwrap_or_default()));
    let Ok(b) = fs::read(path) else { return Vec::new() };
    let mut i = 0;
    let field = |i: &mut usize| -> Option<&[u8]> {
        let n = u16::from_be_bytes([*b.get(*i)?, *b.get(*i + 1)?]) as usize;
        let f = b.get(*i + 2..*i + 2 + n)?;
        *i += 2 + n;
        Some(f)
    };
    while i + 2 <= b.len() {
        i += 2; // family
        let (Some(_addr), Some(n), Some(name), Some(data)) = (field(&mut i), field(&mut i), field(&mut i), field(&mut i)) else {
            break;
        };
        if n == num.as_bytes() && name == b"MIT-MAGIC-COOKIE-1" {
            return data.to_vec();
        }
    }
    Vec::new()
}

impl Display {
    pub fn open(title: &str, instance: &str, w: u16, h: u16) -> io::Result<Display> {
        let num = display_number()?;
        let mut s = UnixStream::connect(format!("/tmp/.X11-unix/X{num}"))?;
        let auth = cookie(&num);
        let name: &[u8] = if auth.is_empty() { b"" } else { b"MIT-MAGIC-COOKIE-1" };
        let mut v = vec![b'l', 0, 11, 0, 0, 0];
        v.extend((name.len() as u16).to_le_bytes());
        v.extend((auth.len() as u16).to_le_bytes());
        v.extend([0, 0]);
        v.extend(name);
        pad(&mut v);
        v.extend(&auth);
        pad(&mut v);
        s.write_all(&v)?;

        let mut head = [0u8; 8];
        s.read_exact(&mut head)?;
        let mut b = vec![0u8; 4 * u16_at(&head, 6) as usize];
        s.read_exact(&mut b)?;
        if head[0] != 1 {
            let why = String::from_utf8_lossy(&b[..(head[1] as usize).min(b.len())]).into_owned();
            return Err(fail(format!("the X server refused: {why}")));
        }
        // `b` starts at byte 8 of the setup reply.
        let vendor = u16_at(&b, 16) as usize;
        let formats = b[21] as usize;
        let screen = 32 + vendor.div_ceil(4) * 4 + 8 * formats;
        let depth = b[screen + 38];
        let at = 32 + vendor.div_ceil(4) * 4;
        let bpp = (0..formats).map(|i| &b[at + 8 * i..]).find(|f| f[0] == depth).map(|f| f[1]);
        if depth < 24 || bpp != Some(32) {
            return Err(fail(format!("the screen is {depth} bits deep; only 32-bit true colour is drawn")));
        }
        let mut d = Display {
            s,
            out: Vec::new(),
            ids: (u32_at(&b, 4), u32_at(&b, 8), 0),
            root: u32_at(&b, screen),
            win: 0,
            gc: 0,
            depth,
            w,
            h,
            min_key: b[26],
            per_key: 0,
            keysyms: Vec::new(),
            wm_delete: 0,
            shm_op: 0,
            present_op: 0,
            render_op: 0,
            format: 0,
            bufs: [None, None, None],
            back: 0,
            queued: 0,
            target: 0,
            shown: None,
            serial: 0,
        };
        let keys = b[27] - b[26] + 1;

        d.win = d.id();
        d.gc = d.id();
        let (win, root) = (d.win, d.root);
        // At 0, 0 with no border; background black; events: key and button
        // presses, button releases, motion with the left button held,
        // exposures, size changes.
        d.req(1, 0, &words(&[win, root, 0, (h as u32) << 16 | w as u32, 1 << 16, 0, 0x802, 0, 0x2_810D]), &[]);
        d.property(win, 39, 31, 8, title.as_bytes()); // WM_NAME, STRING
        let class = format!("{instance}\0{title}\0");
        d.property(win, 67, 31, 8, class.as_bytes()); // WM_CLASS, STRING
        d.req(55, 0, &words(&[d.gc, win, 0x1_0000, 0]), &[]); // no graphics exposures

        d.shm_op = d.extension("MIT-SHM")?;
        d.present_op = d.extension("Present")?;
        let op = d.present_op;
        d.req(op, 0, &words(&[1, 2]), &[]); // PresentQueryVersion 1.2
        d.reply()?;
        let eid = d.id();
        d.req(op, 3, &words(&[eid, win, 2 | 4]), &[]); // PresentSelectInput: complete, idle
        d.render_op = d.extension("RENDER")?;
        let op = d.render_op;
        d.req(op, 0, &words(&[0, 11]), &[]); // RenderQueryVersion 0.11
        d.reply()?;
        d.req(op, 1, &[], &[]); // RenderQueryPictFormats
        let r = d.reply()?;
        // Direct colour of the screen's depth: red at bit 16, green at 8,
        // blue at 0, no alpha.
        let want = [16, 0xFF, 8, 0xFF, 0, 0xFF, 0, 0];
        let f = r[32..].chunks(28).take(u32_at(&r, 8) as usize).find(|f| {
            f[4] == 1 && f[5] == depth && (0..8).all(|i| u16_at(f, 8 + 2 * i) == want[i])
        });
        d.format = u32_at(f.ok_or_else(|| fail("RENDER has no format for the screen".into()))?, 0);

        let protocols = d.atom("WM_PROTOCOLS")?;
        d.wm_delete = d.atom("WM_DELETE_WINDOW")?;
        d.property(win, protocols, 4, 32, &d.wm_delete.to_le_bytes()); // ATOM
        d.req(101, 0, &[d.min_key, keys, 0, 0], &[]);
        let r = d.reply()?;
        d.per_key = r[1] as usize;
        d.keysyms = r[32..].chunks(4).map(|c| u32_at(c, 0)).collect();

        d.req(8, 0, &win.to_le_bytes(), &[]); // MapWindow
        d.flush()?;
        Ok(d)
    }

    /// A second handle on the connection, for a thread to read messages
    /// from with `message`.
    pub fn reader(&self) -> io::Result<UnixStream> {
        self.s.try_clone()
    }

    fn id(&mut self) -> u32 {
        let (base, mask, n) = &mut self.ids;
        *n += 1;
        *base | (*n & *mask)
    }

    fn req(&mut self, op: u8, b1: u8, body: &[u8], tail: &[u8]) {
        let words = (4 + body.len() + tail.len()).div_ceil(4);
        self.out.extend([op, b1]);
        self.out.extend((words as u16).to_le_bytes());
        self.out.extend(body);
        self.out.extend(tail);
        pad(&mut self.out);
    }

    fn property(&mut self, win: u32, prop: u32, kind: u32, format: u8, data: &[u8]) {
        let n = data.len() as u32 / (format as u32 / 8);
        let mut body = words(&[win, prop, kind, format as u32, n]);
        body.extend(data);
        self.req(18, 0, &body, &[]);
    }

    fn atom(&mut self, name: &str) -> io::Result<u32> {
        let mut body = (name.len() as u32).to_le_bytes().to_vec();
        body.extend(name.as_bytes());
        self.req(16, 0, &body, &[]);
        Ok(u32_at(&self.reply()?, 8))
    }

    /// The major opcode of the extension `name`.
    fn extension(&mut self, name: &str) -> io::Result<u8> {
        let mut body = (name.len() as u32).to_le_bytes().to_vec();
        body.extend(name.as_bytes());
        self.req(98, 0, &body, &[]); // QueryExtension
        let r = self.reply()?;
        match r[8] {
            0 => Err(fail(format!("the X server lacks {name}"))),
            _ => Ok(r[9]),
        }
    }

    /// The answer to the last request, read before any event can come.
    fn reply(&mut self) -> io::Result<Vec<u8>> {
        self.flush()?;
        let mut r = vec![0u8; 32];
        self.s.read_exact(&mut r)?;
        if r[0] != 1 {
            return Err(fail(format!("X error {} before the window opened", r[1])));
        }
        let more = 4 * u32_at(&r, 4) as usize;
        r.resize(32 + more, 0);
        self.s.read_exact(&mut r[32..])?;
        Ok(r)
    }

    /// A frame can be drawn: the server holds fewer than two, so that the
    /// next refresh has one however long the server takes to copy the
    /// last, and a buffer is free.  Before the first is shown no refresh
    /// count is known to aim the second at.
    pub fn ready(&self) -> bool {
        let most = if self.shown.is_some() { 2 } else { 1 };
        self.queued < most && self.bufs.iter().any(|b| b.as_ref().is_none_or(|b| b.idle))
    }

    /// The next frame to draw, `z` times smaller than the window, and its
    /// width and height: 0xRRGGBB pixels, row after row.
    pub fn frame(&mut self, z: i32) -> io::Result<(&mut [u32], i32, i32)> {
        let i = self.bufs.iter().position(|b| b.as_ref().is_none_or(|b| b.idle)).expect("ready() was asked");
        let size = (self.w, self.h, z as u16);
        let (w, h) = (self.w.div_ceil(z as u16), self.h.div_ceil(z as u16));
        if self.bufs[i].as_ref().is_some_and(|b| b.size != size) {
            let old = self.bufs[i].take().expect("tested");
            let op = self.render_op;
            for (pix, pic) in [old.small, old.big] {
                self.req(op, 7, &pic.to_le_bytes(), &[]); // FreePicture
                self.req(54, 0, &pix.to_le_bytes(), &[]); // FreePixmap
            }
            self.req(54, 0, &old.shm.to_le_bytes(), &[]); // FreePixmap
            let op = self.shm_op;
            self.req(op, 2, &old.seg.to_le_bytes(), &[]); // ShmDetach
            unsafe { shmdt(old.px as *const u8) };
        }
        if self.bufs[i].is_none() {
            let n = w as usize * h as usize;
            let id = unsafe { shmget(0, n * 4, 0o1600) }; // IPC_PRIVATE, IPC_CREAT | 0600
            if id < 0 {
                return Err(io::Error::last_os_error());
            }
            let px = unsafe { shmat(id, std::ptr::null(), 0) } as *mut u32;
            let (seg, op) = (self.id(), self.shm_op);
            self.req(op, 1, &words(&[seg, id as u32, 0]), &[]); // ShmAttach, writable, as a pixmap needs
            self.flush()?;
            // Linux keeps a segment marked for removal while either side has
            // it attached, so it goes when the program does, however it ends.
            unsafe { shmctl(id, 0, std::ptr::null_mut()) }; // IPC_RMID
            if px as isize == -1 {
                return Err(io::Error::last_os_error());
            }
            let shm = self.id();
            let mut body = words(&[shm, self.win, (h as u32) << 16 | w as u32]);
            body.extend([self.depth, 0, 0, 0]);
            body.extend(words(&[seg, 0]));
            self.req(op, 5, &body, &[]); // ShmCreatePixmap
            let (small, big, win) = ((self.id(), self.id()), (self.id(), self.id()), self.win);
            for (pix, w, h) in [(small.0, w, h), (big.0, self.w, self.h)] {
                self.req(53, self.depth, &words(&[pix, win, (h as u32) << 16 | w as u32]), &[]); // CreatePixmap
            }
            let (op, format) = (self.render_op, self.format);
            for (pix, pic) in [small, big] {
                self.req(op, 4, &words(&[pic, pix, format, 0]), &[]); // CreatePicture
            }
            // The window's pixel x, y shows the drawing's x / z, y / z.
            let k = 0x1_0000 / z as u32;
            self.req(op, 28, &words(&[small.1, k, 0, 0, 0, k, 0, 0, 0, 0x1_0000]), &[]); // SetPictureTransform
            let mut body = words(&[small.1]);
            body.extend([7, 0, 0, 0]);
            body.extend(b"nearest");
            self.req(op, 30, &body, &[]); // SetPictureFilter
            self.bufs[i] = Some(Buf { seg, shm, small, big, px, size, idle: true });
        }
        self.back = i;
        let px = self.bufs[i].as_ref().expect("made").px;
        Ok((unsafe { std::slice::from_raw_parts_mut(px, w as usize * h as usize) }, w as i32, h as i32))
    }

    /// Has the server enlarge the frame drawn and show it at the refresh
    /// after the last frame's.
    pub fn show(&mut self) -> io::Result<()> {
        let b = self.bufs[self.back].as_mut().expect("a frame was drawn");
        b.idle = false;
        let (shm, small, big) = (b.shm, b.small, b.big);
        let (w, h) = (self.w.div_ceil(b.size.2) as u32, self.h.div_ceil(b.size.2) as u32);
        let gc = self.gc;
        self.req(62, 0, &words(&[shm, small.0, gc, 0, 0, h << 16 | w]), &[]); // CopyArea
        let (w, h) = (self.w as u32, self.h as u32);
        let op = self.render_op;
        self.req(op, 8, &words(&[1, small.1, 0, big.1, 0, 0, 0, h << 16 | w]), &[]); // Composite, Src
        self.serial += 1;
        self.target = match self.shown {
            Some(m) => (self.target + 1).max(m + 1),
            None => 0,
        };
        let (lo, hi) = (self.target as u32, (self.target >> 32) as u32);
        // Window, pixmap, serial; no valid or update region, no offset,
        // any CRTC, no fences, no options; the target refresh, 0 at first
        // for the next one; no divisor or remainder.
        let body = words(&[self.win, big.0, self.serial, 0, 0, 0, 0, 0, 0, 0, 0, lo, hi, 0, 0, 0, 0]);
        let op = self.present_op;
        self.req(op, 1, &body, &[]); // PresentPixmap
        self.queued += 1;
        self.flush()
    }

    fn flush(&mut self) -> io::Result<()> {
        self.s.write_all(&self.out)?;
        self.out.clear();
        Ok(())
    }

    /// What one message from the server means to the program.
    pub fn event(&mut self, e: &[u8]) -> io::Result<Option<Event>> {
        Ok(match e[0] & 0x7F {
            0 => return Err(fail(format!("X error {} in request {}", e[1], e[10]))),
            2 => self.key(e[1], u16_at(e, 28)).map(Event::Key),
            4 => {
                let (x, y, state) = (u16_at(e, 24) as i16, u16_at(e, 26) as i16, u16_at(e, 28));
                // Shift, Control, and Mod1, which is Alt.
                let keys = Keys { shift: state & 1 != 0, ctrl: state & 4 != 0, alt: state & 8 != 0 };
                match e[1] {
                    1 => Some(Event::Click(x, y)),
                    2 => Some(Event::Middle(x, y)),
                    4 | 5 => Some(Event::Wheel(x, y, e[1] == 4, keys)),
                    _ => None,
                }
            }
            5 if e[1] == 1 => Some(Event::Release),
            6 => Some(Event::Drag(u16_at(e, 24) as i16, u16_at(e, 26) as i16)),
            12 if u16_at(e, 16) == 0 => Some(Event::Expose),
            22 => {
                let (w, h) = (u16_at(e, 20), u16_at(e, 22));
                if (w, h) == (self.w, self.h) {
                    return Ok(None);
                }
                (self.w, self.h) = (w, h);
                Some(Event::Resize)
            }
            33 if u32_at(e, 12) == self.wm_delete => Some(Event::Close),
            35 if e[1] == self.present_op => match u16_at(e, 8) {
                1 => {
                    self.queued -= 1;
                    self.shown = Some(u32_at(e, 32) as u64 | (u32_at(e, 36) as u64) << 32);
                    Some(Event::Shown)
                }
                2 => {
                    let pix = u32_at(e, 24);
                    self.bufs.iter_mut().flatten().filter(|b| b.big.0 == pix).for_each(|b| b.idle = true);
                    None
                }
                _ => None,
            },
            _ => None,
        })
    }

    fn key(&self, code: u8, state: u16) -> Option<Key> {
        let at = (code - self.min_key) as usize * self.per_key;
        let shifted = self.keysyms.get(at + 1).filter(|&&k| k != 0);
        let sym = match state & 1 {
            1 => shifted.or(self.keysyms.get(at)),
            _ => self.keysyms.get(at),
        };
        match *sym? {
            k @ 0x20..=0x7E => Some(Key::Char(k as u8 as char)),
            0xFF08 => Some(Key::Backspace),
            0xFF0D | 0xFF8D => Some(Key::Enter),
            0xFF1B => Some(Key::Escape),
            0xFFFF | 0xFF9F => Some(Key::Delete),
            0xFF51 | 0xFF96 => Some(Key::Left),
            0xFF53 | 0xFF98 => Some(Key::Right),
            0xFF50 | 0xFF95 => Some(Key::Home),
            0xFF57 | 0xFF9C => Some(Key::End),
            _ => None,
        }
    }
}

unsafe extern "C" {
    fn shmget(key: i32, size: usize, flags: i32) -> i32;
    fn shmat(id: i32, addr: *const u8, flags: i32) -> *mut u8;
    fn shmdt(addr: *const u8) -> i32;
    fn shmctl(id: i32, cmd: i32, buf: *mut u8) -> i32;
}

/// The server's next message: 32 bytes, or for an extension's generic
/// event as many more as it says.
pub fn message(s: &mut UnixStream) -> io::Result<Vec<u8>> {
    let mut e = vec![0u8; 32];
    s.read_exact(&mut e)?;
    if e[0] & 0x7F == 35 {
        let more = 4 * u32_at(&e, 4) as usize;
        e.resize(32 + more, 0);
        s.read_exact(&mut e[32..])?;
    }
    Ok(e)
}

fn words(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}
