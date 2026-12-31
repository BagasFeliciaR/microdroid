//! Non-blocking Linux sockets, async DNS, and `hands` wakeup bell for `microdroid-ffi`.
//! Adapted from `host/src/unix/sock.rs` and `host/src/net.rs` without `cold` dependencies.
use std::collections::{HashMap, VecDeque};
use std::net::ToSocketAddrs;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use tinydroid_core::vfs::{here, seen, v4, SELF, SIX, WLAN};

const EAGAIN: i32 = 11;
const EINPROGRESS: i32 = 115;
const ROOM: usize = 212_992;
const COMPUTER: [u8; 4] = [10, 0, 2, 2];
const NAMES: [u8; 4] = [10, 0, 2, 3];

type Addr = ([u8; 4], u16);

static BELL: AtomicI32 = AtomicI32::new(-1);
static DOOR: AtomicI32 = AtomicI32::new(-1);
static HANDS: AtomicI32 = AtomicI32::new(-1);

pub fn bell_fd() -> i32 {
    BELL.load(Relaxed)
}

pub fn hands_fd() -> i32 {
    HANDS.load(Relaxed)
}

pub fn drain_hands() {
    let h = HANDS.load(Relaxed);
    if h >= 0 {
        let mut v = 0u64;
        unsafe {
            libc::read(h, (&mut v as *mut u64).cast(), 8);
        }
    }
}

fn hang() {
    let b = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    BELL.store(b, Relaxed);
    let d = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    DOOR.store(d, Relaxed);
    if d >= 0 {
        watch(d);
    }
}

fn watch(s: RawFd) {
    if bell_fd() < 0 {
        hang();
    }
    let mut e = libc::epoll_event {
        events: (libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLRDHUP | libc::EPOLLET) as u32,
        u64: 0,
    };
    unsafe {
        libc::epoll_ctl(bell_fd(), libc::EPOLL_CTL_ADD, s, &mut e);
    }
}

fn ring() {
    let d = DOOR.load(Relaxed);
    if d >= 0 {
        let v = 1u64;
        unsafe {
            libc::write(d, (&v as *const u64).cast(), 8);
        }
    }
}

pub fn crowd() {
    if HANDS.load(Relaxed) >= 0 {
        return;
    }
    let h = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    HANDS.store(h, Relaxed);
    tinydroid_core::hands::bell(|| {
        let v = 1u64;
        unsafe {
            libc::write(HANDS.load(Relaxed), (&v as *const u64).cast(), 8);
        }
    });
}

fn belled() -> bool {
    bell_fd() >= 0
}

fn rang() -> bool {
    let b = bell_fd();
    if b < 0 {
        return false;
    }
    let mut e = [libc::epoll_event { events: 0, u64: 0 }; 64];
    let mut any = false;
    loop {
        let n = unsafe { libc::epoll_wait(b, e.as_mut_ptr(), 64, 0) };
        any |= n > 0;
        if n < 64 {
            return any;
        }
    }
}

fn last() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(5)
}

fn sys(r: isize) -> Result<usize, i32> {
    if r < 0 {
        Err(last())
    } else {
        Ok(r as usize)
    }
}

fn sockaddr(a: Addr) -> libc::sockaddr_in {
    let mut s: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    s.sin_family = libc::AF_INET as u16;
    s.sin_port = a.1.to_be();
    s.sin_addr.s_addr = u32::from_ne_bytes(a.0);
    s
}

fn back_addr(a: &libc::sockaddr_in) -> Addr {
    (a.sin_addr.s_addr.to_ne_bytes(), u16::from_be(a.sin_port))
}

fn sock_open(udp: bool) -> Result<RawFd, i32> {
    let ty = if udp {
        libc::SOCK_DGRAM
    } else {
        libc::SOCK_STREAM
    } | libc::SOCK_NONBLOCK
        | libc::SOCK_CLOEXEC;
    let s = sys(unsafe { libc::socket(libc::AF_INET, ty, 0) } as isize)? as RawFd;
    if !udp {
        let on = 1i32;
        unsafe {
            libc::setsockopt(s, libc::IPPROTO_TCP, libc::TCP_NODELAY, (&on as *const i32).cast(), 4);
        }
    } else {
        let on = 1i32;
        unsafe {
            libc::setsockopt(s, libc::SOL_SOCKET, libc::SO_BROADCAST, (&on as *const i32).cast(), 4);
        }
    }
    watch(s);
    Ok(s)
}

fn sock_connect(s: RawFd, to: Addr) -> Result<(), i32> {
    let a = sockaddr(to);
    sys(unsafe {
        libc::connect(
            s,
            (&a as *const libc::sockaddr_in).cast(),
            std::mem::size_of_val(&a) as u32,
        )
    } as isize)
    .map(|_| ())
}

fn sock_part(s: RawFd) -> Result<(), i32> {
    let mut a = sockaddr(([0; 4], 0));
    a.sin_family = libc::AF_UNSPEC as u16;
    sys(unsafe {
        libc::connect(
            s,
            (&a as *const libc::sockaddr_in).cast(),
            std::mem::size_of_val(&a) as u32,
        )
    } as isize)
    .map(|_| ())
}

fn sock_send(s: RawFd, b: &[u8]) -> Result<usize, i32> {
    sys(unsafe { libc::send(s, b.as_ptr().cast(), b.len(), libc::MSG_NOSIGNAL) })
}

fn sock_send_to(s: RawFd, b: &[u8], to: Addr) -> Result<usize, i32> {
    let a = sockaddr(to);
    sys(unsafe {
        libc::sendto(
            s,
            b.as_ptr().cast(),
            b.len(),
            libc::MSG_NOSIGNAL,
            (&a as *const libc::sockaddr_in).cast(),
            std::mem::size_of_val(&a) as u32,
        )
    })
}

fn sock_recv(s: RawFd, b: &mut [u8], peek: bool) -> Result<(usize, Addr), i32> {
    let mut a = sockaddr(([0; 4], 0));
    let mut l = std::mem::size_of_val(&a) as u32;
    let n = sys(unsafe {
        libc::recvfrom(
            s,
            b.as_mut_ptr().cast(),
            b.len(),
            if peek { libc::MSG_PEEK } else { 0 },
            (&mut a as *mut libc::sockaddr_in).cast(),
            &mut l,
        )
    })?;
    Ok((n, back_addr(&a)))
}

fn sock_ready(s: RawFd) -> u16 {
    let mut p = libc::pollfd {
        fd: s,
        events: libc::POLLIN | libc::POLLOUT | 0x2000,
        revents: 0,
    };
    unsafe {
        libc::poll(&mut p, 1, 0);
    }
    p.revents as u16
}

fn sock_avail(s: RawFd) -> usize {
    let mut n = 0i32;
    unsafe {
        libc::ioctl(s, libc::FIONREAD, &mut n);
    }
    n.max(0) as usize
}

fn sock_connected(s: RawFd) -> Option<i32> {
    let mut p = libc::pollfd {
        fd: s,
        events: libc::POLLOUT,
        revents: 0,
    };
    if unsafe { libc::poll(&mut p, 1, 0) } <= 0 {
        return None;
    }
    let (mut e, mut l) = (0i32, 4u32);
    unsafe {
        libc::getsockopt(
            s,
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&mut e as *mut i32).cast(),
            &mut l,
        );
    }
    Some(e)
}

fn sock_name(s: RawFd) -> Addr {
    let mut a = sockaddr(([0; 4], 0));
    let mut l = std::mem::size_of_val(&a) as u32;
    unsafe {
        libc::getsockname(s, (&mut a as *mut libc::sockaddr_in).cast(), &mut l);
    }
    back_addr(&a)
}

fn sock_shut(s: RawFd, how: i32) {
    unsafe {
        libc::shutdown(s, how);
    }
}

fn sock_close(s: RawFd) {
    unsafe {
        libc::close(s);
    }
}

fn resolvers() -> Vec<[u8; 4]> {
    let s = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    s.lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .filter_map(|a| a.trim().parse::<std::net::Ipv4Addr>().ok())
        .map(|a| a.octets())
        .take(3)
        .collect()
}

fn back(h: &str) -> Option<[u8; 4]> {
    let mut a = h
        .strip_suffix(".in-addr.arpa")?
        .parse::<std::net::Ipv4Addr>()
        .ok()?
        .octets();
    a.reverse();
    Some(a)
}

fn resolve_sync(h: &str) -> Vec<Vec<u8>> {
    if let Some(ip) = back(h) {
        let (a, mut b) = (sockaddr((ip, 0)), [0u8; 256]);
        if unsafe {
            libc::getnameinfo(
                (&a as *const libc::sockaddr_in).cast(),
                std::mem::size_of_val(&a) as u32,
                b.as_mut_ptr().cast(),
                256,
                std::ptr::null_mut(),
                0,
                libc::NI_NAMEREQD,
            )
        } != 0
        {
            return vec![];
        }
        return b.split(|c| *c == 0).take(1).map(|n| n.to_vec()).collect();
    }
    (h, 0).to_socket_addrs().map_or(vec![], |i| {
        i.filter_map(|a| match a.ip() {
            std::net::IpAddr::V4(v) => Some(v.octets().to_vec()),
            _ => None,
        })
        .collect()
    })
}

fn outside(ip: [u8; 4], asks: Option<[u8; 4]>) -> [u8; 4] {
    match ip {
        COMPUTER => [127, 0, 0, 1],
        NAMES => asks.unwrap_or(ip),
        _ => ip,
    }
}

fn inside(from: Addr, asks: Option<[u8; 4]>) -> [u8; 4] {
    if from.0[0] != 127 {
        from.0
    } else if from.1 == 53 && asks == Some(from.0) {
        NAMES
    } else {
        COMPUTER
    }
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum St {
    New,
    Connecting,
    Open,
    Dead(i32),
}

struct S {
    fd: RawFd,
    udp: bool,
    st: St,
    to: Addr,
    at: Option<Addr>,
    share: bool,
    mail: VecDeque<(Addr, Vec<u8>)>,
    out: bool,
}

impl S {
    fn part(&mut self) {
        if std::mem::take(&mut self.out) {
            let _ = sock_part(self.fd);
        }
    }

    fn go(&mut self) {
        if self.st == St::Connecting {
            self.st = match sock_connected(self.fd) {
                None => return,
                Some(0) => St::Open,
                Some(e) => St::Dead(e),
            };
        }
    }
}

type Answers = Arc<Mutex<HashMap<String, Option<Vec<Vec<u8>>>>>>;

#[derive(Default)]
pub struct Net {
    pub rang: bool,
    pub on: bool,
    s: Vec<Option<S>>,
    dns: Answers,
    asks: Option<[u8; 4]>,
    at: Option<std::time::Instant>,
    pub count: [u64; 4],
}

impl Net {
    pub fn new(on: bool) -> Net {
        Net {
            on,
            ..Default::default()
        }
    }

    pub fn resolve(&mut self, h: &str) -> Result<Vec<Vec<u8>>, i32> {
        if h == "localhost" {
            return Ok(vec![SELF.into()]);
        }
        if !self.on {
            return Err(2);
        }
        if let Some([a, b, c, _]) = back(h) {
            if [a, b, c] == WLAN[..3] {
                return Err(2);
            }
        }
        self.busy();
        let mut d = self.dns.lock().unwrap();
        match d.get(h) {
            Some(Some(v)) => {
                let v = v.clone();
                d.remove(h);
                if v.is_empty() {
                    Err(2)
                } else {
                    Ok(v)
                }
            }
            Some(None) => Err(EAGAIN),
            None => {
                d.insert(h.into(), None);
                drop(d);
                let (name, table) = (h.to_string(), Arc::clone(&self.dns));
                let _blind = crate::cold::blind();
                std::thread::spawn(move || {
                    let r = resolve_sync(&name);
                    drop(_blind);
                    if let Ok(mut m) = table.lock() {
                        m.insert(name, Some(r));
                    }
                    ring();
                });
                Err(EAGAIN)
            }
        }
    }

    pub fn servers(&mut self) -> String {
        if !self.on {
            return String::new();
        }
        let mut l = resolvers();
        self.asks = l.iter().copied().find(|a| a[0] == 127);
        for a in &mut l {
            if a[0] == 127 {
                *a = NAMES;
            }
        }
        l.dedup();
        l.iter()
            .map(|a| std::net::Ipv4Addr::from(*a).to_string())
            .collect::<Vec<_>>()
            .join(",")
    }

    fn way(&mut self, ip: [u8; 4]) -> [u8; 4] {
        if ip == NAMES && self.asks.is_none() {
            self.servers();
        }
        outside(ip, self.asks)
    }

    pub fn socket(&mut self, ty: i32) -> Result<i32, i32> {
        let udp = ty & 15 == 2;
        let fd = sock_open(udp)?;
        let s = S {
            fd,
            udp,
            st: St::New,
            to: ([0; 4], 0),
            at: None,
            share: false,
            mail: VecDeque::new(),
            out: false,
        };
        let i = self
            .s
            .iter()
            .position(|x| x.is_none())
            .unwrap_or_else(|| {
                self.s.push(None);
                self.s.len() - 1
            });
        self.s[i] = Some(s);
        Ok(i as i32)
    }

    pub fn quiet(&self) -> u64 {
        self.at.map_or(u64::MAX, |t| t.elapsed().as_nanos() as u64)
    }

    fn busy(&mut self) {
        self.at = Some(std::time::Instant::now());
    }

    fn s(&mut self, h: i32) -> Result<&mut S, i32> {
        self.s
            .get_mut(h as usize)
            .and_then(|x| x.as_mut())
            .ok_or(9)
    }

    pub fn connect(&mut self, h: i32, ip: &[u8], port: u16) -> Result<(), i32> {
        if ip.is_empty() {
            let s = self.s(h)?;
            if s.udp {
                s.st = St::New;
                s.part();
            }
            return Ok(());
        }
        let ip = v4(ip).ok_or(101)?;
        if let Some(to) = self.near(h, Some((&ip, port))) {
            self.known(h)?;
            let s = self.s(h)?;
            s.part();
            (s.to, s.st) = (to, St::Open);
            return Ok(());
        }
        if here(ip) {
            if !self.s(h)?.udp {
                return Err(111);
            }
            self.known(h)?;
            let s = self.s(h)?;
            s.part();
            (s.to, s.st) = ((ip, port), St::Open);
            return Ok(());
        }
        if !self.on {
            return Err(101);
        }
        self.busy();
        if self.s(h)?.udp {
            self.known(h)?;
        }
        let there = self.way(ip);
        let s = self.s(h)?;
        if s.udp {
            s.st = St::New;
        }
        if s.st == St::New {
            s.to = (ip, port);
            s.out = s.udp;
            match sock_connect(s.fd, (there, port)) {
                Ok(_) => s.st = St::Open,
                Err(EINPROGRESS) => s.st = St::Connecting,
                Err(e) => {
                    s.st = St::Dead(e);
                    return Err(e);
                }
            }
        }
        s.go();
        match s.st {
            St::Open => Ok(()),
            St::Dead(e) => Err(e),
            _ => Err(EINPROGRESS),
        }
    }

    pub fn send(&mut self, h: i32, b: &[u8], to: Option<(&[u8], u16)>) -> Result<usize, i32> {
        let n = self.put(h, b, to)?;
        self.count[2] += n as u64;
        self.count[3] += n.div_ceil(1400) as u64;
        Ok(n)
    }

    fn put(&mut self, h: i32, b: &[u8], to: Option<(&[u8], u16)>) -> Result<usize, i32> {
        if let Some(to) = self.near(h, to) {
            return self.post(h, b, to);
        }
        let on = self.on;
        let s = self.s(h)?;
        let udp = s.udp;
        let at = match to {
            Some((ip, p)) if s.udp => Some((v4(ip).ok_or(101)?, p)),
            None if s.udp && s.st == St::Open => Some(s.to),
            _ => None,
        };
        if at.is_some_and(|a| here(a.0)) {
            return Ok(b.len());
        }
        if !on {
            return Err(101);
        }
        self.busy();
        if udp {
            self.known(h)?;
        }
        if let (Some(_), Some((ip, p))) = (to, at) {
            let to = (self.way(ip), p);
            return sock_send_to(self.s(h)?.fd, b, to);
        }
        let s = self.s(h)?;
        s.go();
        match s.st {
            St::Open => sock_send(s.fd, b),
            St::Dead(e) => Err(e),
            St::New => Err(107),
            _ => Err(EAGAIN),
        }
    }

    pub fn recv(
        &mut self,
        h: i32,
        b: &mut [u8],
        peek: bool,
    ) -> Result<(usize, Option<(Vec<u8>, u16)>), i32> {
        let asks = self.asks;
        let s = self.s(h)?;
        let queued = if peek {
            s.mail.front().cloned()
        } else {
            s.mail.pop_front()
        };
        if let Some((from, d)) = queued {
            let n = d.len().min(b.len());
            b[..n].copy_from_slice(&d[..n]);
            return Ok((n, Some((seen(from.0), from.1))));
        }
        s.go();
        if !s.udp {
            match s.st {
                St::Open => {}
                St::Dead(e) => return Err(e),
                St::New => return Err(107),
                _ => return Err(EAGAIN),
            }
        }
        let (n, a) = sock_recv(s.fd, b, peek)?;
        let from = if s.udp {
            Some((inside(a, asks).to_vec(), a.1))
        } else {
            None
        };
        self.busy();
        if !peek {
            self.count[0] += n as u64;
            self.count[1] += n.div_ceil(1400) as u64;
        }
        Ok((n, from))
    }

    pub fn poll(&mut self, h: i32) -> u16 {
        let s = match self.s(h) {
            Ok(s) => s,
            Err(_) => return 0x20,
        };
        s.go();
        match s.st {
            St::Dead(_) => return 0x1d,
            St::New if !s.udp => return 0x14,
            St::Connecting => return 0,
            _ => {}
        }
        sock_ready(s.fd) | u16::from(!s.mail.is_empty())
    }

    pub fn error(&mut self, h: i32) -> i32 {
        match self.s(h) {
            Ok(S { st: St::Dead(e), .. }) => *e,
            Ok(_) => 0,
            Err(e) => e,
        }
    }

    pub fn avail(&mut self, h: i32) -> usize {
        match self.s(h) {
            Ok(s) => {
                if let Some(m) = s.mail.front() {
                    return m.1.len();
                }
                s.go();
                if s.udp || s.st == St::Open {
                    sock_avail(s.fd)
                } else {
                    0
                }
            }
            Err(_) => 0,
        }
    }

    pub fn udp(&mut self, h: i32) -> bool {
        self.s(h).map_or(false, |s| s.udp)
    }

    pub fn name(&mut self, h: i32, peer: bool) -> Option<(Vec<u8>, u16)> {
        let s = self.s(h).ok()?;
        if peer {
            return if s.st == St::Open {
                Some((seen(s.to.0), s.to.1))
            } else {
                None
            };
        }
        if let Some(a) = s.at {
            let ip = if s.st == St::Open && a.0 == [0; 4] {
                match s.to.0 {
                    SIX => SIX,
                    [127, ..] => SELF,
                    _ => WLAN,
                }
            } else {
                a.0
            };
            return Some((seen(ip), a.1));
        }
        let a = sock_name(s.fd);
        Some((if a.0[0] == 127 { WLAN } else { a.0 }.to_vec(), a.1))
    }

    pub fn share(&mut self, h: i32) {
        if let Ok(s) = self.s(h) {
            s.share = true;
        }
    }

    pub fn bind(&mut self, h: i32, ip: &[u8], port: u16) -> Result<(), i32> {
        let ip = v4(ip).ok_or(99)?;
        let s = self.s(h)?;
        if s.at.is_some() {
            return Err(22);
        }
        let share = s.share;
        let taken = |n: &Net, p: u16, all: bool| {
            n.s.iter().flatten().any(|s| {
                s.at.is_some_and(|a| {
                    a.1 == p
                        && (all || !(share && s.share) && (a.0 == ip || a.0 == [0; 4] || ip == [0; 4]))
                })
            })
        };
        let port = if port != 0 {
            if taken(self, port, false) {
                return Err(98);
            }
            port
        } else {
            let from = 32768
                + (std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |t| t.subsec_nanos())
                    >> 8)
                    % 28000;
            (0..28000)
                .map(|k| (32768 + (from - 32768 + k) % 28000) as u16)
                .find(|p| !taken(self, *p, true))
                .ok_or(98)?
        };
        self.s(h)?.at = Some((ip, port));
        Ok(())
    }

    fn known(&mut self, h: i32) -> Result<Addr, i32> {
        if self.s(h)?.at.is_none() {
            self.bind(h, &[0; 4], 0)?;
        }
        Ok(self.s(h)?.at.unwrap())
    }

    fn near(&mut self, h: i32, to: Option<(&[u8], u16)>) -> Option<Addr> {
        let s = self.s(h).ok()?;
        if !s.udp {
            return None;
        }
        let to = match to {
            Some((ip, p)) => (v4(ip)?, p),
            None if s.st == St::Open => s.to,
            None => return None,
        };
        if !here(to.0) {
            return None;
        }
        let all = match to.0 {
            [0, 0, 0, 0] | SELF => [SELF, SIX],
            SIX => [SIX, SELF],
            ip => [ip; 2],
        };
        all.map(|ip| (ip, to.1))
            .into_iter()
            .find(|to| self.box_of(*to).is_some())
    }

    fn box_of(&self, to: Addr) -> Option<usize> {
        self.s.iter().rposition(|s| {
            s.as_ref()
                .is_some_and(|s| s.at.is_some_and(|a| a.1 == to.1 && (a.0 == to.0 || a.0 == [0; 4])))
        })
    }

    fn post(&mut self, h: i32, b: &[u8], to: Addr) -> Result<usize, i32> {
        if b.len() > 65507 {
            return Err(90);
        }
        let from = self.known(h)?;
        let from = (if from.0 == [0; 4] { to.0 } else { from.0 }, from.1);
        let Some(s) = self.box_of(to).and_then(|i| self.s[i].as_mut()) else {
            return Ok(b.len());
        };
        let hears = s.st != St::Open || s.to == from;
        if hears && s.mail.iter().map(|m| m.1.len() + 256).sum::<usize>() + b.len() <= ROOM {
            s.mail.push_back((from, b.to_vec()));
            self.rang = true;
        }
        Ok(b.len())
    }

    pub fn shut(&mut self, h: i32, how: i32) {
        if let Ok(s) = self.s(h) {
            sock_shut(s.fd, how);
        }
    }

    pub fn close(&mut self, h: i32) {
        if let Some(x) = self.s.get_mut(h as usize) {
            if let Some(s) = x.take() {
                sock_close(s.fd);
            }
        }
    }

    pub fn belled(&self) -> bool {
        self.rang || belled()
    }

    pub fn took_rang(&mut self) -> bool {
        std::mem::take(&mut self.rang) | rang()
    }
}
