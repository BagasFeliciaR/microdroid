//! Dynamic `libavcodec.so.63` (FFmpeg AVX2 + multi-threaded) H.264/HEVC decoder
//! backend for `Ltinydroid/Codec;`. Runs decode calls on a dedicated background
//! worker thread with a bounded decoded-frame queue (`MAX_OUT = 4`) and instant
//! cancel on `flush()`/`Drop`. Falls back to the pure-Rust decoder if
//! unavailable or when `MICRODROID_FFDEC=0`.
use crate::video::{Frame, Shot};
use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

const RTLD_LAZY: c_int = 1;
const RTLD_LOCAL: c_int = 0;

const AV_CODEC_ID_H264: c_int = 27;
const AV_CODEC_ID_HEVC: c_int = 172;
const AV_PIX_FMT_YUV420P: c_int = 0;
const AV_PIX_FMT_YUVJ420P: c_int = 12;
const AV_PIX_FMT_YUV420P10LE: c_int = 62;
const AV_PIX_FMT_YUV420P12LE: c_int = 123;
const AVCOL_RANGE_JPEG: c_int = 2;
const AVCOL_SPC_BT709: c_int = 1;

const CTX_WIDTH_OFF: usize = 112;
const CTX_HEIGHT_OFF: usize = 116;
const CTX_THREAD_COUNT_OFF: usize = 656;

const PKT_PTS_OFF: usize = 8;
const PKT_DTS_OFF: usize = 16;
const PKT_DATA_OFF: usize = 24;

const FRAME_DATA_OFF: usize = 0;
const FRAME_LINESIZE_OFF: usize = 64;
const FRAME_WIDTH_OFF: usize = 104;
const FRAME_HEIGHT_OFF: usize = 108;
const FRAME_FORMAT_OFF: usize = 116;
const FRAME_PTS_OFF: usize = 136;
const FRAME_COLOR_RANGE_OFF: usize = 280;
const FRAME_COLORSPACE_OFF: usize = 292;

const MAX_OUT: usize = 4;
const MAX_POOL: usize = 4;

extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

struct FfApi {
    _lib: *mut c_void,
    avcodec_version: unsafe extern "C" fn() -> u32,
    avcodec_find_decoder: unsafe extern "C" fn(c_int) -> *const c_void,
    avcodec_alloc_context3: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    avcodec_open2: unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> c_int,
    avcodec_send_packet: unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int,
    avcodec_receive_frame: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    avcodec_flush_buffers: unsafe extern "C" fn(*mut c_void),
    avcodec_free_context: unsafe extern "C" fn(*mut *mut c_void),
    av_packet_alloc: unsafe extern "C" fn() -> *mut c_void,
    av_new_packet: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    av_packet_unref: unsafe extern "C" fn(*mut c_void),
    av_packet_free: unsafe extern "C" fn(*mut *mut c_void),
    av_frame_alloc: unsafe extern "C" fn() -> *mut c_void,
    av_frame_unref: unsafe extern "C" fn(*mut c_void),
    av_frame_free: unsafe extern "C" fn(*mut *mut c_void),
}

unsafe impl Send for FfApi {}
unsafe impl Sync for FfApi {}

unsafe fn load_sym<T: Copy>(lib: *mut c_void, name: &CStr) -> Option<T> {
    let p = dlsym(lib, name.as_ptr());
    if p.is_null() {
        return None;
    }
    Some(std::mem::transmute_copy(&p))
}

fn api() -> Option<&'static FfApi> {
    static API: OnceLock<Option<FfApi>> = OnceLock::new();
    API.get_or_init(|| {
        if std::env::var("MICRODROID_FFDEC").is_ok_and(|v| v == "0") {
            return None;
        }
        unsafe {
            let lib = dlopen(c"libavcodec.so.63".as_ptr(), RTLD_LAZY | RTLD_LOCAL);
            if lib.is_null() {
                return None;
            }
            let avcodec_version: unsafe extern "C" fn() -> u32 =
                load_sym(lib, c"avcodec_version")?;
            if (avcodec_version() >> 16) != 63 {
                return None;
            }
            Some(FfApi {
                _lib: lib,
                avcodec_version,
                avcodec_find_decoder: load_sym(lib, c"avcodec_find_decoder")?,
                avcodec_alloc_context3: load_sym(lib, c"avcodec_alloc_context3")?,
                avcodec_open2: load_sym(lib, c"avcodec_open2")?,
                avcodec_send_packet: load_sym(lib, c"avcodec_send_packet")?,
                avcodec_receive_frame: load_sym(lib, c"avcodec_receive_frame")?,
                avcodec_flush_buffers: load_sym(lib, c"avcodec_flush_buffers")?,
                avcodec_free_context: load_sym(lib, c"avcodec_free_context")?,
                av_packet_alloc: load_sym(lib, c"av_packet_alloc")?,
                av_new_packet: load_sym(lib, c"av_new_packet")?,
                av_packet_unref: load_sym(lib, c"av_packet_unref")?,
                av_packet_free: load_sym(lib, c"av_packet_free")?,
                av_frame_alloc: load_sym(lib, c"av_frame_alloc")?,
                av_frame_unref: load_sym(lib, c"av_frame_unref")?,
                av_frame_free: load_sym(lib, c"av_frame_free")?,
            })
        }
    })
    .as_ref()
}

pub fn available() -> bool {
    api().is_some()
}

struct RawYuv {
    w: usize,
    h: usize,
    pts: i64,
    full: bool,
    bt709: bool,
    buf: Vec<u8>,
}

enum Cmd {
    Push(Vec<u8>, i64),
    PushSync(Vec<u8>, i64, mpsc::Sender<()>),
    Flush,
    Drain,
}

struct State {
    cmds: VecDeque<Cmd>,
    out: VecDeque<RawYuv>,
    pool: Vec<Vec<u8>>,
    gen: u64,
    draining: bool,
    stop: bool,
}

const AVERROR_EOF: c_int = -541478725;

struct Shared {
    dims: AtomicU64,
    st: Mutex<State>,
    cv: Condvar,
}

struct WorkerCtx {
    api: &'static FfApi,
    ctx: *mut c_void,
    pkt: *mut c_void,
    frame: *mut c_void,
}

unsafe impl Send for WorkerCtx {}

impl WorkerCtx {
    fn update_dims(&self, shared: &Shared) {
        unsafe {
            let w = *((self.ctx as usize + CTX_WIDTH_OFF) as *const c_int);
            let h = *((self.ctx as usize + CTX_HEIGHT_OFF) as *const c_int);
            if w > 0 && h > 0 {
                let packed = ((w as u64) << 32) | (h as u32 as u64);
                shared.dims.store(packed, Ordering::Relaxed);
            }
        }
    }

    fn push(&mut self, data: &[u8], pts: i64, shared: &Shared, gen: u64) {
        if data.is_empty() {
            return;
        }
        unsafe {
            (self.api.av_packet_unref)(self.pkt);
            if (self.api.av_new_packet)(self.pkt, data.len() as c_int) < 0 {
                return;
            }
            let dst = *((self.pkt as usize + PKT_DATA_OFF) as *const *mut u8);
            if dst.is_null() {
                (self.api.av_packet_unref)(self.pkt);
                return;
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
            *((self.pkt as usize + PKT_PTS_OFF) as *mut i64) = pts;
            *((self.pkt as usize + PKT_DTS_OFF) as *mut i64) = pts;
            let rc = (self.api.avcodec_send_packet)(self.ctx, self.pkt);
            if rc == AVERROR_EOF {
                (self.api.avcodec_flush_buffers)(self.ctx);
                let _ = (self.api.avcodec_send_packet)(self.ctx, self.pkt);
            }
            (self.api.av_packet_unref)(self.pkt);
            self.update_dims(shared);
            self.receive_all(shared, gen);
        }
    }

    fn receive_all(&mut self, shared: &Shared, gen: u64) {
        unsafe {
            while (self.api.avcodec_receive_frame)(self.ctx, self.frame) == 0 {
                let base = self.frame as usize;
                let w = *((base + FRAME_WIDTH_OFF) as *const c_int);
                let h = *((base + FRAME_HEIGHT_OFF) as *const c_int);
                let fmt = *((base + FRAME_FORMAT_OFF) as *const c_int);
                let pts = *((base + FRAME_PTS_OFF) as *const i64);
                let range = *((base + FRAME_COLOR_RANGE_OFF) as *const c_int);
                let space = *((base + FRAME_COLORSPACE_OFF) as *const c_int);
                let data = &*((base + FRAME_DATA_OFF) as *const [*const u8; 3]);
                let lines = &*((base + FRAME_LINESIZE_OFF) as *const [c_int; 3]);
                let fmt_ok = fmt == AV_PIX_FMT_YUV420P
                    || fmt == AV_PIX_FMT_YUVJ420P
                    || fmt == AV_PIX_FMT_YUV420P10LE
                    || fmt == AV_PIX_FMT_YUV420P12LE;
                if w > 0
                    && h > 0
                    && fmt_ok
                    && !data[0].is_null()
                    && !data[1].is_null()
                    && !data[2].is_null()
                    && lines[0] > 0
                    && lines[1] > 0
                    && lines[2] > 0
                {
                    let (wu, hu) = (w as usize, h as usize);
                    let cw = wu / 2;
                    let ch = hu.div_ceil(2);
                    let y_len = wu * hu;
                    let c_len = cw * ch;
                    let total = y_len + c_len * 2;
                    let ys = lines[0] as usize;
                    let us = lines[1] as usize;
                    let vs = lines[2] as usize;

                    let (stop, mut buf) = match shared.st.lock() {
                        Ok(mut st) => {
                            if st.stop {
                                (true, Vec::new())
                            } else {
                                (false, st.pool.pop().unwrap_or_default())
                            }
                        }
                        Err(_) => (true, Vec::new()),
                    };
                    if stop {
                        (self.api.av_frame_unref)(self.frame);
                        break;
                    }
                    if buf.len() != total {
                        buf.resize(total, 0);
                    }
                    let dst = buf.as_mut_ptr();
                    if fmt == AV_PIX_FMT_YUV420P10LE || fmt == AV_PIX_FMT_YUV420P12LE {
                        let shift = if fmt == AV_PIX_FMT_YUV420P12LE { 4 } else { 2 };
                        for r in 0..hu {
                            let srow = data[0].add(r * ys);
                            let drow = dst.add(r * wu);
                            for x in 0..wu {
                                let v = u16::from_le_bytes([*srow.add(x * 2), *srow.add(x * 2 + 1)]);
                                *drow.add(x) = (v >> shift).min(255) as u8;
                            }
                        }
                        for r in 0..ch {
                            let su = data[1].add(r * us);
                            let sv = data[2].add(r * vs);
                            let du = dst.add(y_len + r * cw);
                            let dv = dst.add(y_len + c_len + r * cw);
                            for x in 0..cw {
                                let vu = u16::from_le_bytes([*su.add(x * 2), *su.add(x * 2 + 1)]);
                                let vv = u16::from_le_bytes([*sv.add(x * 2), *sv.add(x * 2 + 1)]);
                                *du.add(x) = (vu >> shift).min(255) as u8;
                                *dv.add(x) = (vv >> shift).min(255) as u8;
                            }
                        }
                    } else {
                        for r in 0..hu {
                            std::ptr::copy_nonoverlapping(data[0].add(r * ys), dst.add(r * wu), wu);
                        }
                        for r in 0..ch {
                            std::ptr::copy_nonoverlapping(
                                data[1].add(r * us),
                                dst.add(y_len + r * cw),
                                cw,
                            );
                            std::ptr::copy_nonoverlapping(
                                data[2].add(r * vs),
                                dst.add(y_len + c_len + r * cw),
                                cw,
                            );
                        }
                    }
                    let full = fmt == AV_PIX_FMT_YUVJ420P || range == AVCOL_RANGE_JPEG;
                    let bt709 = space == AVCOL_SPC_BT709 || crate::video::wide(wu, hu);
                    shared.dims.store(
                        ((wu as u64) << 32) | (hu as u32 as u64),
                        Ordering::Relaxed,
                    );
                    if let Ok(mut st) = shared.st.lock() {
                        if !st.stop && st.gen == gen {
                            st.out.push_back(RawYuv {
                                w: wu,
                                h: hu,
                                pts,
                                full,
                                bt709,
                                buf,
                            });
                            shared.cv.notify_all();
                        } else if !st.stop && st.pool.len() < MAX_POOL {
                            st.pool.push(buf);
                        }
                    }
                }
                (self.api.av_frame_unref)(self.frame);
            }
        }
    }

    fn flush(&mut self, shared: &Shared) {
        unsafe {
            (self.api.avcodec_flush_buffers)(self.ctx);
        }
        if let Ok(mut st) = shared.st.lock() {
            while let Some(raw) = st.out.pop_front() {
                if st.pool.len() < MAX_POOL {
                    st.pool.push(raw.buf);
                }
            }
        }
    }

    fn drain(&mut self, shared: &Shared, gen: u64) {
        unsafe {
            let _ = (self.api.avcodec_send_packet)(self.ctx, std::ptr::null());
            self.receive_all(shared, gen);
        }
        if let Ok(mut st) = shared.st.lock() {
            if st.gen == gen {
                st.draining = false;
                shared.cv.notify_all();
            }
        }
    }
}

impl Drop for WorkerCtx {
    fn drop(&mut self) {
        unsafe {
            if !self.frame.is_null() {
                let mut f = self.frame;
                (self.api.av_frame_free)(&mut f);
            }
            if !self.pkt.is_null() {
                let mut p = self.pkt;
                (self.api.av_packet_free)(&mut p);
            }
            if !self.ctx.is_null() {
                let mut c = self.ctx;
                (self.api.avcodec_free_context)(&mut c);
            }
        }
    }
}

pub struct FfDecoder {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl FfDecoder {
    pub fn open(hevc: bool) -> Option<Self> {
        let a = api()?;
        let wctx = unsafe {
            let id = if hevc {
                AV_CODEC_ID_HEVC
            } else {
                AV_CODEC_ID_H264
            };
            let codec = (a.avcodec_find_decoder)(id);
            if codec.is_null() {
                return None;
            }
            let ctx = (a.avcodec_alloc_context3)(codec);
            if ctx.is_null() {
                return None;
            }
            *((ctx as usize + CTX_THREAD_COUNT_OFF) as *mut c_int) = 2;
            if (a.avcodec_open2)(ctx, codec, std::ptr::null_mut()) < 0 {
                let mut c = ctx;
                (a.avcodec_free_context)(&mut c);
                return None;
            }
            let pkt = (a.av_packet_alloc)();
            let frame = (a.av_frame_alloc)();
            if pkt.is_null() || frame.is_null() {
                if !frame.is_null() {
                    let mut f = frame;
                    (a.av_frame_free)(&mut f);
                }
                if !pkt.is_null() {
                    let mut p = pkt;
                    (a.av_packet_free)(&mut p);
                }
                let mut c = ctx;
                (a.avcodec_free_context)(&mut c);
                return None;
            }
            let _ = a.avcodec_version;
            WorkerCtx {
                api: a,
                ctx,
                pkt,
                frame,
            }
        };

        let shared = Arc::new(Shared {
            dims: AtomicU64::new(0),
            st: Mutex::new(State {
                cmds: VecDeque::new(),
                out: VecDeque::with_capacity(MAX_OUT),
                pool: Vec::with_capacity(MAX_POOL),
                gen: 0,
                draining: false,
                stop: false,
            }),
            cv: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name("ffdec".into())
            .stack_size(512 << 10)
            .spawn(move || {
                let mut wctx = wctx;
                loop {
                    let (cmd, gen) = {
                        let Ok(mut st) = worker_shared.st.lock() else {
                            break;
                        };
                        loop {
                            if st.stop {
                                return;
                            }
                            if let Some(front) = st.cmds.front() {
                                let ready = match front {
                                    Cmd::Flush | Cmd::Drain => true,
                                    Cmd::Push(_, _) | Cmd::PushSync(_, _, _) => {
                                        st.out.len() < MAX_OUT
                                    }
                                };
                                if ready {
                                    break (st.cmds.pop_front(), st.gen);
                                }
                            }
                            st = match worker_shared.cv.wait(st) {
                                Ok(s) => s,
                                Err(_) => return,
                            };
                        }
                    };
                    let Some(cmd) = cmd else { continue };
                    match cmd {
                        Cmd::Push(data, pts) => wctx.push(&data, pts, &worker_shared, gen),
                        Cmd::PushSync(data, pts, ack) => {
                            wctx.push(&data, pts, &worker_shared, gen);
                            let _ = ack.send(());
                        }
                        Cmd::Flush => wctx.flush(&worker_shared),
                        Cmd::Drain => wctx.drain(&worker_shared, gen),
                    }
                }
            })
            .ok()?;

        Some(Self {
            shared,
            worker: Some(worker),
        })
    }

    pub fn fits(&self) -> i32 {
        if self.size().is_some() { 1 } else { 0 }
    }

    pub fn size(&self) -> Option<(usize, usize, [usize; 4])> {
        let packed = self.shared.dims.load(Ordering::Relaxed);
        let w = (packed >> 32) as usize;
        let h = (packed & 0xffff_ffff) as usize;
        if w > 0 && h > 0 {
            Some((w, h, [0, 0, w, h]))
        } else {
            None
        }
    }

    pub fn push(&mut self, data: &[u8], pts: i64) {
        if data.is_empty() {
            return;
        }
        if self.size().is_none() && data.len() <= 2048 {
            let (ack_tx, ack_rx) = mpsc::channel();
            if let Ok(mut st) = self.shared.st.lock() {
                if !st.stop {
                    st.cmds.push_back(Cmd::PushSync(data.to_vec(), pts, ack_tx));
                    self.shared.cv.notify_one();
                }
            }
            let _ = ack_rx.recv_timeout(Duration::from_millis(15));
        } else if let Ok(mut st) = self.shared.st.lock() {
            if !st.stop {
                st.cmds.push_back(Cmd::Push(data.to_vec(), pts));
                self.shared.cv.notify_one();
            }
        }
    }

    pub fn drain(&mut self) {
        if let Ok(mut st) = self.shared.st.lock() {
            if !st.stop {
                st.draining = true;
                st.cmds.push_back(Cmd::Drain);
                self.shared.cv.notify_one();
            }
        }
    }

    pub fn flush(&mut self) {
        if let Ok(mut st) = self.shared.st.lock() {
            st.gen = st.gen.wrapping_add(1);
            st.draining = false;
            st.cmds.clear();
            while let Some(raw) = st.out.pop_front() {
                if st.pool.len() < MAX_POOL {
                    st.pool.push(raw.buf);
                }
            }
            if !st.stop {
                st.cmds.push_back(Cmd::Flush);
            }
            self.shared.cv.notify_all();
        }
    }

    pub fn frame(&mut self) -> Option<Rc<Shot>> {
        let raw = {
            let mut st = self.shared.st.lock().ok()?;
            let deadline = std::time::Instant::now() + Duration::from_millis(25);
            while st.out.is_empty() && !st.stop && (st.draining || st.cmds.len() >= 4) {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                if rem.is_zero() {
                    break;
                }
                let wait_for = rem.min(Duration::from_millis(20));
                st = match self.shared.cv.wait_timeout(st, wait_for) {
                    Ok((s, _)) => s,
                    Err(_) => return None,
                };
            }
            let r = st.out.pop_front()?;
            self.shared.cv.notify_all();
            r
        };
        let shot = Frame::from_yuv420p_packed(raw.w, raw.h, raw.pts, raw.full, raw.bt709, &raw.buf);
        if let Ok(mut st) = self.shared.st.lock() {
            if !st.stop && st.pool.len() < MAX_POOL {
                st.pool.push(raw.buf);
            }
        }
        Some(shot)
    }
}

impl Drop for FfDecoder {
    fn drop(&mut self) {
        if let Ok(mut st) = self.shared.st.lock() {
            st.stop = true;
            st.cmds.clear();
            st.out.clear();
            st.pool.clear();
            self.shared.cv.notify_all();
        }
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffdec_opens_h264_and_hevc() {
        if !available() {
            return;
        }
        let mut h264 = FfDecoder::open(false).expect("H.264 libavcodec.so.63 open failed");
        h264.flush();
        h264.drain();
        drop(h264);

        let mut hevc = FfDecoder::open(true).expect("HEVC libavcodec.so.63 open failed");
        hevc.flush();
        hevc.drain();
        drop(hevc);
    }

    #[test]
    fn ffdec_drain_and_flush_never_block() {
        if !available() {
            return;
        }
        let mut d = FfDecoder::open(false).expect("H.264 libavcodec.so.63 open failed");
        let t0 = std::time::Instant::now();
        d.drain();
        d.flush();
        d.drain();
        assert!(t0.elapsed() < Duration::from_millis(20));
        drop(d);
    }
}
