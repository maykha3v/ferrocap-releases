//! The snip overlay as Ferrocap's own window (not a window of the UI framework).
//!
//! Made once at start-up on its own thread and kept hidden, so a snip never waits for a window to be
//! created or for the main app to wake up. It is a layered window: Windows shows it together with its
//! first picture, so it can't flash white or black. Each frame redraws only what changed (the strips
//! under the guide lines, the cursor and magnifier, the selection while dragging) and hands Windows just
//! those rectangles.
//!
//! Looks and works like the old overlay: frozen, dimmed screen; drag for a region, or pick a window or
//! the whole screen (R / W / F or the toolbar); Esc or the X cancels. The picked image goes to the snip
//! editor (`snip::deliver`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use ab_glyph::{Font, FontVec, ScaleFont, point};
use eframe::egui::Color32;
use tiny_skia::{FillRule, LineCap, Paint, PathBuilder, Pixmap, Rect as SRect, Stroke, Transform};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::snip::Img;

pub struct Job {
    pub shot: Img,
    pub mon: (i32, i32, i32, i32),
    pub wins: Vec<(i32, i32, i32, i32)>,
    pub restore_main: bool,
    pub hz: u32,
    pub t0: Instant,
}

static TX: Mutex<Option<Sender<Job>>> = Mutex::new(None);
static HWND_: AtomicUsize = AtomicUsize::new(0);
static OPEN: AtomicBool = AtomicBool::new(false);
const WM_JOB: u32 = WM_APP + 7;
pub const TITLE: &str = "Ferrocap snip";

/// Start the overlay thread (once). Its window is made hidden right away.
pub fn spawn() {
    if TX.lock().unwrap().is_some() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel::<Job>();
    *TX.lock().unwrap() = Some(tx);
    let _ = std::thread::Builder::new().name("snip-overlay".into()).spawn(move || run(rx));
}

/// Show the overlay for this snip. Gives the job back when the overlay window isn't available (the old
/// overlay is used then).
pub fn show(job: Job) -> Result<(), Job> {
    let h = HWND_.load(Ordering::SeqCst);
    if h == 0 || std::env::var_os("FC_OLD_SNIP").is_some() {
        return Err(job);
    }
    let Some(tx) = TX.lock().unwrap().clone() else { return Err(job) };
    OPEN.store(true, Ordering::SeqCst);
    if let Err(e) = tx.send(job) {
        OPEN.store(false, Ordering::SeqCst);
        return Err(e.0);
    }
    unsafe {
        PostMessageW(h as HWND, WM_JOB, 0, 0);
    }
    Ok(())
}

/// The overlay is on screen (or about to be).
pub fn is_open() -> bool {
    OPEN.load(Ordering::SeqCst)
}

// ------------------------------------------------------------------------------------------ drawing

fn col(c: Color32) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba8(c.r(), c.g(), c.b(), c.a())
}

fn rgba(c: Color32, a: f32) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba8(c.r(), c.g(), c.b(), (a.clamp(0.0, 1.0) * 255.0) as u8)
}

fn paint(c: tiny_skia::Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(c);
    p.anti_alias = true;
    p
}

fn rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

fn fill_round(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, c: tiny_skia::Color) {
    if let Some(p) = rounded(x, y, w, h, r) {
        pm.fill_path(&p, &paint(c), FillRule::Winding, Transform::identity(), None);
    }
}

fn stroke_round(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, width: f32, c: tiny_skia::Color) {
    if let Some(p) = rounded(x, y, w, h, r) {
        let st = Stroke { width, ..Default::default() };
        pm.stroke_path(&p, &paint(c), &st, Transform::identity(), None);
    }
}

fn fill_rect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, c: tiny_skia::Color) {
    if let Some(r) = SRect::from_xywh(x, y, w.max(0.0), h.max(0.0)) {
        pm.fill_rect(r, &paint(c), Transform::identity(), None);
    }
}

fn line(pm: &mut Pixmap, pts: &[(f32, f32)], width: f32, c: tiny_skia::Color) {
    if pts.len() < 2 {
        return;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(pts[0].0, pts[0].1);
    for p in &pts[1..] {
        pb.line_to(p.0, p.1);
    }
    if let Some(path) = pb.finish() {
        let st = Stroke { width, line_cap: LineCap::Round, ..Default::default() };
        pm.stroke_path(&path, &paint(c), &st, Transform::identity(), None);
    }
}

fn circle(pm: &mut Pixmap, x: f32, y: f32, r: f32, c: tiny_skia::Color) {
    if let Some(p) = PathBuilder::from_circle(x, y, r) {
        pm.fill_path(&p, &paint(c), FillRule::Winding, Transform::identity(), None);
    }
}

struct Fonts {
    ui: Option<FontVec>,
    mono: Option<FontVec>,
    icons: Option<FontVec>,
}

fn load_font(files: &[&str]) -> Option<FontVec> {
    files.iter().find_map(|f| std::fs::read(format!("C:\\Windows\\Fonts\\{f}")).ok().and_then(|b| FontVec::try_from_vec(b).ok()))
}

fn text_width(font: &FontVec, s: &str, size: f32) -> f32 {
    let sc = font.as_scaled(size);
    let mut w = 0.0;
    let mut prev = None;
    for ch in s.chars() {
        let id = font.glyph_id(ch);
        if let Some(p) = prev {
            w += sc.kern(p, id);
        }
        w += sc.h_advance(id);
        prev = Some(id);
    }
    w
}

/// Text with its left edge at x, vertically centered on y_mid.
fn text(pm: &mut Pixmap, font: &FontVec, s: &str, size: f32, x: f32, y_mid: f32, c: Color32) {
    let sc = font.as_scaled(size);
    let base = y_mid + (sc.ascent() + sc.descent()) / 2.0;
    let (w, h) = (pm.width() as i32, pm.height() as i32);
    let data = pm.data_mut();
    let mut xx = x;
    let mut prev = None;
    for ch in s.chars() {
        let id = font.glyph_id(ch);
        if let Some(p) = prev {
            xx += sc.kern(p, id);
        }
        if let Some(og) = font.outline_glyph(id.with_scale_and_position(size, point(xx, base))) {
            let b = og.px_bounds();
            og.draw(|gx, gy, cov| {
                let px = b.min.x as i32 + gx as i32;
                let py = b.min.y as i32 + gy as i32;
                if px < 0 || py < 0 || px >= w || py >= h {
                    return;
                }
                let k = ((py * w + px) * 4) as usize;
                let a = cov.clamp(0.0, 1.0) * c.a() as f32 / 255.0;
                for (i, v) in [c.r(), c.g(), c.b()].iter().enumerate() {
                    data[k + i] = (data[k + i] as f32 * (1.0 - a) + *v as f32 * a) as u8;
                }
                data[k + 3] = 255;
            });
        }
        xx += sc.h_advance(id);
        prev = Some(id);
    }
}

// ------------------------------------------------------------------------------------------ state

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Region,
    Window,
    Screen,
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct IR {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl IR {
    fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0: x0.floor() as i32, y0: y0.floor() as i32, x1: x1.ceil() as i32, y1: y1.ceil() as i32 }
    }
    fn pad(self, p: i32) -> Self {
        Self { x0: self.x0 - p, y0: self.y0 - p, x1: self.x1 + p, y1: self.y1 + p }
    }
    fn clamp(self, w: i32, h: i32) -> Self {
        Self { x0: self.x0.clamp(0, w), y0: self.y0.clamp(0, h), x1: self.x1.clamp(0, w), y1: self.y1.clamp(0, h) }
    }
    fn empty(&self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }
    fn hits(&self, o: &IR) -> bool {
        self.x0 < o.x1 && o.x0 < self.x1 && self.y0 < o.y1 && o.y0 < self.y1
    }
    fn contains(&self, o: &IR) -> bool {
        self.x0 <= o.x0 && self.y0 <= o.y0 && self.x1 >= o.x1 && self.y1 >= o.y1
    }
    fn union(&self, o: &IR) -> IR {
        IR { x0: self.x0.min(o.x0), y0: self.y0.min(o.y0), x1: self.x1.max(o.x1), y1: self.y1.max(o.y1) }
    }
    fn area(&self) -> i64 {
        if self.empty() { 0 } else { (self.x1 - self.x0) as i64 * (self.y1 - self.y0) as i64 }
    }
}

struct Dib {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp as _);
            DeleteDC(self.dc);
        }
    }
}

/// the window that had focus before the snip (given back when it closes)
static PREV_FG: AtomicUsize = AtomicUsize::new(0);

struct Snip {
    job: Job,
    w: i32,
    h: i32,
    /// UI scale (monitor DPI / 96)
    s: f32,
    dim: Vec<u8>,
    back: Pixmap,
    dib: Dib,
    mode: Mode,
    /// region drag, image px
    drag: Option<((f32, f32), (f32, f32))>,
    press: Option<(i32, i32)>,
    pressed_toolbar: bool,
    cursor: Option<(f32, f32)>,
    hover_btn: Option<usize>,
    /// what the screen shows now: overlay rects and the selection
    shown_items: Vec<IR>,
    shown_sel: Option<IR>,
    shown_toolbar: Option<(Option<usize>, u8)>,
    first: bool,
    dirty: bool,
    last_frame: Instant,
    spin0: Instant,
    esc_was_down: bool,
    focused: bool,
    focus_tries: u32,
    frames: u32,
    shown_at: Option<f32>,
}

struct Ctx {
    hwnd: HWND,
    fonts: Fonts,
    snip: Option<Snip>,
    result: Option<Option<Img>>,
}

thread_local! {
    static CTX: std::cell::RefCell<Option<Ctx>> = const { std::cell::RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Ctx) -> R) -> Option<R> {
    CTX.with(|c| c.try_borrow_mut().ok().and_then(|mut c| c.as_mut().map(f)))
}

// ------------------------------------------------------------------------------------------ thread

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn run(rx: Receiver<Job>) {
    unsafe {
        // the overlay must follow the mouse even with a game using every core
        windows_sys::Win32::System::Threading::SetThreadPriority(
            windows_sys::Win32::System::Threading::GetCurrentThread(),
            windows_sys::Win32::System::Threading::THREAD_PRIORITY_ABOVE_NORMAL,
        );
        let class = wide("FerrocapSnipOverlay");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), lpszClassName: class.as_ptr(), hInstance: std::ptr::null_mut(), ..std::mem::zeroed() };
        RegisterClassW(&wc);
        let title = wide(TITLE);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            16,
            16,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        if hwnd.is_null() {
            log::warn!("snip overlay window could not be made");
            return;
        }
        let no_anim: u32 = 1;
        windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
            hwnd,
            windows_sys::Win32::Graphics::Dwm::DWMWA_TRANSITIONS_FORCEDISABLED as u32,
            &no_anim as *const _ as *const _,
            4,
        );
        let fonts = Fonts {
            ui: load_font(&["seguisb.ttf", "segoeuib.ttf", "segoeui.ttf", "arial.ttf"]),
            mono: load_font(&["consola.ttf", "CascadiaMono.ttf", "cour.ttf"]),
            icons: load_font(&["SegoeIcons.ttf", "segmdl2.ttf"]),
        };
        CTX.with(|c| *c.borrow_mut() = Some(Ctx { hwnd, fonts, snip: None, result: None }));
        HWND_.store(hwnd as usize, Ordering::SeqCst);

        let mut msg: MSG = std::mem::zeroed();
        loop {
            let open = with(|c| c.snip.is_some()).unwrap_or(false);
            if !open {
                // idle: sleep until a message (a new snip) comes
                if GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) <= 0 {
                    return;
                }
                if msg.message == WM_JOB {
                    if let Ok(job) = rx.try_recv() {
                        begin(job);
                    }
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
                continue;
            }
            // open: handle input, draw when something changed (at most once per screen refresh), and
            // keep the reticle turning
            let period = with(|c| c.snip.as_ref().map(|s| 1000 / s.job.hz.clamp(60, 360)).unwrap_or(4)).unwrap_or(4);
            MsgWaitForMultipleObjects(0, std::ptr::null(), 0, period, QS_ALLINPUT);
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_JOB {
                    // a second snip while one is open: keep the open one
                    while rx.try_recv().is_ok() {}
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            tick();
            let done = with(|c| c.result.take()).flatten();
            if let Some(r) = done {
                finish(r);
            }
        }
    }
}

fn begin(job: Job) {
    let r = with(|c| {
        let (mx, my, mw, mh) = job.mon;
        let (w, h) = (job.shot.w as i32, job.shot.h as i32);
        if w <= 0 || h <= 0 || mw <= 0 || mh <= 0 {
            return false;
        }
        unsafe {
            // move it onto the snip's monitor first (while hidden), so it takes that monitor's scale
            SetWindowPos(c.hwnd, HWND_TOPMOST, mx, my, w, h, SWP_NOACTIVATE | SWP_HIDEWINDOW);
        }
        PREV_FG.store(unsafe { GetForegroundWindow() } as usize, Ordering::SeqCst);
        let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(c.hwnd) }.max(96);
        let s = dpi as f32 / 96.0;
        let mut pt = POINT { x: 0, y: 0 };
        unsafe { GetCursorPos(&mut pt) };
        let cursor = Some(((pt.x - mx) as f32, (pt.y - my) as f32)).filter(|(x, y)| *x >= 0.0 && *y >= 0.0 && *x < w as f32 && *y < h as f32);
        match new_snip(job, s, cursor) {
            Some(sn) => {
                c.snip = Some(sn);
                true
            }
            None => false,
        }
    })
    .unwrap_or(false);
    if !r {
        OPEN.store(false, Ordering::SeqCst);
        return;
    }
    crate::snip::snip_event("overlay: begin");
    tick();
}

fn new_snip(job: Job, s: f32, cursor: Option<(f32, f32)>) -> Option<Snip> {
    {
        let (w, h) = (job.shot.w as i32, job.shot.h as i32);
        // dimmed copy of the screenshot (half brightness, like before)
        let mut dim = job.shot.rgba.clone();
        for px in dim.chunks_exact_mut(4) {
            px[0] >>= 1;
            px[1] >>= 1;
            px[2] >>= 1;
            px[3] = 255;
        }
        let mut back = Pixmap::new(w as u32, h as u32)?;
        back.data_mut().copy_from_slice(&dim);
        let dib = unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let dc = CreateCompatibleDC(screen);
            ReleaseDC(std::ptr::null_mut(), screen);
            let mut bi: BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = w;
            bi.bmiHeader.biHeight = -h;
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            bi.bmiHeader.biCompression = BI_RGB;
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if bmp.is_null() || bits.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bmp as _);
            Dib { dc, bmp, old, bits: bits as *mut u8 }
        };
        Some(Snip {
            job,
            w,
            h,
            s,
            dim,
            back,
            dib,
            mode: Mode::Region,
            drag: None,
            press: None,
            pressed_toolbar: false,
            cursor,
            hover_btn: None,
            shown_items: Vec::new(),
            shown_sel: None,
            shown_toolbar: None,
            first: true,
            dirty: true,
            last_frame: Instant::now() - Duration::from_secs(1),
            spin0: Instant::now(),
            esc_was_down: unsafe { GetAsyncKeyState(VK_ESCAPE as i32) } as u16 & 0x8000 != 0,
            focused: false,
            focus_tries: 0,
            frames: 0,
            shown_at: None,
        })
    }
}

/// Troubleshooting: `--snip-overlay-test=DIR` draws the overlay over a made-up picture into DIR\overlay-*.png
/// (region hover, region drag, window mode), with no window on screen; also times the frames.
pub fn render_test(dir: &str) {
    let (w, h) = (1920u32, 1080u32);
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let k = ((y * w + x) * 4) as usize;
            rgba[k] = (x * 255 / w) as u8;
            rgba[k + 1] = (y * 255 / h) as u8;
            rgba[k + 2] = 160;
            rgba[k + 3] = 255;
            if (x / 40 + y / 40) % 2 == 0 {
                rgba[k + 2] = 90;
            }
        }
    }
    let job = Job { shot: Img { rgba, w, h }, mon: (0, 0, w as i32, h as i32), wins: vec![(300, 200, 800, 500), (0, 0, 1920, 1080)], restore_main: false, hz: 240, t0: Instant::now() };
    let fonts = Fonts {
        ui: load_font(&["seguisb.ttf", "segoeuib.ttf", "segoeui.ttf", "arial.ttf"]),
        mono: load_font(&["consola.ttf", "CascadiaMono.ttf", "cour.ttf"]),
        icons: load_font(&["SegoeIcons.ttf", "segmdl2.ttf"]),
    };
    let Some(mut sn) = new_snip(job, 1.25, Some((900.0, 500.0))) else { return };
    let save = |sn: &Snip, name: &str| {
        let _ = image::save_buffer(format!("{dir}/overlay-{name}.png"), sn.back.data(), w, h, image::ColorType::Rgba8);
    };
    let null: HWND = std::ptr::null_mut();
    render(&mut sn, &fonts, null);
    sn.hover_btn = Some(1);
    sn.dirty = true;
    render(&mut sn, &fonts, null);
    save(&sn, "a-hover");
    // drag a region, many small moves (timed)
    sn.hover_btn = None;
    sn.drag = Some(((600.0, 300.0), (600.0, 300.0)));
    let t = Instant::now();
    let mut n = 0;
    for i in 0..120 {
        let p = (600.0 + i as f32 * 4.0, 300.0 + i as f32 * 2.5);
        sn.cursor = Some(p);
        sn.drag = Some(((600.0, 300.0), p));
        sn.dirty = true;
        render(&mut sn, &fonts, null);
        n += 1;
    }
    let drag_ms = t.elapsed().as_secs_f64() * 1000.0 / n as f64;
    save(&sn, "b-drag");
    // move without dragging (guides + reticle + loupe)
    sn.drag = None;
    let t = Instant::now();
    for i in 0..120 {
        sn.cursor = Some((400.0 + i as f32 * 7.0, 700.0 - i as f32 * 3.0));
        sn.dirty = true;
        render(&mut sn, &fonts, null);
    }
    let move_ms = t.elapsed().as_secs_f64() * 1000.0 / 120.0;
    save(&sn, "c-move");
    sn.mode = Mode::Window;
    sn.cursor = Some((700.0, 400.0));
    sn.dirty = true;
    render(&mut sn, &fonts, null);
    save(&sn, "d-window");
    let _ = std::fs::write(format!("{dir}/overlay-times.txt"), format!("drag frame {drag_ms:.2} ms, move frame {move_ms:.2} ms\n"));
}

/// One step: keyboard fallbacks, focus, and a frame when one is due.
fn tick() {
    with(|c| {
        let hwnd = c.hwnd;
        let Some(sn) = c.snip.as_mut() else { return };
        // Esc works even without keyboard focus (Windows can refuse it to a window that just appeared)
        let esc = unsafe { GetAsyncKeyState(VK_ESCAPE as i32) } as u16 & 0x8000 != 0;
        if esc && !sn.esc_was_down && !sn.focused {
            c.result = Some(None);
            return;
        }
        sn.esc_was_down = esc;
        if !sn.first && !sn.focused && sn.focus_tries < 3 && sn.frames >= 1 {
            sn.focus_tries += 1;
            unsafe {
                let fg = GetForegroundWindow();
                if fg == hwnd {
                    sn.focused = true;
                } else {
                    let fg_tid = GetWindowThreadProcessId(fg, std::ptr::null_mut());
                    let me = windows_sys::Win32::System::Threading::GetCurrentThreadId();
                    let attached = fg_tid != 0 && fg_tid != me && windows_sys::Win32::System::Threading::AttachThreadInput(me, fg_tid, 1) != 0;
                    BringWindowToTop(hwnd);
                    SetForegroundWindow(hwnd);
                    SetFocus(hwnd);
                    if attached {
                        windows_sys::Win32::System::Threading::AttachThreadInput(me, fg_tid, 0);
                    }
                    if GetForegroundWindow() == hwnd {
                        sn.focused = true;
                        crate::snip::snip_event("overlay: focused");
                    }
                }
            }
        }
        let period = Duration::from_micros(1_000_000 / sn.job.hz.clamp(60, 360) as u64);
        // the reticle turns slowly: a frame for it at most 120 times a second
        let anim = sn.cursor.is_some() && sn.last_frame.elapsed() >= Duration::from_micros(8_300);
        if (sn.dirty || anim) && sn.last_frame.elapsed() >= period.mul_f32(0.9) {
            render(sn, &c.fonts, hwnd);
        }
    });
}

fn finish(r: Option<Img>) {
    let (job_restore, mon, t0, frames, shown_at) = match with(|c| {
        unsafe {
            ShowWindow(c.hwnd, SW_HIDE);
            // back to the game (or whatever you were in): the snip took the focus to read the keyboard
            let prev = PREV_FG.swap(0, Ordering::SeqCst) as HWND;
            if !prev.is_null() && prev != c.hwnd && IsWindow(prev) != 0 {
                SetForegroundWindow(prev);
            }
        }
        c.snip.take().map(|s| (s.job.restore_main, s.job.mon, s.job.t0, s.frames, s.shown_at))
    })
    .flatten()
    {
        Some(v) => v,
        None => return,
    };
    OPEN.store(false, Ordering::SeqCst);
    crate::snip::snip_event("overlay: closed");
    crate::snip::native_log(t0, shown_at, frames);
    crate::snip::deliver(r, mon, job_restore);
}

// ------------------------------------------------------------------------------------------ frame

const TB_W: f32 = 388.0;
const TB_H: f32 = 46.0;

fn toolbar_rect(sn: &Snip) -> (f32, f32, f32, f32) {
    let s = sn.s;
    let (w, h) = (TB_W * s, TB_H * s);
    (sn.w as f32 / 2.0 - w / 2.0, 40.0 * s - h / 2.0, w, h)
}

/// Toolbar buttons: 0..3 modes, 3 = close.
fn toolbar_buttons(sn: &Snip) -> [(f32, f32, f32, f32); 4] {
    let s = sn.s;
    let (tx, ty, tw, _) = toolbar_rect(sn);
    let m = |i: usize| (tx + (6.0 + i as f32 * 112.0) * s, ty + 6.0 * s, 108.0 * s, 34.0 * s);
    [m(0), m(1), m(2), (tx + tw - 46.0 * s, ty + 6.0 * s, 40.0 * s, 34.0 * s)]
}

fn button_at(sn: &Snip, x: f32, y: f32) -> Option<usize> {
    toolbar_buttons(sn).iter().position(|b| x >= b.0 && x < b.0 + b.2 && y >= b.1 && y < b.1 + b.3)
}

fn over_toolbar(sn: &Snip, x: f32, y: f32) -> bool {
    let (tx, ty, tw, th) = toolbar_rect(sn);
    x >= tx && x < tx + tw && y >= ty && y < ty + th
}

/// The selection now, in image px.
fn selection(sn: &Snip) -> Option<(f32, f32, f32, f32)> {
    match sn.mode {
        Mode::Region => sn.drag.map(|(a, b)| (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1))),
        Mode::Window => {
            let (cx, cy) = sn.cursor?;
            let (mx, my, _, _) = sn.job.mon;
            let (ax, ay) = (cx as i32 + mx, cy as i32 + my);
            sn.job.wins.iter().find(|(x, y, w, h)| ax >= *x && ax < x + w && ay >= *y && ay < y + h).map(|&(x, y, w, h)| {
                (((x - mx) as f32).max(0.0), ((y - my) as f32).max(0.0), ((x - mx + w) as f32).min(sn.w as f32), ((y - my + h) as f32).min(sn.h as f32))
            })
        }
        Mode::Screen => Some((0.0, 0.0, sn.w as f32, sn.h as f32)),
    }
}

fn sel_ir(sel: Option<(f32, f32, f32, f32)>) -> Option<IR> {
    sel.map(|(a, b, c, d)| IR::new(a, b, c, d)).filter(|r| !r.empty())
}

/// Copy the base picture (dimmed screenshot, bright inside the selection) into `back` for rect r.
fn restore(sn: &mut Snip, r: IR, sel: Option<IR>) {
    let w = sn.w as usize;
    let data = sn.back.data_mut();
    for y in r.y0..r.y1 {
        let row = y as usize * w * 4;
        let (a, b) = (row + r.x0 as usize * 4, row + r.x1 as usize * 4);
        data[a..b].copy_from_slice(&sn.dim[a..b]);
        if let Some(s) = sel {
            if y >= s.y0 && y < s.y1 {
                let x0 = s.x0.max(r.x0);
                let x1 = s.x1.min(r.x1);
                if x1 > x0 {
                    let (a, b) = (row + x0 as usize * 4, row + x1 as usize * 4);
                    data[a..b].copy_from_slice(&sn.job.shot.rgba[a..b]);
                }
            }
        }
    }
}

/// Everything drawn over the picture this frame: (bounds, what).
#[derive(Clone, Copy)]
enum Item {
    SelDecor,
    GuideH,
    GuideV,
    Reticle,
    Loupe,
    Toolbar,
}

fn items(sn: &Snip, fonts: &Fonts, sel: Option<(f32, f32, f32, f32)>) -> Vec<(IR, Item)> {
    let s = sn.s;
    let (w, h) = (sn.w, sn.h);
    let mut v = Vec::new();
    if let Some((x0, y0, x1, y1)) = sel {
        // border (2 px outside), corner handles, the size label above
        let mut r = IR::new(x0, y0, x1, y1).pad((6.0 * s).ceil() as i32);
        let lw = fonts.ui.as_ref().map(|f| text_width(f, "00000 × 00000", 12.0 * s)).unwrap_or(120.0) + 20.0 * s;
        let lh = 30.0 * s;
        let ly = (y0 - lh - 6.0 * s).max(4.0 * s);
        r = r.union(&IR::new(x0, ly, x0 + lw, ly + lh));
        v.push((r.pad(2), Item::SelDecor));
    }
    if let Some((cx, cy)) = sn.cursor {
        if sn.mode == Mode::Region && sn.drag.is_none() {
            let b = (3.0 * s).ceil() + 2.0;
            v.push((IR::new(0.0, cy - b, w as f32, cy + b), Item::GuideH));
            v.push((IR::new(cx - b, 0.0, cx + b, h as f32), Item::GuideV));
        }
        let rr = 30.0 * s;
        v.push((IR::new(cx - rr, cy - rr, cx + rr, cy + rr), Item::Reticle));
        if sn.mode == Mode::Region {
            let (lx, ly, lw, lh) = loupe_rect(sn, cx, cy);
            v.push((IR::new(lx, ly, lx + lw, ly + lh).pad((5.0 * s).ceil() as i32), Item::Loupe));
        }
    }
    let (tx, ty, tw, th) = toolbar_rect(sn);
    v.push((IR::new(tx, ty, tx + tw, ty + th).pad(2), Item::Toolbar));
    v.into_iter().map(|(r, i)| (r.clamp(w, h), i)).filter(|(r, _)| !r.empty()).collect()
}

fn loupe_rect(sn: &Snip, cx: f32, cy: f32) -> (f32, f32, f32, f32) {
    let s = sn.s;
    let bx = 135.0 * s;
    let (mut x, mut y) = (cx + 24.0 * s, cy + 24.0 * s);
    let (w, h) = (bx, bx + 34.0 * s);
    if x + w > sn.w as f32 - 8.0 * s {
        x -= bx + 48.0 * s;
    }
    if y + h > sn.h as f32 - 8.0 * s {
        y -= bx + 82.0 * s;
    }
    (x, y, w, h)
}

fn render(sn: &mut Snip, fonts: &Fonts, hwnd: HWND) {
    let p = crate::theme::pal();
    let s = sn.s;
    let sel = selection(sn);
    let sel_r = sel_ir(sel);
    let its = items(sn, fonts, sel);
    let tb_state = (sn.hover_btn, sn.mode as u8);

    // what has to be redrawn: where things were, where they are now, and the changed selection
    let mut dirty: Vec<IR> = Vec::new();
    let full = IR { x0: 0, y0: 0, x1: sn.w, y1: sn.h };
    if sn.first {
        dirty.push(full);
    } else {
        dirty.extend(sn.shown_items.iter().copied());
        for (r, it) in &its {
            if matches!(it, Item::Toolbar) && sn.shown_toolbar == Some(tb_state) {
                continue; // unchanged, and nothing over it moved (checked below)
            }
            dirty.push(*r);
        }
        if sn.shown_sel != sel_r {
            match (sn.shown_sel, sel_r) {
                (Some(a), Some(b)) => {
                    // only the strips that changed between the two selections
                    let u = a.union(&b);
                    if a.contains(&b) || b.contains(&a) || a.hits(&b) {
                        for strip in [
                            IR { x0: u.x0, y0: u.y0, x1: u.x1, y1: a.y0.max(b.y0) },
                            IR { x0: u.x0, y0: a.y1.min(b.y1), x1: u.x1, y1: u.y1 },
                            IR { x0: u.x0, y0: u.y0, x1: a.x0.max(b.x0), y1: u.y1 },
                            IR { x0: a.x1.min(b.x1), y0: u.y0, x1: u.x1, y1: u.y1 },
                        ] {
                            if !strip.empty() {
                                dirty.push(strip);
                            }
                        }
                    } else {
                        dirty.push(a);
                        dirty.push(b);
                    }
                }
                (Some(a), None) | (None, Some(a)) => dirty.push(a),
                (None, None) => {}
            }
        }
    }
    // anything drawn that a dirty rect cuts into must be redrawn whole (and so restored whole)
    loop {
        let mut grew = false;
        for (r, _) in &its {
            if dirty.iter().any(|d| d.hits(r)) && !dirty.iter().any(|d| d.contains(r)) {
                dirty.push(*r);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let dirty: Vec<IR> = {
        let total: i64 = dirty.iter().map(|d| d.area()).sum();
        if total > full.area() / 3 { vec![full] } else { dirty.into_iter().map(|d| d.clamp(sn.w, sn.h)).filter(|d| !d.empty()).collect() }
    };
    if dirty.is_empty() {
        sn.dirty = false;
        return;
    }
    for d in &dirty {
        restore(sn, *d, sel_r);
    }

    let accent = p.accent;
    let to_draw: Vec<Item> = its.iter().filter(|(r, _)| dirty.iter().any(|d| d.contains(r))).map(|(_, i)| *i).collect();
    let has = |i: fn(&Item) -> bool| to_draw.iter().any(i);
    let loupe_r = sn.cursor.map(|(cx, cy)| loupe_rect(sn, cx, cy));
    let tb_r = toolbar_rect(sn);
    let btns = toolbar_buttons(sn);
    let back = &mut sn.back;

    // selection: accent border, white corner handles, size label
    if has(|i| matches!(i, Item::SelDecor)) {
        if let Some((x0, y0, x1, y1)) = sel {
            let bw = 2.0 * s;
            stroke_round(back, x0 - bw / 2.0, y0 - bw / 2.0, x1 - x0 + bw, y1 - y0 + bw, 0.0, bw, col(accent));
            for (hx, hy) in [(x0, y0), (x1, y0), (x0, y1), (x1, y1)] {
                fill_round(back, hx - 4.0 * s, hy - 4.0 * s, 8.0 * s, 8.0 * s, 2.0 * s, col(Color32::WHITE));
            }
            if let Some(f) = fonts.ui.as_ref() {
                let label = format!("{} × {}", (x1 - x0).round() as i32, (y1 - y0).round() as i32);
                let size = 12.0 * s;
                let tw = text_width(f, &label, size);
                let lh = size * 1.25 + 8.0 * s;
                let ly = (y0 - lh - 12.0 * s).max(4.0 * s);
                fill_round(back, x0, ly, tw + 14.0 * s, lh, 6.0 * s, rgba(Color32::BLACK, 0.8));
                text(back, f, &label, size, x0 + 7.0 * s, ly + lh / 2.0, Color32::WHITE);
            }
        }
    }

    // guides + reticle
    if let Some((hx, hy)) = sn.cursor {
        let (tick_in, tick_out, ring_r) = (17.0 * s, 23.0 * s, 13.0 * s);
        let dark = rgba(Color32::BLACK, 0.6);
        let (w, h) = (sn.w as f32, sn.h as f32);
        if has(|i| matches!(i, Item::GuideH)) {
            for seg in [[(0.0, hy), (hx - tick_out, hy)], [(hx + tick_out, hy), (w, hy)]] {
                line(back, &seg, 3.5 * s, rgba(Color32::BLACK, 0.5));
                line(back, &seg, 1.5 * s, col(accent));
            }
        }
        if has(|i| matches!(i, Item::GuideV)) {
            for seg in [[(hx, 0.0), (hx, hy - tick_out)], [(hx, hy + tick_out), (hx, h)]] {
                line(back, &seg, 3.5 * s, rgba(Color32::BLACK, 0.5));
                line(back, &seg, 1.5 * s, col(accent));
            }
        }
        if has(|i| matches!(i, Item::Reticle)) {
            circle(back, hx, hy, ring_r + 7.0 * s, rgba(accent, 0.10));
            let spin = sn.spin0.elapsed().as_secs_f32() * 0.9;
            let arcs: Vec<Vec<(f32, f32)>> = (0..4)
                .map(|k| {
                    let a0 = spin + k as f32 * std::f32::consts::FRAC_PI_2 + 0.2;
                    (0..=12).map(|i| a0 + i as f32 / 12.0 * 1.15).map(|a| (hx + a.cos() * ring_r, hy + a.sin() * ring_r)).collect()
                })
                .collect();
            let dirs = [(1.0f32, 0.0f32), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)];
            for (dx, dy) in dirs {
                line(back, &[(hx + dx * (tick_in - s), hy + dy * (tick_in - s)), (hx + dx * (tick_out + s), hy + dy * (tick_out + s))], 4.5 * s, dark);
            }
            for a in &arcs {
                line(back, a, 4.5 * s, dark);
            }
            for (dx, dy) in dirs {
                line(back, &[(hx + dx * tick_in, hy + dy * tick_in), (hx + dx * tick_out, hy + dy * tick_out)], 2.5 * s, col(accent));
            }
            for a in &arcs {
                line(back, a, 2.5 * s, col(accent));
            }
            circle(back, hx, hy, 3.0 * s, col(Color32::BLACK));
            circle(back, hx, hy, 1.8 * s, col(Color32::WHITE));
        }
    }

    // magnifier
    if let (Some((cx, cy)), Some((lx, ly, lw, lh)), true) = (sn.cursor, loupe_r, has(|i| matches!(i, Item::Loupe))) {
        let n = 15i32;
        let bx = lw;
        let cell = bx / n as f32;
        fill_round(back, lx - 3.0 * s, ly - 3.0 * s, lw + 6.0 * s, lh + 6.0 * s, 10.0 * s, rgba(Color32::BLACK, 0.85));
        let (ix, iy) = (cx.floor() as i32, cy.floor() as i32);
        let shot = &sn.job.shot;
        for j in 0..n {
            for i in 0..n {
                let (sx, sy) = (ix - n / 2 + i, iy - n / 2 + j);
                let c = if sx >= 0 && sy >= 0 && sx < shot.w as i32 && sy < shot.h as i32 {
                    let k = ((sy as u32 * shot.w + sx as u32) * 4) as usize;
                    Color32::from_rgb(shot.rgba[k], shot.rgba[k + 1], shot.rgba[k + 2])
                } else {
                    Color32::BLACK
                };
                let (x0, y0) = ((lx + i as f32 * cell).round(), (ly + j as f32 * cell).round());
                let (x1, y1) = ((lx + (i + 1) as f32 * cell).round(), (ly + (j + 1) as f32 * cell).round());
                fill_rect(back, x0, y0, x1 - x0, y1 - y0, col(c));
            }
        }
        for i in 1..n {
            let o = (i as f32 * cell).round();
            fill_rect(back, lx + o, ly, (0.5 * s).max(1.0), bx, rgba(Color32::BLACK, 0.25));
            fill_rect(back, lx, ly + o, bx, (0.5 * s).max(1.0), rgba(Color32::BLACK, 0.25));
        }
        let mid = (n / 2) as f32 * cell;
        stroke_round(back, lx + mid - 0.75 * s, ly + mid - 0.75 * s, cell + 1.5 * s, cell + 1.5 * s, 0.0, 1.5 * s, col(accent));
        stroke_round(back, lx + 0.5, ly + 0.5, bx - 1.0, bx - 1.0, 4.0 * s, 1.0 * s, col(p.line2));
        let (px, py) = (ix.clamp(0, shot.w as i32 - 1) as u32, iy.clamp(0, shot.h as i32 - 1) as u32);
        let k = ((py * shot.w + px) * 4) as usize;
        let (r, g, b) = (shot.rgba[k], shot.rgba[k + 1], shot.rgba[k + 2]);
        fill_round(back, lx + 4.0 * s, ly + bx + 10.0 * s, 14.0 * s, 14.0 * s, 3.0 * s, col(Color32::from_rgb(r, g, b)));
        if let Some(f) = fonts.mono.as_ref() {
            text(back, f, &format!("#{r:02X}{g:02X}{b:02X}  {px},{py}"), 11.0 * s, lx + 24.0 * s, ly + bx + 17.0 * s, Color32::WHITE);
        }
    }

    // toolbar
    if has(|i| matches!(i, Item::Toolbar)) {
        let (tx, ty, tw, th) = tb_r;
        fill_round(back, tx, ty, tw, th, 14.0 * s, rgba(p.panel, 0.96));
        stroke_round(back, tx + 0.5 * s, ty + 0.5 * s, tw - s, th - s, 14.0 * s, 1.0 * s, col(p.line2));
        let modes = [(Mode::Region, "Region  R", '\u{E739}'), (Mode::Window, "Window  W", '\u{E8F1}'), (Mode::Screen, "Screen  F", '\u{E80F}')];
        for (i, (m, label, glyph)) in modes.iter().enumerate() {
            let (bx, by, bw, bh) = btns[i];
            let on = sn.mode == *m;
            if on || sn.hover_btn == Some(i) {
                fill_round(back, bx, by, bw, bh, 10.0 * s, col(if on { p.text } else { p.panel3 }));
            }
            let c = if on { p.bg } else { p.text };
            let cy = by + bh / 2.0;
            if let Some(f) = fonts.icons.as_ref() {
                let size = 14.0 * s;
                let gw = text_width(f, &glyph.to_string(), size);
                text(back, f, &glyph.to_string(), size, bx + 18.0 * s - gw / 2.0, cy, c);
            }
            if let Some(f) = fonts.ui.as_ref() {
                text(back, f, label, 12.5 * s, bx + 32.0 * s, cy, c);
            }
        }
        let (xx, xy, xw, xh) = btns[3];
        if sn.hover_btn == Some(3) {
            fill_round(back, xx, xy, xw, xh, 10.0 * s, col(Color32::from_rgb(0xd9, 0x34, 0x2b)));
        }
        let (ccx, ccy) = (xx + xw / 2.0, xy + xh / 2.0);
        line(back, &[(ccx - 5.0 * s, ccy - 5.0 * s), (ccx + 5.0 * s, ccy + 5.0 * s)], 1.5 * s, col(p.text));
        line(back, &[(ccx - 5.0 * s, ccy + 5.0 * s), (ccx + 5.0 * s, ccy - 5.0 * s)], 1.5 * s, col(p.text));
    }

    // copy the changed rects to the window's bitmap (RGBA -> BGRA) and hand them to Windows
    let w = sn.w as usize;
    let src = sn.back.data();
    let dst = unsafe { std::slice::from_raw_parts_mut(sn.dib.bits, w * sn.h as usize * 4) };
    for d in &dirty {
        for y in d.y0..d.y1 {
            let row = y as usize * w * 4;
            let (a, b) = (row + d.x0 as usize * 4, row + d.x1 as usize * 4);
            for (o, i) in dst[a..b].chunks_exact_mut(4).zip(src[a..b].chunks_exact(4)) {
                o[0] = i[2];
                o[1] = i[1];
                o[2] = i[0];
                o[3] = 255;
            }
        }
    }
    unsafe {
        let size = SIZE { cx: sn.w, cy: sn.h };
        let zero = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: 0 };
        if sn.first {
            let pos = POINT { x: sn.job.mon.0, y: sn.job.mon.1 };
            let screen = GetDC(std::ptr::null_mut());
            UpdateLayeredWindow(hwnd, screen, &pos, &size, sn.dib.dc, &zero, 0, &blend, ULW_OPAQUE);
            ReleaseDC(std::ptr::null_mut(), screen);
            // shown together with its picture: no blank first frame
            ShowWindow(hwnd, SW_SHOW);
            sn.shown_at = Some(sn.job.t0.elapsed().as_secs_f32() * 1000.0);
            crate::snip::snip_event("overlay: on screen");
        } else {
            for d in &dirty {
                let rc = RECT { left: d.x0, top: d.y0, right: d.x1, bottom: d.y1 };
                let info = UPDATELAYEREDWINDOWINFO {
                    cbSize: std::mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
                    hdcDst: std::ptr::null_mut(),
                    pptDst: std::ptr::null(),
                    psize: &size,
                    hdcSrc: sn.dib.dc,
                    pptSrc: &zero,
                    crKey: 0,
                    pblend: &blend,
                    dwFlags: ULW_OPAQUE,
                    prcDirty: &rc,
                };
                UpdateLayeredWindowIndirect(hwnd, &info);
            }
        }
    }
    sn.first = false;
    sn.dirty = false;
    sn.frames += 1;
    sn.last_frame = Instant::now();
    sn.shown_items = its.iter().map(|(r, _)| *r).collect();
    sn.shown_sel = sel_r;
    sn.shown_toolbar = Some(tb_state);
}

// ------------------------------------------------------------------------------------------ input

fn pick(sn: &Snip, sel: Option<(f32, f32, f32, f32)>) -> Option<Img> {
    let (x0, y0, x1, y1) = sel?;
    let (w, h) = ((x1 - x0) as u32, (y1 - y0) as u32);
    if w < 3 || h < 3 {
        return None;
    }
    if x0 <= 0.0 && y0 <= 0.0 && w >= sn.job.shot.w && h >= sn.job.shot.h {
        return Some(sn.job.shot.clone());
    }
    Some(sn.job.shot.crop(x0.max(0.0) as u32, y0.max(0.0) as u32, w, h))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let xy = || ((lp & 0xFFFF) as i16 as f32, ((lp >> 16) & 0xFFFF) as i16 as f32);
    let handled = with(|c| {
        let Some(sn) = c.snip.as_mut() else { return None };
        match msg {
            WM_MOUSEMOVE => {
                let (x, y) = xy();
                sn.cursor = Some((x, y));
                sn.hover_btn = button_at(sn, x, y);
                if let Some((a, _)) = sn.drag {
                    sn.drag = Some((a, (x.clamp(0.0, sn.w as f32), y.clamp(0.0, sn.h as f32))));
                }
                sn.dirty = true;
                Some(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = xy();
                unsafe { SetCapture(hwnd) };
                sn.press = Some((x as i32, y as i32));
                sn.pressed_toolbar = over_toolbar(sn, x, y);
                if let Some(b) = button_at(sn, x, y) {
                    match b {
                        0 => sn.mode = Mode::Region,
                        1 => sn.mode = Mode::Window,
                        2 => sn.mode = Mode::Screen,
                        _ => c.result = Some(None),
                    }
                    sn.drag = None;
                } else if !sn.pressed_toolbar && sn.mode == Mode::Region {
                    sn.drag = Some(((x, y), (x, y)));
                }
                sn.dirty = true;
                Some(0)
            }
            WM_LBUTTONUP => {
                unsafe { ReleaseCapture() };
                let (x, y) = xy();
                let was_toolbar = std::mem::take(&mut sn.pressed_toolbar);
                let moved = sn.press.take().map(|(px, py)| (px - x as i32).abs().max((py - y as i32).abs()) > 3).unwrap_or(false);
                if !was_toolbar {
                    match sn.mode {
                        Mode::Region => {
                            if let Some((a, _)) = sn.drag.take() {
                                let b = (x.clamp(0.0, sn.w as f32), y.clamp(0.0, sn.h as f32));
                                let sel = (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1));
                                if let Some(img) = pick(sn, Some(sel)) {
                                    c.result = Some(Some(img));
                                }
                            }
                        }
                        Mode::Window | Mode::Screen if !moved => {
                            if let Some(img) = pick(sn, selection(sn)) {
                                c.result = Some(Some(img));
                            }
                        }
                        _ => {}
                    }
                }
                sn.dirty = true;
                Some(0)
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                match wp as u16 {
                    VK_ESCAPE => c.result = Some(None),
                    0x52 => sn.mode = Mode::Region, // R
                    0x57 => sn.mode = Mode::Window, // W
                    0x46 => sn.mode = Mode::Screen, // F
                    _ => {}
                }
                if matches!(wp as u16, 0x52 | 0x57 | 0x46) {
                    sn.drag = None;
                }
                sn.dirty = true;
                Some(0)
            }
            WM_SETFOCUS => {
                sn.focused = true;
                None
            }
            WM_KILLFOCUS => {
                sn.focused = false;
                None
            }
            WM_SETCURSOR => {
                // our reticle replaces the system cursor over the screenshot; the arrow over the toolbar
                let over = sn.cursor.is_some_and(|(x, y)| over_toolbar(sn, x, y));
                unsafe { SetCursor(if over { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) } else { std::ptr::null_mut() }) };
                Some(1)
            }
            WM_MOUSEACTIVATE => Some(MA_ACTIVATE as isize),
            _ => None,
        }
    })
    .flatten();
    match handled {
        Some(r) => r,
        None => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}
