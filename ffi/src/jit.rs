//! Linux x86_64 JIT memory and signal-trap provider for `microdroid-ffi`.
//! Mirrors `host/src/unix/code.rs` so `tinydroid-core` compiles ARM64 native
//! code (`a64::jit`), Dalvik bytecode (`dj`), and shaders (`gl::jit`) instead
//! of falling back to the slow interpreter.
use std::sync::Once;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod imp {
    use std::ffi::{c_char, c_int, c_void};
    use tinydroid_core::a64::{jit, trap};
    use tinydroid_core::gl::jit::{provide as shaders, ROOM};

    extern "C" {
        fn mmap(a: *mut c_void, n: usize, p: c_int, f: c_int, fd: c_int, o: i64) -> *mut c_void;
        fn madvise(a: *mut c_void, n: usize, k: c_int) -> c_int;
        fn ftruncate(fd: c_int, n: i64) -> c_int;
        fn fallocate(fd: c_int, mode: c_int, o: i64, n: i64) -> c_int;
        fn memfd_create(name: *const c_char, flags: u32) -> c_int;
        fn sigaction(sig: c_int, new: *const Act, old: *mut Act) -> c_int;
        fn close(fd: c_int) -> c_int;
    }

    #[repr(C)]
    struct Act {
        f: usize,
        mask: [u64; 16],
        flags: c_int,
        restorer: usize,
    }

    const NONE: Act = Act {
        f: 0,
        mask: [0; 16],
        flags: 0,
        restorer: 0,
    };

    static mut FD: c_int = -1;
    static mut RW: usize = 0;

    fn drop_(a: usize, n: usize, all: bool) {
        let (a, e) = (a & !4095, (a + n + 4095) & !4095);
        if e == a {
            return;
        }
        unsafe {
            if all {
                fallocate(FD, 3, a as i64, (e - a) as i64);
            }
            madvise((RW + a) as *mut c_void, e - a, 4);
        }
    }

    pub fn provide(len: usize, less: bool, near: usize) -> Result<(), &'static str> {
        unsafe {
            let all = len + ROOM;
            let mut fd = memfd_create(c"code".as_ptr(), 0x11);
            if fd < 0 {
                fd = memfd_create(c"code".as_ptr(), 1);
            }
            if fd < 0 {
                return Err("no memory for code (memfd)");
            }
            if ftruncate(fd, all as i64) != 0 {
                close(fd);
                return Err("no memory for code (size)");
            }
            let bad = -1isize as *mut c_void;
            let rw = mmap(std::ptr::null_mut(), all, 3, 1, fd, 0);
            let rx = mmap((near.max(len * 4) - len * 4) as *mut c_void, all, 5, 1, fd, 0);
            if rw == bad || rx == bad {
                close(fd);
                return Err("the system does not allow translated code");
            }
            FD = fd;
            RW = rw as usize;
            crate::page::catch();
            catch(8);
            catch(7);
            jit::provide(
                jit::Space {
                    rw: rw as usize,
                    rx: rx as usize,
                    len,
                    drop: drop_,
                    traps: true,
                },
                less,
            );
            shaders(rw as usize + len, rx as usize + len, ROOM);
        }
        Ok(())
    }

    fn catch(sig: c_int) {
        unsafe {
            let a = Act {
                f: signal as *const () as usize,
                mask: [0; 16],
                flags: 4 | 0x4000_0000,
                restorer: 0,
            };
            sigaction(sig, &a, std::ptr::null_mut());
        }
    }

    extern "C" fn signal(sig: c_int, info: *const u8, ctx: *mut c_void) {
        unsafe {
            let a = *(info.add(16) as *const usize);
            if resume(ctx, if sig == 8 { 0 } else { a }) {
                return;
            }
            sigaction(sig, &NONE, std::ptr::null_mut());
        }
    }

    const GP: [usize; 16] = [13, 14, 12, 11, 15, 10, 9, 8, 0, 1, 2, 3, 4, 5, 6, 7];

    pub unsafe fn resume(ctx: *mut c_void, a: usize) -> bool {
        let g = (ctx as usize + 40) as *mut u64;
        let fp = *g.add(23) as *const u8;
        let mut r = trap::Regs {
            gp: GP.map(|k| *g.add(k)),
            ip: *g.add(16),
            flags: *g.add(17),
            xmm: fp.wrapping_add(160) as *const [u64; 2],
        };
        if !trap::fault(&mut r, a as u64) {
            return false;
        }
        for (k, v) in GP.iter().zip(r.gp) {
            *g.add(*k) = v;
        }
        *g.add(16) = r.ip;
        *g.add(17) = r.flags;
        true
    }

    static mut DFD: c_int = -1;
    static mut DRW: usize = 0;

    fn ddrop(a: usize, n: usize, all: bool) {
        let (a, e) = (a & !4095, (a + n + 4095) & !4095);
        if e == a {
            return;
        }
        unsafe {
            if all {
                fallocate(DFD, 3, a as i64, (e - a) as i64);
            }
            madvise((DRW + a) as *mut c_void, e - a, 4);
        }
    }

    pub fn java(len: usize, more: usize) -> Result<tinydroid_core::dj::Space, &'static str> {
        unsafe {
            let mut fd = memfd_create(c"java".as_ptr(), 0x11);
            if fd < 0 {
                fd = memfd_create(c"java".as_ptr(), 1);
            }
            if fd < 0 {
                return Err("no memory for code (memfd)");
            }
            if ftruncate(fd, len as i64) != 0 {
                close(fd);
                return Err("no memory for code (size)");
            }
            let bad = -1isize as *mut c_void;
            let rw = mmap(std::ptr::null_mut(), len, 3, 1, fd, 0);
            let all = mmap(std::ptr::null_mut(), len + more, 0, 0x4022, -1, 0);
            let rx = if all == bad {
                bad
            } else {
                mmap(all, len, 5, 0x11, fd, 0)
            };
            if rw == bad || rx == bad {
                close(fd);
                return Err("the system does not allow translated code");
            }
            DFD = fd;
            DRW = rw as usize;
            Ok(tinydroid_core::dj::Space {
                rw: rw as usize,
                rx: rx as usize,
                len,
                more,
                drop: ddrop,
            })
        }
    }

    pub fn shelf(p: &str, at: usize, room: usize) -> Option<usize> {
        use std::os::fd::AsRawFd;
        let f = std::fs::File::open(p).ok()?;
        let n = f.metadata().ok()?.len() as usize;
        if n == 0 || n > room {
            return None;
        }
        if unsafe { mmap(at as *mut c_void, n, 5, 0x12, f.as_raw_fd(), 0) } == at as *mut c_void {
            return Some(n);
        }
        unshelf(at, n);
        None
    }

    pub fn rest(at: usize, n: usize) {
        unsafe {
            madvise(at as *mut c_void, n, 4);
        }
    }

    pub fn unshelf(at: usize, n: usize) {
        unsafe {
            mmap(at as *mut c_void, n, 0, 0x4032, -1, 0);
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use imp::{rest, resume, shelf, unshelf};

pub fn init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        #[cfg(unix)]
        unsafe {
            let mut l: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 && l.rlim_cur < 32768 {
                l.rlim_cur = l.rlim_max.min(32768);
                libc::setrlimit(libc::RLIMIT_NOFILE, &l);
            }
        }
        let n = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(4);
        tinydroid_core::hands::allow(n, tinydroid_core::hands::When::Needed);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        crate::page::space();
        if std::env::var("TINYDROID_JIT").is_ok_and(|v| v == "0") {
            return;
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            tinydroid_core::a64::jit::offer(|| imp::provide(64 << 20, false, 0));
            tinydroid_core::dj::offer(|| imp::java(64 << 20, 16 << 20));
        }
    });
}
