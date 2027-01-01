//! C ABI bridge exposing `tinydroid-core` to the Blood host (`host-blood`).
mod big;
mod cold;
mod gl;
mod jit;
mod net;
mod page;
mod window;

#[cfg(unix)]
#[global_allocator]
static A: big::Big<std::alloc::System> = big::Big(std::alloc::System);

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tinydroid_core::gfx::geom::IRect;
use tinydroid_core::machine::{Config, Event, Machine};
use tinydroid_core::vfs::{
    norm, Fs, Stat, EACCES, EBADF, EEXIST, EINVAL, EISDIR, ENOENT, ENOTDIR, EROFS, O_APPEND,
    O_CREAT, O_EXCL, O_TRUNC, S_DIR, S_REG,
};
use tinydroid_core::vm::{Host, Vm};

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

extern "C" {
    fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
    fn madvise(addr: *mut c_void, len: usize, advice: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, arg: i32) -> i32;
}

const F_SETFD: i32 = 2;
const FD_CLOEXEC: i32 = 1;

fn tune_tcp_fd(fd: i32) {
    if fd < 0 {
        return;
    }
    unsafe {
        let on: i32 = 1;
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            (&on as *const i32).cast(),
            4,
        );
        let snd: i32 = 2 * 1024 * 1024;
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&snd as *const i32).cast(),
            4,
        );
    }
}

static LAST_NODELAY_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

const POLLIN: i16 = 0x0001;
const POLLOUT: i16 = 0x0004;
const CLOCK_PROCESS_CPUTIME_ID: i32 = 2;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;
const MAP_PRIVATE: i32 = 2;
const MADV_RANDOM: i32 = 1;
const MADV_DONTNEED: i32 = 4;
const MAP_FAILED: *mut c_void = !0usize as *mut c_void;

static FILE_MAPS: std::sync::Mutex<Vec<(usize, usize)>> = std::sync::Mutex::new(Vec::new());

fn note_file_map(ptr: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    let a = ptr as usize;
    if let Ok(mut maps) = FILE_MAPS.lock() {
        maps.push((a, a.saturating_add(len)));
    }
}

fn unnote_file_map(ptr: *const u8, len: usize) {
    let a = ptr as usize;
    let e = a.saturating_add(len);
    if let Ok(mut maps) = FILE_MAPS.lock() {
        if let Some(i) = maps.iter().position(|&(lo, hi)| lo == a && hi == e) {
            maps.swap_remove(i);
        }
    }
}

fn is_file_mapped(a: usize, e: usize) -> bool {
    if FILE_MAPS
        .lock()
        .map_or(false, |maps| maps.iter().any(|&(lo, hi)| a >= lo && e <= hi))
    {
        return true;
    }
    GUEST_MAPS.lock().map_or(false, |t| {
        let mut at = a;
        for (_, m) in t
            .range(..=a)
            .next_back()
            .into_iter()
            .chain(t.range(a + 1..e.max(a + 1)))
        {
            if m.end <= at || m.anon || !m.clean {
                break;
            }
            at = m.end;
            if at >= e {
                break;
            }
        }
        at >= e
    })
}

fn forget_file_slice(d: &'static [u8]) {
    if d.is_empty() {
        return;
    }
    let a = (d.as_ptr() as usize + 4095) & !4095;
    let e = (d.as_ptr() as usize + d.len()) & !4095;
    if e > a && is_file_mapped(a, e) {
        unsafe {
            madvise(a as *mut c_void, e - a, MADV_DONTNEED);
        }
    }
}

fn exact(a: usize, n: usize) {
    use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
    static UFFD: AtomicI32 = AtomicI32::new(-1);
    if UFFD.load(Relaxed) == -1 {
        let f = unsafe { libc::syscall(libc::SYS_userfaultfd, libc::O_CLOEXEC | 1) } as i32;
        let mut api = [0xaau64, 1 << 15, 0];
        let ok = f >= 0 && unsafe { libc::ioctl(f, 0xc018_aa3f, api.as_mut_ptr()) } == 0;
        UFFD.store(if ok { f } else { -2 }, Relaxed);
    }
    let f = UFFD.load(Relaxed);
    if f >= 0 {
        let mut r = [a as u64, ((n + 4095) & !4095) as u64, 2, 0];
        unsafe {
            libc::ioctl(f, 0xc020_aa00, r.as_mut_ptr());
        }
    }
}

fn init_binary_maps() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for l in fs::read_to_string("/proc/self/maps")
            .unwrap_or_default()
            .lines()
        {
            let w: Vec<&str> = l.split_whitespace().collect();
            if w.len() > 5 && w[5].starts_with('/') && !w[1].contains('w') {
                if let Some((a, e)) = w[0].split_once('-') {
                    if let (Ok(a), Ok(e)) = (
                        usize::from_str_radix(a, 16),
                        usize::from_str_radix(e, 16),
                    ) {
                        exact(a, e - a);
                        if w[1].contains('x') {
                            note_file_map(a as *const u8, e - a);
                            unsafe {
                                madvise(a as *mut c_void, e - a, MADV_DONTNEED);
                            }
                        }
                    }
                }
            }
        }
    });
}

fn reclaim_memory(deep: bool, most: u64) -> (usize, usize, bool) {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let from = NEXT.swap(0, Relaxed);
    let began = Instant::now();
    let late = |p: usize| {
        let l = most != u64::MAX && began.elapsed().as_nanos() as u64 >= most;
        if l {
            NEXT.store(p, Relaxed);
        }
        l
    };
    let mut files: Vec<(usize, usize)> = FILE_MAPS
        .lock()
        .map_or_else(|_| Vec::new(), |m| m.clone());
    if let Ok(t) = GUEST_MAPS.lock() {
        for (&k, m) in t.iter() {
            if !m.anon && m.clean {
                files.push((k, m.end));
            }
        }
    }
    files.sort_unstable();
    let (mut f, mut z) = (0usize, 0usize);
    for (a, e) in files {
        if e <= from {
            continue;
        }
        let mut p = (a.max(from) + 4095) & !4095;
        let pe = e & !4095;
        while p < pe {
            let n = (pe - p).min(2 << 20);
            unsafe {
                madvise(p as *mut c_void, n, MADV_DONTNEED);
            }
            f += n;
            p += n;
            if late(p) {
                return (f, 0, false);
            }
        }
    }
    if deep && tinydroid_core::hands::alone() {
        let anons: Vec<(usize, usize)> = GUEST_MAPS.lock().map_or_else(
            |_| Vec::new(),
            |t| {
                t.iter()
                    .filter(|(_, m)| m.anon && (m.prot & 3) == 3)
                    .map(|(&a, m)| (a, m.end))
                    .collect()
            },
        );
        let mut inc = vec![0u8; 4096];
        for (a, end) in anons {
            let mut p = a;
            while p < end {
                let n = ((end - p) / 4096).min(4096);
                if n == 0 {
                    break;
                }
                if unsafe { libc::mincore(p as *mut c_void, n * 4096, inc.as_mut_ptr()) } != 0 {
                    break;
                }
                let mut run = 0usize;
                for i in 0..=n {
                    let zero = i < n
                        && (inc[i] & 1) != 0
                        && unsafe {
                            std::slice::from_raw_parts((p + i * 4096) as *const u128, 256)
                        }
                        .iter()
                        .all(|&v| v == 0);
                    if zero {
                        run += 1;
                    } else if run > 0 {
                        unsafe {
                            madvise((p + (i - run) * 4096) as *mut c_void, run * 4096, MADV_DONTNEED);
                        }
                        z += run * 4096;
                        run = 0;
                    }
                }
                p += n * 4096;
                if most != u64::MAX && began.elapsed().as_nanos() as u64 >= most {
                    return (f, z, false);
                }
            }
        }
        unsafe {
            libc::malloc_trim(0);
        }
        cold::settle(None);
    }
    (f, z, true)
}

fn proc_usage() -> (u64, u64, u64, u64) {
    let s = fs::read_to_string("/proc/self/smaps_rollup").unwrap_or_default();
    let g = |k: &str| {
        s.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    (
        g("Rss:"),
        g("Pss:"),
        g("Private_Dirty:"),
        g("Pss_File:"),
    )
}

fn host_zone() -> String {
    let link = fs::read_link("/etc/localtime").ok().and_then(|p| {
        p.to_str()
            .and_then(|s| s.split_once("zoneinfo/").map(|(_, z)| z.to_string()))
    });
    let east = unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut m: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut m).is_null() {
            None
        } else {
            Some(format!("{:+}", (m.tm_gmtoff / 60) as i32))
        }
    };
    let tz = std::env::var("TZ")
        .ok()
        .map(|t| t.trim_start_matches(':').rsplit("zoneinfo/").next().unwrap_or("").to_string());
    let etc = fs::read_to_string("/etc/timezone")
        .ok()
        .map(|s| s.trim().to_string());
    [tz, link, etc, east]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn host_languages() -> String {
    let of = |v: &[&str]| {
        v.iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .unwrap_or_default()
            .split('.')
            .next()
            .unwrap_or("")
            .replace('_', "-")
    };
    let main = of(&["LC_ALL", "LC_MESSAGES", "LANG"]);
    let mut v = vec![main.clone()];
    if main != "C" && !main.is_empty() {
        if let Ok(lang) = std::env::var("LANGUAGE") {
            v.splice(0..0, lang.split(':').map(|l| l.replace('_', "-")));
        }
    }
    tinydroid_core::machine::languages(&v, &of(&["LC_ALL", "LC_TIME", "LANG"]))
}

#[derive(Clone, Copy)]
struct GuestMap {
    end: usize,
    anon: bool,
    clean: bool,
    prot: i32,
    private: bool,
}

static GUEST_MAPS: std::sync::Mutex<BTreeMap<usize, GuestMap>> =
    std::sync::Mutex::new(BTreeMap::new());

fn up(n: usize) -> usize {
    (n + 4095) & !4095
}

fn carve_guest(t: &mut BTreeMap<usize, GuestMap>, a: usize, e: usize) -> Vec<(usize, GuestMap)> {
    let mut o = vec![];
    let ks: Vec<usize> = t
        .range(..a)
        .next_back()
        .map(|x| *x.0)
        .into_iter()
        .chain(t.range(a..e).map(|x| *x.0))
        .collect();
    for k in ks {
        let m = t[&k];
        if m.end <= a {
            continue;
        }
        t.remove(&k);
        if k < a {
            t.insert(k, GuestMap { end: a, ..m });
        }
        if m.end > e {
            t.insert(e, m);
        }
        o.push((k.max(a), GuestMap { end: m.end.min(e), ..m }));
    }
    o
}

fn put_guest(a: usize, n: usize, m: Option<GuestMap>) {
    let mut t = GUEST_MAPS.lock().unwrap();
    let e = a + up(n);
    carve_guest(&mut t, a, e);
    if let Some(m) = m {
        t.insert(a, GuestMap { end: e, ..m });
    }
}

fn ours_guest(a: usize, e: usize) -> bool {
    let t = GUEST_MAPS.lock().unwrap();
    let mut at = a;
    for (k, m) in t
        .range(..=a)
        .next_back()
        .into_iter()
        .chain(t.range(a + 1..e.max(a + 1)))
    {
        if *k > at || m.end <= at {
            break;
        }
        at = m.end;
        if at >= e {
            break;
        }
    }
    at >= e
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MicrodroidConfig {
    pub w: i32,
    pub h: i32,
    pub dpi: i32,
    pub ram_mb: u32,
    pub budget_mb: u32,
    pub net: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MicrodroidSize {
    pub w: i32,
    pub h: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MicrodroidHostVtable {
    pub ctx: *mut c_void,
    pub now_ns: Option<extern "C" fn(*mut c_void) -> u64>,
    pub wall_ms: Option<extern "C" fn(*mut c_void) -> i64>,
    pub log: Option<extern "C" fn(*mut c_void, i32, *const u8, usize, *const u8, usize)>,
    pub random: Option<extern "C" fn(*mut c_void, *mut u8, usize)>,
    pub show: Option<extern "C" fn(*mut c_void, i32, i32, i32, i32, *const u8, usize, usize, u8)>,
    pub turned: Option<extern "C" fn(*mut c_void, i32, i32)>,
    pub audio: Option<extern "C" fn(*mut c_void, *const i16, usize)>,
}

struct MicrodroidMachine {
    machine: Machine,
    frames: Rc<RefCell<VecDeque<Vec<u8>>>>,
    spare: Rc<RefCell<Vec<Vec<u8>>>>,
    native_win: Rc<RefCell<Option<window::NativeWindow>>>,
    screen: Rc<Cell<(i32, i32)>>,
    ready: Rc<Cell<bool>>,
    audio: Rc<RefCell<Vec<i16>>>,
    audio_on: Rc<Cell<bool>>,
    events: VecDeque<String>,
}

struct CAbiHost {
    vtable: MicrodroidHostVtable,
    t0: Instant,
    rng: u64,
    frames: Option<Rc<RefCell<VecDeque<Vec<u8>>>>>,
    spare: Rc<RefCell<Vec<Vec<u8>>>>,
    native_win: Rc<RefCell<Option<window::NativeWindow>>>,
    screen: Rc<Cell<(i32, i32)>>,
    ready: Rc<Cell<bool>>,
    audio: Option<Rc<RefCell<Vec<i16>>>>,
    audio_on: Rc<Cell<bool>>,
    partial: Vec<u8>,
    last_cap: usize,
    row: Vec<u32>,
    net: net::Net,
    data_dir: String,
    shelf_file: Option<File>,
}

fn encode_rle_row(row: &[u32], out: &mut Vec<u8>) {
    let w = row.len();
    let mut i = 0usize;
    while i < w {
        if i + 2 < w && row[i] == row[i + 1] && row[i] == row[i + 2] {
            let v = row[i];
            let mut k = 3usize;
            while i + k < w && row[i + k] == v {
                k += 1;
            }
            out.extend_from_slice(&(k as u32).to_le_bytes());
            out.extend_from_slice(&v.to_le_bytes());
            i += k;
        } else {
            let a = i;
            i += 1;
            while i < w
                && i - a < 0xffff
                && !(i + 2 < w && row[i] == row[i + 1] && row[i] == row[i + 2])
            {
                i += 1;
            }
            let count = i - a;
            out.extend_from_slice(&(0x8000_0000u32 | count as u32).to_le_bytes());
            #[cfg(target_endian = "little")]
            unsafe {
                let bytes = std::slice::from_raw_parts(row.as_ptr().add(a) as *const u8, count * 4);
                out.extend_from_slice(bytes);
            }
            #[cfg(not(target_endian = "little"))]
            for &v in &row[a..i] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
}

impl CAbiHost {
    fn new(
        vtable: MicrodroidHostVtable,
        frames: Option<Rc<RefCell<VecDeque<Vec<u8>>>>>,
        spare: Rc<RefCell<Vec<Vec<u8>>>>,
        native_win: Rc<RefCell<Option<window::NativeWindow>>>,
        screen: Rc<Cell<(i32, i32)>>,
        ready: Rc<Cell<bool>>,
        audio: Option<Rc<RefCell<Vec<i16>>>>,
        audio_on: Rc<Cell<bool>>,
        net_on: bool,
        data_dir: String,
    ) -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0x9e37_79b9_7f4a_7c15, |d| d.as_nanos() as u64)
            ^ (vtable.ctx as usize as u64);
        Self {
            vtable,
            t0: Instant::now(),
            rng: if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed },
            frames,
            spare,
            native_win,
            screen,
            ready,
            audio,
            audio_on,
            partial: Vec::with_capacity(64 << 10),
            last_cap: 64 << 10,
            row: Vec::new(),
            net: net::Net::new(net_on),
            data_dir,
            shelf_file: None,
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

fn proc_resident() -> (u64, u64) {
    let s = fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let mut w = s.split(' ').skip(1).map(|v| v.parse::<u64>().unwrap_or(0) * 4);
    let (r, f) = (w.next().unwrap_or(0), w.next().unwrap_or(0));
    #[cfg(target_arch = "x86_64")]
    let jit_kb = (tinydroid_core::a64::jit::held() + tinydroid_core::dj::held()) as u64 >> 10;
    #[cfg(not(target_arch = "x86_64"))]
    let jit_kb = 0u64;
    (r, f.saturating_sub(jit_kb))
}

impl Host for CAbiHost {
    fn now(&self) -> u64 {
        if let Some(f) = self.vtable.now_ns {
            f(self.vtable.ctx)
        } else {
            self.t0.elapsed().as_nanos() as u64 + 1_000_000_000
        }
    }

    fn wall_ms(&self) -> i64 {
        if let Some(f) = self.vtable.wall_ms {
            f(self.vtable.ctx)
        } else {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64)
        }
    }

    fn spent(&self) -> u64 {
        let mut tp = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if unsafe { clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &mut tp) } == 0 {
            tp.tv_sec as u64 * 1_000_000_000 + tp.tv_nsec as u64
        } else {
            0
        }
    }

    fn resident(&self) -> (u64, u64) {
        proc_resident()
    }

    fn rss_kb(&self) -> (u64, u64) {
        let m = proc_usage();
        (m.0, m.1)
    }

    fn shown(&self) -> (u64, u64) {
        let (r, f) = proc_resident();
        (r.saturating_sub(f), f)
    }

    fn forget(&mut self, d: &'static [u8]) {
        forget_file_slice(d);
    }

    fn log(&mut self, prio: i32, tag: &str, msg: &str) {
        if let Ok(mut q) = log_ring_ref().lock() {
            while q.len() >= 500 {
                q.pop_front();
            }
            q.push_back(format!("P{prio} {tag}: {msg}"));
        }
        if let Some(f) = self.vtable.log {
            f(
                self.vtable.ctx,
                prio,
                tag.as_ptr(),
                tag.len(),
                msg.as_ptr(),
                msg.len(),
            );
        } else {
            let _ = writeln!(std::io::stderr(), "[tinydroid-core] P{prio} {tag}: {msg}");
        }
    }

    fn random(&mut self, b: &mut [u8]) {
        if let Some(f) = self.vtable.random {
            f(self.vtable.ctx, b.as_mut_ptr(), b.len());
            return;
        }
        let mut i = 0;
        while i < b.len() {
            let r = self.next_u64().to_le_bytes();
            let take = (b.len() - i).min(r.len());
            b[i..i + take].copy_from_slice(&r[..take]);
            i += take;
        }
    }

    fn ready(&mut self) -> bool {
        self.ready.get()
    }

    fn show(&mut self, all: &IRect, part: &IRect, px: &[u8], stride: usize, more: bool) {
        if let Some(win) = self.native_win.borrow_mut().as_mut() {
            let (sw, sh) = self.screen.get();
            win.update_rect(sw, sh, part, px, stride);
            if part.b == all.b && !more {
                win.present();
            }
            return;
        }
        if let Some(f) = self.vtable.show {
            f(
                self.vtable.ctx,
                part.l,
                part.t,
                part.w(),
                part.h(),
                px.as_ptr(),
                px.len(),
                stride,
                u8::from(more),
            );
        }
        let Some(frames) = &self.frames else {
            return;
        };
        let w = part.w() as usize;
        if w == 0 || stride == 0 {
            return;
        }
        let short = stride < w * 4;
        if part.t == all.t {
            self.partial.clear();
            let (sw, sh) = self.screen.get();
            for v in [sw, sh, all.l, all.t, all.w(), all.h()] {
                self.partial.extend_from_slice(&(v as u16).to_le_bytes());
            }
        }
        self.row.resize(w, 0);
        for l in px.chunks_exact(stride) {
            if !short && (l.as_ptr() as usize) % 4 == 0 {
                let src = unsafe { std::slice::from_raw_parts(l.as_ptr().cast::<u32>(), w) };
                for (dst, &px_u32) in self.row.iter_mut().zip(src.iter()) {
                    *dst = px_u32 | 0xff00_0000;
                }
            } else {
                for (x, v) in self.row.iter_mut().enumerate() {
                    *v = if short {
                        tinydroid_core::gfx::paint::from565(l[x * 2] as u32 | (l[x * 2 + 1] as u32) << 8)
                    } else {
                        u32::from_le_bytes([l[x * 4], l[x * 4 + 1], l[x * 4 + 2], l[x * 4 + 3]])
                            | 0xff00_0000
                    };
                }
            }
            encode_rle_row(&self.row, &mut self.partial);
        }
        if part.b == all.b {
            let mut q = frames.borrow_mut();
            while q.len() >= 16 {
                q.pop_front();
            }
            self.last_cap = self.last_cap.max(self.partial.len()).min(4 << 20);
            let next_buf = self
                .spare
                .borrow_mut()
                .pop()
                .map(|mut b| {
                    b.clear();
                    b
                })
                .unwrap_or_else(|| Vec::with_capacity(self.last_cap));
            let frame = std::mem::replace(&mut self.partial, next_buf);
            q.push_back(frame);
            if !more {
                self.ready.set(false);
            }
        }
    }

    fn turned(&mut self, w: i32, h: i32) {
        self.screen.set((w, h));
        if let Some(f) = self.vtable.turned {
            f(self.vtable.ctx, w, h);
        }
    }

    fn listening(&self) -> bool {
        if self
            .native_win
            .borrow()
            .as_ref()
            .is_some_and(|w| w.has_audio())
        {
            return true;
        }
        self.audio_on.get() || self.vtable.audio.is_some()
    }

    fn audio(&mut self, pcm: &[i16]) {
        if let Some(win) = self.native_win.borrow_mut().as_mut() {
            win.queue_audio(pcm);
            return;
        }
        if let Some(f) = self.vtable.audio {
            f(self.vtable.ctx, pcm.as_ptr(), pcm.len());
        }
        if self.audio_on.get() {
            if let Some(q) = &self.audio {
                let mut q = q.borrow_mut();
                if q.len() < 96_000 {
                    q.extend_from_slice(pcm);
                }
            }
        }
    }

    fn gl(&mut self) -> Result<Box<dyn tinydroid_core::gl::host::Driver>, String> {
        let d = gl::open(tinydroid_core::gl::host::desktop())?;
        cold::thaw();
        Ok(d)
    }

    fn parts(&self) -> String {
        cold::parts()
    }

    fn opened(&self) -> (u64, u64) {
        cold::opened()
    }

    fn crowd(&mut self, on: bool) {
        if on {
            net::crowd();
        }
    }

    fn resolve(&mut self, h: &str) -> Result<Vec<Vec<u8>>, i32> {
        self.net.resolve(h)
    }

    fn servers(&mut self) -> String {
        self.net.servers()
    }

    fn net_socket(&mut self, _f: i32, ty: i32) -> Result<i32, i32> {
        self.net.socket(ty)
    }

    fn net_connect(&mut self, h: i32, ip: &[u8], port: u16) -> Result<(), i32> {
        self.net.connect(h, ip, port)
    }

    fn net_send(&mut self, h: i32, b: &[u8], to: Option<(&[u8], u16)>) -> Result<usize, i32> {
        self.net.send(h, b, to)
    }

    fn net_recv(
        &mut self,
        h: i32,
        b: &mut [u8],
        peek: bool,
    ) -> Result<(usize, Option<(Vec<u8>, u16)>), i32> {
        self.net.recv(h, b, peek)
    }

    fn net_avail(&mut self, h: i32) -> usize {
        self.net.avail(h)
    }

    fn net_udp(&mut self, h: i32) -> bool {
        self.net.udp(h)
    }

    fn net_bind(&mut self, h: i32, ip: &[u8], port: u16) -> Result<(), i32> {
        self.net.bind(h, ip, port)
    }

    fn net_share(&mut self, h: i32) {
        self.net.share(h);
    }

    fn net_name(&mut self, h: i32, peer: bool) -> Option<(Vec<u8>, u16)> {
        self.net.name(h, peer)
    }

    fn net_shut(&mut self, h: i32, how: i32) {
        self.net.shut(h, how);
    }

    fn net_poll(&mut self, h: i32) -> u16 {
        self.net.poll(h)
    }

    fn net_error(&mut self, h: i32) -> i32 {
        self.net.error(h)
    }

    fn net_close(&mut self, h: i32) {
        self.net.close(h);
    }

    fn net_quiet(&mut self) -> u64 {
        self.net.quiet()
    }

    fn net_count(&mut self) -> [u64; 4] {
        self.net.count
    }

    fn net_belled(&mut self) -> bool {
        self.net.belled()
    }

    fn net_rang(&mut self) -> bool {
        self.net.took_rang()
    }

    fn vault(&mut self, name: &str, put: Option<&[u8]>) -> Option<Vec<u8>> {
        let dir = format!("{}/data/system", self.data_dir);
        let p = format!("{dir}/{name}");
        let of = ["warm", "places"].into_iter().find(|n| name.starts_with(n));
        let Some(b) = put else {
            let b = fs::read(&p).ok()?;
            if of.is_some() {
                let _ = OpenOptions::new()
                    .append(true)
                    .open(&p)
                    .and_then(|f| f.set_modified(SystemTime::now()));
            }
            return Some(b);
        };
        if b.is_empty() {
            let _ = fs::remove_file(&p);
            return Some(vec![]);
        }
        let _ = fs::create_dir_all(&dir);
        let t = format!("{p}.new");
        let _ = fs::remove_file(&t);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&t)
            .and_then(|mut f| f.write_all(b))
            .ok()?;
        fs::rename(&t, &p).ok()?;
        if let Some(of) = of {
            let mut l: Vec<_> = fs::read_dir(&dir)
                .ok()?
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .strip_prefix(of)
                        .map_or(false, |n| n.starts_with('-'))
                })
                .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
                .collect();
            if l.len() > 40 {
                l.sort();
                for (_, old) in &l[..l.len() - 40] {
                    let _ = fs::remove_file(old);
                }
            }
        }
        Some(vec![])
    }

    fn build(&self) -> Option<u64> {
        let m = std::env::current_exe().ok()?.metadata().ok()?;
        let t = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for b in env!("CARGO_PKG_VERSION")
            .bytes()
            .chain(m.len().to_le_bytes())
            .chain(t.as_nanos().to_le_bytes())
        {
            h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
        Some(h)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn shelf(&mut self, name: &str, what: tinydroid_core::dj::kept::Shelf) -> Option<usize> {
        use tinydroid_core::dj::kept::{Shelf::*, ANEW};
        const MOST: usize = 13;
        let dir = format!("{}/data/system", self.data_dir);
        let p = format!("{dir}/{name}");
        let t = format!("{p}.new");
        match what {
            Is => {
                let of = Path::new(&p);
                for k in 0..8 {
                    let _ = fs::remove_file(of.with_extension(format!("{k}.new")));
                }
                let anew = of.with_extension(ANEW.to_string());
                if name.ends_with(".0")
                    && anew.exists()
                    && (1..ANEW).all(|k| {
                        let part = of.with_extension(k.to_string());
                        !part.exists() || fs::remove_file(part).is_ok()
                    })
                {
                    let _ = fs::rename(&anew, of);
                }
                let n = fs::metadata(&p).ok()?.len() as usize;
                let _ = OpenOptions::new()
                    .append(true)
                    .open(&p)
                    .and_then(|f| f.set_modified(SystemTime::now()));
                Some(n)
            }
            Map(at, room) => jit::shelf(&p, at, room),
            Unmap(at, len) => {
                jit::unshelf(at, len);
                Some(0)
            }
            Rest(at, len) => {
                jit::rest(at, len);
                Some(0)
            }
            Begin => {
                let _ = fs::create_dir_all(&dir);
                let own = Path::new(&p).with_extension("0");
                let mut l: Vec<_> = fs::read_dir(&dir)
                    .ok()?
                    .flatten()
                    .filter(|e| {
                        let n = e.file_name();
                        let n = n.to_string_lossy();
                        n.starts_with("code-") && n.ends_with(".0") && e.path() != own
                    })
                    .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
                    .collect();
                l.sort();
                for (_, old) in l.iter().take(l.len().saturating_sub(MOST - 1)) {
                    for k in 0..8 {
                        let _ = fs::remove_file(old.with_extension(k.to_string()));
                    }
                }
                let _ = fs::remove_file(&t);
                let f = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&t)
                    .ok()?;
                self.shelf_file = Some(f);
                Some(0)
            }
            Add(b) => {
                let f = self.shelf_file.as_mut()?;
                f.write_all(b).ok()?;
                Some(b.len())
            }
            End => {
                let f = self.shelf_file.take()?;
                drop(f);
                fs::rename(&t, &p).ok()?;
                Some(0)
            }
            Remove => {
                self.shelf_file = None;
                let _ = fs::remove_file(&t);
                let _ = fs::remove_file(&p);
                Some(0)
            }
        }
    }
}

/// Minimal read-only system + writable data filesystem for booting Android 11
/// through the C ABI bridge before `host-blood` takes over host I/O directly.
struct DirFs {
    sys: PathBuf,
    data: PathBuf,
    next: u32,
    files: BTreeMap<u32, (File, bool)>,
    maps: BTreeMap<usize, (*mut c_void, usize)>,
}

impl Drop for DirFs {
    fn drop(&mut self) {
        for (_, (base, len)) in std::mem::take(&mut self.maps) {
            unnote_file_map(base as *const u8, len);
            unsafe {
                munmap(base, len);
            }
        }
    }
}

impl DirFs {
    fn new(sys: &str, data: &str) -> Self {
        let data_path = PathBuf::from(data);
        let _ = fs::create_dir_all(data_path.join("data"));
        let _ = fs::create_dir_all(data_path.join("storage/emulated/0"));
        let _ = fs::create_dir_all(data_path.join("cache"));
        let _ = fs::create_dir_all(data_path.join("tmp"));
        Self {
            sys: PathBuf::from(sys),
            data: data_path,
            next: 1,
            files: BTreeMap::new(),
            maps: BTreeMap::new(),
        }
    }

    fn map_err(e: std::io::Error) -> i32 {
        e.raw_os_error().unwrap_or(EINVAL)
    }

    fn resolve(&self, path: &str) -> (PathBuf, bool) {
        let p = norm(path);
        if p == "/system"
            || p.starts_with("/system/")
            || p == "/apex"
            || p.starts_with("/apex/")
            || p.starts_with("/vendor")
            || p.starts_with("/product")
        {
            let mut cur = p;
            for _ in 0..4 {
                let full = self.sys.join(cur.trim_start_matches('/'));
                match fs::read_link(&full) {
                    Ok(t) if t.is_absolute() => cur = t.to_string_lossy().into_owned(),
                    Ok(t) => {
                        let dir = cur.rsplit_once('/').map_or("", |x| x.0).to_string();
                        cur = norm(&format!("{dir}/{}", t.to_string_lossy()));
                    }
                    Err(_) => break,
                }
            }
            return (self.sys.join(cur.trim_start_matches('/')), false);
        }
        let p = p.trim_start_matches('/');
        if p == "sdcard" || p.starts_with("sdcard/") {
            let rest = p.strip_prefix("sdcard").unwrap_or("").trim_start_matches('/');
            return (self.data.join("storage/emulated/0").join(rest), true);
        }
        for prefix in ["data", "storage", "cache", "tmp"] {
            if p == prefix || p.starts_with(&format!("{prefix}/")) {
                return (self.data.join(p), true);
            }
        }
        (self.sys.join(p), false)
    }

    fn meta_to_stat(m: &fs::Metadata) -> Stat {
        let kind = if m.is_dir() { S_DIR } else { S_REG };
        Stat {
            mode: kind | (m.mode() & 0o7777),
            size: m.len(),
            mtime: m.mtime() * 1000,
            ino: m.ino(),
            nlink: m.nlink() as u32,
        }
    }
}

impl Fs for DirFs {
    fn open(&mut self, path: &str, flags: i32, mode: u32) -> Result<u32, i32> {
        let (real, writable_root) = self.resolve(path);
        let acc = flags & 3;
        let wants_write = acc == 1 || acc == 2 || (flags & (O_CREAT | O_TRUNC)) != 0;
        if wants_write && !writable_root {
            return Err(EROFS);
        }
        if real.is_dir() {
            return Err(EISDIR);
        }
        let mut opts = OpenOptions::new();
        opts.read(acc == 0 || acc == 2);
        opts.write(acc == 1 || acc == 2);
        opts.append((flags & O_APPEND) != 0);
        opts.truncate((flags & O_TRUNC) != 0);
        if (flags & O_CREAT) != 0 {
            if let Some(parent) = real.parent() {
                let _ = fs::create_dir_all(parent);
            }
            opts.mode(if mode == 0 { 0o644 } else { mode });
            if (flags & O_EXCL) != 0 {
                opts.create_new(true);
            } else {
                opts.create(true);
            }
        }
        let f = opts.open(&real).map_err(Self::map_err)?;
        let h = self.next;
        self.next += 1;
        self.files.insert(h, (f, writable_root));
        Ok(h)
    }

    fn close(&mut self, h: u32) {
        self.files.remove(&h);
    }

    fn read(&mut self, h: u32, off: u64, b: &mut [u8]) -> Result<usize, i32> {
        let (f, _) = self.files.get_mut(&h).ok_or(EBADF)?;
        f.seek(SeekFrom::Start(off)).map_err(Self::map_err)?;
        f.read(b).map_err(Self::map_err)
    }

    fn write(&mut self, h: u32, off: u64, b: &[u8]) -> Result<usize, i32> {
        let (f, writable) = self.files.get_mut(&h).ok_or(EBADF)?;
        if !*writable {
            return Err(EACCES);
        }
        f.seek(SeekFrom::Start(off)).map_err(Self::map_err)?;
        f.write(b).map_err(Self::map_err)
    }

    fn fstat(&mut self, h: u32) -> Result<Stat, i32> {
        let (f, _) = self.files.get(&h).ok_or(EBADF)?;
        let m = f.metadata().map_err(Self::map_err)?;
        Ok(Self::meta_to_stat(&m))
    }

    fn stat(&mut self, path: &str, follow: bool) -> Result<Stat, i32> {
        let (real, _) = self.resolve(path);
        let m = if follow {
            fs::metadata(&real)
        } else {
            fs::symlink_metadata(&real)
        }
        .map_err(Self::map_err)?;
        Ok(Self::meta_to_stat(&m))
    }

    fn truncate(&mut self, h: u32, len: u64) -> Result<(), i32> {
        let (f, writable) = self.files.get_mut(&h).ok_or(EBADF)?;
        if !*writable {
            return Err(EACCES);
        }
        f.set_len(len).map_err(Self::map_err)
    }

    fn list(&mut self, path: &str) -> Result<Vec<String>, i32> {
        let (real, _) = self.resolve(path);
        if !real.is_dir() {
            return Err(if real.exists() { ENOTDIR } else { ENOENT });
        }
        let mut names = Vec::new();
        for ent in fs::read_dir(&real).map_err(Self::map_err)? {
            let ent = ent.map_err(Self::map_err)?;
            names.push(ent.file_name().to_string_lossy().into_owned());
        }
        Ok(names)
    }

    fn mkdir(&mut self, path: &str) -> Result<(), i32> {
        let (real, writable) = self.resolve(path);
        if !writable {
            return Err(EROFS);
        }
        if real.exists() {
            return Err(EEXIST);
        }
        fs::create_dir_all(&real).map_err(Self::map_err)
    }

    fn remove(&mut self, path: &str, dir: Option<bool>) -> Result<(), i32> {
        let (real, writable) = self.resolve(path);
        if !writable {
            return Err(EROFS);
        }
        if !real.exists() {
            return Err(ENOENT);
        }
        match dir {
            Some(true) => fs::remove_dir(&real).map_err(Self::map_err),
            Some(false) => fs::remove_file(&real).map_err(Self::map_err),
            None => {
                if real.is_dir() {
                    fs::remove_dir(&real).map_err(Self::map_err)
                } else {
                    fs::remove_file(&real).map_err(Self::map_err)
                }
            }
        }
    }

    fn rename(&mut self, a: &str, b: &str) -> Result<(), i32> {
        let (ra, wa) = self.resolve(a);
        let (rb, wb) = self.resolve(b);
        if !wa || !wb {
            return Err(EROFS);
        }
        fs::rename(&ra, &rb).map_err(Self::map_err)
    }

    fn map(
        &mut self,
        h: u32,
        off: u64,
        len: usize,
        write: bool,
        shared: bool,
    ) -> Result<*mut u8, i32> {
        if len == 0 {
            return Err(EINVAL);
        }
        let (f, _) = self.files.get(&h).ok_or(EBADF)?;
        let page_off = off & !4095;
        let delta = (off - page_off) as usize;
        let map_len = len + delta;
        let prot = PROT_READ | if write { PROT_WRITE } else { 0 };
        let flags = if shared { MAP_SHARED } else { MAP_PRIVATE };
        let base = unsafe {
            mmap(
                std::ptr::null_mut(),
                map_len,
                prot,
                flags,
                f.as_raw_fd(),
                page_off as i64,
            )
        };
        if base == MAP_FAILED {
            return Err(Self::map_err(std::io::Error::last_os_error()));
        }
        let ptr = unsafe { (base as *mut u8).add(delta) };
        if !write {
            note_file_map(base as *const u8, map_len);
            unsafe {
                madvise(base, map_len, MADV_RANDOM);
            }
            exact(base as usize, map_len);
        }
        self.maps.insert(ptr as usize, (base, map_len));
        Ok(ptr)
    }

    fn unmap(&mut self, p: *mut u8, _len: usize) {
        if let Some((base, map_len)) = self.maps.remove(&(p as usize)) {
            unnote_file_map(base as *const u8, map_len);
            unsafe {
                munmap(base, map_len);
            }
        }
    }

    fn set_mtime(&mut self, p: &str, ms: i64) -> Result<(), i32> {
        let f = File::open(self.resolve(p).0).map_err(Self::map_err)?;
        f.set_modified(UNIX_EPOCH + std::time::Duration::from_millis(ms.max(0) as u64))
            .map_err(Self::map_err)
    }

    fn set_mode(&mut self, p: &str, mode: u32) -> Result<(), i32> {
        let (real, w) = self.resolve(p);
        if !w {
            return Err(EROFS);
        }
        let m = fs::metadata(&real).map_err(Self::map_err)?;
        let mode = (mode & 0o755) | if m.is_dir() { 0o700 } else { 0 };
        if (m.mode() & 0o777) == mode {
            Ok(())
        } else {
            fs::set_permissions(&real, fs::Permissions::from_mode(mode)).map_err(Self::map_err)
        }
    }

    fn readlink(&mut self, p: &str) -> Result<String, i32> {
        let real = self.resolve(p).0;
        fs::read_link(real)
            .map(|t| t.to_string_lossy().into_owned())
            .map_err(Self::map_err)
    }

    fn mmap(
        &mut self,
        a: u64,
        n: usize,
        prot: i32,
        flags: i32,
        h: Option<u32>,
        off: u64,
    ) -> Result<u64, i32> {
        let fd = match h {
            Some(h) => self.files.get(&h).ok_or(EBADF)?.0.as_raw_fd(),
            None => -1,
        };
        let prot = prot & 3;
        let flags = if h.is_some()
            && (flags & 3) == 1
            && (prot & 2) == 0
            && (unsafe { libc::fcntl(fd, libc::F_GETFL) } & 3) == 0
        {
            (flags & !1) | 2
        } else {
            flags
        };
        let flags = (flags & !0x10_0000)
            | if (flags & 0x10) != 0 && !ours_guest(a as usize, a as usize + up(n)) {
                0x10_0000
            } else {
                0
            };
        let linux_flags = (flags & 0x10_007f)
            | if h.is_none() { libc::MAP_ANONYMOUS } else { 0 }
            | libc::MAP_NORESERVE;
        let p = unsafe { libc::mmap(a as *mut c_void, n, prot, linux_flags, fd, off as i64) };
        if p == MAP_FAILED {
            return Err(Self::map_err(std::io::Error::last_os_error()));
        }
        let clean = h.is_some() && (prot & 2) == 0;
        put_guest(
            p as usize,
            n,
            Some(GuestMap {
                end: 0,
                anon: h.is_none() && (flags & 2) != 0,
                clean,
                prot,
                private: (flags & 1) == 0,
            }),
        );
        if clean {
            unsafe {
                libc::madvise(p, n, libc::MADV_RANDOM);
            }
            exact(p as usize, up(n));
        }
        Ok(p as u64)
    }

    fn munmap(&mut self, a: u64, n: usize) {
        let l = carve_guest(&mut GUEST_MAPS.lock().unwrap(), a as usize, a as usize + up(n));
        for (k, m) in l {
            let len = m.end - k;
            unsafe {
                libc::munmap(k as *mut c_void, len);
            }
        }
    }

    fn mprotect(&mut self, a: u64, n: usize, p: i32) {
        let p = p & 3;
        let len = up(n);
        if !ours_guest(a as usize, a as usize + len) {
            return;
        }
        let l = {
            let mut t = GUEST_MAPS.lock().unwrap();
            let l = carve_guest(&mut t, a as usize, a as usize + len);
            for (k, m) in &l {
                let clean = m.clean && (p & 2) == 0;
                t.insert(*k, GuestMap { clean, prot: p, ..*m });
            }
            l
        };
        let _ = l;
        unsafe {
            libc::mprotect(a as *mut c_void, n, p);
        }
    }

    fn mremap(&mut self, a: u64, o: usize, n: usize, f: i32) -> Result<u64, i32> {
        let (x, o, n) = (a as usize, up(o), up(n));
        let p = unsafe { libc::mremap(a as *mut c_void, o, n, f & 1) };
        if p == MAP_FAILED {
            return Err(Self::map_err(std::io::Error::last_os_error()));
        }
        let old = carve_guest(&mut GUEST_MAPS.lock().unwrap(), x, x + o);
        let m = old.first().map(|entry| entry.1);
        put_guest(p as usize, n, m);
        Ok(p as u64)
    }

    fn move_to(&mut self, a: u64, o: usize, n: usize, to: u64) -> Result<u64, i32> {
        let (x, o, n, t) = (a as usize, up(o), up(n), to as usize);
        let p = unsafe {
            libc::mremap(
                x as *mut c_void,
                o,
                n,
                libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
                t as *mut c_void,
            )
        };
        if p == MAP_FAILED {
            return Err(Self::map_err(std::io::Error::last_os_error()));
        }
        let old = carve_guest(&mut GUEST_MAPS.lock().unwrap(), x, x + o);
        let m = old.first().map(|entry| entry.1);
        put_guest(t, n, m);
        Ok(to)
    }

    fn madvise(&mut self, a: u64, n: usize, k: i32) {
        let k = if k == 8 { 4 } else { k };
        if matches!(k, 0..=4 | 8 | 9) && ours_guest(a as usize, a as usize + up(n)) {
            unsafe {
                libc::madvise(a as *mut c_void, n, k);
            }
        }
    }

    fn zero(&mut self, a: u64, n: usize) -> bool {
        let (a, e) = (a as usize, a as usize + n);
        let ok = {
            let t = GUEST_MAPS.lock().unwrap();
            let mut at = a;
            for (_, m) in t
                .range(..=a)
                .next_back()
                .into_iter()
                .chain(t.range(a + 1..e))
            {
                if m.end <= at || !m.anon {
                    break;
                }
                at = m.end;
                if at >= e {
                    break;
                }
            }
            at >= e
        };
        ok && unsafe { libc::madvise(a as *mut c_void, n, libc::MADV_DONTNEED) == 0 }
    }

    fn mapped(&mut self, a: u64, n: usize) -> bool {
        let s = a & !4095;
        let e = (a + n as u64 + 4095) & !4095;
        let mut v = vec![0u8; ((e - s) / 4096) as usize];
        unsafe { libc::mincore(s as *mut c_void, (e - s) as usize, v.as_mut_ptr()) == 0 }
    }

    fn forget(&mut self, d: &'static [u8]) {
        forget_file_slice(d);
    }

    fn reclaim(&mut self, deep: bool, most: u64) -> (usize, usize, bool) {
        reclaim_memory(deep, most)
    }

    fn scan(&mut self, on: bool) {
        cold::scan(on)
    }

    fn look(&mut self, on: bool) {
        cold::peek(on)
    }

    fn back(&mut self, most: u64) -> bool {
        cold::back(most)
    }

    fn wake(&mut self, now: u64) {
        cold::wake(now)
    }

    fn go_on(&mut self, now: u64) {
        cold::go_on(now)
    }

    fn squeeze(&mut self, most: u64) -> u64 {
        cold::squeeze(most)
    }

    fn cool(&mut self, now: u64, round: u64, _java: usize, rest: bool, most: u64) {
        if round == 0 {
            cold::relax()
        } else if round == u64::MAX {
            cold::frames()
        } else {
            cold::step(now, round, _java, rest, most)
        }
    }

    fn fsync(&mut self, h: u32) {
        if let Some((f, true)) = self.files.get(&h) {
            enqueue_fsync(f.as_raw_fd());
        }
    }

    fn space(&self) -> (u64, u64) {
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        let Ok(cpath) = std::ffi::CString::new(self.data.to_string_lossy().as_bytes()) else {
            return (6 << 30, 16 << 30);
        };
        if unsafe { libc::statvfs(cpath.as_ptr(), &mut s) } != 0 {
            return (6 << 30, 16 << 30);
        }
        (
            (s.f_bavail as u64 * s.f_frsize as u64).min(64 << 30),
            (s.f_blocks as u64 * s.f_frsize as u64).min(128 << 30),
        )
    }
}

fn enqueue_fsync(fd: std::os::unix::io::RawFd) {
    use std::sync::mpsc::{sync_channel, SyncSender};
    use std::sync::OnceLock;
    static TX: OnceLock<SyncSender<libc::c_int>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = sync_channel::<libc::c_int>(128);
        let _ = std::thread::Builder::new()
            .name("fsync-bg".into())
            .stack_size(128 << 10)
            .spawn(move || {
                let mut batch: Vec<(u64, libc::c_int)> = Vec::with_capacity(32);
                while let Ok(first) = rx.recv() {
                    let push = |batch: &mut Vec<(u64, libc::c_int)>, d: libc::c_int| {
                        let mut st: libc::stat = unsafe { std::mem::zeroed() };
                        if unsafe { libc::fstat(d, &mut st) } != 0 {
                            unsafe { libc::close(d) };
                            return;
                        }
                        let ino = st.st_ino as u64;
                        if batch.iter().any(|&(i, _)| i == ino) {
                            unsafe { libc::close(d) };
                        } else {
                            batch.push((ino, d));
                        }
                    };
                    push(&mut batch, first);
                    while batch.len() < 32 {
                        match rx.try_recv() {
                            Ok(d) => push(&mut batch, d),
                            Err(_) => break,
                        }
                    }
                    for (_, d) in batch.drain(..) {
                        unsafe {
                            libc::fdatasync(d);
                            libc::close(d);
                        }
                    }
                }
            });
        tx
    });
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup >= 0 && tx.try_send(dup).is_err() {
        unsafe { libc::close(dup) };
    }
}

unsafe fn slice_str(ptr: *const u8, len: usize) -> Option<String> {
    if ptr.is_null() && len > 0 {
        return None;
    }
    let bytes = if len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(ptr, len) }
    };
    Some(String::from_utf8_lossy(bytes).into_owned())
}

unsafe fn write_err(msg: &str, err_buf: *mut u8, err_cap: usize, err_len_out: *mut usize) {
    let bytes = msg.as_bytes();
    let n = bytes.len().min(err_cap);
    if !err_buf.is_null() && n > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), err_buf, n);
        }
    }
    if !err_len_out.is_null() {
        unsafe {
            *err_len_out = n;
        }
    }
}

fn mmap_file_ro(path: &Path) -> Result<&'static [u8], String> {
    let f = File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let n = f
        .metadata()
        .map_err(|e| format!("failed to stat {}: {e}", path.display()))?
        .len() as usize;
    if n == 0 {
        return Ok(&[]);
    }
    let ptr = unsafe {
        mmap(
            std::ptr::null_mut(),
            n,
            PROT_READ,
            MAP_PRIVATE,
            f.as_raw_fd(),
            0,
        )
    };
    if ptr == MAP_FAILED {
        return Err(format!("mmap failed for {}", path.display()));
    }
    note_file_map(ptr as *const u8, n);
    exact(ptr as usize, n);
    unsafe {
        madvise(ptr, n, MADV_RANDOM);
        Ok(std::slice::from_raw_parts(ptr as *const u8, n))
    }
}

fn load_boot_dex(sys_dir: &str) -> Result<Vec<(String, &'static [u8])>, String> {
    let root = Path::new(sys_dir);
    if sys_dir.is_empty() || !root.is_dir() {
        return Err(format!("system image directory not found: {sys_dir}"));
    }
    let fw = root.join("system").join("framework");
    let mut boot: Vec<(String, &'static [u8])> = Vec::new();
    let own_dex = fw.join("tinydroid.dex");
    let own_jar = fw.join("tinydroid.jar");
    if own_dex.is_file() {
        boot.push((
            "/system/framework/tinydroid.jar".to_string(),
            mmap_file_ro(&own_dex)?,
        ));
    } else if own_jar.is_file() {
        boot.push((
            "/system/framework/tinydroid.jar".to_string(),
            mmap_file_ro(&own_jar)?,
        ));
    }
    let mut found_dex = false;
    for i in 1.. {
        let name = if i == 1 {
            "classes.dex".to_string()
        } else {
            format!("classes{i}.dex")
        };
        let p = fw.join(&name);
        if !p.is_file() {
            break;
        }
        boot.push(("/system/framework/framework.jar".to_string(), mmap_file_ro(&p)?));
        found_dex = true;
    }
    if !found_dex {
        return Err(format!("no boot classes.dex found under {}", fw.display()));
    }
    Ok(boot)
}

fn base64_encode(d: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((d.len() + 2) / 3 * 4);
    for c in d.chunks(3) {
        let n = ((c[0] as u32) << 16)
            | ((*c.get(1).unwrap_or(&0) as u32) << 8)
            | (*c.get(2).unwrap_or(&0) as u32);
        for i in 0..4 {
            if i <= c.len() {
                out.push(TABLE[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[no_mangle]
pub extern "C" fn microdroid_abi_version() -> u32 {
    21
}

#[cfg(not(test))]
extern "C" {
    fn microdroid_blood_certs_sig_block(
        block_ptr: *const u8,
        block_len: usize,
        scheme_out: *mut u32,
        out_ptr: *mut u8,
        out_cap: usize,
        out_len: *mut usize,
    ) -> i32;
    fn microdroid_blood_certs_pkcs7(
        d_ptr: *const u8,
        d_len: usize,
        out_ptr: *mut u8,
        out_cap: usize,
        out_len: *mut usize,
    ) -> i32;
    fn microdroid_blood_lang_seek(
        file_ptr: *const u8,
        file_len: usize,
        en_ptr: *const u8,
        en_len: usize,
        out_start: *mut u64,
        out_len: *mut u64,
    ) -> i32;
    fn microdroid_blood_lang_form(
        rule_ptr: *const u8,
        rule_len: usize,
        n_ptr: *const u8,
        n_len: usize,
    ) -> u64;
    fn microdroid_blood_lang_fill(
        t_ptr: *const u8,
        t_len: usize,
        rule_ptr: *const u8,
        rule_len: usize,
        args_ptr: *const u8,
        args_len: usize,
        out_ptr: *mut u8,
        out_cap: usize,
        out_len: *mut usize,
    ) -> i32;
    fn microdroid_blood_casing_turn(
        old_ptr: *const u16,
        old_len: usize,
        up: u8,
        lang_ptr: *const u8,
        lang_len: usize,
        out_ptr: *mut u16,
        out_cap: usize,
        out_len: *mut usize,
    ) -> i32;
    fn microdroid_blood_zone_date(s: i64, out_ptr: *mut i64, out_len: usize) -> i32;
    fn microdroid_blood_zone_rules(
        d_ptr: *const u8,
        d_len: usize,
        name_ptr: *const u8,
        name_len: usize,
        at: i64,
        out_from: *mut i64,
        out_to: *mut i64,
        out_off: *mut i64,
        out_short: *mut u8,
        out_short_cap: usize,
        out_short_len: *mut usize,
    ) -> i32;
    fn microdroid_blood_zone_near(
        m: i32,
        out_ptr: *mut u8,
        out_cap: usize,
        out_len: *mut usize,
    ) -> i32;
    fn microdroid_blood_inflate_whole(
        src_ptr: *const u8,
        src_len: usize,
        most: u64,
        out_ptr: *mut u8,
        out_cap: usize,
        out_len: *mut usize,
    ) -> i32;
    fn microdroid_blood_crypto_compress(
        kind: u8,
        h_ptr: *mut u64,
        h_len: usize,
        blocks_ptr: *const u8,
        blocks_len: usize,
    ) -> i32;
    fn microdroid_blood_aes_enc(rk_ptr: *const u8, rk_len: usize, blk_ptr: *mut u8, blk_len: usize) -> i32;
    fn microdroid_blood_aes_dec(rk_ptr: *const u8, rk_len: usize, blk_ptr: *mut u8, blk_len: usize) -> i32;
    fn microdroid_blood_aes_ctr(
        rk_ptr: *const u8, rk_len: usize,
        iv_ptr: *mut u8, iv_len: usize,
        d_ptr: *mut u8, d_len: usize,
        inc32: u8,
    ) -> i32;
    fn microdroid_blood_aes_gcm(
        rk_ptr: *const u8, rk_len: usize,
        nonce_ptr: *const u8, nonce_len: usize,
        ad_ptr: *const u8, ad_len: usize,
        d_ptr: *mut u8, d_len: usize,
        seal: u8,
        tag_ptr: *mut u8, tag_len: usize,
    ) -> i32;
    fn microdroid_blood_zip_end(d_ptr: *const u8, d_len: usize, out_eocd: *mut u64) -> i32;
    fn microdroid_blood_zip_parse(
        d_ptr: *const u8, d_len: usize,
        out_cd: *mut u64,
        out_count: *mut u32,
        tab_ptr: *mut u32, tab_len: usize,
        order_ptr: *mut u32, order_len: usize,
    ) -> i32;
    fn microdroid_blood_zip_find(
        d_ptr: *const u8, d_len: usize,
        tab_ptr: *const u32, tab_len: usize,
        name_ptr: *const u8, name_len: usize,
        out_off: *mut u64,
    ) -> i32;
    fn microdroid_blood_vfs_norm(p_ptr: *const u8, p_len: usize, out_ptr: *mut u8, out_cap: usize, out_len: *mut usize) -> i32;
    fn microdroid_blood_watch_canon(p_ptr: *const u8, p_len: usize, out_ptr: *mut u8, out_cap: usize, out_len: *mut usize) -> i32;
    fn microdroid_blood_links_canon(p_ptr: *const u8, p_len: usize, out_ptr: *mut u8, out_cap: usize, out_len: *mut usize) -> i32;
    fn microdroid_blood_links_ino(p_ptr: *const u8, p_len: usize) -> u64;
    fn microdroid_blood_robot_flag(m_ptr: *const u8, m_len: usize) -> i32;
    fn microdroid_blood_near_validate(b_ptr: *const u8, b_len: usize) -> i32;
    fn microdroid_blood_near_differs(
        old_ptr: *const u8,
        old_len: usize,
        new_ptr: *const u8,
        new_len: usize,
    ) -> i32;
    fn microdroid_blood_near_merge(
        now_ptr: *const u8,
        now_len: usize,
        old_ptr: *const u8,
        old_len: usize,
        count: u8,
        most0: u32,
        most1: u32,
        out_ptr: *mut u8,
        out_cap: usize,
        out_len: *mut usize,
    ) -> i32;
    fn microdroid_blood_wav_blocks(
        kind: u32,
        bits: u32,
        ch: u32,
        d_ptr: *const u8,
        d_len: usize,
        coef_ptr: *const i32,
        coef_len: usize,
        out_ptr: *mut i16,
        out_cap: usize,
        out_len: *mut usize,
    ) -> i32;
}

#[no_mangle]
pub extern "C" fn microdroid_register_blood_core() -> u8 {
    #[cfg(not(test))]
    {
        tinydroid_core::certs::register_blood(
            microdroid_blood_certs_sig_block,
            microdroid_blood_certs_pkcs7,
        );
        tinydroid_core::lang::register_blood(
            microdroid_blood_lang_seek,
            microdroid_blood_lang_form,
            microdroid_blood_lang_fill,
        );
        tinydroid_core::casing::register_blood(microdroid_blood_casing_turn);
        tinydroid_core::zone::register_blood(
            microdroid_blood_zone_date,
            microdroid_blood_zone_rules,
            microdroid_blood_zone_near,
        );
        tinydroid_core::inflate::register_blood(microdroid_blood_inflate_whole);
        tinydroid_core::crypto::register_blood(microdroid_blood_crypto_compress);
        tinydroid_core::crypto::register_blood_aes(
            microdroid_blood_aes_enc,
            microdroid_blood_aes_dec,
            microdroid_blood_aes_ctr,
            microdroid_blood_aes_gcm,
        );
        tinydroid_core::zip::register_blood(
            microdroid_blood_zip_end,
            microdroid_blood_zip_parse,
            microdroid_blood_zip_find,
        );
        tinydroid_core::vfs::register_blood_norm(microdroid_blood_vfs_norm);
        tinydroid_core::watch::register_blood_canon(microdroid_blood_watch_canon);
        tinydroid_core::links::register_blood(microdroid_blood_links_canon, microdroid_blood_links_ino);
        tinydroid_core::robot::register_blood(microdroid_blood_robot_flag);
        tinydroid_core::near::register_blood(
            microdroid_blood_near_validate,
            microdroid_blood_near_differs,
            microdroid_blood_near_merge,
        );
        tinydroid_core::sound::wav::register_blood(microdroid_blood_wav_blocks);
        u8::from(
            tinydroid_core::certs::blood_active()
                && tinydroid_core::lang::blood_active()
                && tinydroid_core::casing::blood_active()
                && tinydroid_core::zone::blood_active()
                && tinydroid_core::inflate::blood_active()
                && tinydroid_core::crypto::blood_active()
                && tinydroid_core::zip::blood_active()
                && tinydroid_core::vfs::blood_norm_active()
                && tinydroid_core::watch::blood_canon_active()
                && tinydroid_core::links::blood_active()
                && tinydroid_core::robot::blood_active()
                && tinydroid_core::near::blood_active()
                && tinydroid_core::sound::wav::blood_active(),
        )
    }
    #[cfg(test)]
    {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_wav_decode(
    data_ptr: *const u8,
    data_len: usize,
    out_rate: *mut u32,
    out_ch: *mut u32,
    out_samples: *mut i16,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    if data_len > 0 && data_ptr.is_null() {
        return -1;
    }
    let data = if data_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(data_ptr, data_len) }
    };
    let Some((info, samples)) = tinydroid_core::sound::wav::decode_wav(data) else {
        return -1;
    };
    if !out_rate.is_null() {
        unsafe { *out_rate = info.rate };
    }
    if !out_ch.is_null() {
        unsafe { *out_ch = info.ch };
    }
    if !out_len.is_null() {
        unsafe { *out_len = samples.len() };
    }
    if samples.len() > out_cap {
        return -2;
    }
    if !out_samples.is_null() && !samples.is_empty() {
        unsafe {
            std::ptr::copy_nonoverlapping(samples.as_ptr(), out_samples, samples.len());
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_near_validate(b_ptr: *const u8, b_len: usize) -> i32 {
    if b_len > 0 && b_ptr.is_null() {
        return -1;
    }
    let b = if b_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(b_ptr, b_len) }
    };
    tinydroid_core::near::validate_mgt2(b)
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_near_differs(
    old_ptr: *const u8,
    old_len: usize,
    new_ptr: *const u8,
    new_len: usize,
) -> i32 {
    if (old_len > 0 && old_ptr.is_null()) || (new_len > 0 && new_ptr.is_null()) {
        return -1;
    }
    let o = if old_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(old_ptr, old_len) }
    };
    let n = if new_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(new_ptr, new_len) }
    };
    tinydroid_core::near::differs_mgt2(o, n)
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_near_merge(
    now_ptr: *const u8,
    now_len: usize,
    old_ptr: *const u8,
    old_len: usize,
    count: u8,
    most0: u32,
    most1: u32,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    if (now_len > 0 && now_ptr.is_null()) || (old_len > 0 && old_ptr.is_null()) {
        return -1;
    }
    let now_b = if now_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(now_ptr, now_len) }
    };
    let old_b = if old_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(old_ptr, old_len) }
    };
    let Some(res) = tinydroid_core::near::merge_mgt2(
        now_b,
        old_b,
        count != 0,
        [most0 as usize, most1 as usize],
    ) else {
        return -1;
    };
    if !out_len.is_null() {
        unsafe { *out_len = res.len() };
    }
    if res.len() > out_cap {
        return -2;
    }
    if !out_buf.is_null() && !res.is_empty() {
        unsafe {
            std::ptr::copy_nonoverlapping(res.as_ptr(), out_buf, res.len());
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_robot_axml_flag(m_ptr: *const u8, m_len: usize) -> i32 {
    if m_len > 0 && m_ptr.is_null() {
        return -1;
    }
    let m = if m_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(m_ptr, m_len) }
    };
    match tinydroid_core::robot::flag_axml(m) {
        Some(true) => 1,
        Some(false) => 0,
        None => -1,
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_robot_apk_debuggable(
    path_ptr: *const u8,
    path_len: usize,
) -> i32 {
    let Some(path) = (unsafe { slice_str(path_ptr, path_len) }) else {
        return -1;
    };
    let Ok(data) = std::fs::read(&path) else {
        return -2;
    };
    let leaked: &'static [u8] = Box::leak(data.into_boxed_slice());
    let dbg = tinydroid_core::robot::apk_debuggable(leaked);
    unsafe { drop(Box::from_raw(leaked as *const [u8] as *mut [u8])) };
    i32::from(dbg)
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_path_canon(
    mode: u8,
    p_ptr: *const u8,
    p_len: usize,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    let Some(p) = (unsafe { slice_str(p_ptr, p_len) }) else {
        return -1;
    };
    let res = match mode {
        0 => tinydroid_core::vfs::norm(&p),
        1 => tinydroid_core::watch::canon(&p),
        2 => tinydroid_core::links::canon_path(&p),
        _ => return -1,
    };
    let bytes = res.as_bytes();
    if !out_len.is_null() {
        unsafe { *out_len = bytes.len() };
    }
    if bytes.len() > out_cap {
        return -2;
    }
    if !out_buf.is_null() && !bytes.is_empty() {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, bytes.len());
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_zip_read_entry(
    path_ptr: *const u8,
    path_len: usize,
    entry_ptr: *const u8,
    entry_len: usize,
    out_count: *mut u32,
    out_size: *mut u32,
) -> i32 {
    let Some(path) = (unsafe { slice_str(path_ptr, path_len) }) else {
        return -1;
    };
    let Some(entry) = (unsafe { slice_str(entry_ptr, entry_len) }) else {
        return -1;
    };
    let Ok(data) = std::fs::read(&path) else {
        return -2;
    };
    let leaked: &'static [u8] = Box::leak(data.into_boxed_slice());
    let res = tinydroid_core::zip::Zip::parse(leaked, &path).and_then(|z| {
        let count = z.count;
        let bytes = z.read(&entry)?;
        Some((count, bytes.len() as u32))
    });
    unsafe { drop(Box::from_raw(leaked as *const [u8] as *mut [u8])) };
    let Some((count, size)) = res else {
        return -3;
    };
    if !out_count.is_null() {
        unsafe { *out_count = count };
    }
    if !out_size.is_null() {
        unsafe { *out_size = size };
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_crypto_aes_block(
    key_ptr: *const u8,
    key_len: usize,
    blk_ptr: *mut u8,
    blk_len: usize,
    enc: u8,
) -> i32 {
    if key_ptr.is_null() || blk_ptr.is_null() || blk_len < 16 || (key_len != 16 && key_len != 24 && key_len != 32) {
        return -1;
    }
    let key = unsafe { std::slice::from_raw_parts(key_ptr, key_len) };
    let mut b = [0u8; 16];
    unsafe { std::ptr::copy_nonoverlapping(blk_ptr, b.as_mut_ptr(), 16) };
    let aes = tinydroid_core::crypto::Aes::new(key);
    if enc != 0 {
        aes.enc(&mut b);
    } else {
        aes.dec(&mut b);
    }
    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), blk_ptr, 16) };
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_crypto_aes_gcm(
    key_ptr: *const u8,
    key_len: usize,
    nonce_ptr: *const u8,
    nonce_len: usize,
    ad_ptr: *const u8,
    ad_len: usize,
    data_ptr: *mut u8,
    data_len: usize,
    seal: u8,
    tag_ptr: *mut u8,
    tag_len: usize,
) -> i32 {
    if key_ptr.is_null() || tag_ptr.is_null() || tag_len < 16 || (key_len != 16 && key_len != 24 && key_len != 32) {
        return -1;
    }
    let key = unsafe { std::slice::from_raw_parts(key_ptr, key_len) };
    let nonce = if nonce_len == 0 || nonce_ptr.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(nonce_ptr, nonce_len) } };
    let ad = if ad_len == 0 || ad_ptr.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(ad_ptr, ad_len) } };
    let data = if data_len == 0 || data_ptr.is_null() { &mut [] } else { unsafe { std::slice::from_raw_parts_mut(data_ptr, data_len) } };
    let aes = tinydroid_core::crypto::Aes::new(key);
    let tag = aes.gcm(nonce, ad, data, seal != 0);
    unsafe { std::ptr::copy_nonoverlapping(tag.as_ptr(), tag_ptr, 16) };
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_crypto_hash(
    kind: u8,
    data_ptr: *const u8,
    data_len: usize,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    if data_len > 0 && data_ptr.is_null() {
        return -1;
    }
    let data = if data_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(data_ptr, data_len) }
    };
    let mut h = tinydroid_core::crypto::Hash::new(kind);
    h.update(data);
    let res = h.finish();
    if !out_len.is_null() {
        unsafe { *out_len = res.len() };
    }
    if res.len() > out_cap {
        return -2;
    }
    if !out_buf.is_null() && !res.is_empty() {
        unsafe {
            std::ptr::copy_nonoverlapping(res.as_ptr(), out_buf, res.len());
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_crypto_hmac_sha256(
    key_ptr: *const u8,
    key_len: usize,
    data_ptr: *const u8,
    data_len: usize,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    if (key_len > 0 && key_ptr.is_null()) || (data_len > 0 && data_ptr.is_null()) {
        return -1;
    }
    let key = if key_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(key_ptr, key_len) }
    };
    let data = if data_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(data_ptr, data_len) }
    };
    let mut m = tinydroid_core::crypto::Hmac::new(tinydroid_core::crypto::SHA256, key);
    m.update(data);
    let res = m.finish();
    if !out_len.is_null() {
        unsafe { *out_len = res.len() };
    }
    if res.len() > out_cap {
        return -2;
    }
    if !out_buf.is_null() && !res.is_empty() {
        unsafe {
            std::ptr::copy_nonoverlapping(res.as_ptr(), out_buf, res.len());
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_inflate_whole(
    src_ptr: *const u8,
    src_len: usize,
    most: u64,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    if src_len > 0 && src_ptr.is_null() {
        return -1;
    }
    let src = if src_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(src_ptr, src_len) }
    };
    let Some(res) = tinydroid_core::inflate::whole(src, most as usize) else {
        return -1;
    };
    if !out_len.is_null() {
        unsafe { *out_len = res.len() };
    }
    if res.len() > out_cap {
        return -2;
    }
    if !out_buf.is_null() && !res.is_empty() {
        unsafe {
            std::ptr::copy_nonoverlapping(res.as_ptr(), out_buf, res.len());
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_zone_lookup(
    path_ptr: *const u8,
    path_len: usize,
    name_ptr: *const u8,
    name_len: usize,
    at: i64,
    out_off: *mut i64,
    out_short: *mut u8,
    out_short_cap: usize,
    out_short_len: *mut usize,
) -> i32 {
    let Some(path) = (unsafe { slice_str(path_ptr, path_len) }) else {
        return -1;
    };
    let Some(name) = (unsafe { slice_str(name_ptr, name_len) }) else {
        return -1;
    };
    let Ok(data) = std::fs::read(&path) else {
        return -2;
    };
    let Some(z) = tinydroid_core::zone::rules(&data, &name, at) else {
        return -3;
    };
    if !out_off.is_null() {
        unsafe { *out_off = z.off };
    }
    let bytes = z.short.as_bytes();
    let n = bytes.len().min(out_short_cap);
    if !out_short.is_null() && n > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_short, n);
        }
    }
    if !out_short_len.is_null() {
        unsafe { *out_short_len = n };
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_casing_turn_utf8(
    s_ptr: *const u8,
    s_len: usize,
    up: u8,
    lang_ptr: *const u8,
    lang_len: usize,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    let Some(s) = (unsafe { slice_str(s_ptr, s_len) }) else {
        return -1;
    };
    let lang = (unsafe { slice_str(lang_ptr, lang_len) }).unwrap_or_else(|| "en".to_string());
    let u16s: Vec<u16> = s.encode_utf16().collect();
    let turned = tinydroid_core::casing::turn(&u16s, up != 0, &lang);
    let out_s = String::from_utf16_lossy(&turned);
    let bytes = out_s.as_bytes();
    let n = bytes.len().min(out_cap);
    if !out_buf.is_null() && n > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, n);
        }
    }
    if !out_len.is_null() {
        unsafe { *out_len = n };
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_lang_fill(
    t_ptr: *const u8,
    t_len: usize,
    args_ptr: *const u8,
    args_len: usize,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    let Some(t) = (unsafe { slice_str(t_ptr, t_len) }) else {
        return -1;
    };
    let args_s = (unsafe { slice_str(args_ptr, args_len) }).unwrap_or_default();
    let args: Vec<&str> = if args_s.is_empty() {
        vec![]
    } else {
        args_s.split('\u{1}').collect()
    };
    let formatted = tinydroid_core::lang::fill(&t, &args);
    let bytes = formatted.as_bytes();
    let n = bytes.len().min(out_cap);
    if !out_buf.is_null() && n > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, n);
        }
    }
    if !out_len.is_null() {
        unsafe { *out_len = n };
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_certs_read_apk(
    path_ptr: *const u8,
    path_len: usize,
    scheme_out: *mut u32,
    count_out: *mut u32,
    first_len_out: *mut u32,
) -> i32 {
    let Some(path) = (unsafe { slice_str(path_ptr, path_len) }) else {
        return -1;
    };
    let Ok(data) = std::fs::read(&path) else {
        return -2;
    };
    let leaked: &'static [u8] = Box::leak(data.into_boxed_slice());
    let Some(z) = tinydroid_core::zip::Zip::parse(leaked, &path) else {
        unsafe { drop(Box::from_raw(leaked as *const [u8] as *mut [u8])) };
        return -3;
    };
    let res = tinydroid_core::certs::read(&z);
    unsafe { drop(Box::from_raw(leaked as *const [u8] as *mut [u8])) };
    let Some((scheme, certs)) = res else {
        return -4;
    };
    if !scheme_out.is_null() {
        unsafe { *scheme_out = scheme };
    }
    if !count_out.is_null() {
        unsafe { *count_out = certs.len() as u32 };
    }
    if !first_len_out.is_null() {
        unsafe { *first_len_out = certs.first().map_or(0, |c| c.len() as u32) };
    }
    0
}

#[no_mangle]
pub extern "C" fn microdroid_fd_cloexec(fd: i32) {
    if fd >= 0 {
        unsafe {
            fcntl(fd, F_SETFD, FD_CLOEXEC);
        }
        tune_tcp_fd(fd);
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_exec_self(
    handle: *mut c_void,
    sys_ptr: *const u8,
    sys_len: usize,
    apk_ptr: *const u8,
    apk_len: usize,
    port: u16,
    w: i32,
    h: i32,
    dpi: i32,
    ram_mb: u32,
    budget_mb: u32,
    net: u8,
    fps: u32,
    lfd: i32,
    cfd: i32,
    audio_on: u8,
) -> i32 {
    tinydroid_core::hands::halt();
    if !handle.is_null() {
        let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
        m.machine.vm.ext.files.fs.sync();
    }
    let Some(sys) = (unsafe { slice_str(sys_ptr, sys_len) }) else {
        return -1;
    };
    let Some(apk) = (unsafe { slice_str(apk_ptr, apk_len) }) else {
        return -1;
    };
    if lfd >= 0 {
        unsafe {
            fcntl(lfd, F_SETFD, 0);
        }
    }
    if cfd >= 0 {
        unsafe {
            fcntl(cfd, F_SETFD, 0);
        }
    }
    let mut args = vec![
        "--sys".to_string(),
        sys,
        "--serve".to_string(),
        port.to_string(),
        "--size".to_string(),
        format!("{w}x{h}"),
        "--dpi".to_string(),
        dpi.to_string(),
        "--ram".to_string(),
        ram_mb.to_string(),
        "--budget".to_string(),
        budget_mb.to_string(),
        "--ws-fds".to_string(),
        format!("{lfd},{cfd},{audio_on}"),
    ];
    if net != 0 {
        args.push("--net".to_string());
    }
    if fps > 0 {
        args.push("--fps".to_string());
        args.push(fps.to_string());
    }
    if !apk.is_empty() {
        args.push("--app".to_string());
        args.push(apk);
    }
    if let Ok(g) = DATA_DIR_OVERRIDE.lock() {
        if let Some(dir) = g.as_ref().filter(|s| !s.is_empty()) {
            args.push("--data".to_string());
            args.push(dir.clone());
        }
    }
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new("/proc/self/exe")
        .args(&args)
        .exec();
    let _ = writeln!(std::io::stderr(), "exec_self failed: {err}");
    -1
}

static DATA_DIR_OVERRIDE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn resolve_data_dir() -> String {
    if let Ok(g) = DATA_DIR_OVERRIDE.lock() {
        if let Some(s) = g.as_ref().filter(|s| !s.is_empty()) {
            return s.clone();
        }
    }
    if let Ok(s) = std::env::var("MICRODROID_DATA") {
        if !s.is_empty() {
            return s;
        }
    }
    if let Ok(s) = std::env::var("XDG_DATA_HOME") {
        if !s.is_empty() {
            return format!("{}/microdroid", s.trim_end_matches('/'));
        }
    }
    if let Ok(s) = std::env::var("HOME") {
        if !s.is_empty() {
            return format!("{}/.local/share/microdroid", s.trim_end_matches('/'));
        }
    }
    "/tmp/microdroid-blood-data".to_string()
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_set_data_dir(ptr: *const u8, len: usize) -> i32 {
    let mut g = DATA_DIR_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner());
    if ptr.is_null() || len == 0 {
        *g = None;
        return 0;
    }
    let Some(s) = (unsafe { slice_str(ptr, len) }) else {
        return -1;
    };
    *g = if s.is_empty() { None } else { Some(s) };
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_data_dir(
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> i32 {
    let dir = resolve_data_dir();
    let bytes = dir.as_bytes();
    let n = bytes.len().min(cap);
    if !buf.is_null() && n > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, n);
        }
    }
    if !out_len.is_null() {
        unsafe { *out_len = n };
    }
    0
}

#[no_mangle]
pub extern "C" fn microdroid_config_default() -> MicrodroidConfig {
    let c = Config::default();
    MicrodroidConfig {
        w: c.w,
        h: c.h,
        dpi: c.dpi,
        ram_mb: c.ram_mb,
        budget_mb: c.budget_mb,
        net: u8::from(c.net),
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_ws_accept_key(
    key_ptr: *const u8,
    key_len: usize,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    let Some(key) = (unsafe { slice_str(key_ptr, key_len) }) else {
        return -1;
    };
    let mut h = tinydroid_core::crypto::Hash::new(tinydroid_core::crypto::SHA1);
    h.update(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
    let accept = base64_encode(&h.finish());
    let bytes = accept.as_bytes();
    if out_buf.is_null() || out_cap < bytes.len() {
        if !out_len.is_null() {
            unsafe { *out_len = bytes.len() };
        }
        return -1;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, bytes.len());
        if !out_len.is_null() {
            *out_len = bytes.len();
        }
    }
    0
}

#[no_mangle]
pub extern "C" fn microdroid_poll_fds(fd1: i32, fd2: i32, want_write: u8, timeout_ns: u64) -> i32 {
    if fd2 >= 0 {
        let prev = LAST_NODELAY_FD.load(std::sync::atomic::Ordering::Relaxed);
        if prev != fd2 {
            tune_tcp_fd(fd2);
            LAST_NODELAY_FD.store(fd2, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let mut fds = [
        libc::pollfd { fd: -1, events: 0, revents: 0 },
        libc::pollfd { fd: -1, events: 0, revents: 0 },
        libc::pollfd { fd: -1, events: 0, revents: 0 },
        libc::pollfd { fd: -1, events: 0, revents: 0 },
    ];
    let mut nfds = 0usize;
    if fd1 >= 0 {
        fds[nfds] = libc::pollfd { fd: fd1, events: POLLIN, revents: 0 };
        nfds += 1;
    }
    if fd2 >= 0 {
        fds[nfds] = libc::pollfd {
            fd: fd2,
            events: POLLIN | if want_write != 0 { POLLOUT } else { 0 },
            revents: 0,
        };
        nfds += 1;
    }
    let bell = net::bell_fd();
    if bell >= 0 {
        fds[nfds] = libc::pollfd { fd: bell, events: POLLIN, revents: 0 };
        nfds += 1;
    }
    let hands = net::hands_fd();
    let hands_idx = if hands >= 0 {
        let i = nfds;
        fds[nfds] = libc::pollfd { fd: hands, events: POLLIN, revents: 0 };
        nfds += 1;
        Some(i)
    } else {
        None
    };
    let capped = timeout_ns.min(1_000_000_000);
    let ts = libc::timespec {
        tv_sec: (capped / 1_000_000_000) as _,
        tv_nsec: (capped % 1_000_000_000) as _,
    };
    let mut ret = 0i32;
    tinydroid_core::hands::sleep(|| {
        ret = unsafe { libc::ppoll(fds.as_mut_ptr(), nfds as libc::nfds_t, &ts, std::ptr::null()) };
        if let Some(i) = hands_idx {
            if fds[i].revents != 0 {
                net::drain_hands();
            }
        }
    });
    ret
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_mem_status(
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> i32 {
    let (rss_kb, _, dirty_kb, _) = proc_usage();
    let msg = if rss_kb > 0 {
        format!(
            "mem {} MB RAM ({} MB private)",
            (rss_kb + 512) >> 10,
            (dirty_kb + 512) >> 10
        )
    } else {
        let (r, _) = proc_resident();
        format!("mem {} MB RAM", (r + 512) >> 10)
    };
    let bytes = msg.as_bytes();
    let n = bytes.len().min(cap);
    if !buf.is_null() && n > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, n);
        }
    }
    if !out_len.is_null() {
        unsafe { *out_len = n };
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_vm_create(vtable: *const MicrodroidHostVtable) -> *mut c_void {
    let vt = if vtable.is_null() {
        MicrodroidHostVtable::default()
    } else {
        unsafe { *vtable }
    };
    let host = Box::new(CAbiHost::new(
        vt,
        None,
        Rc::new(RefCell::new(Vec::new())),
        Rc::new(RefCell::new(None)),
        Rc::new(Cell::new((720, 1280))),
        Rc::new(Cell::new(true)),
        None,
        Rc::new(Cell::new(false)),
        false,
        resolve_data_dir(),
    ));
    let vm = Vm::new(host);
    Box::into_raw(vm) as *mut c_void
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_vm_log(
    handle: *mut c_void,
    prio: i32,
    tag_ptr: *const u8,
    tag_len: usize,
    msg_ptr: *const u8,
    msg_len: usize,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let Some(tag) = (unsafe { slice_str(tag_ptr, tag_len) }) else {
        return -1;
    };
    let Some(msg) = (unsafe { slice_str(msg_ptr, msg_len) }) else {
        return -1;
    };
    let vm = unsafe { &mut *(handle as *mut Vm) };
    vm.log(prio, &tag, &msg);
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_vm_destroy(handle: *mut c_void) {
    if !handle.is_null() {
        unsafe {
            drop(Box::from_raw(handle as *mut Vm));
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_create(
    cfg: *const MicrodroidConfig,
    sys_ptr: *const u8,
    sys_len: usize,
    vtable: *const MicrodroidHostVtable,
    err_buf: *mut u8,
    err_cap: usize,
    err_len_out: *mut usize,
) -> *mut c_void {
    let Some(sys_dir) = (unsafe { slice_str(sys_ptr, sys_len) }) else {
        unsafe { write_err("invalid sys_dir pointer", err_buf, err_cap, err_len_out) };
        return std::ptr::null_mut();
    };
    let boot = match load_boot_dex(&sys_dir) {
        Ok(b) => b,
        Err(e) => {
            unsafe { write_err(&e, err_buf, err_cap, err_len_out) };
            return std::ptr::null_mut();
        }
    };
    jit::init();
    init_binary_maps();
    let _ = microdroid_register_blood_core();
    let data_dir = resolve_data_dir();
    let prefs = fs::read_to_string(format!("{data_dir}/data/system/prefs")).unwrap_or_default();
    let mut config = Config::default();
    config.cache = "/data/cache".to_string();
    config.here(host_languages(), host_zone(), None, &prefs);
    if !cfg.is_null() {
        let c = unsafe { *cfg };
        config.w = c.w;
        config.h = c.h;
        config.dpi = c.dpi;
        config.ram_mb = c.ram_mb;
        config.budget_mb = c.budget_mb;
        config.net = c.net != 0;
    }
    let vt = if vtable.is_null() {
        MicrodroidHostVtable::default()
    } else {
        unsafe { *vtable }
    };
    let frames = Rc::new(RefCell::new(VecDeque::new()));
    let spare = Rc::new(RefCell::new(Vec::new()));
    let native_win = Rc::new(RefCell::new(None));
    let screen = Rc::new(Cell::new((config.w, config.h)));
    let ready = Rc::new(Cell::new(true));
    let audio = Rc::new(RefCell::new(Vec::new()));
    let audio_on = Rc::new(Cell::new(false));
    let fs = Box::new(DirFs::new(&sys_dir, &data_dir));
    let host = Box::new(CAbiHost::new(
        vt,
        Some(Rc::clone(&frames)),
        Rc::clone(&spare),
        Rc::clone(&native_win),
        Rc::clone(&screen),
        Rc::clone(&ready),
        Some(Rc::clone(&audio)),
        Rc::clone(&audio_on),
        config.net,
        data_dir,
    ));
    match Machine::new(host, fs, &boot, &config) {
        Ok(machine) => {
            if std::env::var("MICRODROID_NOPACK").map_or(true, |v| v != "1") {
                cold::start(machine.vm.heap.base);
                if std::thread::available_parallelism().map_or(1, |n| n.get()) > 1 {
                    cold::aside();
                }
            }
            Box::into_raw(Box::new(MicrodroidMachine {
                machine,
                frames,
                spare,
                native_win,
                screen,
                ready,
                audio,
                audio_on,
                events: VecDeque::new(),
            })) as *mut c_void
        }
        Err(e) => {
            unsafe { write_err(&e, err_buf, err_cap, err_len_out) };
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_open(
    handle: *mut c_void,
    apk_ptr: *const u8,
    apk_len: usize,
    err_buf: *mut u8,
    err_cap: usize,
    err_len_out: *mut usize,
) -> i32 {
    if handle.is_null() {
        unsafe { write_err("null machine handle", err_buf, err_cap, err_len_out) };
        return -1;
    }
    let Some(apk) = (unsafe { slice_str(apk_ptr, apk_len) }) else {
        unsafe { write_err("invalid apk pointer", err_buf, err_cap, err_len_out) };
        return -1;
    };
    let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
    match m.machine.open(&apk) {
        Ok(()) => 0,
        Err(e) => {
            unsafe { write_err(&e, err_buf, err_cap, err_len_out) };
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_step(handle: *mut c_void, ns: u64) -> u64 {
    if handle.is_null() {
        return u64::MAX;
    }
    let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
    m.machine.step(ns)
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_rest(handle: *mut c_void, d: u64) -> u64 {
    if handle.is_null() {
        return u64::MAX;
    }
    let m = unsafe { &*(handle as *const MicrodroidMachine) };
    m.machine.rest(d)
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_size(handle: *mut c_void) -> MicrodroidSize {
    if handle.is_null() {
        return MicrodroidSize { w: 0, h: 0 };
    }
    let m = unsafe { &*(handle as *const MicrodroidMachine) };
    let (w, h) = m.machine.size();
    m.screen.set((w, h));
    MicrodroidSize { w, h }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_expose(handle: *mut c_void) {
    if !handle.is_null() {
        let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
        m.machine
            .expose(IRect::new(0, 0, i32::MAX >> 1, i32::MAX >> 1));
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_set_ready(handle: *mut c_void, ready: u8) {
    if !handle.is_null() {
        let m = unsafe { &*(handle as *const MicrodroidMachine) };
        m.ready.set(ready != 0);
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_poll_frame(
    handle: *mut c_void,
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let m = unsafe { &*(handle as *const MicrodroidMachine) };
    let mut q = m.frames.borrow_mut();
    let Some(front) = q.front() else {
        if !out_len.is_null() {
            unsafe { *out_len = 0 };
        }
        return 0;
    };
    let n = front.len();
    if !out_len.is_null() {
        unsafe { *out_len = n };
    }
    if buf.is_null() || n > cap {
        return -2;
    }
    let mut frame = q.pop_front().unwrap();
    unsafe {
        std::ptr::copy_nonoverlapping(frame.as_ptr(), buf, n);
    }
    let mut sp = m.spare.borrow_mut();
    if sp.len() < 2 && frame.capacity() <= (4 << 20) {
        frame.clear();
        sp.push(frame);
    }
    1
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_poll_event(
    handle: *mut c_void,
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
    for e in m.machine.events() {
        match e {
            Event::Home => m.events.push_back("home".to_string()),
            Event::Open(apk) => m.events.push_back(format!("open {apk}")),
            Event::Keyboard(b) => m.events.push_back(format!("keyboard {}", i32::from(b))),
            Event::Crash(s) => {
                let _ = writeln!(std::io::stderr(), "crash: {s}");
            }
            Event::Other(s)
                if s.starts_with("fps ")
                    || s.starts_with("typing ")
                    || s.starts_with("caret ")
                    || s.starts_with("url http")
                    || s.starts_with("language ")
                    || s == "pick" =>
            {
                m.events.push_back(s);
            }
            _ => {}
        }
    }
    let Some(front) = m.events.front() else {
        if !out_len.is_null() {
            unsafe { *out_len = 0 };
        }
        return 0;
    };
    let bytes = front.as_bytes();
    let n = bytes.len();
    if !out_len.is_null() {
        unsafe { *out_len = n };
    }
    if buf.is_null() || n > cap {
        return -2;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, n);
    }
    m.events.pop_front();
    1
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_touch(handle: *mut c_void, action: i32, x: f32, y: f32) {
    if !handle.is_null() {
        let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
        m.machine.touch(action, x, y);
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_wheel(
    handle: *mut c_void,
    x: f32,
    y: f32,
    dx: f32,
    dy: f32,
    notch: u8,
) {
    if !handle.is_null() {
        let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
        m.machine.wheel(x, y, dx, dy, notch != 0);
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_key(
    handle: *mut c_void,
    action: i32,
    code: i32,
    meta: i32,
) {
    if !handle.is_null() {
        let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
        m.machine.key(action, code, meta);
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_text(
    handle: *mut c_void,
    s_ptr: *const u8,
    s_len: usize,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let Some(s) = (unsafe { slice_str(s_ptr, s_len) }) else {
        return -1;
    };
    let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
    m.machine.text(&s);
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_compose(
    handle: *mut c_void,
    s_ptr: *const u8,
    s_len: usize,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let Some(s) = (unsafe { slice_str(s_ptr, s_len) }) else {
        return -1;
    };
    let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
    m.machine.compose(&s);
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_meter(handle: *mut c_void) {
    if !handle.is_null() {
        let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
        m.machine
            .tell("Ltinydroid/Prefs;", "meter(Ljava/lang/String;)V", "");
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_fps_rate(handle: *mut c_void) -> u32 {
    if handle.is_null() {
        return 0;
    }
    let m = unsafe { &*(handle as *const MicrodroidMachine) };
    m.machine.vm.ext.fw.pulse.rate
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_turn(handle: *mut c_void) {
    if !handle.is_null() {
        let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
        m.machine.turn("");
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_fps(handle: *mut c_void, n: u32) {
    if !handle.is_null() {
        let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
        m.machine.fps(n);
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_set_audio(handle: *mut c_void, on: u8) {
    if !handle.is_null() {
        let m = unsafe { &*(handle as *const MicrodroidMachine) };
        let en = on != 0;
        m.audio_on.set(en);
        if !en {
            m.audio.borrow_mut().clear();
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_poll_audio(
    handle: *mut c_void,
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let m = unsafe { &*(handle as *const MicrodroidMachine) };
    if !m.audio_on.get() {
        if !out_len.is_null() {
            unsafe { *out_len = 0 };
        }
        return 0;
    }
    let mut q = m.audio.borrow_mut();
    if q.len() < 960 {
        if !out_len.is_null() {
            unsafe { *out_len = 0 };
        }
        return 0;
    }
    let take = q.len().min(9_600);
    let n = 4 + take * 2;
    if !out_len.is_null() {
        unsafe { *out_len = n };
    }
    if buf.is_null() || cap < n {
        return -2;
    }
    unsafe {
        std::ptr::write_bytes(buf, 0, 4);
        let dst = buf.add(4);
        #[cfg(target_endian = "little")]
        {
            std::ptr::copy_nonoverlapping(q.as_ptr() as *const u8, dst, take * 2);
            q.drain(..take);
        }
        #[cfg(not(target_endian = "little"))]
        for (i, sample) in q.drain(..take).enumerate() {
            let le = sample.to_le_bytes();
            *dst.add(i * 2) = le[0];
            *dst.add(i * 2 + 1) = le[1];
        }
    }
    1
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_toast(
    handle: *mut c_void,
    msg_ptr: *const u8,
    msg_len: usize,
    ms: i32,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let Some(msg) = (unsafe { slice_str(msg_ptr, msg_len) }) else {
        return -1;
    };
    let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
    tinydroid_core::fw::sysui::toast(&mut m.machine.vm, &msg, ms.max(0) as u64);
    0
}

fn exec_window_self(
    m: &mut MicrodroidMachine,
    sys: &str,
    apk: &str,
    w: i32,
    h: i32,
    dpi: i32,
    ram_mb: u32,
    budget_mb: u32,
    net: u8,
    fps: u32,
) -> ! {
    tinydroid_core::hands::halt();
    *m.native_win.borrow_mut() = None;
    m.machine.vm.ext.files.fs.sync();
    let mut args = vec![
        "--sys".to_string(),
        sys.to_string(),
        "--window".to_string(),
        "--size".to_string(),
        format!("{w}x{h}"),
        "--dpi".to_string(),
        dpi.to_string(),
        "--ram".to_string(),
        ram_mb.to_string(),
        "--budget".to_string(),
        budget_mb.to_string(),
    ];
    if net != 0 {
        args.push("--net".to_string());
    }
    if fps > 0 {
        args.push("--fps".to_string());
        args.push(fps.to_string());
    }
    if !apk.is_empty() {
        args.push("--app".to_string());
        args.push(apk.to_string());
    }
    if let Ok(g) = DATA_DIR_OVERRIDE.lock() {
        if let Some(dir) = g.as_ref().filter(|s| !s.is_empty()) {
            args.push("--data".to_string());
            args.push(dir.clone());
        }
    }
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new("/proc/self/exe")
        .args(&args)
        .exec();
    let _ = writeln!(std::io::stderr(), "exec_window_self failed: {err}");
    std::process::exit(1);
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_run_window(
    handle: *mut c_void,
    sys_ptr: *const u8,
    sys_len: usize,
    w: i32,
    h: i32,
    dpi: i32,
    ram_mb: u32,
    budget_mb: u32,
    net: u8,
    fps: u32,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let Some(sys) = (unsafe { slice_str(sys_ptr, sys_len) }) else {
        return -1;
    };
    let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
    let (sw, sh) = m.machine.size();
    m.screen.set((sw, sh));
    // SDL2/Wayland/Mesa/Audio touch `[heap]` via ioctls/sockets that cannot all be intercepted
    // (same as Tinydroid's `gl::open()`). `cold.rs` still packs Java heap, `ghost`, and `a64::blocks`.
    cold::thaw();
    let win = match window::NativeWindow::open(sw, sh) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "native window failed: {e}");
            return -1;
        }
    };
    *m.native_win.borrow_mut() = Some(win);
    m.ready.set(true);
    m.machine
        .expose(IRect::new(0, 0, i32::MAX >> 1, i32::MAX >> 1));
    let data_dir = resolve_data_dir();
    let mut next_title = Instant::now() + std::time::Duration::from_secs(1);

    loop {
        let mut quit = false;
        let mut open_apk: Option<String> = None;
        let mut events = Vec::new();
        if let Some(win) = m.native_win.borrow_mut().as_mut() {
            while let Some(ev) = win.poll_event() {
                events.push(ev);
            }
        }
        for ev in events {
            match ev {
                window::WinEvent::Quit => {
                    quit = true;
                    break;
                }
                window::WinEvent::Touch(a, x, y) => m.machine.touch(a, x, y),
                window::WinEvent::Wheel(x, y, dx, dy, notch) => {
                    m.machine.wheel(x, y, dx, dy, notch)
                }
                window::WinEvent::Key(a, code, meta) => m.machine.key(a, code, meta),
                window::WinEvent::Text(s) => m.machine.text(&s),
                window::WinEvent::Back => {
                    m.machine.key(0, 4, 0);
                    m.machine.key(1, 4, 0);
                }
                window::WinEvent::Home => {
                    m.machine.key(0, 3, 0);
                    m.machine.key(1, 3, 0);
                }
                window::WinEvent::Rotate => m.machine.turn(""),
                window::WinEvent::Exposed => {
                    m.machine
                        .expose(IRect::new(0, 0, i32::MAX >> 1, i32::MAX >> 1));
                    if let Some(win) = m.native_win.borrow_mut().as_mut() {
                        win.present();
                    }
                }
                window::WinEvent::DropFile(path) => {
                    let src = Path::new(&path);
                    let name = src
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let lower = name.to_lowercase();
                    let is_apk = lower.ends_with(".apk")
                        || lower.ends_with(".xapk")
                        || lower.ends_with(".apks")
                        || lower.ends_with(".apkm");
                    let dest_dir = if is_apk {
                        format!("{data_dir}/data/app")
                    } else {
                        format!("{data_dir}/storage/emulated/0/Download")
                    };
                    let _ = fs::create_dir_all(&dest_dir);
                    let dest = format!("{dest_dir}/{name}");
                    if fs::copy(src, &dest).is_ok() {
                        if is_apk {
                            open_apk = Some(format!("/data/app/{name}"));
                        } else {
                            tinydroid_core::fw::sysui::toast(
                                &mut m.machine.vm,
                                &format!("Copied to Downloads: {name}"),
                                4000,
                            );
                        }
                    } else {
                        tinydroid_core::fw::sysui::toast(
                            &mut m.machine.vm,
                            &format!("Failed to copy: {name}"),
                            4000,
                        );
                    }
                }
            }
        }
        if quit {
            break;
        }
        if let Some(apk) = open_apk {
            exec_window_self(m, &sys, &apk, w, h, dpi, ram_mb, budget_mb, net, fps);
        }

        let d = m.machine.step(8_000_000);
        for e in m.machine.events() {
            match e {
                Event::Home => {
                    exec_window_self(m, &sys, "", w, h, dpi, ram_mb, budget_mb, net, fps);
                }
                Event::Open(apk) => {
                    exec_window_self(m, &sys, &apk, w, h, dpi, ram_mb, budget_mb, net, fps);
                }
                Event::Other(s) if s == "pick" => {
                    tinydroid_core::fw::sysui::toast(
                        &mut m.machine.vm,
                        "Drag & drop an APK file onto this window",
                        4000,
                    );
                }
                Event::Crash(s) => {
                    let _ = writeln!(std::io::stderr(), "crash: {s}");
                }
                _ => {}
            }
        }
        if m.machine.vm.exit_code.is_some() {
            exec_window_self(m, &sys, "", w, h, dpi, ram_mb, budget_mb, net, fps);
        }
        let now = Instant::now();
        if now >= next_title {
            next_title = now + std::time::Duration::from_secs(1);
            let (rss_kb, _, dirty_kb, _) = proc_usage();
            if let Some(win) = m.native_win.borrow_mut().as_mut() {
                win.set_title(&format!(
                    "Microdroid — {} MB RAM ({} MB private)",
                    (rss_kb + 512) >> 10,
                    (dirty_kb + 512) >> 10
                ));
            }
        }
        let wait_ns = m.machine.rest(d).min(8_000_000);
        if wait_ns > 0 {
            microdroid_poll_fds(-1, -1, 0, wait_ns);
        }
    }
    *m.native_win.borrow_mut() = None;
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_destroy(handle: *mut c_void) {
    if !handle.is_null() {
        tinydroid_core::hands::halt();
        unsafe {
            drop(Box::from_raw(handle as *mut MicrodroidMachine));
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_screenshot_png(
    handle: *mut c_void,
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
    m.machine
        .expose(IRect::new(0, 0, i32::MAX >> 1, i32::MAX >> 1));
    let mut png = m.machine.grab_png();
    let deadline = Instant::now() + std::time::Duration::from_millis(1500);
    while png.is_none() && Instant::now() < deadline {
        let wait_ns = m.machine.step(8_000_000);
        png = m.machine.grab_png();
        if png.is_some() {
            break;
        }
        let nap = m.machine.rest(wait_ns).clamp(1_000_000, 8_000_000);
        std::thread::sleep(std::time::Duration::from_nanos(nap));
    }
    let Some(data) = png else {
        if !out_len.is_null() {
            unsafe { *out_len = 0 };
        }
        return -1;
    };
    if !out_len.is_null() {
        unsafe { *out_len = data.len() };
    }
    if buf.is_null() || cap < data.len() {
        return -2;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), buf, data.len());
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_adb_cmd(
    handle: *mut c_void,
    cmd_ptr: *const u8,
    cmd_len: usize,
    timeout_ms: u64,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let Some(cmd) = (unsafe { slice_str(cmd_ptr, cmd_len) }) else {
        return -1;
    };
    let parts: Vec<&str> = cmd.split('\u{1}').collect();
    if parts.is_empty() {
        return -1;
    }
    let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
    // Allow uiautomator dump on all apps when driven through the local MCP server.
    m.machine.vm.ext.fw.robot = true;
    let (rc, stdout, stderr) = m.machine.adb_java(&parts, timeout_ms.max(500));
    let mut combined = stdout;
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    let bytes = combined.as_bytes();
    let n = bytes.len().min(out_cap);
    if !out_buf.is_null() && n > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, n);
        }
    }
    if !out_len.is_null() {
        unsafe { *out_len = n };
    }
    rc
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_trim_ram(
    handle: *mut c_void,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let before = proc_usage();
    let _ = reclaim_memory(true, 100_000_000);
    cold::relax();
    cold::settle(None);
    let after = proc_usage();
    let msg = format!(
        "before_rss_kb={} after_rss_kb={} before_private_dirty_kb={} after_private_dirty_kb={} files_kb={}",
        before.0, after.0, before.2, after.2, after.3
    );
    let bytes = msg.as_bytes();
    let n = bytes.len().min(out_cap);
    if !out_buf.is_null() && n > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, n);
        }
    }
    if !out_len.is_null() {
        unsafe { *out_len = n };
    }
    0
}

fn log_ring_ref() -> &'static std::sync::Mutex<VecDeque<String>> {
    use std::sync::{Mutex, OnceLock};
    static LOG_RING: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();
    LOG_RING.get_or_init(|| Mutex::new(VecDeque::with_capacity(500)))
}

fn read_log_ring(max_lines: usize) -> String {
    let n = max_lines.clamp(1, 500);
    if let Ok(q) = log_ring_ref().lock() {
        let start = q.len().saturating_sub(n);
        let mut out = String::new();
        for (i, line) in q.iter().skip(start).enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(line);
        }
        out
    } else {
        String::new()
    }
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_machine_logcat(
    handle: *mut c_void,
    max_lines: u32,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let text = read_log_ring(max_lines as usize);
    let bytes = text.as_bytes();
    let n = bytes.len().min(out_cap);
    if !out_buf.is_null() && n > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, n);
        }
    }
    if !out_len.is_null() {
        unsafe { *out_len = n };
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_exec_mcp_self(
    handle: *mut c_void,
    sys_ptr: *const u8,
    sys_len: usize,
    apk_ptr: *const u8,
    apk_len: usize,
    w: i32,
    h: i32,
    dpi: i32,
    ram_mb: u32,
    budget_mb: u32,
    net: u8,
    fps: u32,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let Some(sys) = (unsafe { slice_str(sys_ptr, sys_len) }) else {
        return -1;
    };
    let apk = (unsafe { slice_str(apk_ptr, apk_len) }).unwrap_or_default();
    let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
    tinydroid_core::hands::halt();
    let _ = m.machine.step(0);
    let mut args = vec![
        "--sys".to_string(),
        sys,
        "--mcp".to_string(),
        "--size".to_string(),
        format!("{w}x{h}"),
        "--dpi".to_string(),
        dpi.to_string(),
        "--ram".to_string(),
        ram_mb.to_string(),
        "--budget".to_string(),
        budget_mb.to_string(),
    ];
    if net != 0 {
        args.push("--net".to_string());
    }
    if fps > 0 {
        args.push("--fps".to_string());
        args.push(fps.to_string());
    }
    args.push("--data".to_string());
    args.push(resolve_data_dir());
    if !apk.is_empty() {
        args.push("--app".to_string());
        args.push(apk);
    }
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new("/proc/self/exe")
        .args(&args)
        .exec();
    let _ = writeln!(std::io::stderr(), "exec_mcp_self failed: {err}");
    std::process::exit(1);
}

#[no_mangle]
pub unsafe extern "C" fn microdroid_exec_daemon_self(
    handle: *mut c_void,
    sys_ptr: *const u8,
    sys_len: usize,
    apk_ptr: *const u8,
    apk_len: usize,
    port: u16,
    w: i32,
    h: i32,
    dpi: i32,
    ram_mb: u32,
    budget_mb: u32,
    net: u8,
    fps: u32,
    lfd: i32,
) -> i32 {
    tinydroid_core::hands::halt();
    if !handle.is_null() {
        let m = unsafe { &mut *(handle as *mut MicrodroidMachine) };
        m.machine.vm.ext.files.fs.sync();
    }
    let Some(sys) = (unsafe { slice_str(sys_ptr, sys_len) }) else {
        return -1;
    };
    let apk = (unsafe { slice_str(apk_ptr, apk_len) }).unwrap_or_default();
    if lfd >= 0 {
        unsafe {
            fcntl(lfd, F_SETFD, 0);
        }
    }
    let mut args = vec![
        "--sys".to_string(),
        sys,
        "--daemon".to_string(),
        port.to_string(),
        "--daemon-fd".to_string(),
        lfd.to_string(),
        "--size".to_string(),
        format!("{w}x{h}"),
        "--dpi".to_string(),
        dpi.to_string(),
        "--ram".to_string(),
        ram_mb.to_string(),
        "--budget".to_string(),
        budget_mb.to_string(),
    ];
    if net != 0 {
        args.push("--net".to_string());
    }
    if fps > 0 {
        args.push("--fps".to_string());
        args.push(fps.to_string());
    }
    args.push("--data".to_string());
    args.push(resolve_data_dir());
    if !apk.is_empty() {
        args.push("--app".to_string());
        args.push(apk);
    }
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new("/proc/self/exe")
        .args(&args)
        .exec();
    let _ = writeln!(std::io::stderr(), "exec_daemon_self failed: {err}");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn capture_log(
        ctx: *mut c_void,
        prio: i32,
        tag_ptr: *const u8,
        tag_len: usize,
        msg_ptr: *const u8,
        msg_len: usize,
    ) {
        let out = unsafe { &mut *(ctx as *mut (i32, String, String)) };
        let tag = unsafe { std::slice::from_raw_parts(tag_ptr, tag_len) };
        let msg = unsafe { std::slice::from_raw_parts(msg_ptr, msg_len) };
        *out = (
            prio,
            String::from_utf8_lossy(tag).into_owned(),
            String::from_utf8_lossy(msg).into_owned(),
        );
    }

    #[test]
    fn abi_version_is_21() {
        assert_eq!(microdroid_abi_version(), 21);
    }

    #[test]
    fn ws_accept_key_rfc6455() {
        let key = b"dGhlIHNhbXBsZSBub25jZQ==";
        let mut out = [0u8; 64];
        let mut out_len = 0usize;
        let rc = unsafe {
            microdroid_ws_accept_key(key.as_ptr(), key.len(), out.as_mut_ptr(), out.len(), &mut out_len)
        };
        assert_eq!(rc, 0);
        assert_eq!(&out[..out_len], b"s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn config_default_matches_core() {
        let c = microdroid_config_default();
        assert_eq!(c.w, 720);
        assert_eq!(c.h, 1280);
        assert_eq!(c.dpi, 320);
    }

    #[test]
    fn vm_log_invokes_custom_callback() {
        let mut captured = (0i32, String::new(), String::new());
        let vt = MicrodroidHostVtable {
            ctx: (&mut captured as *mut (i32, String, String)).cast(),
            log: Some(capture_log),
            ..Default::default()
        };
        unsafe {
            let vm = microdroid_vm_create(&vt);
            assert!(!vm.is_null());
            let rc = microdroid_vm_log(vm, 4, b"ffi".as_ptr(), 3, b"hello".as_ptr(), 5);
            microdroid_vm_destroy(vm);
            assert_eq!(rc, 0);
        }
        assert_eq!(captured.0, 4);
        assert_eq!(captured.1, "ffi");
        assert_eq!(captured.2, "hello");
    }

    #[test]
    fn forget_does_not_zero_heap_memory() {
        let mut host = CAbiHost::new(
            MicrodroidHostVtable::default(),
            None,
            Rc::new(RefCell::new(Vec::new())),
            Rc::new(RefCell::new(None)),
            Rc::new(Cell::new((720, 1280))),
            Rc::new(Cell::new(true)),
            None,
            Rc::new(Cell::new(false)),
            false,
            "/tmp/microdroid-ffi-forget-test".to_string(),
        );
        let data: &'static [u8] = Box::leak(vec![0xABu8; 16 * 1024].into_boxed_slice());
        host.forget(data);
        assert!(data.iter().all(|&b| b == 0xAB));
    }

    #[test]
    fn dirfs_guest_mmap_mprotect_mremap_munmap() {
        let mut fs = DirFs::new("/tmp", "/tmp/microdroid-ffi-mmap-test");
        let p = fs.mmap(0, 4096, 3, 0x22, None, 0).expect("mmap anon");
        assert!(fs.mapped(p, 4096));
        unsafe {
            *(p as *mut u32) = 0x1234_5678;
        }
        fs.mprotect(p, 4096, 1);
        assert_eq!(unsafe { *(p as *const u32) }, 0x1234_5678);
        fs.mprotect(p, 4096, 3);
        let p2 = fs.mremap(p, 4096, 8192, 1).expect("mremap grow");
        assert_eq!(unsafe { *(p2 as *const u32) }, 0x1234_5678);
        assert!(fs.zero(p2, 4096));
        assert_eq!(unsafe { *(p2 as *const u32) }, 0);
        fs.munmap(p2, 8192);
        let _ = std::fs::remove_dir_all("/tmp/microdroid-ffi-mmap-test");
    }

    #[test]
    fn net_offline_and_localhost_resolve() {
        let mut net = net::Net::new(false);
        assert_eq!(net.resolve("localhost"), Ok(vec![vec![127, 0, 0, 1]]));
        assert_eq!(net.resolve("example.com"), Err(2));
        assert_eq!(net.servers(), "");
    }

    #[test]
    fn rle_encode_handles_runs_and_literals() {
        let row = [
            0xff01_0203u32,
            0xff01_0203,
            0xff01_0203,
            0xff01_0203,
            0xffaa_bbcc,
            0xffaa_bbcc,
            0xff11_2233,
        ];
        let mut out = Vec::new();
        encode_rle_row(&row, &mut out);
        // Run of 4 + literal of 3
        assert_eq!(out.len(), 8 + 4 + 3 * 4);
        assert_eq!(u32::from_le_bytes(out[0..4].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()), 0xff01_0203);
        assert_eq!(
            u32::from_le_bytes(out[8..12].try_into().unwrap()),
            0x8000_0003
        );
        assert_eq!(
            u32::from_le_bytes(out[12..16].try_into().unwrap()),
            0xffaa_bbcc
        );
        assert_eq!(
            u32::from_le_bytes(out[16..20].try_into().unwrap()),
            0xffaa_bbcc
        );
        assert_eq!(
            u32::from_le_bytes(out[20..24].try_into().unwrap()),
            0xff11_2233
        );
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn jit_init_enables_ghost_and_blocks() {
        jit::init();
        assert!(tinydroid_core::ghost::on());
        assert!(tinydroid_core::a64::blocks::on());
    }

    #[test]
    fn reclaim_preserves_nonzero_heap_and_returns_complete() {
        let data = vec![0x5Au8; 16 * 1024];
        let (_, _, done1) = reclaim_memory(false, u64::MAX);
        let (_, _, done2) = reclaim_memory(true, u64::MAX);
        assert!(done1);
        assert!(done2);
        assert!(data.iter().all(|&b| b == 0x5A));
    }

    #[test]
    fn reclaim_does_not_wipe_mprotected_or_fixed_guest_pages() {
        let dir = "/tmp/microdroid-ffi-reclaim-test";
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::create_dir_all(format!("{dir}/tmp"));
        let file_path = format!("{dir}/tmp/sample.so");
        std::fs::write(&file_path, vec![0x11u8; 8192]).expect("write temp file");

        let mut fs = DirFs::new("/tmp", dir);
        let h = fs.open("/tmp/sample.so", 0, 0).expect("open temp file");
        let base = fs.mmap(0, 8192, 1, 2, Some(h), 0).expect("mmap ro");

        // (a) Simulate RELRO/hook patch: mprotect RW -> write -> mprotect RO
        fs.mprotect(base, 4096, 3);
        unsafe {
            *(base as *mut u32) = 0xDEADBEEF;
        }
        fs.mprotect(base, 4096, 1);

        // (b) Simulate ELF .bss overlay: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS
        let bss = fs
            .mmap(base + 4096, 4096, 3, 0x32, None, 0)
            .expect("mmap fixed anon");
        assert_eq!(bss, base + 4096);
        unsafe {
            *(bss as *mut u32) = 0xCAFEBABE;
        }

        let (_, _, done) = reclaim_memory(true, u64::MAX);
        assert!(done);
        assert_eq!(unsafe { *(base as *const u32) }, 0xDEADBEEF);
        assert_eq!(unsafe { *(bss as *const u32) }, 0xCAFEBABE);

        fs.munmap(base, 8192);
        fs.close(h);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn machine_create_missing_sys_reports_error() {
        let sys = b"/nonexistent-microdroid-image";
        let mut err_buf = [0u8; 256];
        let mut err_len = 0usize;
        unsafe {
            let m = microdroid_machine_create(
                std::ptr::null(),
                sys.as_ptr(),
                sys.len(),
                std::ptr::null(),
                err_buf.as_mut_ptr(),
                err_buf.len(),
                &mut err_len,
            );
            assert!(m.is_null());
        }
        let msg = String::from_utf8_lossy(&err_buf[..err_len]);
        assert!(
            msg.contains("system image directory not found"),
            "got: {msg}"
        );
    }

    #[test]
    fn data_dir_resolution_and_override() {
        let mut buf = [0u8; 512];
        let mut out_len = 0usize;
        unsafe {
            assert_eq!(microdroid_set_data_dir(std::ptr::null(), 0), 0);
            assert_eq!(microdroid_data_dir(buf.as_mut_ptr(), buf.len(), &mut out_len), 0);
        }
        let def = String::from_utf8_lossy(&buf[..out_len]).into_owned();
        if std::env::var("MICRODROID_DATA").map_or(true, |v| v.is_empty())
            && std::env::var("HOME").map_or(false, |v| !v.is_empty())
        {
            assert!(def.ends_with("/microdroid"), "expected persistent dir, got: {def}");
        }
        let custom = b"/tmp/microdroid-override-test";
        unsafe {
            assert_eq!(microdroid_set_data_dir(custom.as_ptr(), custom.len()), 0);
            assert_eq!(microdroid_data_dir(buf.as_mut_ptr(), buf.len(), &mut out_len), 0);
        }
        assert_eq!(&buf[..out_len], custom);
        unsafe {
            assert_eq!(microdroid_set_data_dir(std::ptr::null(), 0), 0);
        }
    }

    #[test]
    fn vault_and_build_roundtrip() {
        let dir = "/tmp/microdroid-ffi-vault-test";
        let _ = std::fs::remove_dir_all(dir);
        let mut host = CAbiHost::new(
            MicrodroidHostVtable::default(),
            None,
            Rc::new(RefCell::new(Vec::new())),
            Rc::new(RefCell::new(None)),
            Rc::new(Cell::new((720, 1280))),
            Rc::new(Cell::new(true)),
            None,
            Rc::new(Cell::new(false)),
            false,
            dir.to_string(),
        );
        assert!(host.build().is_some());
        assert!(host.vault("warm-test", Some(b"hello")).is_some());
        assert_eq!(host.vault("warm-test", None).as_deref(), Some(&b"hello"[..]));
        assert!(host.vault("warm-test", Some(b"")).is_some());
        assert!(host.vault("warm-test", None).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
