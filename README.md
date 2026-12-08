# Blitscope

Blitscope shows what an SR835 streams, live, on a Linux desktop: the
lock-in's two demodulators as numbers, time charts and X-Y plots, the
ADC's conversions as an oscilloscope, and FFT mode's spectra, waterfalls
and 3-D views with the instrument's markers, lines and menu. It talks to
the instrument over USB or Ethernet, and the buttons at the top choose
which.

It is an example of what a program on a computer can do with the SR835.
It uses no library but Rust's standard library, and it draws through the
X Window System protocol itself.

## Building and running

    cargo build --release
    ./target/release/blitscope [-name NAME] \
        [-stream BOTH|SPECTRA|ADC] [HOST | usb]

HOST is the instrument's name or address on the network, such as
sr835-00001234.local, and usb picks the SR835 on USB. Without either,
blitscope waits for a click on USB or Ethernet. With -stream it starts
that stream at once. Closing the window puts the instrument's stream
settings back as blitscope found them. The ADC's stream is too fast for
Ethernet and goes over USB only. -name sets the window's instance name
for the window manager.

On USB, the user needs to be allowed to open the instrument's USBTMC
device node, /dev/usbtmc*, and its USB device node under /dev/bus/usb.

## The driver

The sr835 crate holds everything that talks to the instrument, and it
does not depend on blitscope: SCPI over USBTMC, TCP or the WebSocket,
the data stream's records, the conversion of spectra into the units the
instrument shows, and the menu that SYSTem:MENU? describes. A program of
your own can use it alone; sr835/examples/numbers.rs prints the
demodulators' outputs in about fifty lines:

    cargo run --release --example numbers -p sr835 -- usb
    cargo run --release --example numbers -p sr835 -- sr835-00001234.local

## License

GPL-3.0-only; see LICENSE.
