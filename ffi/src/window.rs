//! Native Linux desktop window (Wayland + X11) and 48 kHz stereo audio backend
//! using dynamic `dlopen("libSDL2-2.0.so.0")` with zero extra Cargo dependencies.
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use tinydroid_core::gfx::geom::IRect;

const SDL_INIT_VIDEO: u32 = 0x20;
const SDL_INIT_AUDIO: u32 = 0x10;
const SDL_WINDOWPOS_CENTERED: c_int = 0x2fff_0000;
const SDL_WINDOW_RESIZABLE: u32 = 0x20;
const SDL_WINDOW_ALLOW_HIGHDPI: u32 = 0x2000;
const SDL_WINDOW_FULLSCREEN_DESKTOP: u32 = 0x1001;
const SDL_RENDERER_ACCELERATED: u32 = 0x2;
const SDL_RENDERER_PRESENTVSYNC: u32 = 0x4;
const SDL_PIXELFORMAT_ABGR8888: u32 = 0x1676_2004;
const SDL_TEXTUREACCESS_STREAMING: c_int = 1;
const AUDIO_S16LSB: u16 = 0x8010;

const SDL_QUIT: u32 = 0x100;
const SDL_WINDOWEVENT: u32 = 0x200;
const SDL_KEYDOWN: u32 = 0x300;
const SDL_KEYUP: u32 = 0x301;
const SDL_TEXTINPUT: u32 = 0x303;
const SDL_MOUSEMOTION: u32 = 0x400;
const SDL_MOUSEBUTTONDOWN: u32 = 0x401;
const SDL_MOUSEBUTTONUP: u32 = 0x402;
const SDL_MOUSEWHEEL: u32 = 0x403;
const SDL_DROPFILE: u32 = 0x1000;

const SDL_WINDOWEVENT_EXPOSED: u8 = 3;
const SDL_WINDOWEVENT_SIZE_CHANGED: u8 = 6;
const SDL_WINDOWEVENT_RESIZED: u8 = 5;

const SDL_BUTTON_LEFT: u8 = 1;
const SDL_BUTTON_RIGHT: u8 = 3;
const SDL_BUTTON_LMASK: u32 = 1;
const NAV_BAR_H: i32 = 38;

#[repr(C)]
#[derive(Clone, Copy)]
struct SdlRect {
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SdlAudioSpec {
    freq: c_int,
    format: u16,
    channels: u8,
    silence: u8,
    samples: u16,
    padding: u16,
    size: u32,
    callback: *mut c_void,
    userdata: *mut c_void,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct SdlEvent([u8; 56]);

impl SdlEvent {
    fn ty(&self) -> u32 {
        u32::from_ne_bytes([self.0[0], self.0[1], self.0[2], self.0[3]])
    }
    fn u8_at(&self, off: usize) -> u8 {
        self.0[off]
    }
    fn i32_at(&self, off: usize) -> i32 {
        i32::from_ne_bytes([self.0[off], self.0[off + 1], self.0[off + 2], self.0[off + 3]])
    }
    fn u32_at(&self, off: usize) -> u32 {
        u32::from_ne_bytes([self.0[off], self.0[off + 1], self.0[off + 2], self.0[off + 3]])
    }
    fn f32_at(&self, off: usize) -> f32 {
        f32::from_ne_bytes([self.0[off], self.0[off + 1], self.0[off + 2], self.0[off + 3]])
    }
    fn ptr_at(&self, off: usize) -> *mut c_char {
        let bytes = [
            self.0[off],
            self.0[off + 1],
            self.0[off + 2],
            self.0[off + 3],
            self.0[off + 4],
            self.0[off + 5],
            self.0[off + 6],
            self.0[off + 7],
        ];
        usize::from_ne_bytes(bytes) as *mut c_char
    }
}

struct SdlApi {
    _lib: *mut c_void,
    init: unsafe extern "C" fn(u32) -> c_int,
    quit: unsafe extern "C" fn(),
    get_error: unsafe extern "C" fn() -> *const c_char,
    set_hint: unsafe extern "C" fn(*const c_char, *const c_char) -> c_int,
    create_window:
        unsafe extern "C" fn(*const c_char, c_int, c_int, c_int, c_int, u32) -> *mut c_void,
    destroy_window: unsafe extern "C" fn(*mut c_void),
    set_window_title: unsafe extern "C" fn(*mut c_void, *const c_char),
    set_window_fullscreen: unsafe extern "C" fn(*mut c_void, u32) -> c_int,
    get_window_size: unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int),
    create_renderer: unsafe extern "C" fn(*mut c_void, c_int, u32) -> *mut c_void,
    destroy_renderer: unsafe extern "C" fn(*mut c_void),
    get_renderer_output_size: unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int,
    set_render_draw_color: unsafe extern "C" fn(*mut c_void, u8, u8, u8, u8) -> c_int,
    render_clear: unsafe extern "C" fn(*mut c_void) -> c_int,
    render_fill_rect: unsafe extern "C" fn(*mut c_void, *const SdlRect) -> c_int,
    render_draw_rect: unsafe extern "C" fn(*mut c_void, *const SdlRect) -> c_int,
    render_draw_line: unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int, c_int) -> c_int,
    render_copy:
        unsafe extern "C" fn(*mut c_void, *mut c_void, *const SdlRect, *const SdlRect) -> c_int,
    render_present: unsafe extern "C" fn(*mut c_void),
    create_texture: unsafe extern "C" fn(*mut c_void, u32, c_int, c_int, c_int) -> *mut c_void,
    destroy_texture: unsafe extern "C" fn(*mut c_void),
    update_texture:
        unsafe extern "C" fn(*mut c_void, *const SdlRect, *const c_void, c_int) -> c_int,
    poll_event: unsafe extern "C" fn(*mut SdlEvent) -> c_int,
    start_text_input: unsafe extern "C" fn(),
    free: unsafe extern "C" fn(*mut c_void),
    open_audio_device: unsafe extern "C" fn(
        *const c_char,
        c_int,
        *const SdlAudioSpec,
        *mut SdlAudioSpec,
        c_int,
    ) -> u32,
    pause_audio_device: unsafe extern "C" fn(u32, c_int),
    close_audio_device: unsafe extern "C" fn(u32),
    queue_audio: unsafe extern "C" fn(u32, *const c_void, u32) -> c_int,
    get_queued_audio_size: unsafe extern "C" fn(u32) -> u32,
}

unsafe fn load_sym<T: Copy>(lib: *mut c_void, name: &CStr) -> Result<T, String> {
    let p = libc::dlsym(lib, name.as_ptr());
    if p.is_null() {
        return Err(format!("missing SDL2 symbol: {}", name.to_string_lossy()));
    }
    Ok(std::mem::transmute_copy(&p))
}

impl SdlApi {
    fn load() -> Result<Self, String> {
        unsafe {
            let lib = libc::dlopen(
                c"libSDL2-2.0.so.0".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            );
            if lib.is_null() {
                return Err("libSDL2-2.0.so.0 not found".to_string());
            }
            Ok(Self {
                _lib: lib,
                init: load_sym(lib, c"SDL_Init")?,
                quit: load_sym(lib, c"SDL_Quit")?,
                get_error: load_sym(lib, c"SDL_GetError")?,
                set_hint: load_sym(lib, c"SDL_SetHint")?,
                create_window: load_sym(lib, c"SDL_CreateWindow")?,
                destroy_window: load_sym(lib, c"SDL_DestroyWindow")?,
                set_window_title: load_sym(lib, c"SDL_SetWindowTitle")?,
                set_window_fullscreen: load_sym(lib, c"SDL_SetWindowFullscreen")?,
                get_window_size: load_sym(lib, c"SDL_GetWindowSize")?,
                create_renderer: load_sym(lib, c"SDL_CreateRenderer")?,
                destroy_renderer: load_sym(lib, c"SDL_DestroyRenderer")?,
                get_renderer_output_size: load_sym(lib, c"SDL_GetRendererOutputSize")?,
                set_render_draw_color: load_sym(lib, c"SDL_SetRenderDrawColor")?,
                render_clear: load_sym(lib, c"SDL_RenderClear")?,
                render_fill_rect: load_sym(lib, c"SDL_RenderFillRect")?,
                render_draw_rect: load_sym(lib, c"SDL_RenderDrawRect")?,
                render_draw_line: load_sym(lib, c"SDL_RenderDrawLine")?,
                render_copy: load_sym(lib, c"SDL_RenderCopy")?,
                render_present: load_sym(lib, c"SDL_RenderPresent")?,
                create_texture: load_sym(lib, c"SDL_CreateTexture")?,
                destroy_texture: load_sym(lib, c"SDL_DestroyTexture")?,
                update_texture: load_sym(lib, c"SDL_UpdateTexture")?,
                poll_event: load_sym(lib, c"SDL_PollEvent")?,
                start_text_input: load_sym(lib, c"SDL_StartTextInput")?,
                free: load_sym(lib, c"SDL_free")?,
                open_audio_device: load_sym(lib, c"SDL_OpenAudioDevice")?,
                pause_audio_device: load_sym(lib, c"SDL_PauseAudioDevice")?,
                close_audio_device: load_sym(lib, c"SDL_CloseAudioDevice")?,
                queue_audio: load_sym(lib, c"SDL_QueueAudio")?,
                get_queued_audio_size: load_sym(lib, c"SDL_GetQueuedAudioSize")?,
            })
        }
    }

    fn err_str(&self) -> String {
        unsafe {
            let p = (self.get_error)();
            if p.is_null() {
                "unknown SDL2 error".to_string()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }
}

pub enum WinEvent {
    Quit,
    Touch(i32, f32, f32),
    Wheel(f32, f32, f32, f32, bool),
    Key(i32, i32, i32),
    Text(String),
    Back,
    Home,
    Rotate,
    DropFile(String),
    Exposed,
}

pub struct NativeWindow {
    api: SdlApi,
    win: *mut c_void,
    ren: *mut c_void,
    tex: *mut c_void,
    tex_w: i32,
    tex_h: i32,
    audio_dev: u32,
    fullscreen: bool,
    hover_btn: Option<usize>,
    touch_active: bool,
    scratch: Vec<u32>,
    last_mx: i32,
    last_my: i32,
}

fn fit_rect(win_w: i32, win_h: i32, src_w: i32, src_h: i32) -> SdlRect {
    if win_w <= 0 || win_h <= 0 || src_w <= 0 || src_h <= 0 {
        return SdlRect {
            x: 0,
            y: 0,
            w: win_w.max(1),
            h: win_h.max(1),
        };
    }
    let scale = (win_w as f32 / src_w as f32).min(win_h as f32 / src_h as f32);
    let dw = (src_w as f32 * scale).round().max(1.0) as i32;
    let dh = (src_h as f32 * scale).round().max(1.0) as i32;
    SdlRect {
        x: (win_w - dw) / 2,
        y: (win_h - dh) / 2,
        w: dw,
        h: dh,
    }
}

fn sdl_key_to_android(sym: i32) -> Option<i32> {
    if (97..=122).contains(&sym) {
        return Some(sym - 97 + 29); // a-z
    }
    if (48..=57).contains(&sym) {
        return Some(sym - 48 + 7); // 0-9
    }
    match sym {
        8 => Some(67),           // Backspace
        9 => Some(61),           // Tab
        13 => Some(66),          // Return
        27 => Some(4),           // Escape -> Back
        32 => Some(62),          // Space
        127 => Some(112),        // Delete
        0x4000_004a => Some(122), // Home
        0x4000_004d => Some(123), // End
        0x4000_004f => Some(22),  // Right
        0x4000_0050 => Some(21),  // Left
        0x4000_0051 => Some(20),  // Down
        0x4000_0052 => Some(19),  // Up
        _ => None,
    }
}

impl NativeWindow {
    pub fn open(w: i32, h: i32) -> Result<Self, String> {
        let api = SdlApi::load()?;
        unsafe {
            (api.set_hint)(c"SDL_RENDER_SCALE_QUALITY".as_ptr(), c"1".as_ptr());
            (api.set_hint)(c"SDL_VIDEO_WAYLAND_ALLOW_LIBDECOR".as_ptr(), c"1".as_ptr());
            if (api.init)(SDL_INIT_VIDEO | SDL_INIT_AUDIO) != 0 {
                // Retry video-only if audio subsystem unavailable
                if (api.init)(SDL_INIT_VIDEO) != 0 {
                    return Err(format!("SDL_Init failed: {}", api.err_str()));
                }
            }
            let target_h = h.min(820).max(320);
            let target_w = ((w as f32) * (target_h as f32 / h.max(1) as f32)).round() as i32;
            let win = (api.create_window)(
                c"Microdroid".as_ptr(),
                SDL_WINDOWPOS_CENTERED,
                SDL_WINDOWPOS_CENTERED,
                target_w.max(240),
                target_h + NAV_BAR_H,
                SDL_WINDOW_RESIZABLE | SDL_WINDOW_ALLOW_HIGHDPI,
            );
            if win.is_null() {
                let err = api.err_str();
                (api.quit)();
                return Err(format!("SDL_CreateWindow failed: {err}"));
            }
            let mut ren = (api.create_renderer)(
                win,
                -1,
                SDL_RENDERER_ACCELERATED | SDL_RENDERER_PRESENTVSYNC,
            );
            if ren.is_null() {
                ren = (api.create_renderer)(win, -1, SDL_RENDERER_ACCELERATED);
            }
            if ren.is_null() {
                ren = (api.create_renderer)(win, -1, 0);
            }
            if ren.is_null() {
                let err = api.err_str();
                (api.destroy_window)(win);
                (api.quit)();
                return Err(format!("SDL_CreateRenderer failed: {err}"));
            }
            let tex = (api.create_texture)(
                ren,
                SDL_PIXELFORMAT_ABGR8888,
                SDL_TEXTUREACCESS_STREAMING,
                w.max(1),
                h.max(1),
            );
            if tex.is_null() {
                let err = api.err_str();
                (api.destroy_renderer)(ren);
                (api.destroy_window)(win);
                (api.quit)();
                return Err(format!("SDL_CreateTexture failed: {err}"));
            }
            let desired = SdlAudioSpec {
                freq: 48000,
                format: AUDIO_S16LSB,
                channels: 2,
                silence: 0,
                samples: 1024,
                padding: 0,
                size: 0,
                callback: std::ptr::null_mut(),
                userdata: std::ptr::null_mut(),
            };
            let mut obtained = desired;
            let audio_dev =
                (api.open_audio_device)(std::ptr::null(), 0, &desired, &mut obtained, 0);
            if audio_dev > 0 {
                (api.pause_audio_device)(audio_dev, 0);
            }
            (api.start_text_input)();
            Ok(Self {
                api,
                win,
                ren,
                tex,
                tex_w: w.max(1),
                tex_h: h.max(1),
                audio_dev,
                fullscreen: false,
                hover_btn: None,
                touch_active: false,
                scratch: Vec::new(),
                last_mx: w / 2,
                last_my: h / 2,
            })
        }
    }

    pub fn update_rect(&mut self, sw: i32, sh: i32, part: &IRect, px: &[u8], stride: usize) {
        let (sw, sh) = (sw.max(1), sh.max(1));
        if sw != self.tex_w || sh != self.tex_h {
            unsafe {
                let next = (self.api.create_texture)(
                    self.ren,
                    SDL_PIXELFORMAT_ABGR8888,
                    SDL_TEXTUREACCESS_STREAMING,
                    sw,
                    sh,
                );
                if !next.is_null() {
                    (self.api.destroy_texture)(self.tex);
                    self.tex = next;
                    self.tex_w = sw;
                    self.tex_h = sh;
                }
            }
        }
        let pw = part.w();
        let ph = part.h();
        if pw <= 0 || ph <= 0 || stride == 0 {
            return;
        }
        let rect = SdlRect {
            x: part.l,
            y: part.t,
            w: pw,
            h: ph,
        };
        let short = stride < pw as usize * 4;
        if short {
            self.scratch.resize(pw as usize * ph as usize, 0);
            for (row_idx, line) in px.chunks_exact(stride).take(ph as usize).enumerate() {
                let dst = &mut self.scratch[row_idx * pw as usize..(row_idx + 1) * pw as usize];
                for (x, out) in dst.iter_mut().enumerate() {
                    *out = tinydroid_core::gfx::paint::from565(
                        line[x * 2] as u32 | (line[x * 2 + 1] as u32) << 8,
                    );
                }
            }
            unsafe {
                (self.api.update_texture)(
                    self.tex,
                    &rect,
                    self.scratch.as_ptr().cast(),
                    pw * 4,
                );
            }
        } else {
            unsafe {
                (self.api.update_texture)(self.tex, &rect, px.as_ptr().cast(), stride as c_int);
            }
        }
    }

    fn nav_bar_h(&self) -> i32 {
        NAV_BAR_H
    }

    fn draw_nav_bar(&self, ow: i32, oh: i32, bar_h: i32) {
        let bar_y = oh - bar_h;
        unsafe {
            (self.api.set_render_draw_color)(self.ren, 0x10, 0x18, 0x29, 0xff);
            let bg = SdlRect { x: 0, y: bar_y, w: ow, h: bar_h };
            (self.api.render_fill_rect)(self.ren, &bg);
            (self.api.set_render_draw_color)(self.ren, 0x26, 0x34, 0x4f, 0xff);
            (self.api.render_draw_line)(self.ren, 0, bar_y, ow, bar_y);

            let slot_w = ow / 4;
            for idx in 0..4usize {
                let sx = idx as i32 * slot_w;
                let sw = if idx == 3 { ow - sx } else { slot_w };
                if self.hover_btn == Some(idx) {
                    (self.api.set_render_draw_color)(self.ren, 0x1e, 0x2d, 0x4a, 0xff);
                    let hi = SdlRect {
                        x: sx + 6,
                        y: bar_y + 4,
                        w: (sw - 12).max(1),
                        h: (bar_h - 8).max(1),
                    };
                    (self.api.render_fill_rect)(self.ren, &hi);
                }
                let cx = sx + sw / 2;
                let cy = bar_y + bar_h / 2;
                let r = (bar_h / 5).clamp(5, 9);
                (self.api.set_render_draw_color)(self.ren, 0xe2, 0xe8, 0xf0, 0xff);
                match idx {
                    0 => {
                        // Back chevron (<)
                        (self.api.render_draw_line)(self.ren, cx + r / 2, cy - r, cx - r / 2, cy);
                        (self.api.render_draw_line)(self.ren, cx + r / 2 + 1, cy - r, cx - r / 2 + 1, cy);
                        (self.api.render_draw_line)(self.ren, cx - r / 2, cy, cx + r / 2, cy + r);
                        (self.api.render_draw_line)(self.ren, cx - r / 2 + 1, cy, cx + r / 2 + 1, cy + r);
                    }
                    1 => {
                        // Home rounded square outline
                        let box1 = SdlRect { x: cx - r, y: cy - r, w: r * 2, h: r * 2 };
                        let box2 = SdlRect { x: cx - r + 1, y: cy - r + 1, w: (r * 2 - 2).max(1), h: (r * 2 - 2).max(1) };
                        (self.api.render_draw_rect)(self.ren, &box1);
                        (self.api.render_draw_rect)(self.ren, &box2);
                    }
                    2 => {
                        // Rotate clockwise arrow (↻)
                        (self.api.render_draw_line)(self.ren, cx - r, cy - r, cx + r - 1, cy - r);
                        (self.api.render_draw_line)(self.ren, cx - r, cy - r + 1, cx + r - 1, cy - r + 1);
                        (self.api.render_draw_line)(self.ren, cx - r, cy - r, cx - r, cy + r);
                        (self.api.render_draw_line)(self.ren, cx - r + 1, cy - r, cx - r + 1, cy + r);
                        (self.api.render_draw_line)(self.ren, cx - r, cy + r, cx + r, cy + r);
                        (self.api.render_draw_line)(self.ren, cx - r, cy + r - 1, cx + r, cy + r - 1);
                        (self.api.render_draw_line)(self.ren, cx + r, cy + 2, cx + r, cy + r);
                        (self.api.render_draw_line)(self.ren, cx + r - 1, cy + 2, cx + r - 1, cy + r);
                        // Arrowhead pointing right
                        (self.api.render_draw_line)(self.ren, cx + r - 3, cy - r - 3, cx + r + 1, cy - r);
                        (self.api.render_draw_line)(self.ren, cx + r - 3, cy - r - 2, cx + r + 1, cy - r + 1);
                        (self.api.render_draw_line)(self.ren, cx + r - 3, cy - r + 4, cx + r + 1, cy - r + 1);
                        (self.api.render_draw_line)(self.ren, cx + r - 3, cy - r + 3, cx + r + 1, cy - r);
                    }
                    _ => {
                        let l = (r / 2 + 1).max(3);
                        if !self.fullscreen {
                            // Fullscreen 4-corner outward brackets
                            (self.api.render_draw_line)(self.ren, cx - r, cy - r, cx - r + l, cy - r);
                            (self.api.render_draw_line)(self.ren, cx - r, cy - r, cx - r, cy - r + l);
                            (self.api.render_draw_line)(self.ren, cx + r, cy - r, cx + r - l, cy - r);
                            (self.api.render_draw_line)(self.ren, cx + r, cy - r, cx + r, cy - r + l);
                            (self.api.render_draw_line)(self.ren, cx - r, cy + r, cx - r + l, cy + r);
                            (self.api.render_draw_line)(self.ren, cx - r, cy + r, cx - r, cy + r - l);
                            (self.api.render_draw_line)(self.ren, cx + r, cy + r, cx + r - l, cy + r);
                            (self.api.render_draw_line)(self.ren, cx + r, cy + r, cx + r, cy + r - l);
                        } else {
                            // Exit-fullscreen 4-corner inward arrows
                            let o = (r / 2).max(2);
                            (self.api.render_draw_line)(self.ren, cx - o, cy - o, cx - o - l, cy - o);
                            (self.api.render_draw_line)(self.ren, cx - o, cy - o, cx - o, cy - o - l);
                            (self.api.render_draw_line)(self.ren, cx + o, cy - o, cx + o + l, cy - o);
                            (self.api.render_draw_line)(self.ren, cx + o, cy - o, cx + o, cy - o - l);
                            (self.api.render_draw_line)(self.ren, cx - o, cy + o, cx - o - l, cy + o);
                            (self.api.render_draw_line)(self.ren, cx - o, cy + o, cx - o, cy + o + l);
                            (self.api.render_draw_line)(self.ren, cx + o, cy + o, cx + o + l, cy + o);
                            (self.api.render_draw_line)(self.ren, cx + o, cy + o, cx + o, cy + o + l);
                        }
                    }
                }
            }
        }
    }

    pub fn present(&mut self) {
        let mut ww = self.tex_w;
        let mut wh = self.tex_h + self.nav_bar_h();
        let mut ow = ww;
        let mut oh = wh;
        unsafe {
            (self.api.get_window_size)(self.win, &mut ww, &mut wh);
            let _ = (self.api.get_renderer_output_size)(self.ren, &mut ow, &mut oh);
            let bar_out_h =
                (NAV_BAR_H as f32 * (oh as f32 / wh.max(1) as f32)).round() as i32;
            let dst = fit_rect(ow, (oh - bar_out_h).max(1), self.tex_w, self.tex_h);
            (self.api.set_render_draw_color)(self.ren, 0x0a, 0x0f, 0x1c, 0xff);
            (self.api.render_clear)(self.ren);
            (self.api.render_copy)(self.ren, self.tex, std::ptr::null(), &dst);
            if bar_out_h > 0 {
                self.draw_nav_bar(ow, oh, bar_out_h);
            }
            (self.api.render_present)(self.ren);
        }
    }

    pub fn queue_audio(&mut self, pcm: &[i16]) {
        if self.audio_dev == 0 || pcm.is_empty() {
            return;
        }
        unsafe {
            let queued = (self.api.get_queued_audio_size)(self.audio_dev);
            if queued < 48000 * 4 / 2 {
                (self.api.queue_audio)(self.audio_dev, pcm.as_ptr().cast(), (pcm.len() * 2) as u32);
            }
        }
    }

    pub fn has_audio(&self) -> bool {
        self.audio_dev > 0
    }

    pub fn set_title(&self, title: &str) {
        if let Ok(c) = CString::new(title) {
            unsafe {
                (self.api.set_window_title)(self.win, c.as_ptr());
            }
        }
    }

    pub fn toggle_fullscreen(&mut self) {
        self.fullscreen = !self.fullscreen;
        unsafe {
            let flag = if self.fullscreen {
                SDL_WINDOW_FULLSCREEN_DESKTOP
            } else {
                0
            };
            (self.api.set_window_fullscreen)(self.win, flag);
        }
    }

    fn map_coords(&self, wx: i32, wy: i32) -> (f32, f32) {
        let mut ww = self.tex_w;
        let mut wh = self.tex_h + self.nav_bar_h();
        unsafe {
            (self.api.get_window_size)(self.win, &mut ww, &mut wh);
        }
        let dst = fit_rect(ww, (wh - self.nav_bar_h()).max(1), self.tex_w, self.tex_h);
        let gx = ((wx - dst.x) as f32 / dst.w.max(1) as f32) * self.tex_w as f32;
        let gy = ((wy - dst.y) as f32 / dst.h.max(1) as f32) * self.tex_h as f32;
        (gx, gy)
    }

    pub fn poll_event(&mut self) -> Option<WinEvent> {
        let mut ev = SdlEvent([0u8; 56]);
        loop {
            let got = unsafe { (self.api.poll_event)(&mut ev) };
            if got == 0 {
                return None;
            }
            match ev.ty() {
                SDL_QUIT => return Some(WinEvent::Quit),
                SDL_WINDOWEVENT => {
                    let sub = ev.u8_at(12);
                    if matches!(
                        sub,
                        SDL_WINDOWEVENT_EXPOSED | SDL_WINDOWEVENT_RESIZED | SDL_WINDOWEVENT_SIZE_CHANGED
                    ) {
                        return Some(WinEvent::Exposed);
                    }
                }
                SDL_MOUSEBUTTONDOWN => {
                    let btn = ev.u8_at(16);
                    let mx = ev.i32_at(20);
                    let my = ev.i32_at(24);
                    self.last_mx = mx;
                    self.last_my = my;
                    if btn == SDL_BUTTON_LEFT {
                        let mut ww = self.tex_w;
                        let mut wh = self.tex_h + self.nav_bar_h();
                        unsafe {
                            (self.api.get_window_size)(self.win, &mut ww, &mut wh);
                        }
                        if my >= wh - NAV_BAR_H {
                            let slot = ((mx.max(0) * 4) / ww.max(1)).clamp(0, 3);
                            match slot {
                                0 => return Some(WinEvent::Back),
                                1 => return Some(WinEvent::Home),
                                2 => return Some(WinEvent::Rotate),
                                _ => {
                                    self.toggle_fullscreen();
                                    return Some(WinEvent::Exposed);
                                }
                            }
                        }
                        self.touch_active = true;
                        let (gx, gy) = self.map_coords(mx, my);
                        return Some(WinEvent::Touch(0, gx, gy));
                    } else if btn == SDL_BUTTON_RIGHT {
                        return Some(WinEvent::Back);
                    }
                }
                SDL_MOUSEMOTION => {
                    let state = ev.u32_at(16);
                    let mx = ev.i32_at(20);
                    let my = ev.i32_at(24);
                    self.last_mx = mx;
                    self.last_my = my;
                    let mut ww = self.tex_w;
                    let mut wh = self.tex_h + self.nav_bar_h();
                    unsafe {
                        (self.api.get_window_size)(self.win, &mut ww, &mut wh);
                    }
                    let new_hover = if my >= wh - NAV_BAR_H {
                        Some(((mx.max(0) * 4) / ww.max(1)).clamp(0, 3) as usize)
                    } else {
                        None
                    };
                    if self.touch_active && (state & SDL_BUTTON_LMASK) != 0 {
                        let (gx, gy) = self.map_coords(mx, my);
                        return Some(WinEvent::Touch(2, gx, gy));
                    }
                    if new_hover != self.hover_btn {
                        self.hover_btn = new_hover;
                        return Some(WinEvent::Exposed);
                    }
                }
                SDL_MOUSEBUTTONUP => {
                    let btn = ev.u8_at(16);
                    let mx = ev.i32_at(20);
                    let my = ev.i32_at(24);
                    self.last_mx = mx;
                    self.last_my = my;
                    if btn == SDL_BUTTON_LEFT && self.touch_active {
                        self.touch_active = false;
                        let (gx, gy) = self.map_coords(mx, my);
                        return Some(WinEvent::Touch(1, gx, gy));
                    }
                }
                SDL_MOUSEWHEEL => {
                    let dir = ev.u32_at(24);
                    let sign = if dir == 1 { -1.0 } else { 1.0 };
                    let px = ev.f32_at(28) * sign;
                    let py = ev.f32_at(32) * sign;
                    let (gx, gy) = self.map_coords(self.last_mx, self.last_my);
                    let dx = (px * 60.0).clamp(-168.0, 168.0);
                    let dy = (py * 60.0).clamp(-168.0, 168.0);
                    let notch = (px.abs() + py.abs()) >= 0.8;
                    return Some(WinEvent::Wheel(gx, gy, dx, dy, notch));
                }
                SDL_KEYDOWN | SDL_KEYUP => {
                    let down = ev.ty() == SDL_KEYDOWN;
                    let sym = ev.i32_at(20);
                    let kmod = ev.u32_at(24);
                    let shift = (kmod & 0x0003) != 0;
                    if down {
                        if sym == 27 && self.fullscreen {
                            self.toggle_fullscreen();
                            return Some(WinEvent::Exposed);
                        } else if sym == 0x4000_0044 {
                            // F11
                            self.toggle_fullscreen();
                            return Some(WinEvent::Exposed);
                        } else if sym == 0x4000_0042 {
                            // F9 -> Rotate
                            return Some(WinEvent::Rotate);
                        } else if sym == 0x4000_003c {
                            // F2 -> Home
                            return Some(WinEvent::Home);
                        }
                    }
                    if let Some(code) = sdl_key_to_android(sym) {
                        return Some(WinEvent::Key(if down { 0 } else { 1 }, code, i32::from(shift)));
                    }
                }
                SDL_TEXTINPUT => {
                    let slice = &ev.0[12..44];
                    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                    if end > 0 {
                        if let Ok(s) = std::str::from_utf8(&slice[..end]) {
                            return Some(WinEvent::Text(s.to_string()));
                        }
                    }
                }
                SDL_DROPFILE => {
                    let p = ev.ptr_at(8);
                    if !p.is_null() {
                        let s = unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() };
                        unsafe {
                            (self.api.free)(p.cast());
                        }
                        return Some(WinEvent::DropFile(s));
                    }
                }
                _ => {}
            }
        }
    }
}

impl Drop for NativeWindow {
    fn drop(&mut self) {
        unsafe {
            if self.audio_dev > 0 {
                (self.api.close_audio_device)(self.audio_dev);
            }
            if !self.tex.is_null() {
                (self.api.destroy_texture)(self.tex);
            }
            if !self.ren.is_null() {
                (self.api.destroy_renderer)(self.ren);
            }
            if !self.win.is_null() {
                (self.api.destroy_window)(self.win);
            }
            (self.api.quit)();
        }
    }
}
