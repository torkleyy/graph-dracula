//! Live data: where lines of text arrive from, and the threads that wait for them.

use crate::{live, live::Lines, source::now, theme::Theme};
use eframe::egui::{self, RichText, Ui};
use std::{
    collections::VecDeque,
    fmt,
    io::{ErrorKind, Read},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    thread,
    time::Duration,
};
use web_time::Instant;

pub const BAUD: u32 = 115_200;
/// How often the plots take in new rows, unless that takes long.
const PACE: Duration = Duration::from_millis(33);
/// The longest wait for data before looking whether to stop.
const PATIENCE: Duration = Duration::from_millis(300);
/// The pause before trying to connect again.
const PAUSE: Duration = Duration::from_secs(1);
/// What is taken in at once, so that the window stays responsive.
const PORTION: usize = 8 << 20;
/// Something longer without a line break is no line.
const LONGEST: usize = 1 << 20;

// ---------------------------------------------------------------- addresses

#[derive(Clone, PartialEq, Debug)]
pub enum Address {
    /// `tcp://host:port`
    Connect(String),
    /// `tcp://:port`, for devices that connect to this computer.
    Listen(u16),
    /// `udp://:port`
    Udp(u16),
    /// `serial:///dev/ttyUSB0?baud=9600` or `serial://COM3`
    Serial(String, u32),
    /// `-`
    Input,
}

impl Address {
    /// None if the text is something else than the address of a stream.
    pub fn parse(text: &str) -> Option<Result<Self, String>> {
        if text == "-" {
            return Some(Ok(Self::Input));
        }
        let (scheme, rest) = text.split_once(':')?;
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        let port = |s: &str| s.parse::<u16>().ok().filter(|p| *p > 0);
        let found = match scheme {
            "tcp" => match rest.rsplit_once(':').and_then(|(host, p)| Some((host, port(p)?))) {
                Some(("", p)) => Ok(Self::Listen(p)),
                Some(_) => Ok(Self::Connect(rest.to_owned())),
                None => Err("needs a port, as in tcp://localhost:9000, or tcp://:9000 to wait for connections"),
            },
            "udp" => {
                rest.strip_prefix(':').and_then(port).map(Self::Udp).ok_or("needs a port alone, as in udp://:9000")
            }
            "serial" => {
                let (name, options) = rest.split_once('?').unwrap_or((rest, ""));
                let baud = if options.is_empty() { Some(BAUD) } else { options.strip_prefix("baud=").and_then(baud) };
                match baud {
                    Some(baud) if !name.is_empty() => Ok(Self::Serial(name.to_owned(), baud)),
                    _ => Err("needs a port and maybe a rate, as in serial:///dev/ttyUSB0?baud=9600 or serial://COM3"),
                }
            }
            _ => return None,
        };
        Some(found.map_err(|e| format!("“{text}” {e}")))
    }

    /// The name of the tab.
    pub fn title(&self) -> String {
        match self {
            Self::Connect(to) => format!("TCP {to}"),
            Self::Listen(port) => format!("TCP port {port}"),
            Self::Udp(port) => format!("UDP port {port}"),
            Self::Serial(name, _) => short(name).to_owned(),
            Self::Input => "Standard input".into(),
        }
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Connect(to) => write!(f, "tcp://{to}"),
            Self::Listen(port) => write!(f, "tcp://:{port}"),
            Self::Udp(port) => write!(f, "udp://:{port}"),
            Self::Serial(name, baud) => write!(f, "serial://{name}?baud={baud}"),
            Self::Input => write!(f, "-"),
        }
    }
}

pub fn baud(text: &str) -> Option<u32> {
    text.trim().parse().ok().filter(|b| (50..=20_000_000).contains(b))
}

/// The name of a serial port without its folder.
pub fn short(port: &str) -> &str {
    let name = port.rsplit('/').next().unwrap_or(port);
    name.strip_prefix("cu.").unwrap_or(name)
}

/// The serial ports of this computer and what is connected to them, first those that more likely are of use.
#[cfg(not(target_arch = "wasm32"))]
pub fn ports() -> Vec<(String, String)> {
    use serialport::SerialPortType::UsbPort;
    let mut all = serialport::available_ports().unwrap_or_default();
    // On macOS, each port has a second name that waits for a modem to answer, and some belong to the system.
    const OWN: [&str; 3] = ["Bluetooth-Incoming-Port", "debug-console", "wlan-debug"];
    let useful = |name: &str| !name.starts_with("/dev/tty.") && !OWN.contains(&short(name));
    all.retain(|p| !cfg!(target_os = "macos") || useful(&p.port_name));
    all.sort_by_key(|p| (!matches!(p.port_type, UsbPort(_)), p.port_name.clone()));
    let what = |p: &serialport::SerialPortInfo| match &p.port_type {
        UsbPort(usb) => usb.product.clone().unwrap_or_else(|| "USB".into()),
        _ => String::new(),
    };
    all.iter().map(|p| (p.port_name.clone(), what(p))).collect()
}

#[cfg(target_arch = "wasm32")]
pub fn ports() -> Vec<(String, String)> {
    Vec::new()
}

/// The address of this computer in its network. This sends nothing, it only asks which way a packet would take.
pub fn own_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    Some(socket.local_addr().ok()?.ip()).filter(|ip| !ip.is_unspecified())
}

// ---------------------------------------------------------------- receiving

#[derive(Clone, PartialEq, Debug)]
pub enum State {
    /// Nothing can arrive yet, and why.
    Waiting(String),
    Open(String),
    Ended(String),
}

/// What the window and the threads that receive have in common.
struct Link {
    ctx: egui::Context,
    /// Whole lines, and when they arrived.
    queue: Mutex<VecDeque<(i64, Vec<u8>)>>,
    state: Mutex<State>,
    bytes: AtomicU64,
    stop: AtomicBool,
    /// The window knows that there is something in the queue.
    told: AtomicBool,
}

impl Link {
    fn stopped(&self) -> bool {
        self.stop.load(Relaxed)
    }

    fn set(&self, state: State) {
        let mut now = self.state.lock().unwrap();
        // The last word is with the one who stops it.
        if *now != state && !self.stopped() {
            *now = state;
            self.ctx.request_repaint();
        }
    }

    fn deliver(&self, lines: Vec<u8>) {
        if lines.is_empty() || self.stopped() {
            return;
        }
        let mut queue = self.queue.lock().unwrap();
        queue.push_back((now(), lines));
        // This changes along with the queue, or a wake-up could get lost.
        let told = self.told.swap(true, Relaxed);
        drop(queue);
        if !told {
            self.ctx.request_repaint();
        }
    }

    /// Passes on all lines until the end. Returns why it ended.
    fn pump(&self, mut from: impl Read, mut lines: Cutter) -> String {
        let mut buffer = vec![0; 1 << 16];
        while !self.stopped() {
            match from.read(&mut buffer) {
                Ok(0) => {
                    self.deliver(lines.end());
                    return "The connection was closed".into();
                }
                Ok(n) => {
                    self.bytes.fetch_add(n as u64, Relaxed);
                    self.deliver(lines.feed(&buffer[..n]));
                }
                // With TCP, this also is how the system says that the other side is gone. Windows has another way.
                Err(e) if is_pause(&e) && (lines.serial || cfg!(windows) || e.kind() != ErrorKind::TimedOut) => {}
                Err(e) => return explain(&e),
            }
        }
        String::new()
    }

    fn connect(&self, to: &str) -> String {
        self.set(State::Waiting(format!("Connecting to {to}")));
        let mut why = format!("There is no {to}, or no network");
        for address in to.to_socket_addrs().into_iter().flatten() {
            match TcpStream::connect_timeout(&address, Duration::from_secs(5)) {
                Ok(s) => {
                    watch_over(&s);
                    self.set(State::Open(format!("Connected to {to}")));
                    return self.pump(s, Cutter::default());
                }
                Err(e) => why = explain(&e),
            }
        }
        why
    }

    fn listen(self: &Arc<Self>, port: u16) -> String {
        let sockets = match everywhere(port, TcpListener::bind) {
            Ok(sockets) => sockets,
            Err(e) => return explain(&e),
        };
        sockets.iter().for_each(|s| _ = s.set_nonblocking(true));
        let count = Arc::new(AtomicUsize::new(0));
        while !self.stopped() {
            self.set(match count.load(Relaxed) {
                0 => State::Waiting(format!("Waiting for a connection to port {port}")),
                1 => State::Open(format!("Connected on port {port}")),
                n => State::Open(format!("{n} connections on port {port}")),
            });
            for (client, _) in sockets.iter().filter_map(|s| s.accept().ok()) {
                let _ = client.set_nonblocking(false);
                watch_over(&client);
                let (link, count) = (self.clone(), count.clone());
                count.fetch_add(1, Relaxed);
                thread::spawn(move || {
                    link.pump(client, Cutter::default());
                    count.fetch_sub(1, Relaxed);
                });
            }
            thread::sleep(Duration::from_millis(50));
        }
        String::new()
    }

    fn datagrams(self: &Arc<Self>, port: u16) -> String {
        let sockets = match everywhere(port, UdpSocket::bind) {
            Ok(sockets) => sockets,
            Err(e) => return explain(&e),
        };
        self.set(State::Open(format!("Listening on port {port}")));
        thread::scope(|scope| {
            for socket in &sockets {
                scope.spawn(move || {
                    let _ = socket.set_read_timeout(Some(PATIENCE));
                    let mut buffer = vec![0; 1 << 16];
                    while !self.stopped() {
                        match socket.recv(&mut buffer) {
                            Ok(n) => {
                                self.bytes.fetch_add(n as u64, Relaxed);
                                // Every datagram stands for itself, with or without a line break.
                                let mut lines = Cutter::default();
                                let mut whole = lines.feed(&buffer[..n]);
                                whole.extend(lines.end());
                                self.deliver(whole);
                            }
                            Err(e) if is_pause(&e) => {}
                            // Windows reports here that an answer did not arrive, which there is none of.
                            Err(_) => thread::sleep(Duration::from_millis(10)),
                        }
                    }
                });
            }
        });
        String::new()
    }

    #[cfg(target_arch = "wasm32")]
    fn serial(&self, _: &str, _: u32) -> String {
        String::new()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn serial(&self, name: &str, baud: u32) -> String {
        // Some boards only send while this line says that someone listens.
        let open = |baud| serialport::new(name, baud).timeout(PATIENCE).dtr_on_open(true).open();
        // On macOS, a port that only exists in software refuses any speed.
        let port = match open(baud) {
            Err(e) if cfg!(target_os = "macos") && e.to_string().contains("typewriter") => open(0),
            port => port,
        };
        match port {
            Ok(port) => {
                self.set(State::Open(format!("Connected to {} at {baud} baud", short(name))));
                let why = self.pump(port, Cutter { serial: true, cut: true, ..Default::default() });
                if why.is_empty() { why } else { format!("{} is gone", short(name)) }
            }
            Err(e) if matches!(e.kind(), serialport::ErrorKind::Io(ErrorKind::NotFound)) => {
                format!("There is no port {}", short(name))
            }
            Err(e) => format!("{}: {}", short(name), without_number(&e.to_string())),
        }
    }

    fn run(self: Arc<Self>, address: Address) {
        while !self.stopped() {
            let why = match &address {
                Address::Connect(to) => self.connect(to),
                Address::Listen(port) => self.listen(*port),
                Address::Udp(port) => self.datagrams(*port),
                Address::Serial(name, baud) => self.serial(name, *baud),
                Address::Input => {
                    self.set(State::Open("Reading the standard input".into()));
                    self.pump(std::io::stdin().lock(), Cutter::default());
                    return self.set(State::Ended("The input has ended".into()));
                }
            };
            self.set(State::Waiting(format!("{why}. Trying again …")));
            let since = Instant::now();
            while !self.stopped() && since.elapsed() < PAUSE {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// Makes a connection end when the other side is gone without a word, as after a power cut.
fn watch_over(socket: &TcpStream) {
    let _ = socket.set_read_timeout(Some(PATIENCE));
    #[cfg(not(target_arch = "wasm32"))]
    {
        let often = socket2::TcpKeepalive::new().with_time(PATIENCE * 30).with_interval(PATIENCE * 10);
        let _ = socket2::SockRef::from(socket).set_tcp_keepalive(&often);
    }
}

/// Opens a port for all networks. Where a socket for IPv6 also takes IPv4, the second one may fail.
fn everywhere<T>(port: u16, bind: impl Fn((IpAddr, u16)) -> std::io::Result<T>) -> std::io::Result<Vec<T>> {
    let both = [IpAddr::V6(Ipv6Addr::UNSPECIFIED), IpAddr::V4(Ipv4Addr::UNSPECIFIED)].map(|ip| bind((ip, port)));
    let (mut open, mut failed) = (Vec::new(), None);
    for socket in both {
        match socket {
            Ok(s) => open.push(s),
            Err(e) => failed = Some(e),
        }
    }
    if open.is_empty() { Err(failed.unwrap()) } else { Ok(open) }
}

/// Nothing arrived for a while.
fn is_pause(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

fn explain(e: &std::io::Error) -> String {
    match e.kind() {
        ErrorKind::AddrInUse => "Another program uses this port".into(),
        ErrorKind::PermissionDenied => "The system does not allow to use this port".into(),
        ErrorKind::ConnectionRefused => "Nothing answers at this address".into(),
        ErrorKind::TimedOut => "There was no answer".into(),
        _ => without_number(&e.to_string()),
    }
}

fn without_number(error: &str) -> String {
    error.split(" (os error").next().unwrap_or(error).trim_end_matches('.').to_owned()
}

/// Cuts what arrives into whole lines.
#[derive(Default)]
struct Cutter {
    rest: Vec<u8>,
    serial: bool,
    /// The first line may lack its beginning.
    cut: bool,
}

impl Cutter {
    fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let plain = bytes.iter().filter(|b| **b != 0).map(|b| if *b == b'\r' { b'\n' } else { *b });
        self.rest.extend(plain);
        let end = self.rest.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let mut whole: Vec<u8> = self.rest.drain(..end).collect();
        if self.rest.len() > LONGEST {
            self.rest.clear();
        }
        if self.cut && !whole.is_empty() {
            self.cut = false;
            // `3.5` may have been `23.5`. A header is sent after a restart, so that one is complete.
            let first = whole.iter().position(|b| *b == b'\n').unwrap_or(0);
            if live::is_data(&whole[..first]) {
                whole.drain(..=first);
            }
        }
        whole
    }

    /// The last line, if it has no line break.
    fn end(&mut self) -> Vec<u8> {
        let mut last = std::mem::take(&mut self.rest);
        if self.serial {
            // The plug was pulled in the middle of a number.
            last.clear();
        }
        if !last.is_empty() {
            last.push(b'\n');
        }
        last
    }
}

// ---------------------------------------------------------------- streams

pub struct Stream {
    pub address: Address,
    pub name: String,
    pub lines: Lines,
    link: Arc<Link>,
    /// When to take in rows again.
    due: Instant,
    /// The document lacks rows that were taken in.
    pub behind: bool,
}

impl Stream {
    pub fn open(address: Address, name: String, ctx: &egui::Context) -> Self {
        let link = Self::begin(&address, ctx);
        Self { address, name, lines: Lines::default(), link, due: Instant::now(), behind: false }
    }

    fn begin(address: &Address, ctx: &egui::Context) -> Arc<Link> {
        let link = Arc::new(Link {
            ctx: ctx.clone(),
            queue: Mutex::default(),
            state: Mutex::new(State::Waiting("Connecting".into())),
            bytes: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            told: AtomicBool::new(false),
        });
        let (shared, address) = (link.clone(), address.clone());
        thread::spawn(move || shared.run(address));
        link
    }

    pub fn state(&self) -> State {
        self.link.state.lock().unwrap().clone()
    }

    pub fn stop(&mut self) {
        self.link.stop.store(true, Relaxed);
        *self.link.state.lock().unwrap() = State::Ended("Stopped".into());
    }

    /// Receives again after `stop`. The new rows follow those from before.
    pub fn go_on(&mut self, ctx: &egui::Context) {
        self.take(usize::MAX);
        self.link = Self::begin(&self.address, ctx);
    }

    fn take(&mut self, most: usize) -> bool {
        let (mut some, mut size) = (Vec::new(), 0);
        let mut queue = self.link.queue.lock().unwrap();
        while size < most
            && let Some(lines) = queue.pop_front()
        {
            size += lines.1.len();
            some.push(lines);
        }
        let more = !queue.is_empty();
        self.link.told.store(more, Relaxed);
        drop(queue);
        some.iter().for_each(|(at, lines)| self.lines.push(*at, lines));
        if more {
            self.link.ctx.request_repaint();
        }
        !some.is_empty()
    }

    /// Takes in what has arrived. Returns whether there may be rows for the document, and it is time to show them.
    pub fn receive(&mut self) -> bool {
        if self.link.queue.lock().unwrap().is_empty() && !self.behind {
            return false;
        }
        let early = self.due.saturating_duration_since(Instant::now());
        if early > Duration::ZERO {
            self.link.ctx.request_repaint_after(early);
            return false;
        }
        self.take(PORTION) | std::mem::take(&mut self.behind)
    }

    /// To be called after `receive` with the time that it took to show the rows. Most of the time is for other things.
    pub fn shown(&mut self, took: Duration, active: bool) {
        self.due = Instant::now() + (took * 3).max(if active { PACE } else { PACE * 15 });
    }

    /// The page while there are no rows yet.
    pub fn show_waiting(&self, ui: &mut Ui, theme: &Theme) {
        let (text, color) = match self.state() {
            State::Waiting(text) => (text, theme.warning()),
            State::Open(text) => (format!("{text}, but no rows yet"), theme.text),
            State::Ended(text) => (text, theme.text),
        };
        let bytes = self.link.bytes.load(Relaxed);
        let (odd, last) = &self.lines.odd;
        let hint = match &self.address {
            Address::Serial(..) if *odd > 2 => format!("What arrives has no values. Is the baud rate right?  {last}"),
            _ if *odd > 2 => format!("What arrives has no values: {last}"),
            _ if bytes > 0 => format!("{bytes} bytes have arrived, but no line with values"),
            Address::Listen(port) | Address::Udp(port) => {
                let ip = own_address().map_or("this computer".into(), |ip| ip.to_string());
                format!("Devices in your network reach it at {ip}, port {port}")
            }
            _ => String::new(),
        };
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.34);
            ui.label(RichText::new(&self.name).font(crate::theme::semibold(20.0)).color(theme.text));
            ui.add_space(4.0);
            ui.colored_label(color, text);
            ui.colored_label(theme.subtext, hint);
            ui.add_space(12.0);
            ui.label(RichText::new(FORMS).size(12.0).color(theme.overlay));
        });
        // The numbers above change without rows.
        ui.ctx().request_repaint_after(Duration::from_millis(500));
    }
}

/// What the lines may look like.
pub const FORMS: &str = "Each line is a row, such as  21.5,40  or  temp:21.5,hum:40  or  {\"temp\": 21.5}";

impl Drop for Stream {
    fn drop(&mut self) {
        self.link.stop.store(true, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn addresses() {
        let parse = |s: &str| Address::parse(s).map(|a| a.unwrap());
        assert_eq!(parse("tcp://localhost:9000"), Some(Address::Connect("localhost:9000".into())));
        assert_eq!(parse("tcp://[::1]:9000"), Some(Address::Connect("[::1]:9000".into())));
        assert_eq!((parse("tcp://:9000"), parse("udp://:9")), (Some(Address::Listen(9000)), Some(Address::Udp(9))));
        assert_eq!(parse("serial://COM3"), Some(Address::Serial("COM3".into(), BAUD)));
        let usb = Address::Serial("/dev/cu.usbmodem1".into(), 9600);
        assert_eq!(
            (parse("serial:///dev/cu.usbmodem1?baud=9600"), usb.title()),
            (Some(usb.clone()), "usbmodem1".into())
        );
        for a in ["tcp://a.b:1", "tcp://:1", "udp://:1", "serial:///dev/ttyS0?baud=300", "-"] {
            assert_eq!(parse(a).unwrap().to_string(), a);
        }
        for wrong in ["tcp://localhost", "tcp://a:0", "udp://a:1", "udp://:x", "serial://", "serial://COM3?baud=x"] {
            assert!(Address::parse(wrong).unwrap().is_err(), "{wrong}");
        }
        for other in ["a.csv", "C:\\a.csv", "https://a.b:80", "/dev/ttyUSB0"] {
            assert_eq!(Address::parse(other), None, "{other}");
        }
    }

    #[test]
    fn lines_are_put_together() {
        assert!(Cutter { rest: b"21.5,4".to_vec(), serial: true, cut: false }.end().is_empty());
        let mut c = Cutter { cut: true, ..Default::default() };
        let mut fed = |s: &str| String::from_utf8(c.feed(s.as_bytes())).unwrap();
        assert_eq!([fed("3.5"), fed(",4\r"), fed("\n21."), fed("5,4\n2")], ["", "", "\n", "21.5,4\n"]);
        assert_eq!(String::from_utf8(c.end()).unwrap(), "2\n");
        let mut c = Cutter { cut: true, ..Default::default() };
        assert_eq!(c.feed(b"time,temp\n1,2\n"), b"time,temp\n1,2\n");
        c.feed(&vec![b'x'; LONGEST + 1]);
        assert_eq!(c.feed(b"1\n"), b"1\n");
    }

    /// Waits until as many rows are there.
    fn rows(s: &mut Stream, want: usize) -> usize {
        let start = Instant::now();
        loop {
            s.receive();
            let rows = s.lines.table().map_or(0, |t| t.rows);
            if rows >= want || start.elapsed().as_secs() > 10 {
                return rows;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    /// Whenever something waits, the window has been told to come and get it.
    #[test]
    fn no_wake_up_gets_lost() {
        let mut s = Stream::open(Address::Udp(free_port()), String::new(), &egui::Context::default());
        s.stop();
        let link = Arc::new(Link {
            ctx: egui::Context::default(),
            queue: Mutex::default(),
            state: Mutex::new(State::Open(String::new())),
            bytes: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            told: AtomicBool::new(false),
        });
        s.link = link.clone();
        let (sender, done) = (link.clone(), Arc::new(AtomicBool::new(false)));
        let ended = done.clone();
        let sending = thread::spawn(move || {
            (0..50_000).for_each(|_| sender.deliver(b"1\n".to_vec()));
            ended.store(true, Relaxed);
        });
        while !done.load(Relaxed) {
            s.take(4);
            let queue = link.queue.lock().unwrap();
            assert_eq!(link.told.load(Relaxed), !queue.is_empty());
        }
        sending.join().unwrap();
        s.take(usize::MAX);
        assert_eq!(s.lines.table().unwrap().rows, 50_000);
    }

    #[test]
    fn lines_arrive_over_the_network() {
        let ctx = egui::Context::default();
        // This one is not there at first, and goes away for a while.
        let port = free_port();
        let mut s = Stream::open(Address::Connect(format!("127.0.0.1:{port}")), String::new(), &ctx);
        assert_eq!(rows(&mut s, 0), 0);
        for want in [2, 4] {
            let server = TcpListener::bind(("127.0.0.1", port)).unwrap();
            let (mut client, _) = server.accept().unwrap();
            client.write_all(b"a,b\n1,2\n3,4\n").unwrap();
            drop(client);
            assert_eq!(rows(&mut s, want), want);
        }
        s.stop();
        assert_eq!(s.state(), State::Ended("Stopped".into()));

        let port = free_port();
        let mut s = Stream::open(Address::Listen(port), String::new(), &ctx);
        let connect = || loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(c) => return c,
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        };
        // Lines of two devices do not get mixed up.
        let (mut a, mut b) = (connect(), connect());
        a.write_all(b"x:1").unwrap();
        b.write_all(b"y:2\n").unwrap();
        a.write_all(b"5\n").unwrap();
        assert_eq!(rows(&mut s, 2), 2);

        let port = free_port();
        let mut s = Stream::open(Address::Udp(port), String::new(), &ctx);
        while !matches!(s.state(), State::Open(_)) {
            thread::sleep(Duration::from_millis(10));
        }
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        for text in ["{\"a\":1}", "{\"a\":2}\n{\"a\":3}\n"] {
            socket.send_to(text.as_bytes(), ("127.0.0.1", port)).unwrap();
        }
        assert_eq!(rows(&mut s, 3), 3);
    }
}
