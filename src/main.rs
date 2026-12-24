#![windows_subsystem = "windows"]
//! Ferrocap: clip it after it happens.
//!
//! A tiny Windows replay-buffer app. Everything lives in this one file, split into modules:
//!
//!   settings  persisted settings (JSON in %APPDATA%\Ferrocap)
//!   sys       Win32 helpers: ffmpeg lookup, job object, monitors, hotkey names, sounds
//!   procs     game & app detection (Roblox, Minecraft, Discord…)
//!   audio     WASAPI capture (system, mic, per-app) -> named pipes
//!   engine    GPU capture -> hardware encoder -> RAM ring buffer -> MP4
//!   hotkeys   global hotkeys thread
//!   tray      tray icon (right-click opens the custom menu drawn in `ui`)
//!   shots     lossless PNG screenshots
//!   library   clips & screenshots with thumbnails
//!   editor    trim / cut / crop / track mute / frame blending / export
//!   app       shared state between UI, tray and hotkeys
//!   theme     palettes, fonts and hand-drawn widgets
//!   ui        the window: Live, Library, Editor, Settings, tray menu, toasts


use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub static START_HIDDEN: AtomicBool = AtomicBool::new(false);

/// FC_SANDBOX=<folder> (testing): a second copy with its own settings and cache there, that leaves the
/// real one alone: no hotkeys, tray icon, updates, Discord or start-with-Windows.
pub fn sandbox() -> Option<&'static std::path::Path> {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| std::env::var_os("FC_SANDBOX").map(std::path::PathBuf::from)).as_deref()
}

/// FC_SHOTS=<folder> (testing, sandbox only): draw every page off-screen, save each as a PNG, then quit.
pub fn shots_dir() -> Option<&'static std::path::Path> {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| sandbox().and_then(|_| std::env::var_os("FC_SHOTS")).map(std::path::PathBuf::from)).as_deref()
}

/// Warnings and errors from Ferrocap and its libraries go to %LOCALAPPDATA%\Ferrocap\app.log.

pub mod prof {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::time::Instant;
    static ACC: Mutex<(Option<Instant>, BTreeMap<&'static str, (f64, f64, u32)>)> = Mutex::new((None, BTreeMap::new()));
    pub fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("FC_PROF").is_some())
    }
    pub fn add(name: &'static str, ms: f64) {
        if !on() { return; }
        let mut a = ACC.lock().unwrap();
        let e = a.1.entry(name).or_insert((0.0, 0.0, 0));
        e.0 += ms; e.1 = e.1.max(ms); e.2 += 1;
    }
    pub fn time<R>(name: &'static str, f: impl FnOnce() -> R) -> R {
        if !on() { return f(); }
        let t = Instant::now();
        let r = f();
        add(name, t.elapsed().as_secs_f64() * 1000.0);
        r
    }
    pub fn flush() {
        if !on() { return; }
        {
            let mut a = ACC.lock().unwrap();
            let start = *a.0.get_or_insert_with(Instant::now);
            if start.elapsed().as_secs_f64() < 3.0 { return; }
            let mut line = String::new();
            for (k, (tot, max, n)) in a.1.iter() {
                line += &format!(" | {k}: n={n} avg={:.2} max={:.2}", tot / *n as f64, max);
            }
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(crate::settings::cache_dir().join("prof.log")) {
                let _ = writeln!(f, "{}", line);
            }
            a.1.clear();
            a.0 = Some(Instant::now());
        }
    }
}
struct FileLog;
static FILE_LOG: FileLog = FileLog;
impl log::Log for FileLog {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Warn
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            use std::io::Write as _;
            let dir = settings::cache_dir();
            let _ = std::fs::create_dir_all(&dir);
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("app.log")) {
                let _ = writeln!(f, "[{}] {} {}: {}", sys::timestamp(), r.level(), r.target(), r.args());
            }
        }
    }
    fn flush(&self) {}
}

thread_local! {
    /// per extra window: (frames drawn, last frame number it was shown on)
    static VIEWPORT_FRAMES: std::cell::RefCell<std::collections::HashMap<eframe::egui::ViewportId, (u32, u64)>> = Default::default();
    /// last builder of each extra window, to keep it alive (hidden) for a moment after it closes
    static VIEWPORT_BUILDERS: std::cell::RefCell<std::collections::HashMap<eframe::egui::ViewportId, eframe::egui::ViewportBuilder>> = Default::default();
    /// extra windows being closed: kept hidden for a couple of frames before they're destroyed
    static VIEWPORT_CLOSING: std::cell::RefCell<std::collections::HashMap<eframe::egui::ViewportId, u32>> = Default::default();
    /// set while `safe_viewport` runs: an expected, recovered panic, not a crash to log
    static IN_SAFE_VIEWPORT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Show an extra window (snip overlay, snip editor, tray menu) without ever crashing the app.
/// Right after Ferrocap's hidden main window is parked to make room for these, Windows already calls it
/// visible while eframe can't create windows yet; egui then panics ("the user callback was never
/// called"), which used to close Ferrocap. Here that just means "not this frame": try again next one.
/// Returns false when the window couldn't be shown this frame.
pub fn safe_viewport(
    ctx: &eframe::egui::Context,
    id: eframe::egui::ViewportId,
    builder: eframe::egui::ViewportBuilder,
    f: impl FnMut(&mut eframe::egui::Ui, eframe::egui::ViewportClass),
) -> bool {
    // A new window is cloaked (drawn but invisible) for its first frames and appears once it has real
    // content: Windows otherwise shows it blank (white or black) for a moment.
    let frame = ctx.cumulative_frame_nr();
    let drawn = VIEWPORT_FRAMES.with(|m| {
        let mut m = m.borrow_mut();
        let e = m.entry(id).or_insert((0u32, 0u64));
        if e.1 + 1 < frame {
            e.0 = 0; // wasn't shown last frame: it's a new window
        }
        e.1 = frame;
        e.0
    });
    VIEWPORT_CLOSING.with(|c| c.borrow_mut().remove(&id));
    let title = builder.title.clone();
    VIEWPORT_BUILDERS.with(|b| b.borrow_mut().insert(id, builder.clone()));
    // frame 0: created hidden, and a helper thread cloaks it (the Windows call takes ~100 ms; it used to
    // hold up the snip). Frames after that stay hidden until the cloak is in place; then shown (still
    // cloaked) and drawn twice, then uncloaked.
    let ready = drawn >= 1 && title.as_deref().is_none_or(crate::sys::cloak_ready);
    let builder = builder.with_visible(ready);
    if (4..8).contains(&drawn) {
        ctx.send_viewport_cmd_to(id, eframe::egui::ViewportCommand::Focus);
    }
    if drawn < 4 {
        ctx.request_repaint();
    }
    IN_SAFE_VIEWPORT.with(|c| c.set(true));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ctx.show_viewport_immediate(id, builder, f)));
    if r.is_ok() {
        // count a frame only once the window is created (frame 0) or showing; it waits at 1 for the cloak
        if drawn == 0 || ready {
            VIEWPORT_FRAMES.with(|m| {
                if let Some(e) = m.borrow_mut().get_mut(&id) {
                    e.0 += 1;
                }
            });
        }
        if let Some(t) = &title {
            if drawn == 0 {
                crate::snip::snip_event("frame0 drawn");
                crate::sys::cloak_own_window_async(t.clone(), ctx.clone());
            } else if drawn == 3 && ready {
                // three frames drawn while showing (cloaked) are on it now: uncloak so textures are
                // fully uploaded and swapped with zero white flash.
                crate::sys::uncloak_own_window_async(t.clone());
            }
        }
    }
    IN_SAFE_VIEWPORT.with(|c| c.set(false));
    if r.is_err() {
        ctx.request_repaint();
    }
    r.is_ok()
}

/// Call once per frame after all extra windows have been shown. A window that wasn't shown this frame has
/// just been closed: instead of letting it be destroyed right away (Windows then flashed it white for a
/// moment), keep it alive but hidden for two more frames.
pub fn pump_closing_viewports(ctx: &eframe::egui::Context) {
    let frame = ctx.cumulative_frame_nr();
    let just_closed: Vec<eframe::egui::ViewportId> = VIEWPORT_FRAMES.with(|m| {
        m.borrow().iter().filter(|(_, e)| e.1 + 1 == frame && e.0 >= 1).map(|(id, _)| *id).collect()
    });
    VIEWPORT_CLOSING.with(|c| {
        let mut c = c.borrow_mut();
        for id in just_closed {
            // hide it right away: the frames that keep it alive are drawn empty (dark), and egui's own
            // "hide" only lands after the first of them was already on screen (a black flash)
            if let Some(t) = VIEWPORT_BUILDERS.with(|b| b.borrow().get(&id).and_then(|b| b.title.clone())) {
                crate::sys::hide_own_window(&t);
            }
            c.entry(id).or_insert(0);
        }
    });
    let closing: Vec<(eframe::egui::ViewportId, u32)> = VIEWPORT_CLOSING.with(|c| c.borrow().iter().map(|(a, b)| (*a, *b)).collect());
    for (id, n) in closing {
        if n >= 2 {
            VIEWPORT_CLOSING.with(|c| c.borrow_mut().remove(&id));
            VIEWPORT_FRAMES.with(|m| m.borrow_mut().remove(&id));
            continue;
        }
        let Some(b) = VIEWPORT_BUILDERS.with(|b| b.borrow().get(&id).cloned()) else {
            VIEWPORT_CLOSING.with(|c| c.borrow_mut().remove(&id));
            continue;
        };
        IN_SAFE_VIEWPORT.with(|c| c.set(true));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ctx.show_viewport_immediate(id, b.with_visible(false), |ui, _| {
                ui.painter().rect_filled(ui.max_rect(), 0.0, eframe::egui::Color32::TRANSPARENT);
            })
        }));
        IN_SAFE_VIEWPORT.with(|c| c.set(false));
        VIEWPORT_CLOSING.with(|c| {
            if let Some(v) = c.borrow_mut().get_mut(&id) {
                *v += 1;
            }
        });
        // keep the frame number stale so it isn't seen as "just closed" again
        VIEWPORT_FRAMES.with(|m| {
            if let Some(e) = m.borrow_mut().get_mut(&id) {
                e.0 = 0;
            }
        });
        ctx.request_repaint();
    }
}

/// An extra window was just closed by its owner (snip cancelled, menu closed...): hide it right away
/// and make sure that if the same window is opened again it starts over as a new one (hidden, cloaked,
/// drawn, then shown). Counting frames alone wasn't enough: while the main window is hidden its frame
/// counter stops, so the next snip could look like the same one continuing and showed a stale, half-
/// ready window (a flash, slow frames, no keyboard).
pub fn viewport_closed(id: eframe::egui::ViewportId, title: &str) {
    crate::sys::hide_own_window(title);
    VIEWPORT_FRAMES.with(|m| {
        if let Some(e) = m.borrow_mut().get_mut(&id) {
            e.0 = 0;
        }
    });
    VIEWPORT_CLOSING.with(|c| {
        c.borrow_mut().entry(id).or_insert(0);
    });
}

/// Some extra window is still open or being closed (shown last frame, or in `pump_closing_viewports`).
/// The parked main window waits for this: hiding it first kept the closed snip on screen a moment longer.
pub fn closing_viewports(ctx: &eframe::egui::Context) -> bool {
    let frame = ctx.cumulative_frame_nr();
    VIEWPORT_CLOSING.with(|c| !c.borrow().is_empty()) || VIEWPORT_FRAMES.with(|m| m.borrow().values().any(|e| e.0 >= 1 && e.1 + 1 >= frame))
}

// ------------------------------------------------------------------------------------ renderer
//
// Ferrocap draws with OpenGL (glow). Some graphics drivers crash inside OpenGL: seen on a laptop with two
// AMD GPUs on mismatched drivers (two different versions of AMD's OpenGL driver ended up loaded), where
// Ferrocap closed as soon as it was opened. So OpenGL is first tried in a child process
// (`--gl-probe`: a tiny off-screen window that draws a few frames); if that crashes or hangs, Ferrocap
// draws with Direct3D 12 (wgpu) instead. The verdict is kept per version and graphics driver.
// Two more guards: a launch that dies while its window is starting switches the next launch to the
// other renderer, and a renderer that fails cleanly relaunches Ferrocap with the other one.
// FC_RENDERER=gl|dx forces one (troubleshooting).

const RENDERER_FILE: &str = "renderer.txt";
const UI_PENDING_FILE: &str = "ui-start.pending";

fn gl_probe_main() -> i32 {
    native::quiet_crashes();
    if std::env::var_os("FC_GL_PROBE_CRASH").is_some() {
        // troubleshooting: behave like an OpenGL driver that crashes the process
        std::process::abort();
    }
    struct Probe(u32);
    impl eframe::App for Probe {
        fn ui(&mut self, ui: &mut eframe::egui::Ui, _: &mut eframe::Frame) {
            self.0 += 1;
            ui.label("probe");
            if self.0 >= 4 {
                ui.ctx().send_viewport_cmd(eframe::egui::ViewportCommand::Close);
            }
            ui.ctx().request_repaint();
        }
    }
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Ferrocap probe")
            .with_inner_size([64.0, 64.0])
            .with_position([-32000.0, -32000.0])
            .with_decorations(false)
            .with_taskbar(false)
            .with_active(false),
        renderer: eframe::Renderer::Glow,
        glow_options: eframe::egui_glow::GlowConfiguration { vsync: false, ..Default::default() },
        ..Default::default()
    };
    match eframe::run_native("Ferrocap probe", options, Box::new(|_| Ok(Box::new(Probe(0))))) {
        Ok(()) => 0,
        Err(_) => 3,
    }
}

/// Use Direct3D (wgpu) instead of OpenGL for the UI?
fn ui_uses_dx() -> bool {
    match std::env::var("FC_RENDERER").ok().as_deref() {
        Some("gl") => return false,
        Some("dx") => return true,
        _ => {}
    }
    let dir = settings::cache_dir();
    let _ = std::fs::create_dir_all(&dir);
    let file = dir.join(RENDERER_FILE);
    let key = native::probe_key();
    let saved = std::fs::read_to_string(&file).ok().and_then(|t| {
        let mut l = t.lines();
        (l.next() == Some(key.as_str())).then(|| l.next().unwrap_or("").to_string())
    });
    let mut dx = saved.as_deref().is_some_and(|v| v.starts_with("dx"));
    // the last launch died while its window was starting: try the other renderer
    if dir.join(UI_PENDING_FILE).exists() {
        let _ = std::fs::remove_file(dir.join(UI_PENDING_FILE));
        dx = !dx;
        let why = if dx { "dx (closed while starting with OpenGL)" } else { "gl (closed while starting with Direct3D)" };
        let _ = std::fs::write(&file, format!("{key}\n{why}\n"));
        return dx;
    }
    if saved.is_some() {
        return dx;
    }
    // first launch on this version / driver: does OpenGL survive a few frames?
    let verdict = match std::env::current_exe().and_then(|exe| {
        use std::os::windows::process::CommandExt;
        std::process::Command::new(exe).arg("--gl-probe").creation_flags(sys::CREATE_NO_WINDOW).spawn()
    }) {
        Ok(mut c) => {
            let t0 = std::time::Instant::now();
            loop {
                match c.try_wait() {
                    Ok(Some(st)) if st.code() == Some(0) => break "gl".to_string(),
                    Ok(Some(st)) => break format!("dx (OpenGL probe exit {})", st.code().map(|c| format!("{:#x}", c as u32)).unwrap_or_else(|| "unknown".into())),
                    Ok(None) if t0.elapsed() > std::time::Duration::from_secs(12) => {
                        let _ = c.kill();
                        break "dx (OpenGL probe hung)".to_string();
                    }
                    Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
                    Err(_) => break "gl".to_string(),
                }
            }
        }
        Err(_) => return false, // couldn't test: OpenGL as before, nothing remembered
    };
    log::warn!("UI renderer: {verdict}");
    let _ = std::fs::write(&file, format!("{key}\n{verdict}\n"));
    verdict.starts_with("dx")
}

/// The window came up and drew for a while: it isn't going to crash on start.
fn ui_start_settled() {
    let _ = std::fs::remove_file(settings::cache_dir().join(UI_PENDING_FILE));
}

/// A renderer failed cleanly (no crash): remember the other one, so the next start uses it.
fn ui_switch_renderer(from_dx: bool) {
    let why = if from_dx { "gl (Direct3D failed to start)" } else { "dx (OpenGL failed to start)" };
    let _ = std::fs::write(settings::cache_dir().join(RENDERER_FILE), format!("{}\n{why}\n", native::probe_key()));
}

fn main() {
    // write panics to %LOCALAPPDATA%\Ferrocap\crash.log (there's no console in a windows-subsystem app)
    std::panic::set_hook(Box::new(|info| {
        if IN_SAFE_VIEWPORT.with(|c| c.get()) {
            return; // recovered by safe_viewport
        }
        let dir = settings::cache_dir();
        let _ = std::fs::create_dir_all(&dir);
        let bt = std::backtrace::Backtrace::force_capture();
        let msg = format!("[{}] {info}
{bt}

", sys::timestamp());
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("crash.log")) {
            let _ = f.write_all(msg.as_bytes());
        }
        // the main thread going down closes Ferrocap: say so instead of vanishing without a word
        if std::thread::current().name() == Some("main") {
            sys::error_box(
                "Ferrocap",
                &format!("Ferrocap ran into a problem and has to close.\n\n{info}\n\nDetails were saved to:\n{}", dir.join("crash.log").display()),
            );
        }
    }));
    if let Some(spec) = std::env::args().find_map(|a| a.strip_prefix("--snip-render-test=").map(String::from)) {
        snip::render_test(&spec);
        return;
    }
    if let Some(out) = std::env::args().find_map(|a| a.strip_prefix("--detect-test=").map(String::from)) {
        // troubleshooting: which window counts as a game right now
        let d = procs::scan(&[]);
        let txt = match d.game {
            Some(g) => format!("game: {} ({}, {}x{})
", g.name, g.win.exe, g.win.w, g.win.h),
            None => "game: none
".into(),
        };
        let _ = std::fs::write(out, txt);
        return;
    }
    if let Some(out) = std::env::args().find_map(|a| a.strip_prefix("--logo-test=").map(String::from)) {
        // troubleshooting: the logo in every theme (tile row, bare mark row on the app's background)
        let n = settings::ThemeId::ALL.len() as u32;
        let mut sheet = image::RgbaImage::from_pixel(n * 140 + 20, 300, image::Rgba([18, 16, 15, 255]));
        for (i, t) in settings::ThemeId::ALL.iter().enumerate() {
            theme::set_theme(*t);
            for (row, tile) in [(0u32, true), (1, false)] {
                let (raw, w, h) = theme::logo_rgba(128, tile);
                let img = image::RgbaImage::from_raw(w, h, raw).unwrap();
                image::imageops::overlay(&mut sheet, &img, (20 + i as u32 * 140) as i64, (20 + row * 140) as i64);
            }
        }
        let _ = sheet.save(out);
        return;
    }
    if let Some(spec) = std::env::args().find_map(|a| a.strip_prefix("--shrink-test=").map(String::from)) {
        // troubleshooting: shrink a clip for Discord (no upload); writes the result's path + size next to it
        let (src, mb) = spec.split_once('|').unwrap_or((&spec, "10"));
        let limit = mb.parse::<u64>().unwrap_or(10) * 1_000_000 * 99 / 100;
        let r = share::shrink_for_test(std::path::Path::new(src), limit);
        let _ = std::fs::write(format!("{src}.shrink.txt"), format!("{r:?}
"));
        return;
    }
    if let Some(spec) = std::env::args().find_map(|a| a.strip_prefix("--social-test=").map(String::from)) {
        // troubleshooting: run the Social client against FC_API (sign up, post, feed, like, delete)
        let r = social::self_test(std::path::Path::new(&spec));
        let _ = std::fs::write(format!("{spec}.social.txt"), r);
        return;
    }
    if let Some(spec) = std::env::args().find_map(|a| a.strip_prefix("--join-test=").map(String::from)) {
        // troubleshooting: join recording parts A|B|...|OUT
        let mut v: Vec<std::path::PathBuf> = spec.split('|').map(std::path::PathBuf::from).collect();
        let out = v.pop().unwrap();
        let r = engine::join_parts_test(&v, &out);
        let _ = std::fs::write(format!("{}.txt", out.display()), format!("{r:?}"));
        return;
    }
    if std::env::args().any(|a| a == "--sigv4-test") {
        let ok = social::sigv4_selftest();
        let _ = std::fs::write(std::env::temp_dir().join("ferrocap-sigv4.txt"), if ok { "ok" } else { "FAIL" });
        return;
    }
    if let Some(dir) = std::env::args().find_map(|a| a.strip_prefix("--snip-overlay-test=").map(String::from)) {
        snipwin::render_test(&dir);
        return;
    }
    if let Some(dir) = std::env::args().find_map(|a| a.strip_prefix("--ui-sound-test=").map(std::path::PathBuf::from)) {
        // troubleshooting: play the interface sounds and save them as WAV files in DIR
        sys::ui_sound_test(&dir);
        return;
    }
    if std::env::args().any(|a| a == "--gl-probe") {
        std::process::exit(gl_probe_main());
    }
    if std::env::args().any(|a| a == "--native-probe") {
        // child process: try the GPU encoder where a driver crash can't take Ferrocap down
        std::process::exit(native::probe_main());
    }
    if let Some(spec) = std::env::args().find_map(|a| a.strip_prefix("--encode-test=").map(String::from)) {
        let r = native::encode_test(&spec);
        let _ = std::fs::write(format!("{}.txt", spec.rsplit(',').next().unwrap_or("encode-test")), format!("{r:?}"));
        return;
    }
    if let Some(spec) = std::env::args().find_map(|a| a.strip_prefix("--native-test=").map(String::from)) {
        native::self_test(&spec);
        return;
    }
    if let Some(spec) = std::env::args().find_map(|a| a.strip_prefix("--clip-test=").map(String::from)) {
        // troubleshooting: run the replay buffer for N seconds (no window), save a clip to DIR
        let mut it = spec.split(',');
        let secs: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(8);
        let dir = std::path::PathBuf::from(it.next().unwrap_or("."));
        let mut s = settings::Settings::load();
        s.paused = false;
        s.game_only = false;
        s.source = settings::Source::Display;
        if s.encoder.is_none() {
            s.encoder = Some("h264_nvenc".into());
        }
        let e = engine::Engine::new(s);
        // FC_TEST_RESTARTS=N: restart the capture N times first (stress test)
        let n: u32 = std::env::var("FC_TEST_RESTARTS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        for i in 0..n {
            std::thread::sleep(std::time::Duration::from_millis(400 + (i as u64 * 137) % 900));
            e.restart();
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
        let st = e.stats();
        let (c0, f0) = (sys::process_cpu_time(None).unwrap_or(0), st.ffmpeg_pid.and_then(|p| sys::process_cpu_time(Some(p))).unwrap_or(0));
        let t0 = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_secs(secs.saturating_sub(2)));
        let st = e.stats();
        let (c1, f1) = (sys::process_cpu_time(None).unwrap_or(0), st.ffmpeg_pid.and_then(|p| sys::process_cpu_time(Some(p))).unwrap_or(0));
        let wall = t0.elapsed().as_secs_f64() * 1e7;
        let mut rep = format!("state {:?} encoder {} {}x{} {} fps held {:.1}s bytes {}
", st.state, st.info.encoder, st.info.width, st.info.height, st.info.fps, st.held_secs, st.bytes);
        rep += &format!("cpu (one core = 100%): ferrocap {:.1}%, ffmpeg {:.1}%\n", (c1 - c0) as f64 / wall * 100.0, f1.saturating_sub(f0) as f64 / wall * 100.0);
        match e.save_clip(&dir, None) {
            engine::Saved::Ok { path, secs, bytes } => rep += &format!("saved {} {:.1}s {} bytes
", path.display(), secs, bytes),
            engine::Saved::Err(x) => rep += &format!("save failed: {x}
"),
        }
        e.shutdown();
        let _ = std::fs::write(dir.join("clip-test.txt"), rep);
        return;
    }
    if let Some(spec) = std::env::args().find_map(|a| a.strip_prefix("--mp4-test=").map(String::from)) {
        // troubleshooting: store a transport stream with the built-in MP4 writer
        let r = mp4::test(&spec);
        let _ = std::fs::write(format!("{}.txt", spec.split('|').nth(3).unwrap_or("mp4-test")), format!("{r:?}\n"));
        return;
    }
    if let Some(spec) = std::env::args().find_map(|a| a.strip_prefix("--play-test=").map(String::from)) {
        let _ = std::fs::write(format!("{}.play.txt", spec.split('|').next().unwrap_or("x")), editor::play_test(&spec));
        return;
    }
    if let Some(spec) = std::env::args().find_map(|a| a.strip_prefix("--viddec-test=").map(String::from)) {
        let r = viddec::test(&spec);
        let _ = std::fs::write(std::path::Path::new(spec.split('|').nth(3).unwrap_or(".")).join("viddec.txt"), r);
        return;
    }
    if let Some(tid) = std::env::args().find_map(|a| a.strip_prefix("--keyhook=").and_then(|t| t.parse().ok())) {
        hotkeys::run_keyhook(tid);
        return;
    }
    log::set_logger(&FILE_LOG).ok();
    log::set_max_level(log::LevelFilter::Warn);
    sys::set_dpi_aware();
    let is_updated_relaunch = std::env::args().any(|a| a == "--updated");
    if sandbox().is_none() && !sys::claim_single_instance(is_updated_relaunch) {
        return; // the running instance has been asked to show itself
    }
    sys::no_power_throttling();
    let settings = settings::Settings::load();
    let start_hidden = std::env::args().any(|a| a == "--tray") && settings.start_minimized;
    START_HIDDEN.store(start_hidden, Ordering::SeqCst);
    if settings.start_with_windows && sandbox().is_none() {
        sys::set_start_with_windows(true); // keep the path current if the exe moved
    }
    let rec_dir = settings.clips_dir.join("Recordings");
    std::thread::spawn(move || engine::recover_recordings(&rec_dir));
    let core = app::init(settings);
    if sandbox().is_none() {
        snipwin::spawn();
        hotkeys::spawn();
    }
    if let Some(f) = std::env::args().find_map(|a| a.strip_prefix("--snip-edit=").map(std::path::PathBuf::from)) {
        snip::open_file(f);
    }
    if std::env::args().any(|a| a == "--snip") {
        snip::trigger(1500, false);
    }
    if sandbox().is_none() {
        update::cleanup_old();
        update::spawn_auto();
        let clips = core.settings().clips_dir;
        std::thread::spawn(move || share::sweep_leftovers(clips));
    }
    if std::env::args().any(|a| a == "--updated") {
        core.toast(app::ToastKind::Clip, "Ferrocap updated", format!("You're on version {}.", release::VERSION), None);
        app::hud_set(app::HudPhase::Done { title: "Ferrocap updated".into(), detail: format!("You're on version {}", release::VERSION) });
    }
    if sandbox().is_none() {
        discord::spawn();
        social::spawn_presence();
    }
    procs::spawn(|| {
        let c = app::core();
        c.engine.on_detection();
        c.repaint();
    });
    if sandbox().is_none() {
        sys::on_second_instance(|| app::core().request_show());
    }

    {
        let s0 = app::core().settings();
        theme::set_custom(s0.custom_theme);
        theme::set_theme(s0.theme);
    }
    let use_dx = ui_uses_dx();
    let (rgba, width, height) = tray::rounded_rgba(64);
    // The layout needs about 1180 x 760 points. On a smaller screen (a 1366 x 768 laptop, or 1080p at
    // 150 % scaling) the window ran off the bottom of the screen and couldn't be made smaller, so the
    // whole UI is scaled down to fit instead (egui zoom), window sizes included.
    let (work_w, work_h) = sys::work_area_logical().unwrap_or((1920.0, 1040.0));
    // FC_ZOOM=0.8 (troubleshooting): try the scaled-down UI on a big screen
    // (page renders for the website may be twice as sharp, and larger than the screen)
    let render = shots_dir().is_some();
    let zoom = std::env::var("FC_ZOOM").ok().and_then(|v| v.parse::<f32>().ok()).unwrap_or((work_w / 1200.0).min(work_h / 780.0)).clamp(0.6, if render { 2.0 } else { 1.0 });
    let min_size = [1180.0 * zoom, 760.0 * zoom];
    let mut start_size = [(1360.0 * zoom).min(work_w - 20.0).max(min_size[0]), (860.0 * zoom).min(work_h - 20.0).max(min_size[1])];
    let mut viewport = eframe::egui::ViewportBuilder::default();
    if render && zoom > 1.0 {
        start_size = [1360.0 * zoom, 860.0 * zoom];
        viewport = viewport.with_max_inner_size(start_size).with_clamp_size_to_monitor_size(false);
    }
    let options = eframe::NativeOptions {
        viewport: viewport
            .with_title("Ferrocap")
            // opaque swapchain: Windows OpenGL transparent viewports flash white on Alt+Tab & restore
            .with_transparent(false)
            .with_app_id("Ferrocap")
            .with_inner_size(start_size)
            .with_min_inner_size(min_size)
            .with_decorations(false)
            .with_resizable(true)
            // always created hidden and off-screen: darkened and pre-rendered before moving into place
            // so Windows never flashes white on open or restore
            .with_visible(false)
            .with_position([-32000.0, -32000.0])
            .with_icon(Arc::new(eframe::egui::IconData { rgba, width, height })),
        centered: false,
        // Ferrocap paces its own frames (see FerrocapApp::logic). With vsync on, every extra window
        // (snip overlay, menu) waited for the screen refresh one after another, and the main window parked
        // off-screen during a snip made those waits stall: the snip overlay ran at ~5 fps.
        glow_options: eframe::egui_glow::GlowConfiguration { vsync: false, ..Default::default() },
        renderer: if use_dx { eframe::Renderer::Wgpu } else { eframe::Renderer::Glow },
        wgpu_options: {
            use eframe::egui_wgpu::{WgpuSetup, WgpuSetupCreateNew};
            let mut setup = WgpuSetupCreateNew::without_display_handle();
            // Direct3D 12 only: no OpenGL (what's being avoided) and no Vulkan either (just looking for
            // Vulkan loads the same vendor driver DLLs, e.g. NVIDIA's nvoglv64.dll, on a PC whose drivers
            // already misbehave)
            setup.instance_descriptor.backends = eframe::wgpu::Backends::DX12;
            eframe::WgpuConfiguration {
                // no vsync wait, like the OpenGL path: Ferrocap paces its own frames
                surface: eframe::SurfaceConfig { present_mode: eframe::wgpu::PresentMode::AutoNoVsync, desired_maximum_frame_latency: Some(1) },
                wgpu_setup: WgpuSetup::CreateNew(setup),
                ..Default::default()
            }
        },
        ..Default::default()
    };
    // if this launch dies while its window is starting, the next one uses the other renderer
    let _ = std::fs::write(settings::cache_dir().join(UI_PENDING_FILE), if use_dx { "dx" } else { "gl" });
    if let Err(e) = eframe::run_native(
        "Ferrocap",
        options,
        Box::new(move |cc| {
            let _ = core.ctx.set(cc.egui_ctx.clone());
            if zoom != 1.0 {
                cc.egui_ctx.set_zoom_factor(zoom);
            }
            if sandbox().is_none() {
                tray::create();
            }
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(5));
                ui_start_settled();
            });
            Ok(Box::new(ui::FerrocapApp::new(cc)))
        }),
    ) {
        ui_start_settled();
        log::error!("eframe::run_native failed ({}): {e}", if use_dx { "Direct3D" } else { "OpenGL" });
        let dir = settings::cache_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("crash.log")) {
            use std::io::Write;
            let _ = writeln!(f, "--- {} ---\neframe::run_native failed ({}): {e}\n", sys::timestamp(), if use_dx { "Direct3D" } else { "OpenGL" });
        }
        let relaunched = std::env::var_os("FC_RENDERER_RETRY").is_none() && std::env::var_os("FC_RENDERER").is_none() && {
            // one renderer can't start here (no OpenGL on Remote Desktop / a VM / a basic display
            // driver, or no Direct3D 12): start again right away with the other one
            ui_switch_renderer(use_dx);
            app::core().engine.shutdown();
            sys::release_single_instance();
            std::env::current_exe()
                .and_then(|exe| std::process::Command::new(exe).args(std::env::args().skip(1)).env("FC_RENDERER_RETRY", "1").spawn())
                .is_ok()
        };
        if !relaunched {
            sys::error_box(
                "Ferrocap can't open its window",
                &format!(
                    "Ferrocap couldn't start its window: {e}\n\nThis usually means the graphics driver is missing or out of date. \
                     Update the driver from NVIDIA, AMD or Intel (not just Windows Update), then open Ferrocap again.\n\n\
                     If you're on Remote Desktop or in a virtual machine, run Ferrocap on the PC itself."
                ),
            );
        }
    }
    // closed normally (even within the first seconds): not a crash on start
    ui_start_settled();
    app::core().engine.shutdown();
    sys::release_single_instance();
}

// ================================================================================================
// settings
// ================================================================================================

mod mp4;
mod native;
mod social;
mod snipwin;
mod viddec;

mod settings {
    use serde::{Deserialize, Serialize};
    use std::path::PathBuf;

    #[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
    pub struct Hotkey {
        pub vk: u32,
        pub ctrl: bool,
        pub shift: bool,
        pub alt: bool,
    }

    impl Hotkey {
        pub const fn key(vk: u32) -> Self {
            Self { vk, ctrl: false, shift: false, alt: false }
        }
        pub fn parts(&self) -> Vec<String> {
            let mut v = Vec::new();
            if self.ctrl {
                v.push("Ctrl".into());
            }
            if self.shift {
                v.push("Shift".into());
            }
            if self.alt {
                v.push("Alt".into());
            }
            v.push(crate::sys::vk_name(self.vk));
            v
        }
        pub fn label(&self) -> String {
            self.parts().join(" + ")
        }
    }

    #[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Quality {
        Low,
        Balanced,
        High,
        Ultra,
    }

    impl Quality {
        pub const ALL: [Quality; 4] = [Quality::Low, Quality::Balanced, Quality::High, Quality::Ultra];
        pub fn name(self) -> &'static str {
            match self {
                Quality::Low => "Low",
                Quality::Balanced => "Balanced",
                Quality::High => "High",
                Quality::Ultra => "Ultra",
            }
        }
        fn base_mbps(self) -> f64 {
            match self {
                Quality::Low => 9.0,
                Quality::Balanced => 18.0,
                Quality::High => 34.0,
                Quality::Ultra => 60.0,
            }
        }
    }

    #[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
    pub enum ShotMode {
        Screen,
        Window,
    }

    /// What gets recorded.
    #[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Source {
        /// The whole monitor.
        Display,
        /// Follow the detected game's window; falls back to the display when no game is running.
        Game,
    }

    #[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Blend {
        Off,
        Light,
        Strong,
    }

    #[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
    pub enum EncoderPref {
        Auto,
        Nvenc,
        Amf,
        Qsv,
        Cpu,
    }

    impl EncoderPref {
        pub fn codec(self) -> Option<&'static str> {
            match self {
                EncoderPref::Auto => None,
                EncoderPref::Nvenc => Some("h264_nvenc"),
                EncoderPref::Amf => Some("h264_amf"),
                EncoderPref::Qsv => Some("h264_qsv"),
                EncoderPref::Cpu => Some("libx264"),
            }
        }
    }

    #[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
    pub enum ThemeId {
        #[serde(alias = "Paper")]
        Ferro,
        Sable,
        Cobalt,
        Verdant,
        Crimson,
        Amethyst,
        Sakura,
        Gold,
        Lagoon,
        Frost,
        Synthwave,
        Aurora,
        Phosphor,
        Matcha,
        Custom,
    }

    impl ThemeId {
        pub const ALL: [ThemeId; 15] = [
            ThemeId::Ferro,
            ThemeId::Sable,
            ThemeId::Cobalt,
            ThemeId::Verdant,
            ThemeId::Crimson,
            ThemeId::Amethyst,
            ThemeId::Sakura,
            ThemeId::Gold,
            ThemeId::Lagoon,
            ThemeId::Frost,
            ThemeId::Synthwave,
            ThemeId::Aurora,
            ThemeId::Phosphor,
            ThemeId::Matcha,
            ThemeId::Custom,
        ];
        pub fn name(self) -> &'static str {
            match self {
                ThemeId::Ferro => "Ferro",
                ThemeId::Sable => "Sable",
                ThemeId::Cobalt => "Cobalt",
                ThemeId::Verdant => "Verdant",
                ThemeId::Crimson => "Crimson",
                ThemeId::Amethyst => "Amethyst",
                ThemeId::Sakura => "Sakura",
                ThemeId::Gold => "Gold",
                ThemeId::Lagoon => "Lagoon",
                ThemeId::Frost => "Frost",
                ThemeId::Synthwave => "Synthwave",
                ThemeId::Aurora => "Aurora",
                ThemeId::Phosphor => "Phosphor",
                ThemeId::Matcha => "Matcha",
                ThemeId::Custom => "Custom",
            }
        }
    }

    /// User-crafted palette edited via the color wheel in Settings → Appearance.
    #[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
    #[serde(default)]
    pub struct CustomTheme {
        pub accent: [u8; 3],
        pub surface: [u8; 3],
        /// How strongly panels absorb the surface hue (0.0 = neutral dark, 1.0 = rich tinted).
        pub tint: f32,
        /// Background elevation (0.0 = OLED black, 1.0 = soft graphite).
        pub lift: f32,
    }

    impl Default for CustomTheme {
        fn default() -> Self {
            Self { accent: [0x8b, 0x5c, 0xf6], surface: [0x8b, 0x5c, 0xf6], tint: 0.30, lift: 0.35 }
        }
    }

    /// An application whose audio is recorded on its own track.
    #[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
    pub struct AppTrack {
        /// lowercase exe name, or `GAME` for "whatever game is detected"
        pub exe: String,
        pub label: String,
        pub enabled: bool,
    }

    pub const GAME: &str = "<game>";

    #[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
    #[serde(default)]
    pub struct Settings {
        pub clip_key: Hotkey,
        pub shot_key: Hotkey,
        /// start / stop a recording
        pub record_key: Hotkey,
        pub buffer_secs: u32,
        pub quality: Quality,
        /// Custom capture bitrate in Mb/s (`0` = Auto, calculated from Quality, resolution, and frame rate).
        pub bitrate_mbps: u32,
        pub fps: u32,
        pub monitor: u32,
        pub show_cursor: bool,
        /// mark clips as 16:9 when capturing a stretched resolution (e.g. 1440x1080), like in game
        pub stretch_169: bool,
        pub source: Source,
        pub game_only: bool,
        pub extra_games: Vec<String>,
        /// Discord webhook link clips are sent to ("Send to Discord")
        pub discord_webhook: String,
        /// Ferrocap Social sign-in (encrypted for this Windows user) and the username it belongs to
        pub social_token: String,
        pub social_user: String,
        /// your own S3-compatible storage for clips past the free quota (R2, Backblaze B2…); the secret
        /// is encrypted for this Windows user
        pub own_endpoint: String,
        pub own_region: String,
        pub own_bucket: String,
        pub own_access_key: String,
        pub own_secret: String,
        pub own_public_url: String,
        /// the upload limit of that Discord server, in MB (10 normally, 50 / 100 with server boosts)
        pub discord_max_mb: u32,
        /// show "Playing <game>" on your Ferrocap Social profile and count your playtime
        pub share_playing: bool,
        pub desktop_audio: bool,
        pub mic: bool,
        pub mic_device: Option<String>,
        pub app_tracks: Vec<AppTrack>,
        pub clips_dir: PathBuf,
        pub shots_dir: PathBuf,
        pub shot_mode: ShotMode,
        /// Win+Shift+S opens Ferrocap's snip instead of Windows' Snipping Tool
        pub snip_override: bool,
        /// Win+Shift+S snips go straight to the clipboard instead of opening the editor
        pub snip_copy_only: bool,
        /// open the editor after an F9 screenshot
        pub shot_editor: bool,
        pub copy_shot: bool,
        pub start_with_windows: bool,
        /// install new versions by itself when Ferrocap starts
        pub auto_update: bool,
        pub start_minimized: bool,
        pub sound: bool,
        /// soft ticks when switching pages and clicking buttons in Ferrocap's window
        pub ui_sounds: bool,
        /// small on-screen badge while a clip saves (works while Ferrocap is in the tray)
        pub save_hud: bool,
        /// Discord Rich Presence ("Clipping Roblox")
        pub discord_rpc: bool,
        pub discord_app_id: String,
        pub paused: bool,
        pub blend: Blend,
        pub blend_fps: u32,
        pub blend_on_save: bool,
        pub encoder_pref: EncoderPref,
        pub theme: ThemeId,
        #[serde(default)]
        pub custom_theme: CustomTheme,
        /// Cached result of encoder auto-detection.
        pub encoder: Option<String>,
        /// capture source was switched to Auto once (it became the default in 0.4.4). Missing in older
        /// settings files = not yet (not the struct default).
        #[serde(default)]
        pub source_auto_v2: bool,
        /// (0.4.5, replaced by v4)
        #[serde(default)]
        pub source_screen_v3: bool,
        /// switched to Auto (game-window capture) once, 0.4.6. Measured losslessly on the same Roblox
        /// scene: whole-screen capture got 45 frames/s with new content (a game drawing straight to the
        /// display only reaches it when Windows composes the desktop), window capture got every frame.
        #[serde(default)]
        pub source_game_v4: bool,
    }

    pub const BUFFER_STEPS: [u32; 12] = [5, 10, 15, 20, 30, 45, 60, 90, 120, 180, 240, 300];
    pub const FPS_STEPS: [u32; 5] = [30, 60, 120, 144, 240];
    /// Stepped capture bitrate choices in Mb/s (`0` = Auto).
    pub const BITRATE_STEPS: [u32; 14] = [0, 4, 8, 12, 16, 20, 25, 35, 50, 65, 80, 100, 125, 150];

    impl Default for Settings {
        fn default() -> Self {
            let videos = dirs::video_dir().unwrap_or_else(|| home().join("Videos"));
            let pics = dirs::picture_dir().unwrap_or_else(|| home().join("Pictures"));
            Self {
                clip_key: Hotkey::key(0x77), // F8
                shot_key: Hotkey::key(0x78), // F9
                record_key: Hotkey::key(0x79), // F10
                buffer_secs: 30,
                quality: Quality::Balanced,
                bitrate_mbps: 0,
                fps: 60,
                monitor: 0,
                show_cursor: true,
                stretch_169: false,
                source: Source::Game,
                game_only: false,
                extra_games: vec![],
                discord_webhook: String::new(),
                social_token: String::new(),
                social_user: String::new(),
                own_endpoint: String::new(),
                own_region: String::new(),
                own_bucket: String::new(),
                own_access_key: String::new(),
                own_secret: String::new(),
                own_public_url: String::new(),
                discord_max_mb: 10,
                share_playing: true,
                desktop_audio: true,
                mic: false,
                mic_device: None,
                app_tracks: vec![
                    AppTrack { exe: GAME.into(), label: "Game".into(), enabled: true },
                    AppTrack { exe: "discord.exe".into(), label: "Discord".into(), enabled: true },
                ],
                clips_dir: videos.join("Ferrocap"),
                shots_dir: pics.join("Ferrocap"),
                shot_mode: ShotMode::Screen,
                snip_override: true,
                snip_copy_only: false,
                shot_editor: false,
                copy_shot: true,
                start_with_windows: false,
                auto_update: true,
                start_minimized: true,
                sound: true,
                ui_sounds: true,
                save_hud: true,
                discord_rpc: true,
                discord_app_id: String::new(),
                paused: false,
                blend: Blend::Off,
                blend_fps: 0,
                blend_on_save: false,
                encoder_pref: EncoderPref::Auto,
                theme: ThemeId::Ferro,
                custom_theme: CustomTheme::default(),
                encoder: None,
                source_auto_v2: true,
                source_screen_v3: true,
                source_game_v4: true,
            }
        }
    }

    fn home() -> PathBuf {
        dirs::home_dir().unwrap_or_else(|| PathBuf::from("C:\\"))
    }

    pub fn config_dir() -> PathBuf {
        if let Some(d) = crate::sandbox() {
            return d.join("config");
        }
        dirs::config_dir().unwrap_or_else(home).join("Ferrocap")
    }

    pub fn cache_dir() -> PathBuf {
        if let Some(d) = crate::sandbox() {
            return d.join("cache");
        }
        dirs::cache_dir().unwrap_or_else(home).join("Ferrocap")
    }

    /// Everything that requires restarting the capture pipeline when it changes.
    #[derive(PartialEq, Clone)]
    pub struct CaptureKey {
        fps: u32,
        quality: Quality,
        bitrate_mbps: u32,
        monitor: u32,
        cursor: bool,
        source: Source,
        game_only: bool,
        desktop: bool,
        mic: bool,
        mic_device: Option<String>,
        apps: Vec<AppTrack>,
        encoder: Option<String>,
        pref: EncoderPref,
        paused: bool,
    }

    impl Settings {
        pub fn load() -> Self {
            let p = config_dir().join("settings.json");
            std::fs::read_to_string(p)
                .ok()
                .and_then(|s| serde_json::from_str::<Settings>(s.trim_start_matches('\u{feff}')).ok())
                .map(|mut s| {
                    if !BUFFER_STEPS.contains(&s.buffer_secs) {
                        s.buffer_secs = 30;
                    }
                    if !FPS_STEPS.contains(&s.fps) {
                        s.fps = 60;
                    }
                    if s.bitrate_mbps > 0 && !BITRATE_STEPS.contains(&s.bitrate_mbps) {
                        s.bitrate_mbps = BITRATE_STEPS[1..]
                            .iter()
                            .copied()
                            .min_by_key(|&v| v.abs_diff(s.bitrate_mbps))
                            .unwrap_or(0);
                    }
                    if ![0, 30, 60].contains(&s.blend_fps) {
                        s.blend_fps = 0;
                    }
                    // Auto (capture the game's own window) is the default now: whole-screen capture misses
                    // about a third of a full-screen game's frames. Switch existing installs over once.
                    if !s.source_game_v4 {
                        s.source_auto_v2 = true;
                        s.source_screen_v3 = true;
                        s.source_game_v4 = true;
                        s.source = Source::Game;
                        s.save();
                    }
                    s
                })
                .unwrap_or_default()
        }

        pub fn save(&self) {
            let dir = config_dir();
            let _ = std::fs::create_dir_all(&dir);
            if let Ok(json) = serde_json::to_string_pretty(self) {
                let tmp = dir.join("settings.json.tmp");
                if std::fs::write(&tmp, json).is_ok() {
                    let _ = std::fs::rename(tmp, dir.join("settings.json"));
                }
            }
        }

        pub fn capture_key(&self) -> CaptureKey {
            CaptureKey {
                fps: self.fps,
                quality: self.quality,
                bitrate_mbps: self.bitrate_mbps,
                monitor: self.monitor,
                cursor: self.show_cursor,
                source: self.source,
                game_only: self.game_only,
                desktop: self.desktop_audio,
                mic: self.mic,
                mic_device: self.mic_device.clone(),
                apps: self.app_tracks.iter().filter(|a| a.enabled).cloned().collect(),
                encoder: self.encoder.clone(),
                pref: self.encoder_pref,
                paused: self.paused,
            }
        }

        pub fn auto_video_kbps(&self, w: u32, h: u32) -> u32 {
            let px = (w.max(320) as f64) * (h.max(240) as f64);
            let res = (px / 2_073_600.0).powf(0.8);
            let fps = (self.fps as f64 / 60.0).powf(0.6);
            (self.quality.base_mbps() * res * fps * 1000.0).round() as u32
        }

        pub fn video_kbps(&self, w: u32, h: u32) -> u32 {
            if self.bitrate_mbps > 0 {
                self.bitrate_mbps * 1000
            } else {
                self.auto_video_kbps(w, h)
            }
        }

        pub fn audio_tracks(&self) -> usize {
            let apps = self.app_tracks.iter().filter(|a| a.enabled).count();
            let base = self.desktop_audio as usize + self.mic as usize + apps;
            base + (self.desktop_audio && self.mic) as usize
        }

        pub fn buffer_bytes(&self, w: u32, h: u32) -> u64 {
            let kbps = self.video_kbps(w, h) as u64 + 192 * self.audio_tracks() as u64;
            (kbps * 1000 / 8) * (self.buffer_secs as u64 + 1) * 104 / 100
        }
    }
}

// ================================================================================================
// sys
// ================================================================================================

mod sys {
    //! Small Win32 helpers.
    #![allow(clippy::missing_safety_doc)]

    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::*;
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Graphics::Dwm::*;
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::System::JobObjects::*;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    use windows_sys::Win32::System::Threading::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    use windows_sys::Win32::UI::Shell::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    pub const BELOW_NORMAL: u32 = 0x0000_4000;

    /// This thread's work can wait for the game's (saving a clip, decoding a preview).
    pub fn background_thread() {
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
    }

    /// End this process right now, skipping DLL shutdown (used when a normal exit is stuck).
    pub fn terminate_self() {
        unsafe {
            TerminateProcess(GetCurrentProcess(), 0);
        }
    }

    /// A plain Windows message box. Used when Ferrocap can't start, so a failed launch says why instead
    /// of doing nothing (there's no console in a windows-subsystem app).
    pub fn error_box(title: &str, text: &str) {
        unsafe {
            MessageBoxW(std::ptr::null_mut(), wide(text).as_ptr(), wide(title).as_ptr(), MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST);
        }
    }
    pub const ABOVE_NORMAL: u32 = 0x0000_8000;


    pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
    }

    /// A background command with no console window.
    pub fn quiet(cmd: impl AsRef<OsStr>) -> Command {
        let mut c = Command::new(cmd);
        c.creation_flags(CREATE_NO_WINDOW);
        c
    }

    /// The primary monitor's work area (without the taskbar) in logical pixels (at its DPI scaling).
    pub fn work_area_logical() -> Option<(f32, f32)> {
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            if SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut RECT as *mut _, 0) == 0 {
                return None;
            }
            let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForSystem().max(96) as f32;
            let k = 96.0 / dpi;
            let (w, h) = ((r.right - r.left) as f32 * k, (r.bottom - r.top) as f32 * k);
            (w > 200.0 && h > 200.0).then_some((w, h))
        }
    }

    pub fn set_dpi_aware() {
        unsafe {
            windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
                windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );
        }
    }

    // ---------------------------------------------------------------- ffmpeg location

    /// Where Ferrocap keeps the capture engine it downloads on first launch.
    pub fn engine_dir() -> PathBuf {
        crate::settings::cache_dir().join("engine")
    }

    pub fn ffmpeg_path() -> Option<PathBuf> {
        static P: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
        if let Some(p) = P.lock().unwrap().clone() {
            return Some(p);
        }
        let found = (|| {
            let own = engine_dir().join("ffmpeg.exe");
            if own.exists() {
                return Some(own);
            }
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    for c in [dir.join("ffmpeg.exe"), dir.join("bin").join("ffmpeg.exe")] {
                        if c.exists() {
                            return Some(c);
                        }
                    }
                }
            }
            if let Some(path) = std::env::var_os("PATH") {
                for d in std::env::split_paths(&path) {
                    let c = d.join("ffmpeg.exe");
                    if c.exists() {
                        return Some(c);
                    }
                }
            }
            // winget install location
            if let Some(local) = dirs::data_local_dir() {
                let pk = local.join("Microsoft").join("WinGet").join("Packages");
                if let Ok(rd) = std::fs::read_dir(&pk) {
                    for e in rd.flatten() {
                        if e.file_name().to_string_lossy().starts_with("Gyan.FFmpeg") {
                            if let Ok(rd2) = std::fs::read_dir(e.path()) {
                                for e2 in rd2.flatten() {
                                    let c = e2.path().join("bin").join("ffmpeg.exe");
                                    if c.exists() {
                                        return Some(c);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            None
        })();
        if found.is_some() {
            *P.lock().unwrap() = found.clone();
        }
        found
    }

    /// Download + unpack FFmpeg from Ferrocap's GitHub release.
    /// Uses curl.exe and tar.exe, which ship with Windows 10/11. `progress` gets the bytes so far and in all
    /// (0 = not known yet); once both are the same, it's being unpacked. The error is for the user to read.
    pub fn download_engine(progress: impl Fn(u64, u64)) -> Result<PathBuf, String> {
        const ROOM: &str = "Is the disk full? This needs about 320 MB for a moment.";
        let dir = engine_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("Can't write to {}: {e}", dir.display()))?;
        let (zip, head) = (dir.join("engine.zip.part"), dir.join("engine.head.part"));
        let _ = std::fs::remove_file(&zip);
        let _ = std::fs::remove_file(&head);
        let mut c = quiet("curl.exe")
            // a connection that has gone silent counts as broken after half a minute, or this would wait
            // forever. No --retry: the caller tries again, and says so
            .args(["-L", "--fail", "--silent", "--connect-timeout", "15", "--speed-limit", "1000", "--speed-time", "30", "-D"])
            .arg(&head)
            .arg("-o")
            .arg(&zip)
            .arg(crate::release::ENGINE_URL)
            .spawn()
            .map_err(|e| format!("Windows couldn't start curl.exe: {e}"))?;
        adopt_child(&c);
        let mut total = 0;
        let st = loop {
            match c.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if total == 0 {
                        total = std::fs::read_to_string(&head).map_or(0, |h| body_size(&h));
                    }
                    // (short of the end: that means unpacking)
                    let done = std::fs::metadata(&zip).map_or(0, |m| m.len());
                    progress(if total > 0 { done.min(total - 1) } else { done }, total);
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                Err(e) => return Err(e.to_string()),
            }
        };
        let _ = std::fs::remove_file(&head);
        if !st.success() {
            let _ = std::fs::remove_file(&zip);
            log::warn!("FFmpeg download: curl stopped with {:?}", st.code());
            return Err(match st.code() {
                // not found, no answer, too slow, cut off
                Some(5..=7 | 18 | 28 | 52 | 55 | 56) => "Check your internet connection.".into(),
                Some(23) => ROOM.into(),
                Some(35 | 60 | 77) => "The secure connection to GitHub failed. Check this PC's date and time, or your antivirus.".into(),
                Some(22) => "GitHub isn't handing out the file right now.".into(),
                other => format!("The download stopped (curl error {}).", other.unwrap_or(-1)),
            });
        }
        let size = std::fs::metadata(&zip).map_or(1, |m| m.len().max(1));
        progress(size, size);
        // unpacked next door and moved over in one go: half an ffmpeg.exe (power cut, full disk) would be
        // taken for a whole one from then on
        let (exe, part) = (dir.join("ffmpeg.exe"), dir.join("unpack.part"));
        let _ = std::fs::remove_dir_all(&part);
        let _ = std::fs::create_dir_all(&part);
        let ok = quiet("tar.exe").arg("-xf").arg(&zip).arg("-C").arg(&part).status().is_ok_and(|s| s.success());
        // (a virus scanner may still be looking at the new file)
        let ok = ok && (0..30).any(|i| {
            std::thread::sleep(std::time::Duration::from_millis(if i == 0 { 0 } else { 100 }));
            std::fs::rename(part.join("ffmpeg.exe"), &exe).is_ok()
        });
        let _ = std::fs::remove_file(&zip);
        let _ = std::fs::remove_dir_all(&part);
        if !ok {
            log::warn!("FFmpeg download: unpacking failed");
            return Err(format!("Unpacking it failed. {ROOM}"));
        }
        Ok(exe)
    }

    /// The size of the file itself, from the headers of a download that was redirected to it.
    fn body_size(headers: &str) -> u64 {
        let sizes = headers.lines().filter_map(|l| l.split_once(':')).filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"));
        sizes.filter_map(|(_, v)| v.trim().parse().ok()).filter(|n| *n > 1_000_000).last().unwrap_or(0)
    }

    // ---------------------------------------------------------------- job object

    /// Every child process is put in a job that dies with us, so ffmpeg never outlives Ferrocap.
    pub fn adopt_child(child: &std::process::Child) {
        use std::os::windows::io::AsRawHandle;
        static JOB: OnceLock<usize> = OnceLock::new();
        let job = *JOB.get_or_init(|| unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            job as usize
        });
        unsafe {
            AssignProcessToJobObject(job as HANDLE, child.as_raw_handle() as HANDLE);
        }
    }

    // ---------------------------------------------------------------- CPU usage

    /// Total CPU time (user+kernel) of a process in 100ns units.
    pub fn process_cpu_time(pid: Option<u32>) -> Option<u64> {
        unsafe {
            let (h, close) = match pid {
                None => (GetCurrentProcess(), false),
                Some(pid) => {
                    let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                    if h.is_null() {
                        return None;
                    }
                    (h, true)
                }
            };
            let mut c = std::mem::zeroed();
            let mut e = std::mem::zeroed();
            let mut k: FILETIME = std::mem::zeroed();
            let mut u: FILETIME = std::mem::zeroed();
            let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u);
            if close {
                CloseHandle(h);
            }
            if ok == 0 {
                return None;
            }
            let f = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
            Some(f(k) + f(u))
        }
    }

    // ---------------------------------------------------------------- monitors

    #[derive(Clone, Copy, Debug)]
    pub struct Monitor {
        pub x: i32,
        pub y: i32,
        pub w: i32,
        pub h: i32,
        pub primary: bool,
        /// refresh rate in Hz (0 if unknown)
        pub hz: u32,
    }

    /// Monitors, primary first (matches DXGI output order on single-GPU systems). Cached for 4s.
    ///
    /// Once there's a cached list, a stale one is refreshed on a background thread and the old list is
    /// returned meanwhile: the UI asks for this every frame (frame pacing), and the refresh
    /// (`EnumDisplaySettingsW` asks the display driver) can take tens of milliseconds, which showed up
    /// as a hitch in animations and scrolling every 4 seconds.
    pub fn monitors() -> Vec<Monitor> {
        use std::sync::atomic::{AtomicBool, Ordering};
        static CACHE: std::sync::Mutex<Option<(std::time::Instant, Vec<Monitor>)>> = std::sync::Mutex::new(None);
        static REFRESHING: AtomicBool = AtomicBool::new(false);
        if let Ok(g) = CACHE.lock() {
            if let Some((at, v)) = g.as_ref() {
                if at.elapsed() >= std::time::Duration::from_secs(4) && !REFRESHING.swap(true, Ordering::SeqCst) {
                    std::thread::spawn(|| {
                        let v = enum_monitors();
                        if let Ok(mut g) = CACHE.lock() {
                            *g = Some((std::time::Instant::now(), v));
                        }
                        REFRESHING.store(false, Ordering::SeqCst);
                    });
                }
                return v.clone();
            }
        }
        let v = enum_monitors();
        if let Ok(mut g) = CACHE.lock() {
            *g = Some((std::time::Instant::now(), v.clone()));
        }
        v
    }

    fn enum_monitors() -> Vec<Monitor> {
        unsafe extern "system" fn cb(hm: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
            unsafe {
                let v = &mut *(data as *mut Vec<Monitor>);
                let mut mi: MONITORINFOEXW = std::mem::zeroed();
                mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
                if GetMonitorInfoW(hm, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO) != 0 {
                    let r = mi.monitorInfo.rcMonitor;
                    let mut dm: DEVMODEW = std::mem::zeroed();
                    dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
                    let hz = if EnumDisplaySettingsW(mi.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm) != 0 { dm.dmDisplayFrequency } else { 0 };
                    v.push(Monitor {
                        x: r.left,
                        y: r.top,
                        w: r.right - r.left,
                        h: r.bottom - r.top,
                        primary: mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                        hz: if hz > 1 { hz } else { 0 },
                    });
                }
                1
            }
        }
        let mut v: Vec<Monitor> = Vec::new();
        unsafe {
            EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(cb), &mut v as *mut _ as LPARAM);
        }
        v.sort_by_key(|m| (!m.primary, m.x, m.y));
        if v.is_empty() {
            v.push(Monitor { x: 0, y: 0, w: 1920, h: 1080, primary: true, hz: 60 });
        }
        v
    }

    /// Primary display refresh rate, clamped to a smooth 60..=165 Hz range for UI pacing.
    pub fn primary_hz() -> u32 {
        let hz = monitors().first().map(|m| m.hz).unwrap_or(60);
        if hz >= 55 { hz.clamp(60, 165) } else { 60 }
    }

    /// True when `hwnd` is a visible, non-minimized window covering its monitor in fullscreen mode.
    pub fn win_is_fullscreen(hwnd: usize) -> bool {
        if hwnd == 0 {
            return false;
        }
        unsafe {
            let h = hwnd as HWND;
            if IsWindow(h) == 0 || IsWindowVisible(h) == 0 || IsIconic(h) != 0 {
                return false;
            }
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(h, &mut r) == 0 {
                return false;
            }
            let (rw, rh) = (r.right - r.left, r.bottom - r.top);
            if rw < 320 || rh < 200 {
                return false;
            }
            let cx = (r.left + r.right) / 2;
            let cy = (r.top + r.bottom) / 2;
            let mons = monitors();
            let mon = mons
                .iter()
                .find(|m| cx >= m.x && cx < m.x + m.w && cy >= m.y && cy < m.y + m.h)
                .or_else(|| mons.first());
            let Some(m) = mon else { return false };
            // Fullscreen covers the monitor (within a few pixels of border tolerance)
            let covers = rw >= m.w - 4 && rh >= m.h - 4 && (r.left - m.x).abs() <= 8 && (r.top - m.y).abs() <= 8;
            if !covers {
                return false;
            }
            let style = GetWindowLongW(h, GWL_STYLE) as u32;
            // True fullscreen or borderless fullscreen has no titlebar, or covers the entire monitor
            (style & WS_CAPTION) == 0 || (rw >= m.w && rh >= m.h)
        }
    }

    /// Index into `monitors()` of the display that contains `hwnd`'s center.
    pub fn monitor_index_for_hwnd(hwnd: usize) -> Option<u32> {
        if hwnd == 0 {
            return None;
        }
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd as HWND, &mut r) == 0 {
                return None;
            }
            let cx = (r.left + r.right) / 2;
            let cy = (r.top + r.bottom) / 2;
            let mons = monitors();
            mons.iter()
                .position(|m| cx >= m.x && cx < m.x + m.w && cy >= m.y && cy < m.y + m.h)
                .map(|i| i as u32)
        }
    }

    /// Sub-millisecond sleep using a thread-local high-resolution waitable timer (0% CPU spin).
    /// How long to sleep so the next frame starts just after a screen refresh, waiting at least
    /// `at_least`. From DWM's composition timing (no blocking wait: `DwmFlush` measured here
    /// sometimes returned after 0.4 ms and sometimes blocked for three refreshes). None when DWM
    /// timing isn't available; pace with a plain timer then.
    pub fn until_next_refresh(at_least: std::time::Duration) -> Option<std::time::Duration> {
        use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
        unsafe {
            let mut ti: DWM_TIMING_INFO = std::mem::zeroed();
            ti.cbSize = std::mem::size_of::<DWM_TIMING_INFO>() as u32;
            if DwmGetCompositionTimingInfo(std::ptr::null_mut(), &mut ti) < 0 {
                return None;
            }
            let (mut now, mut freq) = (0i64, 0i64);
            QueryPerformanceCounter(&mut now).ok()?;
            QueryPerformanceFrequency(&mut freq).ok()?;
            let (period, vblank) = (ti.qpcRefreshPeriod as i128, ti.qpcVBlank as i128);
            let f = freq as i128;
            // sanity: a refresh between 20 and 500 Hz
            if f <= 0 || period < f / 500 || period > f / 20 {
                return None;
            }
            let earliest = now as i128 + at_least.as_nanos() as i128 * f / 1_000_000_000;
            let n = (earliest - vblank + period - 1).div_euclid(period);
            // 0.3 ms after the refresh: safely past it even with timer jitter
            let wake = vblank + n * period + f * 3 / 10_000;
            let wait = (wake - now as i128).max(0);
            Some(std::time::Duration::from_nanos((wait * 1_000_000_000 / f) as u64))
        }
    }

    pub fn sleep_precise(d: std::time::Duration) {
        if d.is_zero() {
            return;
        }
        thread_local! {
            static TIMER: HANDLE = unsafe {
                // CREATE_WAITABLE_TIMER_HIGH_RESOLUTION (0x2), TIMER_ALL_ACCESS (0x1F0003)
                CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), 0x0000_0002, 0x001F_0003)
            };
        }
        let ok = TIMER.with(|&h| {
            if h.is_null() {
                return false;
            }
            let due_100ns = -((d.as_nanos() / 100).max(1) as i64);
            unsafe {
                if SetWaitableTimer(h, &due_100ns, 0, None, std::ptr::null(), 0) != 0 {
                    WaitForSingleObject(h, INFINITE);
                    return true;
                }
            }
            false
        });
        if !ok {
            std::thread::sleep(d);
        }
    }

    // ---------------------------------------------------------------- foreground window

    pub fn own_pid() -> u32 {
        std::process::id()
    }

    pub fn foreground_title() -> Option<String> {
        unsafe {
            let h = GetForegroundWindow();
            if h.is_null() {
                return None;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, &mut pid);
            if pid == own_pid() {
                return None;
            }
            let mut buf = [0u16; 256];
            let n = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
            if n <= 0 {
                return None;
            }
            let s = String::from_utf16_lossy(&buf[..n as usize]);
            let skip = ["Program Manager", "Windows Input Experience", "Task Switching", "Search"];
            if skip.contains(&s.as_str()) {
                return None;
            }
            Some(s)
        }
    }

    /// Visible bounds of the foreground window in physical desktop coordinates.
    pub fn foreground_rect() -> Option<(i32, i32, i32, i32)> {
        unsafe {
            let h = GetForegroundWindow();
            if h.is_null() {
                return None;
            }
            let mut r: RECT = std::mem::zeroed();
            let ok = DwmGetWindowAttribute(
                h,
                DWMWA_EXTENDED_FRAME_BOUNDS as u32,
                &mut r as *mut _ as *mut _,
                std::mem::size_of::<RECT>() as u32,
            );
            if ok != 0 && GetWindowRect(h, &mut r) == 0 {
                return None;
            }
            Some((r.left, r.top, r.right - r.left, r.bottom - r.top))
        }
    }

    pub fn sanitize_filename(s: &str) -> String {
        let mut out: String = s
            .chars()
            .map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { ' ' } else { c })
            .collect();
        out = out.split_whitespace().collect::<Vec<_>>().join(" ");
        let out: String = out.chars().take(48).collect();
        out.trim().trim_end_matches('.').to_string()
    }

    pub fn cursor_pos() -> (i32, i32) {
        unsafe {
            let mut pt: POINT = std::mem::zeroed();
            GetCursorPos(&mut pt);
            (pt.x, pt.y)
        }
    }

    /// Instant screen grab of a rectangle (physical px) as RGBA. GDI: fast, fine for the desktop.
    pub fn grab_screen(x: i32, y: i32, w: i32, h: i32) -> Option<(Vec<u8>, u32, u32)> {
        unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let mem = CreateCompatibleDC(screen);
            let bmp = CreateCompatibleBitmap(screen, w, h);
            let old = SelectObject(mem, bmp as _);
            let ok = BitBlt(mem, 0, 0, w, h, screen, x, y, SRCCOPY | CAPTUREBLT) != 0;
            SelectObject(mem, old);
            let mut bi: BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = w;
            bi.bmiHeader.biHeight = -h;
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            let mut px = vec![0u8; (w * h * 4) as usize];
            let got = GetDIBits(mem, bmp, 0, h as u32, px.as_mut_ptr() as *mut _, &mut bi, DIB_RGB_COLORS);
            DeleteObject(bmp as _);
            DeleteDC(mem);
            ReleaseDC(std::ptr::null_mut(), screen);
            if !ok || got == 0 {
                return None;
            }
            for c in px.chunks_exact_mut(4) {
                c.swap(0, 2);
                c[3] = 255;
            }
            Some((px, w as u32, h as u32))
        }
    }

    /// Visible top-level windows (top of the z-order first) with their on-screen frame, physical px.
    pub fn window_rects() -> Vec<(i32, i32, i32, i32)> {
        unsafe extern "system" fn cb(h: HWND, data: LPARAM) -> BOOL {
            unsafe {
                let v = &mut *(data as *mut Vec<(i32, i32, i32, i32)>);
                if IsWindowVisible(h) == 0 || IsIconic(h) != 0 {
                    return 1;
                }
                let mut cloaked: u32 = 0;
                DwmGetWindowAttribute(h, DWMWA_CLOAKED as u32, &mut cloaked as *mut _ as *mut _, 4);
                if cloaked != 0 {
                    return 1;
                }
                let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
                if ex & WS_EX_TOOLWINDOW != 0 && ex & WS_EX_APPWINDOW == 0 {
                    return 1;
                }
                let mut pid = 0;
                GetWindowThreadProcessId(h, &mut pid);
                if pid == own_pid() {
                    return 1;
                }
                let mut r: RECT = std::mem::zeroed();
                if DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS as u32, &mut r as *mut _ as *mut _, std::mem::size_of::<RECT>() as u32) != 0 {
                    GetWindowRect(h, &mut r);
                }
                let (w, hh) = (r.right - r.left, r.bottom - r.top);
                if w >= 40 && hh >= 30 {
                    v.push((r.left, r.top, w, hh));
                }
                1
            }
        }
        let mut v: Vec<(i32, i32, i32, i32)> = Vec::new();
        unsafe {
            EnumWindows(Some(cb), &mut v as *mut _ as LPARAM);
        }
        v
    }

    pub fn timestamp() -> String {
        unsafe {
            let mut t: SYSTEMTIME = std::mem::zeroed();
            GetLocalTime(&mut t);
            format!(
                "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
                t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
            )
        }
    }

    pub fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
        let mut p = dir.join(format!("{stem}.{ext}"));
        let mut i = 2;
        while p.exists() {
            p = dir.join(format!("{stem} ({i}).{ext}"));
            i += 1;
        }
        p
    }

    // ---------------------------------------------------------------- exe icons

    /// The icon embedded in an .exe, as RGBA at roughly `size` px.
    pub fn exe_icon(path: &str, size: i32) -> Option<(Vec<u8>, u32, u32)> {
        unsafe {
            let mut hicon: HICON = std::ptr::null_mut();
            let w = wide(path);
            let n = PrivateExtractIconsW(w.as_ptr(), 0, size, size, &mut hicon, std::ptr::null_mut(), 1, 0);
            if n == 0 || n == u32::MAX || hicon.is_null() {
                return None;
            }
            let mut info: ICONINFO = std::mem::zeroed();
            if GetIconInfo(hicon, &mut info) == 0 || info.hbmColor.is_null() {
                DestroyIcon(hicon);
                return None;
            }
            let mut bm: BITMAP = std::mem::zeroed();
            GetObjectW(info.hbmColor as _, std::mem::size_of::<BITMAP>() as i32, &mut bm as *mut _ as *mut _);
            let (bw, bh) = (bm.bmWidth.max(1), bm.bmHeight.max(1));
            let mut bi: BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = bw;
            bi.bmiHeader.biHeight = -bh; // top-down
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            bi.bmiHeader.biCompression = 0; // BI_RGB
            let mut px = vec![0u8; (bw * bh * 4) as usize];
            let dc = GetDC(std::ptr::null_mut());
            let got = GetDIBits(dc, info.hbmColor, 0, bh as u32, px.as_mut_ptr() as *mut _, &mut bi, DIB_RGB_COLORS);
            ReleaseDC(std::ptr::null_mut(), dc);
            DeleteObject(info.hbmColor as _);
            if !info.hbmMask.is_null() {
                DeleteObject(info.hbmMask as _);
            }
            DestroyIcon(hicon);
            if got == 0 {
                return None;
            }
            let any_alpha = px.chunks_exact(4).any(|c| c[3] != 0);
            for c in px.chunks_exact_mut(4) {
                c.swap(0, 2); // BGRA -> RGBA
                if !any_alpha {
                    c[3] = 255;
                }
            }
            Some((px, bw as u32, bh as u32))
        }
    }

    // ---------------------------------------------------------------- keys

    pub fn vk_name(vk: u32) -> String {
        match vk {
            0x70..=0x87 => format!("F{}", vk - 0x6F),
            0x30..=0x39 | 0x41..=0x5A => char::from_u32(vk).unwrap().to_string(),
            0x60..=0x69 => format!("Num {}", vk - 0x60),
            0x2C => "PrtSc".into(),
            0x13 => "Pause".into(),
            0x91 => "ScrLk".into(),
            0x2D => "Ins".into(),
            0x2E => "Del".into(),
            0x24 => "Home".into(),
            0x23 => "End".into(),
            0x21 => "PgUp".into(),
            0x22 => "PgDn".into(),
            0x25 => "←".into(),
            0x26 => "↑".into(),
            0x27 => "→".into(),
            0x28 => "↓".into(),
            0x20 => "Space".into(),
            0x09 => "Tab".into(),
            0x08 => "Backspace".into(),
            0x0D => "Enter".into(),
            0x6A => "Num *".into(),
            0x6B => "Num +".into(),
            0x6D => "Num -".into(),
            0x6E => "Num .".into(),
            0x6F => "Num /".into(),
            0x05 => "Mouse 4".into(),
            0x06 => "Mouse 5".into(),
            _ => unsafe {
                let sc = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC);
                let mut buf = [0u16; 32];
                let n = GetKeyNameTextW((sc << 16) as i32, buf.as_mut_ptr(), 32);
                if n > 0 {
                    String::from_utf16_lossy(&buf[..n as usize])
                } else {
                    format!("Key {vk:#04x}")
                }
            },
        }
    }

    fn down(vk: u32) -> bool {
        unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
    }

    /// Poll the keyboard for a newly pressed non-modifier key. Used while rebinding.
    pub struct KeyCapture {
        was_down: [bool; 256],
    }

    impl KeyCapture {
        pub fn new() -> Self {
            let mut s = Self { was_down: [false; 256] };
            for vk in 0..256u32 {
                s.was_down[vk as usize] = down(vk);
            }
            s
        }
        /// Returns Some(None) for Escape (cancel), Some(Some(hotkey)) for a new key.
        pub fn poll(&mut self) -> Option<Option<crate::settings::Hotkey>> {
            const SKIP: [u32; 14] = [0x01, 0x02, 0x04, 0x10, 0x11, 0x12, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C];
            let mut hit = None;
            for vk in 0x08..0xFFu32 {
                let d = down(vk);
                if d && !self.was_down[vk as usize] && !SKIP.contains(&vk) && hit.is_none() {
                    hit = Some(vk);
                }
                self.was_down[vk as usize] = d;
            }
            let vk = hit?;
            if vk == 0x1B {
                return Some(None);
            }
            Some(Some(crate::settings::Hotkey { vk, ctrl: down(0x11), shift: down(0x10), alt: down(0x12) }))
        }
    }

    // ---------------------------------------------------------------- shell

    pub fn open_path(p: &Path) {
        unsafe {
            let op = wide("open");
            let f = wide(p.as_os_str());
            ShellExecuteW(std::ptr::null_mut(), op.as_ptr(), f.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
        }
    }

    pub fn reveal(p: &Path) {
        let _ = Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", p.display())).spawn();
    }

    /// Move a file to the Recycle Bin (undoable).
    pub fn recycle(p: &Path) -> bool {
        unsafe {
            let mut from: Vec<u16> = p.as_os_str().encode_wide().collect();
            from.push(0);
            from.push(0);
            let mut op: SHFILEOPSTRUCTW = std::mem::zeroed();
            op.wFunc = FO_DELETE;
            op.pFrom = from.as_ptr();
            op.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16;
            SHFileOperationW(&mut op) == 0
        }
    }

    // ---------------------------------------------------------------- startup

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    pub fn set_start_with_windows(on: bool) {
        use winreg::RegKey;
        use winreg::enums::*;
        let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_KEY, KEY_WRITE) else {
            return;
        };
        if on {
            if let Ok(exe) = std::env::current_exe() {
                let _ = key.set_value("Ferrocap", &format!("\"{}\" --tray", exe.display()));
            }
        } else {
            let _ = key.delete_value("Ferrocap");
        }
    }

    // ---------------------------------------------------------------- single instance

    const SINGLE_MUTEX: &str = "Local\\FerrocapSingleInstance";
    const SHOW_EVENT: &str = "Local\\FerrocapShowWindow";
    static INSTANCE_MUTEX: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static SHOW_EVENT_HANDLE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// Returns false if another instance is already running (and asks it to show itself).
    /// When `wait_for_old` is true (auto-update restart), waits for the exiting instance to finish
    /// shutting down instead of signaling the dying process and immediately exiting.
    pub fn claim_single_instance(wait_for_old: bool) -> bool {
        let name = wide(SINGLE_MUTEX);
        let ev_name = wide(SHOW_EVENT);
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_millis(if wait_for_old { 12_000 } else { 1_500 });
        unsafe {
            loop {
                let m = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
                if m.is_null() {
                    return true;
                }
                if GetLastError() != ERROR_ALREADY_EXISTS {
                    // Create the show-window event immediately so a second launch can never hit
                    // ERROR_ALREADY_EXISTS while SHOW_EVENT doesn't exist yet.
                    let ev = CreateEventW(std::ptr::null(), 0, 0, ev_name.as_ptr());
                    INSTANCE_MUTEX.store(m as usize, std::sync::atomic::Ordering::SeqCst);
                    if !ev.is_null() {
                        SHOW_EVENT_HANDLE.store(ev as usize, std::sync::atomic::Ordering::SeqCst);
                    }
                    return true;
                }
                CloseHandle(m);
                if wait_for_old && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                    continue;
                }
                let ev = OpenEventW(EVENT_MODIFY_STATE, 0, ev_name.as_ptr());
                if !ev.is_null() {
                    // Grant foreground permission to the running instance before signaling it so Windows
                    // lets it pop right to the front.
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                    SetEvent(ev);
                    CloseHandle(ev);
                    if !wait_for_old && other_instance_stuck() && offer_to_end_stuck_instance() {
                        return claim_single_instance(true);
                    }
                    return false;
                }
                // Mutex exists but SHOW_EVENT isn't open (the other instance is either starting up or
                // shutting down). Retry briefly before giving up.
                if std::time::Instant::now() >= deadline {
                    if !wait_for_old && other_instance_stuck() && offer_to_end_stuck_instance() {
                        return claim_single_instance(true);
                    }
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(60));
            }
        }
    }

    /// Ferrocap.exe processes other than this one (the running instance and its key-hook helper).
    fn other_instance_pids() -> Vec<u32> {
        use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
        let me = own_pid();
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
            .unwrap_or_else(|| "ferrocap.exe".into());
        let mut v = Vec::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return v;
            }
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut e) != 0 {
                loop {
                    let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                    let name = String::from_utf16_lossy(&e.szExeFile[..n]).to_lowercase();
                    if e.th32ProcessID != me && (name == exe || name == "ferrocap.exe") {
                        v.push(e.th32ProcessID);
                    }
                    if Process32NextW(snap, &mut e) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
        v
    }

    /// (a visible, responding "Ferrocap" window exists, a "Ferrocap" window is hung) among `pids`
    fn instance_windows(pids: &[u32]) -> (bool, bool) {
        struct C<'a> {
            pids: &'a [u32],
            shown: bool,
            hung: bool,
        }
        unsafe extern "system" fn cb(h: HWND, data: LPARAM) -> BOOL {
            unsafe {
                let c = &mut *(data as *mut C);
                let mut pid = 0;
                GetWindowThreadProcessId(h, &mut pid);
                if c.pids.contains(&pid) {
                    let mut buf = [0u16; 32];
                    let n = GetWindowTextW(h, buf.as_mut_ptr(), 32);
                    if String::from_utf16_lossy(&buf[..n.max(0) as usize]) == "Ferrocap" {
                        if IsHungAppWindow(h) != 0 {
                            c.hung = true;
                        } else if IsWindowVisible(h) != 0 {
                            c.shown = true;
                        }
                    }
                }
                1
            }
        }
        let mut c = C { pids, shown: false, hung: false };
        unsafe {
            EnumWindows(Some(cb), &mut c as *mut C as LPARAM);
        }
        (c.shown, c.hung)
    }

    /// The running instance was asked to show itself: did it? A frozen or half-closed instance kept the
    /// single-instance lock, so every new launch quietly pinged it and exited, and Ferrocap "wouldn't open"
    /// until it was ended in Task Manager.
    fn other_instance_stuck() -> bool {
        let t0 = std::time::Instant::now();
        while t0.elapsed() < std::time::Duration::from_secs(5) {
            let pids = other_instance_pids();
            if pids.is_empty() {
                return false; // it just exited; the next launch will start normally
            }
            if instance_windows(&pids).0 {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        !other_instance_pids().is_empty()
    }

    /// Ask whether to end the stuck instance; ends it on Yes. True if it was ended.
    fn offer_to_end_stuck_instance() -> bool {
        let text = "Ferrocap is already running, but it isn't responding.\n\nClose it and start Ferrocap again?";
        let r = unsafe { MessageBoxW(std::ptr::null_mut(), wide(text).as_ptr(), wide("Ferrocap").as_ptr(), MB_YESNO | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST) };
        if r != IDYES {
            return false;
        }
        let mut ended = false;
        for pid in other_instance_pids() {
            unsafe {
                let h = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
                if !h.is_null() {
                    if TerminateProcess(h, 1) != 0 {
                        ended = true;
                        WaitForSingleObject(h, 3000);
                    }
                    CloseHandle(h);
                }
            }
        }
        ended
    }

    /// Release the single-instance lock & show event while shutting down so an incoming relaunch or
    /// auto-update starts immediately instead of signaling a dying process.
    pub fn release_single_instance() {
        unsafe {
            let ev = SHOW_EVENT_HANDLE.swap(0, std::sync::atomic::Ordering::SeqCst) as HANDLE;
            if !ev.is_null() {
                CloseHandle(ev);
            }
            let m = INSTANCE_MUTEX.swap(0, std::sync::atomic::Ordering::SeqCst) as HANDLE;
            if !m.is_null() {
                CloseHandle(m);
            }
        }
    }

    /// Calls `f` whenever a second instance is launched.
    pub fn on_second_instance(f: impl Fn() + Send + 'static) {
        std::thread::spawn(move || unsafe {
            let mut ev = SHOW_EVENT_HANDLE.load(std::sync::atomic::Ordering::SeqCst) as HANDLE;
            if ev.is_null() {
                ev = CreateEventW(std::ptr::null(), 0, 0, wide(SHOW_EVENT).as_ptr());
                if ev.is_null() {
                    return;
                }
                SHOW_EVENT_HANDLE.store(ev as usize, std::sync::atomic::Ordering::SeqCst);
            }
            loop {
                if SHOW_EVENT_HANDLE.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                    break;
                }
                if WaitForSingleObject(ev, INFINITE) == WAIT_OBJECT_0 {
                    if SHOW_EVENT_HANDLE.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                        break;
                    }
                    f();
                } else {
                    break;
                }
            }
        });
    }

    // ---------------------------------------------------------------- window chrome

    /// Win11 rounded corners + dark mode for our borderless window.
    /// Is one of Ferrocap's own windows the one in front?
    pub fn own_window_foreground() -> bool {
        unsafe {
            let h = GetForegroundWindow();
            if h.is_null() {
                return false;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(h, &mut pid);
            pid == own_pid() && IsWindowVisible(h) != 0
        }
    }

    /// Bounds (physical px) of the monitor showing the window in front: where the game is.
    pub fn foreground_monitor() -> Option<(i32, i32, i32, i32)> {
        unsafe {
            let h = GetForegroundWindow();
            if h.is_null() {
                return None;
            }
            let mon = MonitorFromWindow(h, MONITOR_DEFAULTTOPRIMARY);
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(mon, &mut mi) == 0 {
                return None;
            }
            let r = mi.rcMonitor;
            Some((r.left, r.top, r.right - r.left, r.bottom - r.top))
        }
    }

    /// Make one of our own windows (found by title) unable to take focus or appear in Alt+Tab:
    /// for overlays drawn on top of games.
    pub fn make_window_passive(title: &str) {
        struct Find<'a> {
            title: &'a str,
        }
        unsafe extern "system" fn cb(h: HWND, data: LPARAM) -> BOOL {
            unsafe {
                let f = &*(data as *const Find);
                let mut pid = 0;
                GetWindowThreadProcessId(h, &mut pid);
                if pid == own_pid() {
                    let mut buf = [0u16; 64];
                    let n = GetWindowTextW(h, buf.as_mut_ptr(), 64);
                    if String::from_utf16_lossy(&buf[..n.max(0) as usize]) == f.title {
                        let want = (WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW) as isize;
                        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
                        if ex & want != want {
                            SetWindowLongPtrW(h, GWL_EXSTYLE, ex | want);
                        }
                    }
                }
                1
            }
        }
        let f = Find { title };
        unsafe {
            EnumWindows(Some(cb), &f as *const Find as LPARAM);
        }
    }

    static MAIN_HWND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// Is Ferrocap's main window really shown (Win32 view, not egui's)? Cached HWND avoids enumerating
    /// every top-level window on Windows 60–144 times per second.
    pub fn main_window_visible() -> bool {
        let cached = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed) as HWND;
        if !cached.is_null() {
            unsafe {
                if IsWindow(cached) != 0 {
                    return IsWindowVisible(cached) != 0;
                }
            }
            MAIN_HWND.store(0, std::sync::atomic::Ordering::Relaxed);
        }
        crate::prof::time("mwv", main_window_visible_)
    }
    fn main_window_visible_() -> bool {
        unsafe extern "system" fn cb(h: HWND, out: LPARAM) -> BOOL {
            unsafe {
                let mut pid = 0;
                GetWindowThreadProcessId(h, &mut pid);
                if pid == own_pid() {
                    let mut buf = [0u16; 32];
                    let n = GetWindowTextW(h, buf.as_mut_ptr(), 32);
                    if String::from_utf16_lossy(&buf[..n.max(0) as usize]) == "Ferrocap" {
                        MAIN_HWND.store(h as usize, std::sync::atomic::Ordering::Relaxed);
                        *(out as *mut bool) = IsWindowVisible(h) != 0;
                        return 0;
                    }
                }
                1
            }
        }
        let mut vis = false;
        unsafe {
            EnumWindows(Some(cb), &mut vis as *mut bool as LPARAM);
        }
        vis
    }

    /// Post a harmless WM_NULL to wake the Win32 message loop immediately when hidden in the tray.
    pub fn wake_main_window() {
        let h = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed) as HWND;
        unsafe {
            if !h.is_null() && IsWindow(h) != 0 {
                let _ = PostMessageW(h, WM_NULL, 0, 0);
            } else {
                with_own_window("Ferrocap", &mut |hw| {
                    MAIN_HWND.store(hw as usize, std::sync::atomic::Ordering::Relaxed);
                    let _ = PostMessageW(hw, WM_NULL, 0, 0);
                });
            }
        }
    }

    /// True if the main window is minimized, cloaked, or sitting off-screen (e.g. parked at -32000 or
    /// left on a disconnected monitor).
    pub fn main_window_offscreen() -> bool {
        let mut off = false;
        let mons = monitors();
        with_own_window("Ferrocap", &mut |h| unsafe {
            if IsIconic(h) != 0 {
                off = true;
                return;
            }
            let mut cloaked: u32 = 0;
            DwmGetWindowAttribute(h, DWMWA_CLOAKED as u32, &mut cloaked as *mut _ as *mut _, 4);
            if cloaked != 0 {
                off = true;
                return;
            }
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(h, &mut r) == 0 {
                off = true;
                return;
            }
            let on_any = mons.iter().any(|m| {
                let ox = (r.right.min(m.x + m.w) - r.left.max(m.x)).max(0);
                let oy = (r.bottom.min(m.y + m.h) - r.top.max(m.y)).max(0);
                ox >= 200 && oy >= 120
            });
            if !on_any {
                off = true;
            }
        });
        off
    }

    /// Ensure Ferrocap's main window is uncloaked, restored, has its taskbar button, and is brought to front.
    pub fn ensure_main_window_foreground() {
        with_own_window("Ferrocap", &mut |h| unsafe {
            cloak(h, false);
            if IsIconic(h) != 0 {
                ShowWindow(h, SW_RESTORE);
            } else if IsWindowVisible(h) == 0 {
                ShowWindow(h, SW_SHOW);
            }
        });
        taskbar_button("Ferrocap", true);
        force_foreground("Ferrocap");
    }

    /// Turn off Windows' open/close animation for our window titled `title` (its close animation used a
    /// blank white snapshot of the window).
    pub fn no_window_animations(title: &str) {
        struct C<'a> {
            title: &'a str,
        }
        unsafe extern "system" fn cb(h: HWND, data: LPARAM) -> BOOL {
            unsafe {
                let c = &*(data as *const C);
                let mut pid = 0;
                GetWindowThreadProcessId(h, &mut pid);
                if pid == own_pid() {
                    let mut buf = [0u16; 64];
                    let n = GetWindowTextW(h, buf.as_mut_ptr(), 64);
                    if String::from_utf16_lossy(&buf[..n.max(0) as usize]) == c.title {
                        let on: u32 = 1;
                        DwmSetWindowAttribute(h, DWMWA_TRANSITIONS_FORCEDISABLED as u32, &on as *const _ as *const _, 4);
                    }
                }
                1
            }
        }
        let c = C { title };
        unsafe {
            EnumWindows(Some(cb), &c as *const C as LPARAM);
        }
    }

    /// Opt out of Windows 11's "efficiency mode" for background apps. After Ferrocap sat in the tray for a
    /// while, Windows stretched its timers so a 6 ms frame wait became ~100 ms: the snip then ran at 10 fps
    /// for its whole life. Also ask for 1 ms timers so frame pacing is exact. (Ferrocap sleeps between
    /// frames, so this doesn't cost power while idle.)
    pub fn no_power_throttling() {
        unsafe {
            let state = PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
                StateMask: 0,
            };
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                &state as *const _ as *const _,
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
            windows_sys::Win32::Media::timeBeginPeriod(1);
            // Normal priority: the capture and encoding run inside Ferrocap now, and above-normal let them
            // cut in front of the game's own threads. Only the window's thread (this one) and the snip
            // overlay's get a little more, so a game pegging the CPU doesn't make them wait.
            SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }
        gpu_priority_self();
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn D3DKMTSetProcessSchedulingPriorityClass(process: HANDLE, priority: i32) -> i32;
    }

    /// Ferrocap's own drawing gets GPU time ahead of a game that keeps the graphics card at 100%: the snip
    /// screen otherwise dropped to ~30 fps while a game ran. (Ferrocap draws little, so the game doesn't
    /// notice.) Called again once the window's graphics are set up.
    pub fn gpu_priority_self() {
        unsafe {
            // BELOW_NORMAL: the game's frames always go first on the GPU. Ferrocap's GPU work (scaling the
            // captured frame, about 0.6% of the GPU) fits in the gaps between them. At HIGH it went ahead of
            // the game's frames and cost fps (the same happened with ffmpeg); at NORMAL it still competed.
            D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), 1);
        }
    }

    /// Bring our window titled `title` to the front and give it the keyboard, even while a game is in
    /// front (Windows normally refuses: it then kept treating Ferrocap as a background app and the snip
    /// ran slowly). Briefly joins the foreground window's input queue, which is how Windows allows it.
    pub fn force_foreground(title: &str) {
        with_own_window(title, &mut |h| unsafe {
            let fg = GetForegroundWindow();
            if fg == h {
                return;
            }
            let fg_tid = GetWindowThreadProcessId(fg, std::ptr::null_mut());
            let me = GetCurrentThreadId();
            let attached = fg_tid != 0 && fg_tid != me && AttachThreadInput(me, fg_tid, 1) != 0;
            BringWindowToTop(h);
            SetForegroundWindow(h);
            SetFocus(h);
            if attached {
                AttachThreadInput(me, fg_tid, 0);
            }
        });
    }

    /// Is this key held down right now (any window has focus)?
    pub fn key_down(vk: u16) -> bool {
        unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
    }

    /// Run `f` on each of our windows titled exactly `title`.
    fn with_own_window(title: &str, f: &mut dyn FnMut(HWND)) {
        struct C<'a> {
            title: &'a str,
            f: &'a mut dyn FnMut(HWND),
        }
        unsafe extern "system" fn cb(h: HWND, data: LPARAM) -> BOOL {
            unsafe {
                let c = &mut *(data as *mut C);
                let mut pid = 0;
                GetWindowThreadProcessId(h, &mut pid);
                if pid == own_pid() {
                    let mut buf = [0u16; 64];
                    let n = GetWindowTextW(h, buf.as_mut_ptr(), 64);
                    if String::from_utf16_lossy(&buf[..n.max(0) as usize]) == c.title {
                        (c.f)(h);
                    }
                }
                1
            }
        }
        let mut c = C { title, f };
        unsafe {
            EnumWindows(Some(cb), &mut c as *mut C as LPARAM);
        }
    }

    /// Remove (or put back) the taskbar button of our window titled `title`, without touching how it's
    /// shown. Windows adds the button again by itself the next time the window is shown.
    pub fn taskbar_button(title: &str, on: bool) {
        use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
        use windows::Win32::UI::Shell::{ITaskbarList, TaskbarList};
        with_own_window(title, &mut |h| unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            if let Ok(tb) = CoCreateInstance::<_, ITaskbarList>(&TaskbarList, None, CLSCTX_INPROC_SERVER) {
                if tb.HrInit().is_ok() {
                    let hw = windows::Win32::Foundation::HWND(h as _);
                    let _ = if on { tb.AddTab(hw) } else { tb.DeleteTab(hw) };
                }
            }
        });
    }

    fn cloak(h: HWND, on: bool) {
        let v: u32 = on as u32;
        unsafe {
            DwmSetWindowAttribute(h, DWMWA_CLOAK as u32, &v as *const _ as *const _, 4);
        }
    }

    /// Cloak / uncloak our window titled `title`. A cloaked window is drawn normally but kept invisible:
    /// it can be shown, draw its first frames, and then appear with real content instead of a blank flash.
    pub fn cloak_own_window(title: &str, on: bool) {
        with_own_window(title, &mut |h| cloak(h, on));
    }

    /// Is our window titled `title` visible and not cloaked (really on screen)?
    pub fn own_window_shown(title: &str) -> bool {
        let mut shown = false;
        with_own_window(title, &mut |h| unsafe {
            let mut v: u32 = 0;
            DwmGetWindowAttribute(h, DWMWA_CLOAKED as u32, &mut v as *mut _ as *mut _, 4);
            shown |= IsWindowVisible(h) != 0 && v == 0;
        });
        shown
    }

    /// Is our window titled `title` cloaked?
    fn own_window_cloaked(title: &str) -> bool {
        let mut cloaked = false;
        with_own_window(title, &mut |h| unsafe {
            let mut v: u32 = 0;
            DwmGetWindowAttribute(h, DWMWA_CLOAKED as u32, &mut v as *mut _ as *mut _, 4);
            cloaked |= v != 0;
        });
        cloaked
    }

    /// Per window title: (generation, cloak in place). A new window bumps the generation, so a late
    /// helper thread from an earlier window with the same title leaves the new one alone.
    static CLOAK_STATE: std::sync::Mutex<Vec<(String, u64, bool)>> = std::sync::Mutex::new(Vec::new());

    fn cloak_gen(title: &str) -> u64 {
        CLOAK_STATE.lock().unwrap().iter().find(|e| e.0 == title).map(|e| e.1).unwrap_or(0)
    }

    /// Has the helper thread cloaked the newest window titled `title` yet?
    pub fn cloak_ready(title: &str) -> bool {
        CLOAK_STATE.lock().unwrap().iter().find(|e| e.0 == title).is_none_or(|e| e.2)
    }

    /// Cloak a just-created window of ours from a helper thread (the Windows call blocks ~100 ms), and
    /// turn off its open/close animation (~200 ms). `cloak_ready` turns true once the cloak is in place.
    pub fn cloak_own_window_async(title: String, ctx: eframe::egui::Context) {
        let generation = {
            let mut st = CLOAK_STATE.lock().unwrap();
            match st.iter_mut().find(|e| e.0 == title) {
                Some(e) => {
                    e.1 += 1;
                    e.2 = false;
                    e.1
                }
                None => {
                    st.push((title.clone(), 1, false));
                    1
                }
            }
        };
        std::thread::spawn(move || {
            cloak_own_window(&title, true);
            with_own_window(&title, &mut |h| unsafe { darken_hwnd(h) });
            if let Some(e) = CLOAK_STATE.lock().unwrap().iter_mut().find(|e| e.0 == title && e.1 == generation) {
                e.2 = true;
            }
            crate::snip::snip_event("cloaked");
            ctx.request_repaint();
            no_window_animations(&title);
        });
    }

    /// Uncloak our window titled `title` from a helper thread (the DWM call blocks for a frame or more),
    /// checking again shortly after so it can never stay invisible.
    pub fn uncloak_own_window_async(title: String) {
        let generation = cloak_gen(&title);
        std::thread::spawn(move || {
            cloak_own_window(&title, false);
            crate::snip::snip_event("uncloaked");

            for _ in 0..3 {
                std::thread::sleep(std::time::Duration::from_millis(150));
                if cloak_gen(&title) != generation {
                    return; // a newer window has this title now
                }
                if own_window_cloaked(&title) {
                    cloak_own_window(&title, false);
                }
            }
        });
    }

    /// Hide our window titled `title` right now (Win32), without waiting for the next frame.
    pub fn hide_own_window(title: &str) {
        struct C<'a> {
            title: &'a str,
        }
        unsafe extern "system" fn cb(h: HWND, data: LPARAM) -> BOOL {
            unsafe {
                let c = &*(data as *const C);
                let mut pid = 0;
                GetWindowThreadProcessId(h, &mut pid);
                if pid == own_pid() {
                    let mut buf = [0u16; 64];
                    let n = GetWindowTextW(h, buf.as_mut_ptr(), 64);
                    if String::from_utf16_lossy(&buf[..n.max(0) as usize]) == c.title && IsWindowVisible(h) != 0 {
                        ShowWindow(h, SW_HIDE);
                    }
                }
                1
            }
        }
        let c = C { title };
        unsafe {
            EnumWindows(Some(cb), &c as *const C as LPARAM);
        }
    }

    fn dark_brush() -> HBRUSH {
        static DARK_BRUSH: OnceLock<isize> = OnceLock::new();
        *DARK_BRUSH.get_or_init(|| unsafe { CreateSolidBrush(0x000d_0c0c) as isize }) as HBRUSH
    }

    static ORIG_PROCS: OnceLock<std::sync::Mutex<std::collections::HashMap<isize, isize>>> = OnceLock::new();

    unsafe extern "system" fn dark_wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe {
            if msg == WM_ERASEBKGND {
                let hdc = w as HDC;
                if !hdc.is_null() {
                    let mut rc: RECT = std::mem::zeroed();
                    if GetClientRect(h, &mut rc) != 0 {
                        let bg = crate::theme::pal().bg;
                        let colorref = (bg.r() as u32) | ((bg.g() as u32) << 8) | ((bg.b() as u32) << 16);
                        let br = CreateSolidBrush(colorref);
                        FillRect(hdc, &rc, if !br.is_null() { br } else { dark_brush() });
                        if !br.is_null() {
                            DeleteObject(br as _);
                        }
                    }
                }
                return 1;
            }
            if msg == WM_ACTIVATE || msg == WM_ACTIVATEAPP || msg == WM_SETFOCUS || msg == WM_SHOWWINDOW {
                if crate::app::core_ready() {
                    crate::app::core().repaint();
                }
            }
            let prev = ORIG_PROCS
                .get()
                .and_then(|m| m.lock().ok())
                .and_then(|m| m.get(&(h as isize)).copied())
                .unwrap_or(0);
            if msg == WM_NCDESTROY {
                if let Some(m) = ORIG_PROCS.get() {
                    if let Ok(mut g) = m.lock() {
                        g.remove(&(h as isize));
                    }
                }
            }
            if prev != 0 {
                let f: WNDPROC = std::mem::transmute(prev);
                CallWindowProcW(f, h, msg, w, l)
            } else {
                DefWindowProcW(h, msg, w, l)
            }
        }
    }

    /// Replace the Win32 WNDCLASS background brush, subclass WM_ERASEBKGND, pre-fill the GDI
    /// redirection surface dark, and disable DWM open/close transitions so Windows never flashes white
    /// on open, Alt+Tab, minimize/restore, or snip.
    unsafe fn darken_hwnd(h: HWND) {
        unsafe {
            let bg = crate::theme::pal().bg;
            let colorref = (bg.r() as u32) | ((bg.g() as u32) << 8) | ((bg.b() as u32) << 16);
            SetClassLongPtrW(h, GCLP_HBRBACKGROUND, dark_brush() as isize);
            // Subclass WM_ERASEBKGND once per HWND (record original WndProc BEFORE installing hook so
            // dark_wndproc can never observe a missing entry or deadlock on ORIG_PROCS).
            let map = ORIG_PROCS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
            let key = h as isize;
            let need_hook = {
                if let Ok(mut g) = map.lock() {
                    if !g.contains_key(&key) {
                        let cur = GetWindowLongPtrW(h, GWLP_WNDPROC);
                        if cur != 0 && cur != (dark_wndproc as *const () as isize) {
                            g.insert(key, cur);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if need_hook {
                SetWindowLongPtrW(h, GWLP_WNDPROC, dark_wndproc as *const () as isize);
            }
            // Paint the underlying GDI redirection surface dark immediately so even if DWM briefly falls
            // back to GDI during Alt+Tab from a fullscreen game, it shows dark background instead of white.
            let dc = GetDC(h);
            if !dc.is_null() {
                let mut rc: RECT = std::mem::zeroed();
                if GetClientRect(h, &mut rc) != 0 && rc.right > rc.left && rc.bottom > rc.top {
                    let br = CreateSolidBrush(colorref);
                    FillRect(dc, &rc, if !br.is_null() { br } else { dark_brush() });
                    if !br.is_null() {
                        DeleteObject(br as _);
                    }
                }
                ReleaseDC(h, dc);
            }
            let dark: u32 = 1;
            DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, &dark as *const _ as *const _, 4);
            let no_anim: u32 = 1;
            DwmSetWindowAttribute(h, DWMWA_TRANSITIONS_FORCEDISABLED as u32, &no_anim as *const _ as *const _, 4);
            DwmSetWindowAttribute(h, DWMWA_CAPTION_COLOR as u32, &colorref as *const _ as *const _, 4);
        }
    }

    pub fn style_own_window() {
        unsafe extern "system" fn cb(h: HWND, _: LPARAM) -> BOOL {
            unsafe {
                let mut pid = 0;
                GetWindowThreadProcessId(h, &mut pid);
                if pid == own_pid() {
                    let mut buf = [0u16; 32];
                    let n = GetWindowTextW(h, buf.as_mut_ptr(), 32);
                    if String::from_utf16_lossy(&buf[..n.max(0) as usize]) == "Ferrocap" {
                        MAIN_HWND.store(h as usize, std::sync::atomic::Ordering::Relaxed);
                        darken_hwnd(h);
                        let round: u32 = 2; // DWMWCP_ROUND
                        DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE as u32, &round as *const _ as *const _, 4);
                        let border: u32 = 0x0014_1a20; // COLORREF 0x00BBGGRR -> #201a14
                        DwmSetWindowAttribute(h, DWMWA_BORDER_COLOR as u32, &border as *const _ as *const _, 4);
                    }
                }
                1
            }
        }
        unsafe {
            EnumWindows(Some(cb), 0);
        }
    }

    // ---------------------------------------------------------------- sounds

    fn tone_wav(parts: &[(f32, f32, f32)]) -> Vec<u8> {
        // (freq Hz, duration s, gain)
        let rate = 44_100u32;
        let mut samples: Vec<i16> = Vec::new();
        for &(f, d, g) in parts {
            let n = (d * rate as f32) as usize;
            for i in 0..n {
                let t = i as f32 / rate as f32;
                let env = (1.0 - i as f32 / n as f32).powf(2.2) * (i as f32 / 60.0).min(1.0);
                let s = if f > 0.0 {
                    (t * f * std::f32::consts::TAU).sin() + 0.25 * (t * f * 2.0 * std::f32::consts::TAU).sin()
                } else {
                    // noise burst (shutter)
                    let x = ((i as u32).wrapping_mul(2_654_435_761) >> 16) as f32 / 32768.0 - 1.0;
                    x
                };
                samples.push((s * env * g * 9000.0) as i16);
            }
        }
        let data_len = (samples.len() * 2) as u32;
        let mut w = Vec::with_capacity(44 + data_len as usize);
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + data_len).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes());
        w.extend_from_slice(&rate.to_le_bytes());
        w.extend_from_slice(&(rate * 2).to_le_bytes());
        w.extend_from_slice(&2u16.to_le_bytes());
        w.extend_from_slice(&16u16.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            w.extend_from_slice(&s.to_le_bytes());
        }
        w
    }

    pub enum Sound {
        Clip,
        Shot,
        Error,
    }

    pub fn play(sound: Sound) {
        static CLIP: OnceLock<Vec<u8>> = OnceLock::new();
        static SHOT: OnceLock<Vec<u8>> = OnceLock::new();
        static ERR: OnceLock<Vec<u8>> = OnceLock::new();
        let data = match sound {
            Sound::Clip => CLIP.get_or_init(|| tone_wav(&[(880.0, 0.07, 0.8), (1318.5, 0.16, 0.9)])),
            Sound::Shot => SHOT.get_or_init(|| include_bytes!("../assets/shutter.wav").to_vec()),
            Sound::Error => ERR.get_or_init(|| tone_wav(&[(330.0, 0.12, 0.8), (247.0, 0.2, 0.8)])),
        };
        unsafe {
            use windows_sys::Win32::Media::Audio::*;
            PlaySoundW(data.as_ptr() as *const u16, std::ptr::null_mut(), SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
        }
    }

    /// Interface sounds: a page switch and a button click. Kept very quiet (around -26 dBFS peak) and short.
    #[derive(Clone, Copy)]
    pub enum UiSound {
        Tab,
        Click,
    }

    /// 16-bit mono samples at 48 kHz: a soft tick (fast attack, short exponential decay) built from a few
    /// partials, so it sounds rounded rather than like a raw beep.
    fn ui_tick(partials: &[(f32, f32)], decay_ms: f32, len_ms: f32, peak: f32) -> Vec<i16> {
        let rate = 48_000.0;
        let n = (len_ms / 1000.0 * rate) as usize;
        let attack = (0.0012 * rate) as usize; // 1.2 ms: no pop at the start
        let raw: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f32 / rate;
                let env = (i as f32 / attack as f32).min(1.0) * (-t * 1000.0 / decay_ms).exp();
                let s: f32 = partials.iter().map(|&(f, g)| g * (t * f * std::f32::consts::TAU).sin()).sum();
                // fade the last 3 ms to exactly zero
                let tail = ((n - i) as f32 / (0.003 * rate)).min(1.0);
                s * env * tail
            })
            .collect();
        let max = raw.iter().fold(0.0f32, |m, v| m.max(v.abs())).max(1e-6);
        raw.iter().map(|v| (v / max * peak * 32767.0) as i16).collect()
    }

    /// Play an interface sound without blocking. Uses its own audio output (not PlaySound), so it never
    /// cuts off the F8 chirp or the screenshot shutter. The device stays open while sounds keep coming and
    /// closes after a couple of idle seconds (so it follows a change of the default output device).
    pub fn play_ui(sound: UiSound) {
        use std::sync::mpsc;
        static TX: OnceLock<std::sync::Mutex<mpsc::Sender<UiSound>>> = OnceLock::new();
        let tx = TX.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<UiSound>();
            std::thread::Builder::new().name("ui-sounds".into()).spawn(move || ui_sound_loop(rx)).ok();
            std::sync::Mutex::new(tx)
        });
        if let Ok(tx) = tx.lock() {
            let _ = tx.send(sound);
        }
    }

    // page switch: a rounded "tk" (a touch lower); click: one shorter, brighter, quieter tick
    fn ui_tab_samples() -> Vec<i16> {
        ui_tick(&[(1568.0, 1.0), (2349.0, 0.45), (3136.0, 0.12)], 9.0, 46.0, 0.05)
    }
    fn ui_click_samples() -> Vec<i16> {
        ui_tick(&[(2637.0, 1.0), (3951.0, 0.3)], 5.0, 26.0, 0.035)
    }

    pub fn ui_sound_test(dir: &Path) {
        let _ = std::fs::create_dir_all(dir);
        for (name, s) in [("ui-tab.wav", ui_tab_samples()), ("ui-click.wav", ui_click_samples())] {
            let mut w = Vec::new();
            let len = (s.len() * 2) as u32;
            w.extend_from_slice(b"RIFF");
            w.extend_from_slice(&(36 + len).to_le_bytes());
            w.extend_from_slice(b"WAVEfmt ");
            for v in [16u32.to_le_bytes(), [1, 0, 1, 0], 48_000u32.to_le_bytes(), 96_000u32.to_le_bytes(), [2, 0, 16, 0]] {
                w.extend_from_slice(&v);
            }
            w.extend_from_slice(b"data");
            w.extend_from_slice(&len.to_le_bytes());
            for x in s {
                w.extend_from_slice(&x.to_le_bytes());
            }
            let _ = std::fs::write(dir.join(name), w);
        }
        for s in [UiSound::Tab, UiSound::Click, UiSound::Click, UiSound::Tab] {
            play_ui(s);
            std::thread::sleep(std::time::Duration::from_millis(350));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }

    fn ui_sound_loop(rx: std::sync::mpsc::Receiver<UiSound>) {
        use windows_sys::Win32::Media::Audio::*;
        let tab: &'static [i16] = Box::leak(ui_tab_samples().into_boxed_slice());
        let click: &'static [i16] = Box::leak(ui_click_samples().into_boxed_slice());
        let fmt = WAVEFORMATEX { wFormatTag: 1, nChannels: 1, nSamplesPerSec: 48_000, nAvgBytesPerSec: 96_000, nBlockAlign: 2, wBitsPerSample: 16, cbSize: 0 };
        let mut dev: HWAVEOUT = std::ptr::null_mut();
        // headers still owned by the device (freed once it reports them done)
        let mut live: Vec<Box<WAVEHDR>> = Vec::new();
        loop {
            let msg = if dev.is_null() {
                match rx.recv() {
                    Ok(s) => Some(s),
                    Err(_) => return, // Ferrocap is exiting
                }
            } else {
                match rx.recv_timeout(std::time::Duration::from_secs(2)) {
                    Ok(s) => Some(s),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                }
            };
            unsafe {
                // finished buffers
                live.retain_mut(|h| {
                    if h.dwFlags & WHDR_DONE != 0 {
                        waveOutUnprepareHeader(dev, &mut **h, std::mem::size_of::<WAVEHDR>() as u32);
                        false
                    } else {
                        true
                    }
                });
                let Some(s) = msg else {
                    if live.is_empty() && !dev.is_null() {
                        // idle for a while: let the device go
                        waveOutClose(dev);
                        dev = std::ptr::null_mut();
                    }
                    continue;
                };
                if dev.is_null() && waveOutOpen(&mut dev, WAVE_MAPPER, &fmt, 0, 0, CALLBACK_NULL) != 0 /* MMSYSERR_NOERROR */ {
                    dev = std::ptr::null_mut();
                    continue;
                }
                // a burst of clicks: don't stack up more than a few
                if live.len() >= 4 {
                    continue;
                }
                let data = match s {
                    UiSound::Tab => tab,
                    UiSound::Click => click,
                };
                let mut h: Box<WAVEHDR> = Box::new(std::mem::zeroed());
                h.lpData = data.as_ptr() as *mut u8;
                h.dwBufferLength = (data.len() * 2) as u32;
                if waveOutPrepareHeader(dev, &mut *h, std::mem::size_of::<WAVEHDR>() as u32) == 0 /* MMSYSERR_NOERROR */ {
                    if waveOutWrite(dev, &mut *h, std::mem::size_of::<WAVEHDR>() as u32) == 0 /* MMSYSERR_NOERROR */ {
                        live.push(h);
                    } else {
                        waveOutUnprepareHeader(dev, &mut *h, std::mem::size_of::<WAVEHDR>() as u32);
                    }
                }
            }
        }
    }

    pub fn human_bytes(b: u64) -> String {
        let b = b as f64;
        if b >= 1e9 {
            format!("{:.1} GB", b / 1e9)
        } else if b >= 1e6 {
            format!("{:.0} MB", b / 1e6)
        } else {
            format!("{:.0} KB", b / 1e3)
        }
    }
}

// ================================================================================================
// procs
// ================================================================================================

mod procs {
    //! Finds running games and apps (Roblox, Minecraft, Discord…). Polled every 2 s on its own thread;
    //! cheap: one ToolHelp snapshot + one EnumWindows pass.

    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Graphics::Dwm::*;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    use windows_sys::core::BOOL;

    #[derive(Clone, Debug, PartialEq)]
    pub struct Win {
        pub hwnd: usize,
        pub pid: u32,
        pub exe: String, // lowercase
        pub title: String,
        pub w: i32,
        pub h: i32,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct Game {
        pub name: String,
        pub win: Win,
        /// root pid of the game's process tree (for per-app audio)
        pub root_pid: u32,
        /// full path of the game's exe (for its icon)
        pub exe_path: Option<String>,
    }

    #[derive(Default, Clone)]
    pub struct Detected {
        pub game: Option<Game>,
        /// Visible app windows, one per exe, for the "record this app on its own track" picker.
        pub apps: Vec<Win>,
        /// exe -> root pids
        pub procs: HashMap<String, Vec<u32>>,
    }

    /// (exe, friendly name). Lowercase exe names.
    pub const KNOWN_GAMES: &[(&str, &str)] = &[
        ("robloxplayerbeta.exe", "Roblox"),
        ("windows10universal.exe", "Roblox"),
        ("minecraft.windows.exe", "Minecraft"),
        ("javaw.exe", "Minecraft"),
        ("valorant-win64-shipping.exe", "VALORANT"),
        ("cs2.exe", "Counter-Strike 2"),
        ("csgo.exe", "CS:GO"),
        ("fortniteclient-win64-shipping.exe", "Fortnite"),
        ("r5apex.exe", "Apex Legends"),
        ("r5apex_dx12.exe", "Apex Legends"),
        ("gta5.exe", "GTA V"),
        ("gta5_enhanced.exe", "GTA V"),
        ("rocketleague.exe", "Rocket League"),
        ("overwatch.exe", "Overwatch 2"),
        ("league of legends.exe", "League of Legends"),
        ("dota2.exe", "Dota 2"),
        ("rainbowsix.exe", "Rainbow Six Siege"),
        ("rainbowsix_be.exe", "Rainbow Six Siege"),
        ("cod.exe", "Call of Duty"),
        ("marvel-win64-shipping.exe", "Marvel Rivals"),
        ("project8.exe", "Deadlock"),
        ("deadlock.exe", "Deadlock"),
        ("tslgame.exe", "PUBG"),
        ("destiny2.exe", "Destiny 2"),
        ("eldenring.exe", "Elden Ring"),
        ("osu!.exe", "osu!"),
        ("rustclient.exe", "Rust"),
        ("eft.exe", "Escape from Tarkov"),
        ("escapefromtarkov.exe", "Escape from Tarkov"),
        ("bf2042.exe", "Battlefield 2042"),
        ("bf6.exe", "Battlefield 6"),
        ("thefinals.exe", "THE FINALS"),
        ("discovery.exe", "THE FINALS"),
        ("gtx.exe", "Splitgate"),
        ("terraria.exe", "Terraria"),
        ("geometrydash.exe", "Geometry Dash"),
        ("cyberpunk2077.exe", "Cyberpunk 2077"),
        ("re4.exe", "Resident Evil 4"),
        ("palworld-win64-shipping.exe", "Palworld"),
        ("helldivers2.exe", "Helldivers 2"),
        ("warframe.x64.exe", "Warframe"),
        ("starrail.exe", "Honkai: Star Rail"),
        ("genshinimpact.exe", "Genshin Impact"),
        ("zenlesszonezero.exe", "Zenless Zone Zero"),
        ("brawlhalla.exe", "Brawlhalla"),
        ("left4dead2.exe", "Left 4 Dead 2"),
        ("hl2.exe", "Source game"),
        ("tf_win64.exe", "Team Fortress 2"),
        ("fallguys_client_game.exe", "Fall Guys"),
        ("among us.exe", "Among Us"),
        ("rdr2.exe", "Red Dead Redemption 2"),
        ("witcher3.exe", "The Witcher 3"),
        ("bg3.exe", "Baldur's Gate 3"),
        ("bg3_dx11.exe", "Baldur's Gate 3"),
        ("starfield.exe", "Starfield"),
        ("hogwartslegacy.exe", "Hogwarts Legacy"),
        ("sotgame.exe", "Sea of Thieves"),
        ("phasmophobia.exe", "Phasmophobia"),
        ("lethal company.exe", "Lethal Company"),
        ("stardew valley.exe", "Stardew Valley"),
        ("hollow_knight.exe", "Hollow Knight"),
        ("factorio.exe", "Factorio"),
        ("valheim.exe", "Valheim"),
        ("sonsoftheforest.exe", "Sons of the Forest"),
        ("pathofexile_x64.exe", "Path of Exile"),
        ("pathofexile_x64steam.exe", "Path of Exile"),
        ("pathofexile.exe", "Path of Exile"),
        ("wow.exe", "World of Warcraft"),
        ("ffxiv_dx11.exe", "Final Fantasy XIV"),
        ("lostark.exe", "Lost Ark"),
        ("rocketleague.exe", "Rocket League"),
        ("smite2.exe", "SMITE 2"),
        ("paladins.exe", "Paladins"),
        ("halo infinite.exe", "Halo Infinite"),
        ("haloinfinite.exe", "Halo Infinite"),
        ("forzahorizon5.exe", "Forza Horizon 5"),
        ("stumble guys.exe", "Stumble Guys"),
        ("javaw.exe", "Minecraft"),
        ("minecraft.exe", "Minecraft"),
        ("bedrock_server.exe", "Minecraft"),
        ("vrchat.exe", "VRChat"),
        ("beatsaber.exe", "Beat Saber"),
        ("skyrimse.exe", "Skyrim"),
        ("fallout4.exe", "Fallout 4"),
        ("sekiro.exe", "Sekiro"),
        ("darksoulsiii.exe", "Dark Souls III"),
        ("nightreign.exe", "Elden Ring Nightreign"),
        ("monsterhunterwilds.exe", "Monster Hunter Wilds"),
        ("monsterhunterworld.exe", "Monster Hunter: World"),
        ("dyinglightgame.exe", "Dying Light"),
        ("dyinglightgame_x64_rwdi.exe", "Dying Light 2"),
        ("arma3_x64.exe", "Arma 3"),
        ("dayz_x64.exe", "DayZ"),
        ("squadgame.exe", "Squad"),
        ("hunt.exe", "Hunt: Showdown"),
        ("huntgame.exe", "Hunt: Showdown"),
        ("deltaforce-win64-shipping.exe", "Delta Force"),
        ("wuthering waves.exe", "Wuthering Waves"),
        ("client-win64-shipping.exe", "Wuthering Waves"),
        ("bloonstd6.exe", "Bloons TD 6"),
        ("cuphead.exe", "Cuphead"),
        ("celeste.exe", "Celeste"),
        ("undertale.exe", "Undertale"),
        ("teardown.exe", "Teardown"),
        ("bloodstrike.exe", "Blood Strike"),
        ("naraka.exe", "Naraka: Bladepoint"),
        ("narakabladepoint.exe", "Naraka: Bladepoint"),
        ("spiderman.exe", "Marvel's Spider-Man"),
        ("spiderman2.exe", "Marvel's Spider-Man 2"),
        ("gow.exe", "God of War"),
        ("gowr.exe", "God of War Ragnarok"),
        ("acshadows.exe", "Assassin's Creed Shadows"),
        ("acmirage.exe", "Assassin's Creed Mirage"),
        ("ffxvi.exe", "Final Fantasy XVI"),
        ("nba2k25.exe", "NBA 2K25"),
        ("nba2k26.exe", "NBA 2K26"),
        ("fc25.exe", "EA SPORTS FC 25"),
        ("fc26.exe", "EA SPORTS FC 26"),
        ("ow2.exe", "Overwatch 2"),
        ("titanfall2.exe", "Titanfall 2"),
        ("pubg.exe", "PUBG"),
        ("roblox.exe", "Roblox"),
    ];

    /// Launchers, helpers and tools that live in game folders but aren't games.
    const NOT_GAMES_BY_PATH: &[&str] = &[
        "steam.exe", "steamwebhelper.exe", "steamservice.exe", "gameoverlayui.exe", "steamerrorreporter.exe", "steamerrorreporter64.exe",
        "epicgameslauncher.exe", "epicwebhelper.exe", "epiconlineservices.exe", "epiconlineserviceshost.exe",
        "riotclientservices.exe", "riotclientux.exe", "riotclientuxrender.exe", "riotclientcrashhandler.exe", "leagueclient.exe",
        "leagueclientux.exe", "leagueclientuxrender.exe", "battle.net.exe", "agent.exe", "eadesktop.exe", "eabackgroundservice.exe",
        "ealauncher.exe", "origin.exe", "ubisoftconnect.exe", "upc.exe", "uplaywebcore.exe", "galaxyclient.exe", "galaxyclient helper.exe",
        "wallpaper32.exe", "wallpaper64.exe", "wallpaperservice32.exe", "vrmonitor.exe", "vrserver.exe", "vrdashboard.exe", "vrcompositor.exe",
        "crashreportclient.exe", "unitycrashhandler64.exe", "unitycrashhandler32.exe", "easyanticheat.exe", "easyanticheat_eos.exe",
        "start_protected_game.exe", "beservice.exe", "vgtray.exe", "rockstarlauncher.exe", "launcher.exe", "launcherpatcher.exe",
        "xboxpcapp.exe", "gamingservices.exe", "soundpad.exe", "redist", "dxsetup.exe", "vc_redist.x64.exe", "vc_redist.x86.exe",
        "unins000.exe", "setup.exe", "installer.exe", "blender.exe", "aseprite.exe", "obs64.exe",
    ];

    /// Game library folders: anything running from these with a real window is a game.
    const GAME_DIRS: &[&str] = &[
        "\\steamapps\\common\\",
        "\\epic games\\",
        "\\riot games\\",
        "\\xboxgames\\",
        "\\gog galaxy\\games\\",
        "\\gog games\\",
        "\\ubisoft game launcher\\games\\",
        "\\ea games\\",
        "\\rockstar games\\",
        "\\battle.net\\games\\",
        "\\itch\\apps\\",
        "\\games\\",
    ];

    /// Is the program at `path` a game, judging by where it's installed and what it's built with
    /// (Unity, Unreal)? Remembered per path: it means a few file checks once per program.
    fn game_by_path(path: &str) -> bool {
        static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Some(v) = cache.lock().unwrap().get(path) {
            return *v;
        }
        let lower = path.to_lowercase();
        let file = lower.rsplit('\\').next().unwrap_or("").to_string();
        let v = if NOT_GAMES_BY_PATH.iter().any(|n| file == *n) || NOT_GAMES.contains(&file.as_str()) || file.contains("launcher") || file.contains("crash") || file.contains("setup") {
            false
        } else if lower.contains("\\windows\\") || lower.contains("\\microsoft\\") || lower.contains("\\windowsapps\\microsoft.") {
            false
        } else if GAME_DIRS.iter().any(|d| lower.contains(d)) {
            true
        } else if file.ends_with("-win64-shipping.exe") || file.ends_with("-wingdk-shipping.exe") || file.ends_with("-win64-test.exe") {
            true // Unreal Engine
        } else {
            // Unity: UnityPlayer.dll / GameAssembly.dll next to the exe, or a "<name>_Data" folder
            let p = std::path::Path::new(path);
            match (p.parent(), p.file_stem()) {
                (Some(dir), Some(stem)) => {
                    dir.join("UnityPlayer.dll").exists() || dir.join("GameAssembly.dll").exists() || dir.join(format!("{}_Data", stem.to_string_lossy())).is_dir()
                }
                _ => false,
            }
        };
        cache.lock().unwrap().insert(path.to_string(), v);
        v
    }

    /// Never treated as games even when fullscreen.
    const NOT_GAMES: &[&str] = &[
        "explorer.exe", "chrome.exe", "msedge.exe", "firefox.exe", "opera.exe", "brave.exe", "vlc.exe",
        "mpc-hc64.exe", "discord.exe", "spotify.exe", "ferrocap.exe", "code.exe", "obs64.exe", "steamwebhelper.exe",
        "applicationframehost.exe", "searchhost.exe", "startmenuexperiencehost.exe", "lockapp.exe", "claude.exe",
        "textinputhost.exe", "shellexperiencehost.exe", "microsoft.media.player.exe", "powerpnt.exe", "winword.exe",
    ];

    pub fn state() -> &'static Mutex<Detected> {
        static S: OnceLock<Mutex<Detected>> = OnceLock::new();
        S.get_or_init(|| Mutex::new(Detected::default()))
    }

    /// OpenGL / exclusive-fullscreen games whose DWM per-window surface goes solid black under
    /// Windows.Graphics.Capture `CreateForWindow` when fullscreen (e.g. Minecraft F11). While
    /// fullscreen they cover the entire monitor anyway, so capturing their monitor gives identical
    /// framing with zero black screen.
    pub fn needs_monitor_in_fullscreen(exe: &str) -> bool {
        matches!(
            exe,
            "javaw.exe" | "java.exe" | "minecraft.windows.exe" | "minecraft.exe" | "osu!.exe" | "geometrydash.exe"
        )
    }

    pub fn spawn(on_change: impl Fn() + Send + 'static) {
        std::thread::Builder::new()
            .name("detect".into())
            .spawn(move || loop {
                let extra = crate::app::core().settings().extra_games;
                let d = scan(&extra);
                let changed = {
                    let mut s = state().lock().unwrap();
                    let changed = s.game != d.game || s.apps.len() != d.apps.len();
                    *s = d;
                    changed
                };
                if changed {
                    on_change();
                }
                std::thread::sleep(Duration::from_secs(1));
            })
            .unwrap();
    }

    struct Proc {
        pid: u32,
        parent: u32,
        exe: String,
    }

    fn processes() -> Vec<Proc> {
        let mut v = Vec::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return v;
            }
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut e) != 0 {
                loop {
                    let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                    v.push(Proc {
                        pid: e.th32ProcessID,
                        parent: e.th32ParentProcessID,
                        exe: String::from_utf16_lossy(&e.szExeFile[..n]).to_lowercase(),
                    });
                    if Process32NextW(snap, &mut e) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
        v
    }

    fn windows(exe_of: &HashMap<u32, String>) -> Vec<Win> {
        struct Ctx<'a> {
            exe_of: &'a HashMap<u32, String>,
            out: Vec<Win>,
        }
        unsafe extern "system" fn cb(h: HWND, data: LPARAM) -> BOOL {
            unsafe {
                let ctx = &mut *(data as *mut Ctx);
                if IsWindowVisible(h) == 0 || !GetWindow(h, GW_OWNER).is_null() {
                    return 1;
                }
                let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
                if ex & WS_EX_TOOLWINDOW != 0 {
                    return 1;
                }
                let mut cloaked: u32 = 0;
                DwmGetWindowAttribute(h, DWMWA_CLOAKED as u32, &mut cloaked as *mut _ as *mut _, 4);
                if cloaked != 0 {
                    return 1;
                }
                let mut buf = [0u16; 256];
                let n = GetWindowTextW(h, buf.as_mut_ptr(), 256);
                if n <= 0 {
                    return 1;
                }
                let mut r: RECT = std::mem::zeroed();
                GetWindowRect(h, &mut r);
                let (w, hh) = (r.right - r.left, r.bottom - r.top);
                if w < 160 || hh < 120 {
                    return 1;
                }
                let mut pid = 0;
                GetWindowThreadProcessId(h, &mut pid);
                // never Ferrocap itself, whatever its file is called ("Ferrocap (1).exe" after a second download)
                if pid == crate::sys::own_pid() {
                    return 1;
                }
                let exe = ctx.exe_of.get(&pid).cloned().unwrap_or_default();
                ctx.out.push(Win { hwnd: h as usize, pid, exe, title: String::from_utf16_lossy(&buf[..n as usize]), w, h: hh });
                1
            }
        }
        let mut ctx = Ctx { exe_of, out: Vec::new() };
        unsafe {
            EnumWindows(Some(cb), &mut ctx as *mut _ as LPARAM);
        }
        ctx.out
    }

    fn root_pid(pid: u32, by_pid: &HashMap<u32, &Proc>) -> u32 {
        let mut cur = pid;
        for _ in 0..16 {
            let Some(p) = by_pid.get(&cur) else { break };
            match by_pid.get(&p.parent) {
                Some(parent) if parent.exe == p.exe => cur = parent.pid,
                _ => break,
            }
        }
        cur
    }

    pub fn scan(extra_games: &[String]) -> Detected {
        let procs = processes();
        let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
        let exe_of: HashMap<u32, String> = procs.iter().map(|p| (p.pid, p.exe.clone())).collect();
        let wins = windows(&exe_of);

        let mut roots: HashMap<String, Vec<u32>> = HashMap::new();
        for p in &procs {
            let r = root_pid(p.pid, &by_pid);
            let e = roots.entry(p.exe.clone()).or_default();
            if !e.contains(&r) {
                e.push(r);
            }
        }

        // 1) a game window, topmost first: a known game, one you added, or (by its install folder or
        //    engine) anything from a game library / built with Unity or Unreal
        let mut game = None;
        for w in &wins {
            if w.exe.is_empty() || NOT_GAMES.contains(&w.exe.as_str()) {
                continue;
            }
            let known = KNOWN_GAMES.iter().find(|(e, _)| *e == w.exe).map(|(_, n)| n.to_string());
            let extra = extra_games.iter().any(|e| e.eq_ignore_ascii_case(&w.exe));
            if w.exe == "javaw.exe" || w.exe == "java.exe" {
                let tl = w.title.to_lowercase();
                let is_mc = tl.contains("minecraft")
                    || tl.contains("lunar client")
                    || tl.contains("badlion")
                    || tl.contains("feather client")
                    || tl.contains("labymod");
                if !is_mc && !extra {
                    continue;
                }
            }
            let path = exe_path(w.pid);
            let by_path = known.is_none() && !extra && path.as_deref().is_some_and(game_by_path);
            if known.is_some() || extra || by_path {
                let name = known.unwrap_or_else(|| if by_path { pretty_title(&w.title, &w.exe) } else { pretty_exe(&w.exe) });
                game = Some(Game { name, root_pid: root_pid(w.pid, &by_pid), exe_path: path, win: w.clone() });
                break;
            }
        }
        // 2) heuristic: a fullscreen foreground app that isn't a browser/player
        if game.is_none() {
            unsafe {
                let fg = GetForegroundWindow() as usize;
                if let Some(w) = wins.iter().find(|w| w.hwnd == fg) {
                    let mons = crate::sys::monitors();
                    let full = mons.iter().any(|m| w.w >= m.w && w.h >= m.h);
                    if full && !NOT_GAMES.contains(&w.exe.as_str()) && !w.exe.is_empty() {
                        game = Some(Game { name: pretty_title(&w.title, &w.exe), root_pid: root_pid(w.pid, &by_pid), exe_path: exe_path(w.pid), win: w.clone() });
                    }
                }
            }
        }

        let mut seen = std::collections::HashSet::new();
        let mut apps: Vec<Win> = wins
            .into_iter()
            .filter(|w| !w.exe.is_empty() && w.exe != "ferrocap.exe" && w.exe != "explorer.exe")
            .filter(|w| seen.insert(w.exe.clone()))
            .collect();
        apps.sort_by(|a, b| a.exe.cmp(&b.exe));
        Detected { game, apps, procs: roots }
    }

    fn exe_path(pid: u32) -> Option<String> {
        use windows_sys::Win32::System::Threading::*;
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut buf = [0u16; 1024];
            let mut n = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut n);
            CloseHandle(h);
            (ok != 0).then(|| String::from_utf16_lossy(&buf[..n as usize]))
        }
    }

    pub fn pretty_exe(exe: &str) -> String {
        let s = exe.trim_end_matches(".exe");
        let mut c = s.chars();
        match c.next() {
            Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
            None => String::new(),
        }
    }

    fn pretty_title(title: &str, exe: &str) -> String {
        let t = title.trim();
        if t.is_empty() || t.len() > 40 { pretty_exe(exe) } else { t.to_string() }
    }

    /// Root pid to use for an app track right now.
    pub fn pid_for(exe: &str) -> Option<u32> {
        let s = state().lock().unwrap();
        if exe == crate::settings::GAME {
            return s.game.as_ref().map(|g| g.root_pid);
        }
        s.procs.get(exe).and_then(|v| v.first().copied())
    }

    pub fn game_name() -> Option<String> {
        state().lock().unwrap().game.as_ref().map(|g| g.name.clone())
    }

    /// Lowercase exe file name of the detected game, e.g. "robloxplayerbeta.exe".
    pub fn game_exe() -> Option<String> {
        state().lock().unwrap().game.as_ref().map(|g| g.win.exe.rsplit(['\\', '/']).next().unwrap_or(&g.win.exe).to_lowercase())
    }
}

// ================================================================================================
// audio
// ================================================================================================

mod audio {
    //! Audio capture through WASAPI, fed to ffmpeg over named pipes as raw f32 stereo 48 kHz.
    //!
    //! Sources: the whole system mix (loopback), a microphone, or a single application's process tree
    //! (Windows 10 2004+ process loopback). App sources attach and detach on their own as the app
    //! starts and quits; the writer pads silence against the wall clock so every track stays in sync.

    use std::collections::VecDeque;
    use std::io::Write;
    use std::os::windows::io::FromRawHandle;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Storage::FileSystem::*;
    use windows_sys::Win32::System::Pipes::*;

    use crate::sys::wide;

    pub const RATE: u32 = 48_000;

    #[derive(Clone, Debug)]
    pub enum Source {
        System,
        Mic(Option<String>),
        /// lowercase exe name or settings::GAME
        App(String),
    }

    pub struct AudioInput {
        pub pipe: String,
        pub name: String,
        /// latest peak level, f32 bits
        pub level: Arc<AtomicU32>,
        /// true while the source is actually delivering (app running, device open)
        pub live: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
    }

    impl AudioInput {
        pub fn stop(&self) {
            if self.stop.swap(true, Ordering::SeqCst) {
                return;
            }
            unsafe {
                // unblock ConnectNamedPipe if ffmpeg never connected
                let h = CreateFileW(wide(&self.pipe).as_ptr(), FILE_GENERIC_READ, 0, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut());
                if h != INVALID_HANDLE_VALUE {
                    CloseHandle(h);
                }
            }
        }
    }

    impl Drop for AudioInput {
        fn drop(&mut self) {
            self.stop();
        }
    }

    pub fn mic_devices() -> Vec<String> {
        let _ = wasapi::initialize_mta();
        let Ok(en) = wasapi::DeviceEnumerator::new() else { return vec![] };
        let Ok(col) = en.get_device_collection(wasapi::Direction::Capture) else { return vec![] };
        (&col).into_iter().filter_map(|d| d.ok()).filter_map(|d| d.get_friendlyname().ok()).collect()
    }

    struct Open {
        client: wasapi::AudioClient,
        capture: wasapi::AudioCaptureClient,
        event: wasapi::Handle,
        device_id: Option<String>,
    }

    fn fmt() -> wasapi::WaveFormat {
        wasapi::WaveFormat::new(32, 32, wasapi::SampleType::Float, RATE as usize, 2, None)
    }

    fn open(src: &Source) -> Option<Open> {
        use wasapi::*;
        let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 2_000_000 };
        let (mut client, device_id) = match src {
            Source::System => {
                let d = DeviceEnumerator::new().ok()?.get_default_device(Direction::Render).ok()?;
                let id = d.get_id().ok();
                (d.get_iaudioclient().ok()?, id)
            }
            Source::Mic(name) => {
                let en = DeviceEnumerator::new().ok()?;
                let mut dev = None;
                if let Some(name) = name {
                    if let Ok(col) = en.get_device_collection(Direction::Capture) {
                        dev = (&col).into_iter().filter_map(|d| d.ok()).find(|d| d.get_friendlyname().ok().as_deref() == Some(name));
                    }
                }
                let d = match dev {
                    Some(d) => d,
                    None => en.get_default_device(Direction::Capture).ok()?,
                };
                let id = d.get_id().ok();
                (d.get_iaudioclient().ok()?, id)
            }
            Source::App(exe) => {
                let pid = crate::procs::pid_for(exe)?;
                (AudioClient::new_application_loopback_client(pid, true).ok()?, Some(format!("pid{pid}")))
            }
        };
        client.initialize_client(&fmt(), Direction::Capture, mode, None).ok()?;
        let event = client.set_get_eventhandle().ok()?;
        let capture = client.get_audiocaptureclient().ok()?;
        client.start_stream().ok()?;
        Some(Open { client, capture, event, device_id })
    }

    /// What the source *should* be bound to right now (to notice device switches / app restarts).
    fn wanted_id(src: &Source) -> Option<String> {
        match src {
            Source::System => wasapi::DeviceEnumerator::new().ok()?.get_default_device(wasapi::Direction::Render).ok()?.get_id().ok(),
            Source::Mic(None) => wasapi::DeviceEnumerator::new().ok()?.get_default_device(wasapi::Direction::Capture).ok()?.get_id().ok(),
            Source::Mic(Some(_)) => None,
            Source::App(exe) => crate::procs::pid_for(exe).map(|p| format!("pid{p}")),
        }
    }

    pub fn start(source: Source, name: String, pipe: String) -> Result<AudioInput, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let level = Arc::new(AtomicU32::new(0));
        let live = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        let (s2, l2, v2, p2) = (stop.clone(), level.clone(), live.clone(), pipe.clone());
        std::thread::Builder::new()
            .name(format!("audio-{name}"))
            .spawn(move || run(source, p2, s2, l2, v2, tx))
            .map_err(|e| e.to_string())?;
        rx.recv_timeout(Duration::from_secs(5)).map_err(|_| "audio timed out".to_string())??;
        Ok(AudioInput { pipe, name, level, live, stop })
    }

    fn run(src: Source, pipe: String, stop: Arc<AtomicBool>, level: Arc<AtomicU32>, live: Arc<AtomicBool>, ready: mpsc::Sender<Result<(), String>>) {
        let h = unsafe {
            CreateNamedPipeW(wide(&pipe).as_ptr(), PIPE_ACCESS_OUTBOUND, PIPE_TYPE_BYTE | PIPE_WAIT, 1, 1 << 16, 0, 0, std::ptr::null())
        };
        if h == INVALID_HANDLE_VALUE {
            let _ = ready.send(Err("could not create audio pipe".into()));
            return;
        }
        let _ = ready.send(Ok(()));

        // Capture runs on its own thread: opening a device or an app's loopback can block for
        // seconds, and the writer below must keep feeding ffmpeg (silence) meanwhile, or the whole
        // stream stalls waiting for this track.
        let q: Arc<Mutex<VecDeque<u8>>> = Arc::default();
        {
            let (q, stop, live, src) = (q.clone(), stop.clone(), live.clone(), src.clone());
            std::thread::Builder::new()
                .name("audio-capture".into())
                .spawn(move || capture_loop(src, q, stop, live))
                .ok();
        }

        unsafe {
            if ConnectNamedPipe(h, std::ptr::null_mut()) == 0 && GetLastError() != ERROR_PIPE_CONNECTED {
                CloseHandle(h);
                stop.store(true, Ordering::SeqCst);
                return;
            }
        }
        let mut file = unsafe { std::fs::File::from_raw_handle(h as _) };
        if stop.load(Ordering::SeqCst) {
            return;
        }

        let start = Instant::now();
        q.lock().unwrap().clear();
        let mut written: u64 = 0;
        let mut last_data = Instant::now();
        let mut out: Vec<u8> = Vec::with_capacity(64 * 1024);
        let r = RATE as f64;
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
            let target = ((start.elapsed().as_secs_f64() - 0.05).max(0.0) * r) as i64;
            out.clear();
            {
                let mut g = q.lock().unwrap();
                let avail = (g.len() / 8) as i64;
                if avail > 0 {
                    last_data = Instant::now();
                    let ahead = written as i64 + avail - target;
                    let max_ahead = (0.15 * r) as i64;
                    if ahead > max_ahead {
                        let n = ((ahead - max_ahead) as usize).min(avail as usize);
                        g.drain(..n * 8);
                    }
                    let take = (g.len() / 8) * 8;
                    out.extend(g.drain(..take));
                }
            }
            let mut frames = (out.len() / 8) as u64;
            let need = target - written as i64 - frames as i64;
            if need > 0 && last_data.elapsed() > Duration::from_millis(40) {
                out.resize(out.len() + need as usize * 8, 0);
                frames += need as u64;
            }
            let mut peak = 0f32;
            for c in out.chunks_exact(4) {
                let v = f32::from_le_bytes([c[0], c[1], c[2], c[3]]).abs();
                if v > peak {
                    peak = v;
                }
            }
            let prev = f32::from_bits(level.load(Ordering::Relaxed));
            level.store((peak.max(prev * 0.85)).to_bits(), Ordering::Relaxed);
            if !out.is_empty() {
                if file.write_all(&out).is_err() {
                    break;
                }
                written += frames;
            }
        }
        stop.store(true, Ordering::SeqCst);
    }

    /// Owns the WASAPI client. (Re)binds every 2 s (app started/quit, default device changed)
    /// and pushes captured f32 stereo into `q`.
    pub fn capture_loop(src: Source, q: Arc<Mutex<VecDeque<u8>>>, stop: Arc<AtomicBool>, live: Arc<AtomicBool>) {
        let _ = wasapi::initialize_mta();
        let mut dev: Option<Open> = None;
        let mut last_check = Instant::now() - Duration::from_secs(10);
        let mut local: VecDeque<u8> = VecDeque::with_capacity(RATE as usize * 2);
        let cap = RATE as usize * 8;
        while !stop.load(Ordering::Relaxed) {
            if last_check.elapsed() > Duration::from_secs(2) {
                last_check = Instant::now();
                let want = wanted_id(&src);
                let stale = match (&dev, &want) {
                    (Some(d), Some(w)) => d.device_id.as_ref() != Some(w),
                    (Some(_), None) => matches!(src, Source::App(_)),
                    (None, _) => true,
                };
                if stale {
                    if let Some(d) = dev.take() {
                        let _ = d.client.stop_stream();
                    }
                    if want.is_some() || matches!(src, Source::Mic(Some(_))) {
                        dev = open(&src);
                    }
                }
                live.store(dev.is_some(), Ordering::Relaxed);
            }
            if let Some(d) = &dev {
                // Wait on WASAPI's event handle instead of polling every 5 ms: zero wasted wakeups and
                // immediate wakeup the instant an audio packet arrives.
                let _ = d.event.wait_for_event(25);
                let mut failed = false;
                loop {
                    match d.capture.get_next_packet_size() {
                        Ok(Some(n)) if n > 0 => {
                            if d.capture.read_from_device_to_deque(&mut local).is_err() {
                                failed = true;
                                break;
                            }
                        }
                        Ok(_) => break,
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
                if failed {
                    dev = None;
                    live.store(false, Ordering::Relaxed);
                }
            } else {
                std::thread::sleep(Duration::from_millis(50));
            }
            if !local.is_empty() {
                let mut g = q.lock().unwrap();
                g.extend(local.drain(..));
                if g.len() > cap {
                    let drop = (g.len() - cap) / 8 * 8;
                    g.drain(..drop);
                }
            }
        }
        if let Some(d) = dev {
            let _ = d.client.stop_stream();
        }
    }
}

// ================================================================================================
// engine
// ================================================================================================

mod engine {
    //! The replay buffer.
    //!
    //! ffmpeg grabs the screen with Desktop Duplication (`ddagrab`) or, for a single game window,
    //! Windows.Graphics.Capture (`gfxcapture`). Both hand frames over as D3D11 textures that go straight
    //! into the GPU's hardware encoder (NVENC / AMF / Quick Sync) without a trip through system memory.
    //! The compressed MPEG-TS stream comes back over stdout into a RAM ring buffer cut at keyframes.
    //! Saving a clip is a lossless remux of that buffer to MP4.

    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::audio::{self, AudioInput};
    use crate::settings::{GAME, Settings, Source};
    use crate::{procs, sys};

    const TS: usize = 188;
    const PTS_HZ: u64 = 90_000;

    #[derive(Clone, Debug, PartialEq)]
    pub enum State {
        Starting,
        /// First start, FFmpeg isn't there yet: bytes so far, bytes in all (0 = not known yet, the same =
        /// being unpacked), and why the last try failed.
        Setup { done: u64, total: u64, trouble: Option<String> },
        Recording,
        Paused,
        WaitingForGame,
        Error(String),
    }

    #[derive(Clone)]
    pub struct Level {
        pub name: String,
        pub level: Arc<AtomicU32>,
        pub live: Arc<AtomicBool>,
    }

    fn pack_size(w: i32, h: i32) -> u64 {
        ((w.max(0) as u64) << 32) | h.max(0) as u64
    }

    /// True when `new` is a real, different window size compared to `old` (both from `pack_size`).
    fn size_changed(old: u64, new: u64) -> bool {
        let (ow, oh) = ((old >> 32) as i32, (old & 0xffff_ffff) as i32);
        let (nw, nh) = ((new >> 32) as i32, (new & 0xffff_ffff) as i32);
        if nw < 320 || nh < 200 || ow == 0 {
            return false; // minimized, or no size recorded
        }
        (nw - ow).abs() > 8 || (nh - oh).abs() > 8
    }

    /// Set when this launch found no hardware encoder, so restarts of the capture don't re-probe.
    static CPU_THIS_SESSION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    #[derive(Clone, Default)]
    pub struct Info {
        pub encoder: String,
        pub width: u32,
        pub height: u32,
        pub fps: u32,
        pub kbps: u32,
        pub tracks: Vec<String>,
        pub source: String,
        pub levels: Vec<Level>,
    }

    #[derive(Clone)]
    pub struct Stats {
        pub state: State,
        pub info: Info,
        pub held_secs: f32,
        pub bytes: u64,
        /// (seconds-ago, bytes) per keyframe chunk, oldest first. "ago" is the chunk's start, measured
        /// from the start of the newest chunk (the one still being recorded).
        pub chunks: Vec<(f32, u32)>,
        /// seconds since the newest chunk started (capped, so a stalled capture doesn't scroll away)
        pub since_chunk: f32,
        pub ffmpeg_pid: Option<u32>,
    }

    struct Chunk {
        pts: u64,
        data: Arc<Vec<u8>>,
    }

    /// Zero-copy view of the last `secs` seconds in the ring buffer (only `Arc` clones).
    struct Snapshot {
        pat: [u8; TS],
        pmt: [u8; TS],
        chunks: Vec<Arc<Vec<u8>>>,
    }

    impl Snapshot {
        fn write_to(&self, w: &mut impl Write) -> std::io::Result<()> {
            w.write_all(&self.pat)?;
            w.write_all(&self.pmt)?;
            for c in &self.chunks {
                w.write_all(c)?;
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct Ring {
        chunks: VecDeque<Chunk>,
        pat: Option<[u8; TS]>,
        pmt: Option<[u8; TS]>,
        pmt_pid: Option<u16>,
        video_pid: Option<u16>,
        bytes: usize,
        last_pts: u64,
        pts_base: u64,
        raw_last: u64,
        /// newest timestamp seen on any stream (unwrapped)
        latest: u64,
        /// added to every PTS/DTS/PCR of the current capture session, so a restarted ffmpeg
        /// continues the timeline instead of starting over at 0
        shift: u64,
        /// set when a new session should be joined onto the existing buffer
        join: Option<u64>,
        /// when the newest chunk started arriving (lets the chart scroll with the clock)
        last_chunk_at: Option<Instant>,
    }

    const WRAP: u64 = 1 << 33;

    fn read_ts(b: &[u8]) -> u64 {
        (((b[0] >> 1) & 0x07) as u64) << 30 | (b[1] as u64) << 22 | ((b[2] >> 1) as u64) << 15 | (b[3] as u64) << 7 | (b[4] >> 1) as u64
    }

    fn write_ts(b: &mut [u8], v: u64) {
        let v = v % WRAP;
        b[0] = (b[0] & 0xF1) | ((((v >> 30) & 7) as u8) << 1);
        b[1] = (v >> 22) as u8;
        b[2] = ((((v >> 15) & 0x7F) as u8) << 1) | 1;
        b[3] = (v >> 7) as u8;
        b[4] = (((v & 0x7F) as u8) << 1) | 1;
    }

    impl Ring {
        fn clear(&mut self) {
            *self = Ring::default();
        }

        /// Start of a new ffmpeg session. `keep` = same video layout as before, so stitch it on.
        fn begin_session(&mut self, keep: bool) {
            if keep && !self.chunks.is_empty() {
                self.join = Some(self.latest + PTS_HZ / 10);
                self.shift = 0;
            } else {
                self.clear();
            }
        }

        /// Shift this packet's PCR / PTS / DTS by the session offset (deciding the offset on the
        /// first timestamp after a join) and track the newest timestamp.
        fn retime(&mut self, pk: &mut [u8; TS], pusi: bool, afc: u8, off: usize) {
            if afc & 2 != 0 && pk[4] >= 7 && pk[5] & 0x10 != 0 {
                let base = (pk[6] as u64) << 25 | (pk[7] as u64) << 17 | (pk[8] as u64) << 9 | (pk[9] as u64) << 1 | (pk[10] >> 7) as u64;
                if let Some(j) = self.join.take() {
                    self.shift = (j % WRAP + WRAP - base) % WRAP;
                }
                if self.shift != 0 {
                    let v = (base + self.shift) % WRAP;
                    pk[6] = (v >> 25) as u8;
                    pk[7] = (v >> 17) as u8;
                    pk[8] = (v >> 9) as u8;
                    pk[9] = (v >> 1) as u8;
                    pk[10] = (pk[10] & 0x7F) | (((v & 1) as u8) << 7);
                }
            }
            if pusi && off + 14 <= TS && pk[off] == 0 && pk[off + 1] == 0 && pk[off + 2] == 1 {
                let flags = pk[off + 7];
                if flags & 0x80 != 0 {
                    let raw = read_ts(&pk[off + 9..]);
                    if let Some(j) = self.join.take() {
                        self.shift = (j % WRAP + WRAP - raw) % WRAP;
                    }
                    let v = (raw + self.shift) % WRAP;
                    if self.shift != 0 {
                        write_ts(&mut pk[off + 9..off + 14], v);
                        if flags & 0x40 != 0 && off + 19 <= TS {
                            let d = read_ts(&pk[off + 14..]);
                            write_ts(&mut pk[off + 14..off + 19], d + self.shift);
                        }
                    }
                    let u = self.unwrap_pts(v);
                    if u > self.latest {
                        self.latest = u;
                    }
                }
            }
        }

        fn unwrap_pts(&mut self, raw: u64) -> u64 {
            // 33-bit wrap (~26.5 h)
            if self.raw_last > raw && self.raw_last - raw > (1 << 32) {
                self.pts_base += 1 << 33;
            }
            self.raw_last = raw;
            self.pts_base + raw
        }

        fn push_packet(&mut self, p: &[u8], max_secs: u32, mut rec: Option<&mut Rec>) {
            let pid = (((p[1] & 0x1f) as u16) << 8) | p[2] as u16;
            let pusi = p[1] & 0x40 != 0;
            let afc = (p[3] >> 4) & 3;
            let mut off = 4usize;
            let mut rai = false;
            if afc & 2 != 0 {
                let alen = p[4] as usize;
                if alen > 0 {
                    rai = p[5] & 0x40 != 0;
                }
                off = 5 + alen;
            }
            if pid == 0 {
                let mut a = [0u8; TS];
                a.copy_from_slice(p);
                self.pat = Some(a);
                if self.pmt_pid.is_none() && pusi && off < TS {
                    let ptr = p[off] as usize;
                    let s = off + 1 + ptr;
                    // program loop begins 8 bytes into the section
                    let mut i = s + 8;
                    while i + 4 <= TS {
                        let prog = ((p[i] as u16) << 8) | p[i + 1] as u16;
                        let ppid = (((p[i + 2] & 0x1f) as u16) << 8) | p[i + 3] as u16;
                        if prog != 0 {
                            self.pmt_pid = Some(ppid);
                            break;
                        }
                        i += 4;
                    }
                }
                return;
            }
            if Some(pid) == self.pmt_pid {
                let mut a = [0u8; TS];
                a.copy_from_slice(p);
                self.pmt = Some(a);
                if self.video_pid.is_none() && pusi && off < TS {
                    let ptr = p[off] as usize;
                    let s = off + 1 + ptr;
                    if s + 12 < TS {
                        let sec_len = ((((p[s + 1] & 0x0f) as usize) << 8) | p[s + 2] as usize).min(TS - s - 3);
                        let pinfo = (((p[s + 10] & 0x0f) as usize) << 8) | p[s + 11] as usize;
                        let mut i = s + 12 + pinfo;
                        let end = (s + 3 + sec_len).saturating_sub(4);
                        while i + 5 <= end {
                            let st = p[i];
                            let epid = (((p[i + 1] & 0x1f) as u16) << 8) | p[i + 2] as u16;
                            let ilen = (((p[i + 3] & 0x0f) as usize) << 8) | p[i + 4] as usize;
                            if st == 0x1b || st == 0x24 {
                                self.video_pid = Some(epid);
                                break;
                            }
                            i += 5 + ilen;
                        }
                    }
                }
                return;
            }

            let mut pk = [0u8; TS];
            pk.copy_from_slice(p);
            self.retime(&mut pk, pusi, afc, off);
            if Some(pid) == self.video_pid && pusi && rai && off + 14 <= TS {
                // PES header: 00 00 01 sid len(2) flags(2) hdrlen(1) PTS(5)
                let h = &pk[off..];
                if h[0] == 0 && h[1] == 0 && h[2] == 1 && h[7] & 0x80 != 0 {
                    let raw = read_ts(&h[9..]);
                    let pts = self.unwrap_pts(raw);
                    // a recording starts (and each of its parts starts) on a keyframe, with the stream tables
                    if let Some(r) = rec.as_deref_mut() {
                        if r.waiting_key {
                            if let (Some(pat), Some(pmt)) = (self.pat, self.pmt) {
                                r.waiting_key = false;
                                r.first_pts = Some(pts);
                                r.write(&pat);
                                r.write(&pmt);
                            }
                        }
                        if !r.waiting_key {
                            r.last_pts = pts;
                        }
                    }
                    self.chunks.push_back(Chunk { pts, data: Arc::new(Vec::with_capacity(256 * 1024)) });
                    self.last_pts = pts;
                    self.last_chunk_at = Some(Instant::now());
                    // trim: keep the newest chunk that starts at or before (now - max)
                    let keep = max_secs as u64 * PTS_HZ;
                    while self.chunks.len() >= 2 && pts.saturating_sub(self.chunks[1].pts) >= keep {
                        if let Some(c) = self.chunks.pop_front() {
                            self.bytes -= c.data.len();
                        }
                    }
                }
            }
            if let Some(c) = self.chunks.back_mut() {
                Arc::make_mut(&mut c.data).extend_from_slice(&pk);
                self.bytes += TS;
            }
            if let Some(r) = rec {
                if !r.waiting_key {
                    r.write(&pk);
                }
            }
        }

        fn held_secs(&self) -> f32 {
            match self.chunks.front() {
                Some(f) => (self.last_pts.saturating_sub(f.pts) as f32 / PTS_HZ as f32) + 0.5,
                None => 0.0,
            }
        }

        /// Zero-copy snapshot of the last `secs` seconds as a standalone transport stream.
        fn snapshot(&self, secs: u32) -> Option<Snapshot> {
            let (pat, pmt) = (self.pat?, self.pmt?);
            if self.chunks.is_empty() {
                return None;
            }
            let cutoff = self.last_pts.saturating_sub(secs as u64 * PTS_HZ);
            let mut start = 0;
            for (i, c) in self.chunks.iter().enumerate() {
                if c.pts <= cutoff {
                    start = i;
                }
            }
            let chunks: Vec<Arc<Vec<u8>>> = self.chunks.iter().skip(start).map(|c| Arc::clone(&c.data)).collect();
            Some(Snapshot { pat, pmt, chunks })
        }
    }


    /// A recording in progress: the replay buffer's own stream, also written to a file (no second encoder,
    /// so it costs the game nothing extra). Written by a helper thread so a slow disk never holds up capture.
    pub struct Rec {
        tx: Option<std::sync::mpsc::Sender<Vec<u8>>>,
        writer: Option<std::thread::JoinHandle<bool>>,
        buf: Vec<u8>,
        waiting_key: bool,
        first_pts: Option<u64>,
        last_pts: u64,
        /// the part being written now
        part: PathBuf,
        /// finished parts (a new part starts when the size / source / audio tracks change)
        done: Vec<(PathBuf, f32)>,
        pub dir: PathBuf,
        stem: String,
        pub tracks: Vec<String>,
        pub game: Option<String>,
        /// frame size of the recording (the capture keeps it while recording)
        pub size: Option<(u32, u32)>,
    }

    impl Rec {
        fn open_part(path: &Path) -> Option<(std::sync::mpsc::Sender<Vec<u8>>, std::thread::JoinHandle<bool>)> {
            let f = std::fs::File::create(path).ok()?;
            let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
            let h = std::thread::Builder::new()
                .name("rec-writer".into())
                .spawn(move || {
                    let mut f = std::io::BufWriter::with_capacity(4 << 20, f);
                    let mut ok = true;
                    for b in rx {
                        ok &= f.write_all(&b).is_ok();
                    }
                    ok &= f.flush().is_ok();
                    ok
                })
                .ok()?;
            Some((tx, h))
        }

        fn write(&mut self, b: &[u8]) {
            self.buf.extend_from_slice(b);
            if self.buf.len() >= 512 * 1024 {
                self.flush();
            }
        }

        fn flush(&mut self) {
            if !self.buf.is_empty() {
                if let Some(tx) = &self.tx {
                    let _ = tx.send(std::mem::take(&mut self.buf));
                }
            }
        }

        fn part_secs(&self) -> f32 {
            match self.first_pts {
                Some(f) => self.last_pts.saturating_sub(f) as f32 / PTS_HZ as f32,
                None => 0.0,
            }
        }

        /// Seconds recorded so far.
        pub fn secs(&self) -> f32 {
            self.done.iter().map(|d| d.1).sum::<f32>() + self.part_secs()
        }

        /// Close the current part file.
        fn close_part(&mut self) {
            self.flush();
            self.tx = None;
            if let Some(h) = self.writer.take() {
                let _ = h.join();
            }
            let secs = self.part_secs();
            if self.first_pts.is_some() {
                self.done.push((self.part.clone(), secs));
            } else {
                let _ = std::fs::remove_file(&self.part);
            }
        }

        /// Start the next part (after a change of size / source / tracks).
        fn next_part(&mut self, tracks: Vec<String>) {
            self.close_part();
            self.part = self.dir.join(format!(".{}.part{}.ts", self.stem, self.done.len() + 1));
            if let Some((tx, h)) = Self::open_part(&self.part) {
                self.tx = Some(tx);
                self.writer = Some(h);
            }
            self.waiting_key = true;
            self.first_pts = None;
            self.tracks = tracks;
        }
    }

    /// A finished recording, ready to be turned into .mp4 files (see `finish_recording`).
    pub struct RecDone {
        pub parts: Vec<(PathBuf, f32)>,
        pub dir: PathBuf,
        pub stem: String,
        pub tracks: Vec<String>,
        pub game: Option<String>,
    }

    /// A finished capture session kept for stitching (see `Engine::prev`).
    struct PrevSession {
        ring: Ring,
        w: u32,
        h: u32,
        tracks: Vec<String>,
        fps: u32,
        ended: Instant,
    }

    pub struct Engine {
        settings: Mutex<Settings>,
        buffer_secs: AtomicU32,
        ring: Mutex<Ring>,
        state: Mutex<State>,
        info: Mutex<Info>,
        generation: AtomicU64,
        child_pid: AtomicU32,
        child: Mutex<Option<Child>>,
        shutting_down: AtomicBool,
        /// hwnd currently being captured in game-window mode (0 = display)
        target: AtomicUsize,
        /// monitor index when capturing a fullscreen game via monitor fallback (u32::MAX = not in game-monitor mode)
        target_game_mon: AtomicU32,
        /// window size (w << 32 | h) the current window capture was started with
        target_size: std::sync::atomic::AtomicU64,
        /// (width, height, audio track names, fps) of the session filling `ring`
        meta: Mutex<Option<(u32, u32, Vec<String>, u32)>>,
        /// Earlier capture sessions with a different layout (other size / source / tracks), newest
        /// last. Kept so a clip right after a game switch or resize still covers the whole buffer.
        prev: Mutex<VecDeque<PrevSession>>,
        /// a game window that window-capture couldn't get frames from (or gave solid black): use its monitor instead
        gfx_failed: Mutex<Option<usize>>,
        gfx_stalls: AtomicU32,
        /// video layout of the last session (w, h, audio inputs, encoder, fps, source)
        layout: Mutex<Option<(u32, u32, usize, String, u32, String)>>,
        pub saving: AtomicBool,
        /// extra encoder speed steps this setup needed (ffmpeg reported duplicated frames: the encoder
        /// couldn't keep up), reset when size / fps / encoder / quality change
        speed_boost: AtomicU32,
        speed_key: Mutex<Option<(u32, u32, u32, String, u8, u32)>>,
        /// a recording in progress (see `start_recording`)
        rec: Mutex<Option<Rec>>,
        /// stop flag of the running native capture (see `native`)
        native_stop: Mutex<Option<Arc<AtomicBool>>>,
    }

    pub enum Saved {
        Ok { path: PathBuf, secs: f32, bytes: u64 },
        Err(String),
    }

    impl Engine {
        pub fn new(settings: Settings) -> Arc<Self> {
            let bsecs = settings.buffer_secs;
            let e = Arc::new(Self {
                settings: Mutex::new(settings),
                buffer_secs: AtomicU32::new(bsecs),
                ring: Mutex::new(Ring::default()),
                state: Mutex::new(State::Starting),
                info: Mutex::new(Info::default()),
                generation: AtomicU64::new(0),
                child_pid: AtomicU32::new(0),
                child: Mutex::new(None),
                shutting_down: AtomicBool::new(false),
                target: AtomicUsize::new(0),
                target_game_mon: AtomicU32::new(u32::MAX),
                target_size: std::sync::atomic::AtomicU64::new(0),
                meta: Mutex::new(None),
                prev: Mutex::new(VecDeque::new()),
                gfx_failed: Mutex::new(None),
                gfx_stalls: AtomicU32::new(0),
                layout: Mutex::new(None),
                saving: AtomicBool::new(false),
                speed_boost: AtomicU32::new(0),
                speed_key: Mutex::new(None),
                rec: Mutex::new(None),
                native_stop: Mutex::new(None),
            });
            let e2 = e.clone();
            std::thread::Builder::new().name("supervisor".into()).spawn(move || e2.supervise()).unwrap();
            e
        }

        pub fn stats(&self) -> Stats {
            let ring = self.ring.lock().unwrap();
            let last = ring.last_pts;
            let chunks = ring
                .chunks
                .iter()
                .map(|c| (last.saturating_sub(c.pts) as f32 / PTS_HZ as f32, c.data.len() as u32))
                .collect();
            let pid = self.child_pid.load(Ordering::Relaxed);
            let since_chunk = ring.last_chunk_at.map(|t| t.elapsed().as_secs_f32().min(1.5)).unwrap_or(0.0);
            let secs = self.buffer_secs.load(Ordering::Relaxed) as f32;
            let cur = ring.held_secs().min(secs);
            let bytes = ring.bytes as u64;
            drop(ring);
            Stats {
                since_chunk,
                state: self.state.lock().unwrap().clone(),
                info: self.info.lock().unwrap().clone(),
                held_secs: cur + self.prev_plan(secs - cur, secs).iter().map(|p| p.1).sum::<f32>(),
                bytes,
                chunks,
                ffmpeg_pid: (pid != 0).then_some(pid),
            }
        }

        pub fn update_settings(&self, s: &Settings) {
            self.buffer_secs.store(s.buffer_secs, Ordering::Relaxed);
            let (restart, pref_changed) = {
                let mut cur = self.settings.lock().unwrap();
                let r = cur.capture_key() != s.capture_key();
                let pc = cur.encoder_pref != s.encoder_pref || cur.encoder != s.encoder;
                *cur = s.clone();
                (r, pc)
            };
            if pref_changed {
                reset_encoder_fallbacks();
            }
            if restart {
                self.restart();
            }
        }

        /// Decide whether a detected game should be captured by its window or by its display
        /// (for OpenGL/fullscreen games like Minecraft F11, or windows that failed/went black).
        fn resolve_game_target(&self, s: &Settings, game: Option<&procs::Game>) -> (Option<procs::Game>, Option<(u32, String)>) {
            if s.source != Source::Game {
                return (None, None);
            }
            let Some(g) = game else {
                return (None, None);
            };
            let fs = sys::win_is_fullscreen(g.win.hwnd);
            let mut failed_g = self.gfx_failed.lock().unwrap();
            // If window capture previously failed ONLY while fullscreen, allow window capture again once it exits fullscreen
            if *failed_g == Some(g.win.hwnd) && !fs && procs::needs_monitor_in_fullscreen(&g.win.exe) {
                *failed_g = None;
            }
            let use_mon = *failed_g == Some(g.win.hwnd) || (fs && procs::needs_monitor_in_fullscreen(&g.win.exe));
            drop(failed_g);
            if use_mon {
                let mon_idx = sys::monitor_index_for_hwnd(g.win.hwnd).unwrap_or(s.monitor);
                let lbl = if fs { format!("{} (fullscreen)", g.name) } else { format!("{} (screen)", g.name) };
                (None, Some((mon_idx, lbl)))
            } else {
                (Some(g.clone()), None)
            }
        }

        /// Called when game detection changes. Restarts only if the capture target actually moved.
        pub fn on_detection(&self) {
            let s = self.settings.lock().unwrap().clone();
            if s.source != Source::Game && !s.game_only {
                return;
            }
            let game = procs::state().lock().unwrap().game.clone();
            let (win_target, mon_target) = self.resolve_game_target(&s, game.as_ref());
            let want = win_target.as_ref().map(|g| g.win.hwnd).unwrap_or(0);
            let want_size = win_target.as_ref().map(|g| pack_size(g.win.w, g.win.h)).unwrap_or(0);
            let want_mon = mon_target.as_ref().map(|(m, _)| *m).unwrap_or(u32::MAX);
            let waiting = *self.state.lock().unwrap() == State::WaitingForGame;
            let cur = self.target.load(Ordering::SeqCst);
            let cur_mon = self.target_game_mon.load(Ordering::SeqCst);
            let has_game = game.is_some();
            // game_only: waiting but a game appeared, or recording but the game is gone
            let game_only_flip = s.game_only && waiting == has_game;
            let target_moved = s.source == Source::Game && (want != cur || want_mon != cur_mon);
            // The window capture's frame size is fixed when it starts. If the game window then changes
            // size (launches small and gets maximized, goes fullscreen, changes resolution) the picture
            // gets squeezed into the old frame, pinned top-left with black bars. Start over at the new
            // size. Ignore minimized windows (Windows reports a tiny rect for those) and tiny jitter.
            let resized = s.source == Source::Game && want != 0 && want == cur && size_changed(self.target_size.load(Ordering::SeqCst), want_size);
            if game_only_flip || target_moved || resized {
                self.restart();
            }
        }

        pub fn restart(&self) {
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.kill_child();
        }

        pub fn shutdown(&self) {
            self.shutting_down.store(true, Ordering::SeqCst);
            self.kill_child();
            // closing normally right as a capture starts isn't a crash
            crate::native::start_settled();
        }

        fn kill_child(&self) {
            if let Some(c) = self.child.lock().unwrap().as_mut() {
                let _ = c.kill();
            }
            if let Some(st) = self.native_stop.lock().unwrap().as_ref() {
                st.store(true, Ordering::SeqCst);
            }
        }

        fn set_state(&self, s: State) {
            *self.state.lock().unwrap() = s;
        }

        fn wait_gen(&self, gen_: u64, ms: u64) {
            let t = Instant::now();
            while t.elapsed() < Duration::from_millis(ms)
                && self.generation.load(Ordering::SeqCst) == gen_
                && !self.shutting_down.load(Ordering::SeqCst)
            {
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        fn supervise(self: Arc<Self>) {
            let mut failures = 0u32;
            let mut trouble: Option<String> = None;
            let mut prev_gen = u64::MAX;
            loop {
                if self.shutting_down.load(Ordering::SeqCst) {
                    return;
                }
                let gen_ = self.generation.load(Ordering::SeqCst);
                let s = self.settings.lock().unwrap().clone();
                // Keep the last known encoder label visible during quick retries so the UI doesn't
                // flash back and forth between "detecting" and the encoder name.
                {
                    let mut inf = self.info.lock().unwrap();
                    let prev_enc = inf.encoder.clone();
                    *inf = Info::default();
                    inf.encoder = prev_enc;
                }
                // a deliberate restart (settings / source change) starts a fresh buffer;
                // a capture loss keeps it and the next session is stitched on
                if s.paused {
                    self.ring.lock().unwrap().clear();
                    self.prev.lock().unwrap().clear();
                    *self.layout.lock().unwrap() = None;
                } else if gen_ != prev_gen {
                    // new capture setup (game switch, resize, settings): keep what we have for stitching
                    self.archive_session(s.buffer_secs);
                    *self.layout.lock().unwrap() = None;
                }
                prev_gen = gen_;
                if s.paused {
                    self.set_state(State::Paused);
                    self.wait_gen(gen_, u64::MAX);
                    continue;
                }
                let game = procs::state().lock().unwrap().game.clone();
                if s.game_only && game.is_none() {
                    self.target.store(0, Ordering::SeqCst);
                    self.target_game_mon.store(u32::MAX, Ordering::SeqCst);
                    self.set_state(State::WaitingForGame);
                    self.wait_gen(gen_, u64::MAX);
                    continue;
                }
                let Some(ffmpeg) = sys::ffmpeg_path() else {
                    // first launch: fetch FFmpeg (one time, about 88 MB). Why the last try failed stays on
                    // show until the next one gets somewhere
                    let show = |done, total, trouble: &Option<String>| self.set_state(State::Setup { done, total, trouble: trouble.clone() });
                    show(0, 0, &trouble);
                    trouble = sys::download_engine(|done, total| show(done, total, if done > 0 { &None } else { &trouble })).err();
                    if trouble.is_some() {
                        show(0, 0, &trouble);
                        self.wait_gen(gen_, 10_000);
                    }
                    continue;
                };
                self.set_state(State::Starting);
                // A saved "libx264" from an older version (or a failed probe) is never trusted across launches:
                // look for a hardware encoder again each time Ferrocap starts.
                let failed_list = FAILED_ENCODERS.lock().unwrap().clone();
                let saved = s
                    .encoder
                    .clone()
                    .filter(|e| e != "libx264" || CPU_THIS_SESSION.load(Ordering::SeqCst))
                    .filter(|e| !failed_list.contains(e));
                let encoder = match (s.encoder_pref.codec(), saved) {
                    (Some(forced), _) => {
                        // If a forced GPU encoder (e.g. h264_amf on RX 6600) failed repeatedly in direct mode,
                        // fall back to its "+mem" variant (still the same GPU encoder!) instead of looping.
                        if failed_list.iter().any(|x| x == forced) && matches!(forced, "h264_amf" | "h264_nvenc" | "h264_qsv") {
                            format!("{forced}+mem")
                        } else {
                            forced.to_string()
                        }
                    }
                    (None, Some(e)) => e,
                    (None, None) => {
                        let e = detect_encoder_skipping(&ffmpeg, s.monitor, &failed_list);
                        self.settings.lock().unwrap().encoder = Some(e.clone());
                        CPU_THIS_SESSION.store(e == "libx264", Ordering::SeqCst);
                        crate::app::on_encoder_detected(&e);
                        e
                    }
                };
                let (window, mon_override) = self.resolve_game_target(&s, game.as_ref());
                self.target.store(window.as_ref().map(|g| g.win.hwnd).unwrap_or(0), Ordering::SeqCst);
                self.target_game_mon.store(mon_override.as_ref().map(|(m, _)| *m).unwrap_or(u32::MAX), Ordering::SeqCst);
                self.target_size.store(window.as_ref().map(|g| pack_size(g.win.w, g.win.h)).unwrap_or(0), Ordering::SeqCst);
                let native_before = NATIVE_FAILED.load(Ordering::SeqCst);
                let started = Instant::now();
                let err = self.run_once(&ffmpeg, &s, &encoder, window.as_ref(), mon_override.as_ref(), gen_);
                if self.generation.load(Ordering::SeqCst) != gen_ || self.shutting_down.load(Ordering::SeqCst) {
                    failures = 0;
                    continue;
                }
                // Automatic fullscreen black-screen fallback or reshape: restart cleanly right away
                if matches!(err.as_deref(), Some("black_window_fullscreen") | Some("the game's picture changed size")) {
                    failures = 0;
                    self.wait_gen(gen_, 50);
                    continue;
                }
                // Native just tripped its fallback switch -> immediately try FFmpeg without backoff
                if !native_before && NATIVE_FAILED.load(Ordering::SeqCst) {
                    failures = 0;
                    continue;
                }
                if started.elapsed() > Duration::from_secs(20) {
                    failures = 0;
                }
                failures += 1;
                // FFmpeg encoder failed 3 times quickly without running healthily: blacklist it for this
                // session and step down to the next working encoder (e.g. h264_amf -> h264_amf+mem -> h264_mf -> libx264)
                // instead of looping forever on a broken encoder!
                if !native_wanted(&s) && failures >= 3 && encoder != "libx264" {
                    let mut fl = FAILED_ENCODERS.lock().unwrap();
                    if !fl.contains(&encoder) {
                        log::warn!("encoder {encoder} failed repeatedly, switching to fallback");
                        fl.push(encoder.clone());
                        drop(fl);
                        if s.encoder_pref.codec().is_none() {
                            self.settings.lock().unwrap().encoder = None;
                        }
                        failures = 0;
                        continue;
                    }
                }
                self.set_state(State::Error(err.unwrap_or_else(|| "capture stopped".into())));
                // capture losses (alt-tab, fullscreen mode switch) are routine: come back fast
                self.wait_gen(gen_, if failures <= 4 { 150 } else { 500 * failures.min(10) as u64 });
            }
        }

        fn run_once(&self, ffmpeg: &Path, s: &Settings, encoder: &str, game: Option<&procs::Game>, mon_override: Option<&(u32, String)>, gen_: u64) -> Option<String> {
            let mons = sys::monitors();
            let mon_idx = mon_override.map(|(m, _)| *m).unwrap_or(s.monitor);
            let mon = mons.get(mon_idx as usize).copied().unwrap_or(mons[0]);
            // CPU encoding at 120/144 fps eats several cores and still drops frames, and the "+mem" paths
            // copy every frame through system memory: cap both at 60
            let mut s = s.clone();
            if !native_wanted(&s) && (encoder == "libx264" || encoder.ends_with("+mem") || encoder == "h264_mf") {
                s.fps = s.fps.min(60);
            }
            // integrated graphics (Quick Sync) and Windows' fallback encoder fall behind at 144/240 fps:
            // the capture then pads with copies ("More than 10000 frames duplicated") and everything lags
            if !native_wanted(&s) && matches!(codec(encoder), "h264_qsv" | "h264_mf") {
                s.fps = s.fps.min(120);
            }
            let s = &s;
            let (w, h, source_label, video_src) = match game {
                Some(g) => (
                    (g.win.w.max(2) as u32) & !1,
                    (g.win.h.max(2) as u32) & !1,
                    format!("{} window", g.name),
                    format!(
                        "gfxcapture=hwnd={}:max_framerate={}:capture_cursor={}:resize_mode=scale_aspect:width=-2:height=-2",
                        g.win.hwnd,
                        // twice the clip's rate, like the screen capture: asked for exactly the clip's rate,
                        // window capture missed frames (Roblox: ~47 of its 60 fps reached the clip; at twice
                        // the rate, all 60)
                        capture_rate(mon.hz, s.fps),
                        s.show_cursor as u8
                    ),
                ),
                None => (
                    (mon.w.max(2) as u32) & !1,
                    (mon.h.max(2) as u32) & !1,
                    match mon_override {
                        Some((_, lbl)) => lbl.clone(),
                        None if mons.len() > 1 => format!("Screen {}", mon_idx + 1),
                        None => "Whole screen".to_string(),
                    },
                    // Sample at the monitor's refresh rate (never below the clip's frame rate) and let ffmpeg keep
                    // the newest frame for each output slot. Asked for exactly the clip's rate, the screen
                    // capture missed its slots and ffmpeg filled them with copies: a "240 fps" clip was ~46%
                    // repeated frames, which looks choppy. (Measured: 120 fps on a 280 Hz screen went from 26%
                    // copies to 3%.)
                    format!(
                        "ddagrab=output_idx={}:framerate={}:draw_mouse={}:dup_frames={}",
                        mon_idx,
                        capture_rate(mon.hz, s.fps),
                        s.show_cursor as u8,
                        // FC_NODUP=1 (troubleshooting): only real new screen frames, no fill-in copies
                        std::env::var_os("FC_NODUP").is_none() as u8
                    ),
                ),
            };
            let kbps = s.video_kbps(w, h);
            let fps = s.fps;

            // ---- Ferrocap's own capture + GPU encoder (see `native`); ffmpeg's capture is the fallback
            let mut native_sess: Option<crate::native::Session> = None;
            if native_wanted(s) {
                // fresh troubleshooting log for this session (the native capture appends to it)
                let _ = std::fs::create_dir_all(crate::settings::cache_dir());
                let _ = std::fs::write(crate::settings::cache_dir().join("capture.log"), format!("native capture, {w}x{h} up to {fps} fps, {kbps} kbps\n"));
                let mut audio_srcs = Vec::new();
                if s.desktop_audio {
                    audio_srcs.push((audio::Source::System, "System".to_string()));
                }
                for a in s.app_tracks.iter().filter(|a| a.enabled) {
                    audio_srcs.push((audio::Source::App(a.exe.clone()), a.label.clone()));
                }
                if s.mic {
                    audio_srcs.push((audio::Source::Mic(s.mic_device.clone()), "Mic".to_string()));
                }
                let p = crate::native::Params {
                    hwnd: game.map(|g| g.win.hwnd as isize),
                    monitor: (mon.x, mon.y, mon.w, mon.h),
                    w,
                    h,
                    fps,
                    kbps,
                    quality: s.quality,
                    custom_bitrate: s.bitrate_mbps > 0,
                    encoder_pref: s.encoder_pref,
                    cursor: s.show_cursor,
                    audio: audio_srcs,
                    // while recording, keep the recording's frame size: a different one would split the
                    // recording into another file
                    fixed: self.rec.lock().unwrap().as_ref().and_then(|r| r.size),
                };
                // if a driver takes Ferrocap down while this starts, the next launch knows (see native::probe_ok)
                crate::native::start_pending();
                // test hook: the sandbox can make the first start fail
                static FAIL_ONCE: AtomicBool = AtomicBool::new(true);
                let fail = crate::sandbox().is_some() && std::env::var_os("FC_FAIL_ONCE").is_some() && FAIL_ONCE.swap(false, Ordering::SeqCst);
                match if fail { Err("test failure".to_string()) } else { crate::native::start(p) } {
                    Ok(sess) => {
                        native_sess = Some(sess);
                        // ran for a few seconds without taking Ferrocap down: settled
                        std::thread::spawn(|| {
                            std::thread::sleep(Duration::from_secs(6));
                            crate::native::start_ok();
                        });
                    }
                    Err(e) => {
                        crate::native::start_settled();
                        // this PC / driver can't: ffmpeg's capture for the rest of this launch
                        log::warn!("native capture unavailable, using ffmpeg: {e}");
                        native_failed();
                    }
                }
            }

            // the native capture sizes the clip to what the game really draws
            let (w, h) = native_sess.as_ref().map(|n| (n.w, n.h)).unwrap_or((w, h));

            // ---- audio inputs
            let pid = std::process::id();
            let mut inputs: Vec<AudioInput> = Vec::new();
            let mut a: Vec<String> = Vec::new();
            let mut tracks: Vec<String> = Vec::new();
            if let Some(sess) = &native_sess {
                tracks = sess.tracks.clone();
            } else {
            let mut add = |src: audio::Source, name: String| {
                let pipe = format!(r"\\.\pipe\ferrocap-{pid}-{gen_}-{}", inputs.len());
                match audio::start(src, name, pipe) {
                    Ok(a) => inputs.push(a),
                    Err(e) => eprintln!("audio: {e}"),
                }
            };
            if s.desktop_audio {
                add(audio::Source::System, "System".into());
            }
            for a in s.app_tracks.iter().filter(|a| a.enabled) {
                add(audio::Source::App(a.exe.clone()), a.label.clone());
            }
            if s.mic {
                add(audio::Source::Mic(s.mic_device.clone()), "Mic".into());
            }

            let mut arg = |x: &str| a.push(x.to_string());
            // FC_FFSTATS=1: progress lines (speed, frames) into capture.log, for troubleshooting
            let stats = std::env::var_os("FC_FFSTATS").is_some();
            for x in ["-hide_banner", if stats { "-stats" } else { "-nostats" }, "-stats_period", "2", "-loglevel", "warning", "-nostdin", "-f", "lavfi", "-i"] {
                arg(x);
            }
            arg(&video_src);
            for inp in &inputs {
                for x in ["-thread_queue_size", "1024", "-f", "f32le", "-ac", "2", "-ar", "48000", "-i"] {
                    arg(x);
                }
                arg(&inp.pipe);
            }

            let vfilter = video_filter(encoder);
            let mut fc: Vec<String> = Vec::new();
            // screen capture runs at the monitor's rate: pick frames down to the clip's rate first, so the
            // copies to system memory (+mem / CPU paths) only happen for frames that are kept
            let pick = if capture_rate(mon.hz, fps) > fps && std::env::var_os("FC_NODUP").is_none() { Some(format!("fps={fps}")) } else { None };
            let chain: Vec<String> = pick.into_iter().chain(vfilter.map(String::from)).collect();
            let vlabel = if !chain.is_empty() {
                fc.push(format!("[0:v]{}[v]", chain.join(",")));
                "[v]".to_string()
            } else {
                "0:v".to_string()
            };
            // Track 1 is always "what you heard": System+Mic mixed when both exist.
            let mut amaps: Vec<String> = Vec::new();
            let sys_idx = inputs.iter().position(|i| i.name == "System");
            let mic_idx = inputs.iter().position(|i| i.name == "Mic");
            if let (Some(si), Some(mi)) = (sys_idx, mic_idx) {
                fc.push(format!("[{}:a][{}:a]amix=inputs=2:duration=longest:normalize=0[mix]", si + 1, mi + 1));
                amaps.push("[mix]".into());
                tracks.push("Mix".into());
            }
            for (i, inp) in inputs.iter().enumerate() {
                amaps.push(format!("{}:a", i + 1));
                tracks.push(inp.name.clone());
            }
            if !fc.is_empty() {
                arg("-filter_complex");
                arg(&fc.join(";"));
            }
            arg("-map");
            arg(&vlabel);
            for m in &amaps {
                arg("-map");
                arg(m);
            }
            let k = kbps.to_string() + "k";
            let max = (kbps * 3 / 2).to_string() + "k";
            let buf = (kbps * 2).to_string() + "k";
            let g = fps.to_string();
            // encoder effort: from the pixel rate, plus any step-ups this setup needed earlier (see below)
            {
                let key = (w, h, fps, encoder.to_string(), s.quality as u8, s.bitrate_mbps);
                let mut last = self.speed_key.lock().unwrap();
                if last.as_ref() != Some(&key) {
                    self.speed_boost.store(0, Ordering::SeqCst);
                    *last = Some(key);
                }
            }
            let speed = (speed_tier(w, h, fps) as u32 + self.speed_boost.load(Ordering::SeqCst)).min(3) as u8;
            let mut ea = encoder_args(encoder, &k, &max, &buf, &g, true, s.quality, fps, speed);
            if s.bitrate_mbps > 0 {
                apply_custom_bitrate(&mut ea, encoder, &k);
            }
            for x in ea {
                arg(&x);
            }
            for x in ["-fps_mode", "cfr", "-r", &g] {
                arg(x);
            }
            if !amaps.is_empty() {
                for x in ["-c:a", "aac", "-b:a", "192k", "-ar", "48000", "-ac", "2"] {
                    arg(x);
                }
            }
            for x in ["-max_interleave_delta", "500000", "-f", "mpegts", "-flush_packets", "1", "-muxdelay", "0", "-muxpreload", "0", "pipe:1"] {
                arg(x);
            }
            } // (ffmpeg capture)
            let encoder_id = native_sess.as_ref().map(|n| n.encoder.clone()).unwrap_or_else(|| encoder.to_string());
            let n_inputs = native_sess.as_ref().map(|n| n.levels.len()).unwrap_or(inputs.len());

            {
                let layout = (w, h, n_inputs, encoder_id.clone(), fps, video_src.clone());
                let mut last = self.layout.lock().unwrap();
                // while recording, only a real format change (size, tracks, encoder, fps) starts a new file:
                // switching between the game window and the screen at the same size continues the same one
                let recording = self.rec.lock().unwrap().is_some();
                let same_format = last.as_ref().is_some_and(|l| (l.0, l.1, l.2, &l.3, l.4) == (w, h, n_inputs, &encoder_id, fps));
                let keep = last.as_ref() == Some(&layout) || (recording && same_format);
                if !keep {
                    self.archive_session(s.buffer_secs);
                    // different size / source / audio tracks: a recording continues in a new file
                    if let Some(r) = self.rec.lock().unwrap().as_mut() {
                        r.next_part(tracks.clone());
                    }
                }
                self.ring.lock().unwrap().begin_session(keep);
                if std::env::var("FERROCAP_DUMP").is_ok() {
                    use std::io::Write as _;
                    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::env::temp_dir().join("fc_session.log")) {
                        let _ = writeln!(f, "keep={keep} new={:?} old={:?}", layout, last);
                    }
                }
                *last = Some(layout);
            }
            let mut stderr = None;
            let mut stdout: Box<dyn Read + Send> = if let Some(sess) = native_sess.as_mut() {
                *self.native_stop.lock().unwrap() = Some(sess.stop.clone());
                Box::new(sess.reader.take().unwrap())
            } else {
                let mut cmd = sys::quiet(ffmpeg);
                {
                    use std::os::windows::process::CommandExt;
                    // above normal: its work is light (the GPU encodes), but below-normal let a busy game
                    // starve it and the capture fell behind
                    cmd.creation_flags(sys::CREATE_NO_WINDOW | sys::ABOVE_NORMAL);
                }
                cmd.args(&a).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => return Some(format!("could not start ffmpeg: {e}")),
                };
                sys::adopt_child(&child);
                let out = child.stdout.take().unwrap();
                stderr = child.stderr.take();
                self.child_pid.store(child.id(), Ordering::SeqCst);
                *self.child.lock().unwrap() = Some(child);
                Box::new(out)
            };
            // a restart requested while the capture was starting would otherwise be lost
            if self.generation.load(Ordering::SeqCst) != gen_ || self.shutting_down.load(Ordering::SeqCst) {
                self.kill_child();
            }
            *self.meta.lock().unwrap() = Some((w, h, tracks.clone(), fps));
            *self.info.lock().unwrap() = Info {
                encoder: encoder_id.clone(),
                width: w,
                height: h,
                fps,
                kbps,
                tracks,
                source: source_label,
                levels: match &native_sess {
                    Some(n) => n.levels.iter().map(|l| Level { name: l.name.clone(), level: l.level.clone(), live: l.live.clone() }).collect(),
                    None => inputs.iter().map(|i| Level { name: i.name.clone(), level: i.level.clone(), live: i.live.clone() }).collect(),
                },
            };

            let err_lines = Arc::new(Mutex::new(Vec::<String>::new()));
            let el = err_lines.clone();
            // 1 = "More than 1000 frames duplicated", 2 = "More than 10000": the encoder is falling behind
            let dups = Arc::new(AtomicU32::new(0));
            let dups2 = dups.clone();
            let err_thread = stderr.map(|mut stderr| std::thread::spawn(move || {
                let mut s = String::new();
                // keep a log of the last capture session for troubleshooting
                let log = crate::settings::cache_dir().join("capture.log");
                let _ = std::fs::create_dir_all(crate::settings::cache_dir());
                let mut f = std::fs::File::create(&log).ok();
                let mut buf = [0u8; 4096];
                loop {
                    match stderr.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Some(f) = f.as_mut() {
                                let _ = f.write_all(&buf[..n]);
                            }
                            let chunk = String::from_utf8_lossy(&buf[..n]);
                            if chunk.contains("frames duplicated") {
                                dups2.store(if chunk.contains("More than 10000") { 2 } else { 1 }.max(dups2.load(Ordering::SeqCst)), Ordering::SeqCst);
                            }
                            if s.len() < 64 * 1024 {
                                s.push_str(&String::from_utf8_lossy(&buf[..n]));
                            }
                        }
                    }
                }
                *el.lock().unwrap() = s.lines().map(|l| l.to_string()).collect();
            }));

            let mut buf = vec![0u8; 64 * 1024];
            let mut carry: Vec<u8> = Vec::with_capacity(TS * 2);
            let mut first = true;
            let spawned = Instant::now();
            let native_frames = native_sess.as_ref().map(|n| n.frames.clone());
            let mut wd_frames = 0u64;
            let mut wd_pts = u64::MAX;
            let mut wd_at = Instant::now();
            let mut wd_keyframes = 0u32;
            loop {
                let n = match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                if first {
                    first = false;
                    self.set_state(State::Recording);

                    if std::env::var("FERROCAP_DUMP").is_ok() {
                        use std::io::Write as _;
                        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::env::temp_dir().join("fc_session.log")) {
                            let r = self.ring.lock().unwrap();
                            let _ = writeln!(f, "first data after {:?}, ring chunks={} latest={} join={:?}", spawned.elapsed(), r.chunks.len(), r.latest, r.join);
                        }
                    }
                }
                // Whole-screen capture delivers frames at a steady rate, so ffmpeg padding with copies means
                // the encoder can't keep up on this PC: step the encoder up a speed level and restart.
                // (Window capture only gets a frame when the game draws one, so copies are normal there.)
                // Only at high pixel rates (1080p240, 1440p120 and up), and one step at most: below that the
                // encoder is never the bottleneck (copies there mean a busy GPU, which a lighter encoder
                // mode doesn't fix).
                let d = dups.load(Ordering::SeqCst);
                if game.is_none() && speed_tier(w, h, fps) >= 1 && (d >= 2 || (d == 1 && spawned.elapsed() < Duration::from_secs(120))) && self.speed_boost.load(Ordering::SeqCst) < 1 {
                    let b = self.speed_boost.fetch_add(1, Ordering::SeqCst) + 1;
                    log::warn!("encoder falling behind at {w}x{h} {fps} fps ({encoder}): faster encoder mode, step {b}");
                    self.restart();
                    break;
                }
                let max_secs = self.buffer_secs.load(Ordering::Relaxed);
                let mut ring = self.ring.lock().unwrap();
                let mut rec = self.rec.lock().unwrap();
                let mut data: &[u8] = &buf[..n];
                if !carry.is_empty() {
                    let need = TS - carry.len();
                    let take = need.min(data.len());
                    carry.extend_from_slice(&data[..take]);
                    data = &data[take..];
                    if carry.len() == TS {
                        if carry[0] == 0x47 {
                            ring.push_packet(&carry, max_secs, rec.as_mut());
                        }
                        carry.clear();
                    }
                }
                let mut i = 0;
                while i + TS <= data.len() {
                    if data[i] != 0x47 {
                        i += 1;
                        continue;
                    }
                    ring.push_packet(&data[i..i + TS], max_secs, rec.as_mut());
                    i += TS;
                }
                carry.extend_from_slice(&data[i..]);
                // watchdog: screen duplication sometimes hangs (fullscreen games, mode switches)
                // while audio keeps flowing. No new video keyframe for 4 s -> restart the capture;
                // the next session is stitched onto this buffer.
                // (native capture: keyframes come by frame count, so a slow game has them further apart;
                // count encoded frames there instead)
                let nf = native_frames.as_ref().map(|f| f.load(Ordering::Relaxed)).unwrap_or(0);
                if ring.last_pts != wd_pts || nf != wd_frames {
                    if ring.last_pts != wd_pts {
                        wd_keyframes += 1;
                    }
                    wd_frames = nf;
                    wd_pts = ring.last_pts;
                    wd_at = Instant::now();
                    if wd_keyframes == 4 {
                        self.gfx_stalls.store(0, Ordering::SeqCst); // healthy session
                    }
                } else if wd_at.elapsed() > Duration::from_millis(2600) && spawned.elapsed() > Duration::from_secs(3) {
                    if let Some(g) = game {
                        // window capture gave nothing twice in a row: use screen capture for this game
                        if self.gfx_stalls.fetch_add(1, Ordering::SeqCst) + 1 >= 2 {
                            *self.gfx_failed.lock().unwrap() = Some(g.win.hwnd);
                            self.gfx_stalls.store(0, Ordering::SeqCst);
                        }
                    }
                    if wd_keyframes <= 1 && !ring.chunks.is_empty() && ring.chunks.len() <= 1 {
                        // this session never really got going: don't keep a frozen frame
                        ring.clear();
                        *self.layout.lock().unwrap() = None;
                    }
                    if std::env::var("FERROCAP_DUMP").is_ok() {
                        use std::io::Write as _;
                        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::env::temp_dir().join("fc_session.log")) {
                            let _ = writeln!(f, "watchdog: video stalled after {:?}, keyframes={wd_keyframes}", spawned.elapsed());
                        }
                    }
                    drop(rec);
                    drop(ring);
                    self.kill_child();
                    break;
                }
            }

            let mut c = self.child.lock().unwrap().take();
            if let Some(c) = c.as_mut() {
                let _ = c.kill();
                let _ = c.wait();
            }
            self.child_pid.store(0, Ordering::SeqCst);
            for i in &inputs {
                i.stop();
            }
            if let Some(t) = err_thread {
                let _ = t.join();
            }
            if let Some(n) = native_sess.take() {
                *self.native_stop.lock().unwrap() = None;
                let e = n.err.lock().unwrap().clone();
                let produced = n.frames.load(Ordering::Relaxed);
                let user_restart = self.generation.load(Ordering::SeqCst) != gen_ || self.shutting_down.load(Ordering::SeqCst);
                drop(n);
                if e.as_deref() == Some("black_window_fullscreen") {
                    if let Some(g) = game {
                        *self.gfx_failed.lock().unwrap() = Some(g.win.hwnd);
                        self.gfx_stalls.store(0, Ordering::SeqCst);
                    }
                    return e;
                }
                if produced >= 30 || spawned.elapsed() >= Duration::from_secs(10) {
                    NATIVE_RUNTIME_FAILS.store(0, Ordering::SeqCst);
                    if produced >= 30 {
                        NATIVE_WORKED.store(true, Ordering::SeqCst);
                    }
                    if spawned.elapsed() >= Duration::from_secs(600) {
                        NATIVE_RETRIES.store(0, Ordering::SeqCst);
                    }
                } else if !user_restart && e.as_deref() != Some("the game's picture changed size") {
                    // Native encoder/converter failed at runtime (or stalled with 0 frames): after 2
                    // consecutive failures fall back cleanly to FFmpeg instead of looping forever.
                    let n_fails = NATIVE_RUNTIME_FAILS.fetch_add(1, Ordering::SeqCst) + 1;
                    if n_fails >= 2 {
                        log::warn!("native capture failed {n_fails}x at runtime ({:?}), falling back to ffmpeg", e);
                        native_failed();
                    }
                }
                return e;
            }
            let lines = err_lines.lock().unwrap().clone();
            lines.into_iter().rev().find(|l| !l.trim().is_empty()).map(|l| tidy_error(&l))
        }

        /// Move the current session's buffer aside (for stitching) and start an empty one.
        fn archive_session(&self, window_secs: u32) {
            let mut ring = self.ring.lock().unwrap();
            let meta = self.meta.lock().unwrap().take();
            let mut prev = self.prev.lock().unwrap();
            match meta {
                Some((w, h, tracks, fps)) if ring.chunks.len() >= 2 && ring.pat.is_some() && ring.pmt.is_some() => {
                    prev.push_back(PrevSession { ring: std::mem::take(&mut *ring), w, h, tracks, fps, ended: Instant::now() });
                }
                _ => ring.clear(),
            }
            // anything that ended longer ago than the buffer can't be in a clip any more
            prev.retain(|p| p.ended.elapsed().as_secs_f32() < window_secs as f32);
            while prev.len() > 4 {
                prev.pop_front();
            }
        }

        /// Which earlier sessions fill `need` more seconds: (index into `prev`, seconds), newest first.
        fn prev_plan(&self, mut need: f32, window_secs: f32) -> Vec<(usize, f32)> {
            let prev = self.prev.lock().unwrap();
            let mut plan = Vec::new();
            for (i, p) in prev.iter().enumerate().rev() {
                if need < 0.75 {
                    break;
                }
                if p.ended.elapsed().as_secs_f32() >= window_secs {
                    continue;
                }
                let take = p.ring.held_secs().min(need);
                if take >= 0.75 {
                    plan.push((i, take));
                    need -= take;
                }
            }
            plan
        }

        pub fn save_clip(&self, dir: &Path, name_hint: Option<String>) -> Saved {
            let secs = self.settings.lock().unwrap().buffer_secs;
            let tracks = self.info.lock().unwrap().tracks.clone();
            let (vw, vh) = { let i = self.info.lock().unwrap(); (i.width, i.height) };
            let stretch = self.settings.lock().unwrap().stretch_169 && vw > 0 && vh > 0 && vw * 9 != vh * 16;
            let (data, held) = {
                let ring = self.ring.lock().unwrap();
                (ring.snapshot(secs), ring.held_secs().min(secs as f32))
            };
            // the current session is shorter than the buffer (just switched game / resized): stitch the
            // missing seconds on from the earlier sessions
            let plan = self.prev_plan(secs as f32 - held, secs as f32);
            if !plan.is_empty() {
                if let Some(d) = &data {
                    return self.save_stitched(dir, name_hint, d, held, &plan);
                }
            }
            let Some(data) = data else {
                let setup = matches!(*self.state.lock().unwrap(), State::Setup { .. });
                return Saved::Err(if setup { "Still downloading FFmpeg" } else { "Nothing buffered yet" }.into());
            };
            if std::env::var("FERROCAP_DUMP").is_ok() {
                if let Ok(mut f) = std::fs::File::create(std::env::temp_dir().join("fc_snapshot.ts")) {
                    let _ = data.write_to(&mut f);
                }
            }
            let Some(ffmpeg) = sys::ffmpeg_path() else {
                return Saved::Err("ffmpeg.exe not found".into());
            };
            if std::fs::create_dir_all(dir).is_err() {
                return Saved::Err(format!("Can't write to {}", dir.display()));
            }
            let stem = format!("Ferrocap_Clip_{}", sys::timestamp());
            let path = sys::unique_path(dir, &stem, "mp4");
            let game = name_hint.map(|n| sys::sanitize_filename(&n)).unwrap_or_default();
            // Ferrocap stores the clip itself (see `mp4`); ffmpeg only when the picture has to be marked as
            // stretched, or for a stream the built-in writer doesn't know
            if !stretch {
                let src = crate::mp4::Source {
                    pmt: &data.pmt,
                    chunks: data.chunks.iter().map(|c| c.as_slice()).collect(),
                    w: vw,
                    h: vh,
                    names: &tracks,
                    title: &game,
                };
                match crate::mp4::write(&src, &path) {
                    Ok((secs, bytes)) => return Saved::Ok { path, secs: secs as f32, bytes },
                    Err(e) => log::warn!("built-in clip writer: {e}; using ffmpeg"),
                }
            }
            let mut cmd = sys::quiet(&ffmpeg);
            cmd.args(["-hide_banner", "-loglevel", "error", "-f", "mpegts", "-i", "pipe:0", "-map", "0", "-c", "copy"]);
            if stretch {
                // 1440x1080 -> shown as 1920x1080: pixels are 4/3 wide. Lossless, players honour it.
                cmd.args(["-aspect", "16:9"]);
                cmd.arg("-bsf:v").arg(format!("h264_metadata=sample_aspect_ratio={}/{}", 16 * vh, 9 * vw));
            }
            for (i, t) in tracks.iter().enumerate() {
                // MP4 keeps per-track names as handler_name (VLC, Premiere, DaVinci show it)
                cmd.arg(format!("-metadata:s:a:{i}")).arg(format!("handler_name={t}"));
                if i == 0 {
                    cmd.arg("-disposition:a:0").arg("default");
                } else {
                    cmd.arg(format!("-disposition:a:{i}")).arg("0");
                }
            }
            cmd.arg("-metadata").arg(format!("title={game}"));
            cmd.args(["-metadata", "comment=Ferrocap"]);
            cmd.args(["-movflags", "+faststart", "-y"]).arg(&path);
            cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => return Saved::Err(e.to_string()),
            };
            sys::adopt_child(&child);
            let mut stdin = child.stdin.take().unwrap();
            let writer = std::thread::spawn(move || {
                let mut w = std::io::BufWriter::with_capacity(512 * 1024, &mut stdin);
                let _ = data.write_to(&mut w);
                let _ = w.flush();
            });
            let out = child.wait_with_output();
            let _ = writer.join();
            match out {
                Ok(o) if o.status.success() => {
                    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    Saved::Ok { path, secs: held, bytes }
                }
                Ok(o) => Saved::Err(tidy_error(String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("remux failed"))),
                Err(e) => Saved::Err(e.to_string()),
            }
        }
    }

    impl Engine {
        /// Start recording into `dir` (the stream that fills the replay buffer is also written to a file).
        pub fn start_recording(&self, dir: &Path, game: Option<String>) -> Result<(), String> {
            let mut rec = self.rec.lock().unwrap();
            if rec.is_some() {
                return Ok(());
            }
            if !matches!(*self.state.lock().unwrap(), State::Recording) {
                return Err("The capture isn't running yet".into());
            }
            std::fs::create_dir_all(dir).map_err(|_| format!("Can't write to {}", dir.display()))?;
            let stem = format!("Ferrocap_Recording_{}", sys::timestamp());
            let part = dir.join(format!(".{stem}.part1.ts"));
            let (tx, h) = Rec::open_part(&part).ok_or_else(|| format!("Can't write to {}", dir.display()))?;
            let tracks = self.info.lock().unwrap().tracks.clone();
            let size = { let i = self.info.lock().unwrap(); (i.width > 0 && i.height > 0).then_some((i.width, i.height)) };
            *rec = Some(Rec {
                size,
                tx: Some(tx),
                writer: Some(h),
                buf: Vec::with_capacity(1 << 20),
                waiting_key: true,
                first_pts: None,
                last_pts: 0,
                part,
                done: Vec::new(),
                dir: dir.to_path_buf(),
                stem,
                tracks,
                game,
            });
            Ok(())
        }

        /// Seconds recorded so far, or None when not recording.
        pub fn recording_secs(&self) -> Option<f32> {
            self.rec.lock().unwrap().as_ref().map(|r| r.secs())
        }

        /// Stop recording: closes the file(s). Turn them into .mp4 with `finish_recording`.
        pub fn stop_recording(&self) -> Option<RecDone> {
            let mut r = self.rec.lock().unwrap().take()?;
            r.close_part();
            Some(RecDone { parts: r.done, dir: r.dir, stem: r.stem, tracks: r.tracks, game: r.game })
        }

        /// A clip made of several capture sessions (different sizes / sources / track layouts): each
        /// part is scaled to the current size (centered, never stretched) and joined, then encoded on
        /// the GPU. Slower than the lossless copy, so only used when the buffer really spans sessions.
        fn save_stitched(&self, dir: &Path, name_hint: Option<String>, cur: &Snapshot, cur_held: f32, plan: &[(usize, f32)]) -> Saved {
            let Some((w, h, cur_tracks, fps)) = self.meta.lock().unwrap().clone() else {
                return Saved::Err("Nothing buffered yet".into());
            };
            // parts oldest first: (snapshot, audio track count)
            let mut parts: Vec<(Snapshot, usize)> = Vec::new();
            let mut total = cur_held;
            {
                let prev = self.prev.lock().unwrap();
                for &(i, take) in plan.iter().rev() {
                    if let Some(d) = prev.get(i).and_then(|p| p.ring.snapshot(take.ceil() as u32).map(|d| (d, p.tracks.len()))) {
                        parts.push(d);
                        total += take;
                    }
                }
            }
            parts.push((Snapshot { pat: cur.pat, pmt: cur.pmt, chunks: cur.chunks.clone() }, cur_tracks.len()));
            let Some(ffmpeg) = sys::ffmpeg_path() else {
                return Saved::Err("ffmpeg.exe not found".into());
            };
            if std::fs::create_dir_all(dir).is_err() {
                return Saved::Err(format!("Can't write to {}", dir.display()));
            }
            let tmp = std::env::temp_dir();
            let mut files = Vec::new();
            for (i, (d, _)) in parts.iter().enumerate() {
                let f = tmp.join(format!("ferrocap-part-{}-{i}.ts", std::process::id()));
                let ok = std::fs::File::create(&f)
                    .and_then(|file| {
                        let mut bw = std::io::BufWriter::with_capacity(512 * 1024, file);
                        d.write_to(&mut bw)?;
                        bw.flush()
                    })
                    .is_ok();
                if !ok {
                    return Saved::Err("Couldn't write a temporary file".into());
                }
                files.push(f);
            }
            let k = parts.iter().map(|p| p.1).min().unwrap_or(0); // audio tracks every part has
            let (w, h, fps) = (w & !1, h & !1, fps.max(1));
            let mut fc = String::new();
            let mut cat = String::new();
            for i in 0..parts.len() {
                fc.push_str(&format!(
                    "[{i}:v:0]setpts=PTS-STARTPTS,scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={fps},format=nv12[v{i}];"
                ));
                cat.push_str(&format!("[v{i}]"));
                for t in 0..k {
                    fc.push_str(&format!("[{i}:a:{t}]asetpts=PTS-STARTPTS,aresample=48000:async=1[a{i}_{t}];"));
                    cat.push_str(&format!("[a{i}_{t}]"));
                }
            }
            fc.push_str(&cat);
            fc.push_str(&format!("concat=n={}:v=1:a={k}[vout]", parts.len()));
            for t in 0..k {
                fc.push_str(&format!("[aout{t}]"));
            }
            let s = self.settings.lock().unwrap().clone();
            let enc = s.encoder_pref.codec().map(String::from).or(s.encoder.clone()).unwrap_or_else(|| "libx264".into());
            let kbps = s.video_kbps(w, h);
            let (kb, max, buf, gop) = (format!("{kbps}k"), format!("{}k", kbps * 3 / 2), format!("{}k", kbps * 2), fps.to_string());
            let stem = format!("Ferrocap_Clip_{}", sys::timestamp());
            let path = sys::unique_path(dir, &stem, "mp4");
            let game = name_hint.map(|n| sys::sanitize_filename(&n)).unwrap_or_default();
            let mut cmd = sys::quiet(&ffmpeg);
            cmd.args(["-hide_banner", "-loglevel", "error"]);
            for f in &files {
                cmd.args(["-f", "mpegts", "-i"]).arg(f);
            }
            cmd.arg("-filter_complex").arg(&fc).args(["-map", "[vout]"]);
            for t in 0..k {
                cmd.arg("-map").arg(format!("[aout{t}]"));
            }
            cmd.args(encoder_args(&enc, &kb, &max, &buf, &gop, false, s.quality, fps, 0));
            if k > 0 {
                cmd.args(["-c:a", "aac", "-b:a", "192k"]);
            }
            for (i, t) in cur_tracks.iter().take(k).enumerate() {
                cmd.arg(format!("-metadata:s:a:{i}")).arg(format!("handler_name={t}"));
                cmd.arg(format!("-disposition:a:{i}")).arg(if i == 0 { "default" } else { "0" });
            }
            cmd.arg("-metadata").arg(format!("title={game}"));
            cmd.args(["-metadata", "comment=Ferrocap"]);
            cmd.args(["-movflags", "+faststart", "-y"]).arg(&path);
            cmd.args(["-progress", "pipe:1", "-nostats"]);
            cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            crate::app::hud_set(crate::app::HudPhase::Working { title: "Rendering clip".into(), detail: "Joining the last game and this one".into(), progress: Some(0.0) });
            let out = match cmd.spawn() {
                Ok(mut c) => {
                    sys::adopt_child(&c);
                    let stdout = c.stdout.take();
                    let total_s = total.max(0.1) as f64;
                    let reader = std::thread::spawn(move || {
                        use std::io::BufRead;
                        if let Some(o) = stdout {
                            for line in std::io::BufReader::new(o).lines().map_while(Result::ok) {
                                if let Some(v) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) {
                                    crate::app::hud_progress((v / 1e6 / total_s) as f32);
                                }
                            }
                        }
                    });
                    let r = c.wait_with_output();
                    let _ = reader.join();
                    r
                }
                Err(e) => Err(e),
            };
            for f in &files {
                let _ = std::fs::remove_file(f);
            }
            match out {
                Ok(o) if o.status.success() => {
                    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    Saved::Ok { path, secs: total.min(s.buffer_secs as f32), bytes }
                }
                Ok(o) => {
                    let e = String::from_utf8_lossy(&o.stderr).to_string();
                    log::warn!("stitched clip failed: {}", e.lines().rev().take(4).collect::<Vec<_>>().join(" | "));
                    Saved::Err(tidy_error(e.lines().last().unwrap_or("saving failed")))
                }
                Err(e) => Saved::Err(e.to_string()),
            }
        }
    }

    /// Set when the native capture couldn't start or failed repeatedly on this PC: ffmpeg's capture until
    /// Ferrocap restarts (or the user changes encoder preference).
    static NATIVE_FAILED: AtomicBool = AtomicBool::new(false);
    static NATIVE_RUNTIME_FAILS: AtomicU32 = AtomicU32::new(0);
    /// FFmpeg encoders that failed repeatedly at runtime during this launch (never re-selected in a loop).
    static FAILED_ENCODERS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    /// The native capture has recorded frames since Ferrocap started, so this PC can do it.
    static NATIVE_WORKED: AtomicBool = AtomicBool::new(false);
    static NATIVE_RETRIES: AtomicU32 = AtomicU32::new(0);

    /// Use ffmpeg's capture for now, and try the native one again later. A locked screen, a sleeping
    /// monitor or a driver reset makes it fail for a moment; Ferrocap often runs for days, and used to stay
    /// on the heavier path (even CPU encoding) until it was restarted.
    fn native_failed() {
        NATIVE_FAILED.store(true, Ordering::SeqCst);
        let n = NATIVE_RETRIES.fetch_add(1, Ordering::SeqCst) as usize;
        if n >= 3 && !NATIVE_WORKED.load(Ordering::SeqCst) {
            return; // it never worked here: this PC can't
        }
        let wait = if crate::sandbox().is_some() { 5 } else { [60, 300, 900, 1800, 3600][n.min(4)] };
        std::thread::Builder::new()
            .name("native-retry".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs(wait));
                let engine = &crate::app::core().engine;
                // never in the middle of a recording (it would be split)
                while engine.rec.lock().unwrap().is_some() {
                    std::thread::sleep(Duration::from_secs(20));
                }
                if !NATIVE_FAILED.load(Ordering::SeqCst) || engine.shutting_down.load(Ordering::SeqCst) {
                    return;
                }
                log::warn!("trying the native capture again");
                if !FAILED_ENCODERS.lock().unwrap().is_empty() {
                    engine.settings.lock().unwrap().encoder = None;
                }
                reset_encoder_fallbacks();
                engine.restart(); // the buffer so far is kept and stitched on
            })
            .ok();
    }

    pub fn reset_encoder_fallbacks() {
        NATIVE_FAILED.store(false, Ordering::SeqCst);
        NATIVE_RUNTIME_FAILS.store(0, Ordering::SeqCst);
        FAILED_ENCODERS.lock().unwrap().clear();
    }

    /// Use Ferrocap's own capture (see `native`)? Not when the CPU encoder is forced, when it failed this
    /// launch, when no matching hardware MFT exists for the chosen preference, or with FC_LEGACY=1.
    fn native_wanted(s: &Settings) -> bool {
        s.encoder_pref != crate::settings::EncoderPref::Cpu
            && !NATIVE_FAILED.load(Ordering::SeqCst)
            && std::env::var_os("FC_LEGACY").is_none()
            && crate::native::available_for(s.encoder_pref).is_some()
    }

    /// The ffmpeg encoder behind an encoder id. "h264_amf+mem" is AMF fed through system memory
    /// (see `video_filter`); everything else is the ffmpeg name itself.
    pub fn codec(encoder: &str) -> &str {
        encoder.split('+').next().unwrap_or(encoder)
    }

    /// Filter between the captured D3D11 frames and the encoder.
    pub fn video_filter(encoder: &str) -> Option<&'static str> {
        match encoder {
            "h264_qsv" => Some("hwmap=derive_device=qsv,format=qsv"),
            "libx264" => Some("hwdownload,format=bgra"),
            // "+mem": the GPU encoder can't take frames from the capture's D3D11 device (seen with AMF
            // on AMD RX 6000/7000 PCs, and on laptops where another GPU drives the screen). Download and
            // convert to NV12 for AMF/QSV/MF so every AMD/Intel/Windows driver accepts it reliably.
            "h264_nvenc+mem" => Some("hwdownload,format=bgra"),
            "h264_amf+mem" | "h264_qsv+mem" | "h264_mf" => Some("hwdownload,format=bgra,format=nv12"),
            _ => None,
        }
    }

    /// How often the screen is sampled for a clip of `fps`: twice the clip's rate (enough to never miss a
    /// frame slot, which is what made clips choppy), but no more than the monitor shows; sampling every
    /// refresh of a 280 Hz screen for a 60 fps clip only cost GPU time.
    pub fn capture_rate(monitor_hz: u32, fps: u32) -> u32 {
        if monitor_hz == 0 {
            return fps;
        }
        // From 120 fps up, sample every refresh (up to 3x the clip's rate): at 2x a game whose frame times
        // wobble (CS2 at ~270 fps on a 280 Hz screen) still missed ~6 slots a second in a 120 fps clip,
        // each one a repeated frame that reads as a micro-stutter.
        let mult = if fps >= 120 { 3 } else { 2 };
        monitor_hz.min(fps * mult).max(fps)
    }

    /// How much faster than its quality setting the encoder has to run to keep up in real time, from the
    /// pixels per second it has to encode: 0 = as set, 1 = 1080p240 / 1440p120 / 4K60 class, 2 = 1440p240
    /// and up. (A 3060 Ti on Ultra at 1440p240 fell behind: ffmpeg then padded the clip with copies,
    /// "More than 10000 frames duplicated", and it looked choppy.)
    pub fn speed_tier(w: u32, h: u32, fps: u32) -> u8 {
        let mps = w as f64 * h as f64 * fps as f64 / 1e6;
        if mps <= 260.0 {
            0
        } else if mps <= 560.0 {
            1
        } else {
            2
        }
    }

    /// Encoder arguments. `live` = low-latency settings for the replay buffer; `fps` is the frame rate
    /// being encoded (the heavier presets only keep up at lower rates); `speed` (see `speed_tier`) trades
    /// encoder effort for speed without lowering the quality target.
    pub fn encoder_args(encoder: &str, k: &str, max: &str, buf: &str, gop: &str, live: bool, q: crate::settings::Quality, fps: u32, speed: u8) -> Vec<String> {
        use crate::settings::Quality;
        let encoder = codec(encoder);
        // Each quality level really encodes differently now. (Before, every level used the same
        // constant-quality target and only the bitrate cap changed, so Ultra looked like High.)
        let (cq, preset, multipass, lookahead, temporal_aq) = match q {
            Quality::Low => ("26", "p3", "disabled", "0", false),
            Quality::Balanced => ("22", "p4", "qres", "8", false),
            Quality::High => ("18", "p5", "qres", "16", true),
            // the best preset NVENC can still run in real time at this frame rate (measured on an RTX 3080:
            // p6 + full-res two-pass falls just behind at 240 fps)
            Quality::Ultra if fps <= 120 => ("15", "p6", "fullres", "20", true),
            Quality::Ultra => ("15", "p5", "qres", "20", true),
        };
        // In-game live replay buffer skips lookahead, temporal AQ, and multipass so NVENC stays strictly
        // on the dedicated video ASIC and never competes with the game's 3D CUDA shaders.
        let (preset, multipass, lookahead, temporal_aq) = if !live {
            (preset, multipass, lookahead, temporal_aq)
        } else {
            let fast_preset = match q {
                Quality::Low => "p2",
                Quality::Balanced => "p3",
                Quality::High | Quality::Ultra => "p4",
            };
            (fast_preset, "disabled", "0", false)
        };
        // faster encoder modes for high pixel rates: the quality target (cq) stays, the effort goes down
        let (preset, multipass, lookahead, temporal_aq, spatial_aq) = match speed {
            0 => (preset, multipass, lookahead, temporal_aq, q != Quality::Low),
            1 => (if preset > "p4" { "p4" } else { preset }, "disabled", "0", false, q != Quality::Low),
            2 => ("p2", "disabled", "0", false, false),
            _ => ("p1", "disabled", "0", false, false),
        };
        let x264_crf = match q {
            Quality::Low => "26",
            Quality::Balanced => "23",
            Quality::High => "20",
            Quality::Ultra => "18",
        };
        let v: Vec<&str> = match encoder {
            "h264_nvenc" => {
                // NVENC runs on its own chip, so the slower, better preset costs the game nothing.
                // Adaptive quantization spends bits where eyes look (edges, faces, text) and stops banding
                // in dark gradients; lookahead plans bits for fast motion.
                let mut v = vec![
                    "-c:v", "h264_nvenc", "-preset", preset, "-tune", "hq", "-multipass", multipass, "-rc", "vbr", "-cq", cq,
                    "-b:v", k, "-maxrate", max, "-bufsize", buf, "-g", gop, "-bf", "0", "-rc-lookahead", lookahead,
                ];
                if spatial_aq {
                    v.extend(["-spatial-aq", "1", "-aq-strength", "8"]);
                }
                if temporal_aq {
                    v.extend(["-temporal-aq", "1"]);
                }
                v
            }
            "h264_amf" => vec![
                "-c:v", "h264_amf", "-usage", "transcoding", "-quality", if speed > 0 { "speed" } else if live { "balanced" } else { "quality" },
                "-rc", "vbr_peak", "-b:v", k, "-maxrate", max, "-bufsize", buf, "-g", gop, "-bf", "0",
                "-forced_idr", "1", "-async_depth", if live { "4" } else { "8" },
            ],
            "h264_qsv" => vec![
                "-c:v", "h264_qsv", "-preset", if speed > 0 { "veryfast" } else if live { "faster" } else { "medium" }, "-b:v", k, "-maxrate", max,
                "-bufsize", buf, "-g", gop, "-bf", "0",
            ],
            // Windows' own hardware encoder (Media Foundation): works on any AMD / Intel / NVIDIA GPU, and
            // takes the captured D3D11 frames directly. The fallback when the vendor encoder won't start.
            "h264_mf" => {
                let mut v = vec![
                    "-c:v", "h264_mf", "-hw_encoding", "1", "-scenario", if live { "live_streaming" } else { "archive" },
                    "-rate_control", "pc_vbr", "-b:v", k, "-maxrate", max, "-bufsize", buf, "-g", gop, "-bf", "0",
                ];
                if !live {
                    v.extend(["-pix_fmt", "nv12"]); // file exports: the hardware MFT only takes NV12
                }
                v
            }
            _ => vec![
                "-c:v", "libx264", "-preset", if live { "ultrafast" } else { "veryfast" }, "-crf", x264_crf, "-maxrate", max,
                "-bufsize", buf, "-g", gop, "-pix_fmt", "yuv420p",
            ],
        };
        let mut out: Vec<String> = v.into_iter().map(String::from).collect();
        if live && encoder == "libx264" {
            out.extend(["-tune".into(), "zerolatency".into(), "-threads".into(), "2".into()]);
        }
        out
    }

    /// When an explicit bitrate is requested, strip constant-quality flags (`-cq` / `-crf`) so NVENC
    /// and x264 actually target the requested bitrate instead of stopping early at a quality floor.
    pub fn apply_custom_bitrate(args: &mut Vec<String>, encoder: &str, k: &str) {
        match codec(encoder) {
            "h264_nvenc" => {
                if let Some(i) = args.iter().position(|a| a == "-cq") {
                    args.drain(i..i + 2);
                }
            }
            "libx264" => {
                if let Some(i) = args.iter().position(|a| a == "-crf") {
                    args.drain(i..i + 2);
                    args.extend(["-b:v".into(), k.to_string()]);
                }
            }
            _ => {}
        }
    }

    /// Turn a stopped recording into .mp4 files next to it (lossless remux; one file per part). Returns
    /// (files, seconds, bytes) or an error.
    pub fn finish_recording(r: RecDone) -> Result<(Vec<PathBuf>, f32, u64), String> {
        let ffmpeg = sys::ffmpeg_path().ok_or("ffmpeg.exe not found")?;
        let n = r.parts.len();
        let mut out = Vec::new();
        let (mut secs, mut bytes) = (0.0f32, 0u64);
        let mut last_err = None;
        for (i, (ts, s)) in r.parts.iter().enumerate() {
            let stem = if n > 1 { format!("{} (part {})", r.stem, i + 1) } else { r.stem.clone() };
            let path = sys::unique_path(&r.dir, &stem, "mp4");
            let mut cmd = sys::quiet(&ffmpeg);
            cmd.args(["-hide_banner", "-loglevel", "error", "-f", "mpegts", "-i"]).arg(ts);
            cmd.args(["-map", "0", "-c", "copy"]);
            for (t, name) in r.tracks.iter().enumerate() {
                cmd.arg(format!("-metadata:s:a:{t}")).arg(format!("handler_name={name}"));
                cmd.arg(format!("-disposition:a:{t}")).arg(if t == 0 { "default" } else { "0" });
            }
            cmd.arg("-metadata").arg(format!("title={}", r.game.clone().unwrap_or_default()));
            cmd.args(["-metadata", "comment=Ferrocap recording", "-movflags", "+faststart", "-y"]).arg(&path);
            cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
            match cmd.output() {
                Ok(o) if o.status.success() => {
                    let _ = std::fs::remove_file(ts);
                    bytes += std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    secs += s;
                    out.push(path);
                }
                Ok(o) => last_err = Some(tidy_error(String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("remux failed"))),
                Err(e) => last_err = Some(e.to_string()),
            }
        }
        if out.is_empty() {
            return Err(last_err.unwrap_or_else(|| "Nothing was recorded".into()));
        }
        // several parts (the game changed size mid-recording): join them into one video
        if out.len() > 1 {
            let joined = sys::unique_path(&r.dir, &r.stem, "mp4");
            match join_parts(&ffmpeg, &out, &joined, &r) {
                Ok(()) => {
                    for p in &out {
                        let _ = std::fs::remove_file(p);
                    }
                    bytes = std::fs::metadata(&joined).map(|m| m.len()).unwrap_or(bytes);
                    out = vec![joined];
                }
                Err(e) => log::warn!("joining recording parts failed, keeping them apart: {e}"),
            }
        }
        Ok((out, secs, bytes))
    }

    pub fn join_parts_test(parts: &[PathBuf], out: &Path) -> Result<(), String> {
        let r = RecDone { parts: vec![], dir: PathBuf::new(), stem: String::new(), tracks: vec!["Mix".into()], game: None };
        join_parts(&sys::ffmpeg_path().ok_or("no ffmpeg")?, parts, out, &r)
    }

    /// Join recording parts into one file: a straight copy when they share a format, otherwise each is
    /// scaled into the first part's frame (black bars, never stretched) and encoded on the GPU.
    fn join_parts(ffmpeg: &Path, parts: &[PathBuf], out: &Path, r: &RecDone) -> Result<(), String> {
        let probes: Vec<crate::editor::Probe> = parts.iter().map(|p| crate::editor::probe(p).ok_or("can't read a part")).collect::<Result<_, _>>()?;
        let same = probes.windows(2).all(|w| w[0].width == w[1].width && w[0].height == w[1].height && w[0].tracks.len() == w[1].tracks.len());
        let mut cmd = sys::quiet(ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
        if same {
            let list = out.with_extension("txt");
            let body: String = parts.iter().map(|p| format!("file '{}'\n", p.display().to_string().replace('\'', "'\\''"))).collect();
            std::fs::write(&list, body).map_err(|e| e.to_string())?;
            cmd.args(["-f", "concat", "-safe", "0", "-i"]).arg(&list).args(["-map", "0", "-c", "copy"]);
            for (t, name) in r.tracks.iter().enumerate() {
                cmd.arg(format!("-metadata:s:a:{t}")).arg(format!("handler_name={name}"));
            }
            cmd.args(["-movflags", "+faststart"]).arg(out);
            let o = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).output().map_err(|e| e.to_string());
            let _ = std::fs::remove_file(&list);
            let o = o?;
            return if o.status.success() { Ok(()) } else { Err(tidy_error(String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("join failed"))) };
        }
        let (w, h) = (probes[0].width.max(2) & !1, probes[0].height.max(2) & !1);
        let fps = probes.iter().map(|p| p.fps).fold(0.0f64, f64::max).clamp(24.0, 240.0).round() as u32;
        let k = probes.iter().map(|p| p.tracks.len()).min().unwrap_or(0);
        let mut fc = String::new();
        let mut cat = String::new();
        for (i, p) in parts.iter().enumerate() {
            cmd.arg("-i").arg(p);
            fc.push_str(&format!("[{i}:v:0]setpts=PTS-STARTPTS,scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={fps},format=nv12[v{i}];"));
            cat.push_str(&format!("[v{i}]"));
            for t in 0..k {
                fc.push_str(&format!("[{i}:a:{t}]asetpts=PTS-STARTPTS,aresample=48000:async=1[a{i}_{t}];"));
                cat.push_str(&format!("[a{i}_{t}]"));
            }
        }
        fc.push_str(&cat);
        fc.push_str(&format!("concat=n={}:v=1:a={k}[vout]", parts.len()));
        for t in 0..k {
            fc.push_str(&format!("[aout{t}]"));
        }
        cmd.arg("-filter_complex").arg(&fc).args(["-map", "[vout]"]);
        for t in 0..k {
            cmd.arg("-map").arg(format!("[aout{t}]"));
        }
        let s = if crate::app::core_ready() { crate::app::core().settings() } else { crate::settings::Settings::default() };
        let enc = s.encoder_pref.codec().map(String::from).or(s.encoder.clone()).unwrap_or_else(|| "libx264".into());
        let kbps = s.video_kbps(w, h);
        cmd.args(encoder_args(&enc, &format!("{kbps}k"), &format!("{}k", kbps * 3 / 2), &format!("{}k", kbps * 2), &fps.to_string(), false, s.quality, fps, 0));
        if k > 0 {
            cmd.args(["-c:a", "aac", "-b:a", "192k"]);
        }
        for (t, name) in r.tracks.iter().take(k).enumerate() {
            cmd.arg(format!("-metadata:s:a:{t}")).arg(format!("handler_name={name}"));
        }
        cmd.args(["-metadata", "comment=Ferrocap recording", "-movflags", "+faststart"]).arg(out);
        crate::app::hud_set(crate::app::HudPhase::Working { title: "Saving recording".into(), detail: "Joining the parts into one video".into(), progress: None });
        let o = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).output().map_err(|e| e.to_string())?;
        if o.status.success() { Ok(()) } else { Err(tidy_error(String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("join failed"))) }
    }

    /// Recordings left unfinished (Ferrocap closed or crashed while recording): turn them into .mp4.
    pub fn recover_recordings(dir: &Path) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_prefix('.').and_then(|n| n.strip_suffix(".ts")) {
                let stem = stem.split(".part").next().unwrap_or(stem).to_string();
                let r = RecDone { parts: vec![(e.path(), 0.0)], dir: dir.to_path_buf(), stem: format!("{stem} (recovered)"), tracks: vec![], game: None };
                let _ = finish_recording(r);
            }
        }
    }

    pub fn tidy_error(l: &str) -> String {
        let l = l.trim();
        let l = match l.find("] ") {
            Some(i) if l.starts_with('[') => &l[i + 2..],
            _ => l,
        };
        l.chars().take(160).collect()
    }

    /// Finds the first hardware encoder that can take the captured frames, best first:
    ///  1. the GPU encoders fed straight from the capture (no copies at all),
    ///  2. the same encoders fed through system memory (works when the encoder can't use the capture's
    ///     GPU device, which is what broke AMF on AMD RX 6600 / multi-GPU PCs),
    ///  3. Windows Media Foundation hardware encoder,
    ///  4. x264 on the CPU as a last resort.
    /// Any encoder listed in `skip` (failed repeatedly at runtime) is skipped so auto-detection never
    /// loops back onto a broken encoder.
    #[allow(dead_code)]
    pub fn detect_encoder(ffmpeg: &Path, monitor: u32) -> String {
        detect_encoder_skipping(ffmpeg, monitor, &[])
    }

    pub fn detect_encoder_skipping(ffmpeg: &Path, monitor: u32, skip: &[String]) -> String {
        const ORDER: [&str; 7] = ["h264_nvenc", "h264_amf", "h264_qsv", "h264_amf+mem", "h264_nvenc+mem", "h264_qsv+mem", "h264_mf"];
        for attempt in 0..2 {
            let list: &[&str] = if attempt == 0 { &ORDER } else { &["h264_amf", "h264_amf+mem"] };
            for &enc in list {
                if skip.iter().any(|s| s == enc) {
                    continue;
                }
                match probe_encoder(ffmpeg, monitor, enc) {
                    Ok(()) => {
                        log::warn!("using encoder {enc}"); // (warn so it reaches app.log)
                        return enc.to_string();
                    }
                    Err(e) => log::warn!("encoder {enc} unavailable (try {}): {e}", attempt + 1),
                }
            }
            if attempt == 0 && !skip.iter().any(|s| s == "h264_amf" || s == "h264_amf+mem") {
                std::thread::sleep(Duration::from_secs(1));
            } else {
                break;
            }
        }
        "libx264".to_string()
    }

    fn probe_encoder(ffmpeg: &Path, monitor: u32, enc: &str) -> Result<(), String> {
        let src = format!("ddagrab=output_idx={monitor}:framerate=10");
        let mut cmd = sys::quiet(ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", &src]);
        if let Some(f) = video_filter(enc) {
            cmd.args(["-vf", f]);
        }
        // Probe with the real live encoder arguments so any incompatible driver option (e.g. AMF rate
        // control or surface format on RX 6600) is caught here instead of looping at runtime.
        let args = encoder_args(enc, "12000k", "18000k", "24000k", "60", true, crate::settings::Quality::Balanced, 60, 0);
        cmd.args(&args);
        cmd.args(["-frames:v", "3", "-f", "null", "-"]);
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        let mut c = cmd.spawn().map_err(|e| e.to_string())?;
        sys::adopt_child(&c);
        let mut err = c.stderr.take().unwrap();
        let reader = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut err, &mut s);
            s
        });
        let t = Instant::now();
        loop {
            match c.try_wait() {
                Ok(Some(st)) => {
                    let text = reader.join().unwrap_or_default();
                    return if st.success() {
                        Ok(())
                    } else {
                        // keep the lines that say why, not ffmpeg's generic "Terminating thread…" at the end
                        let why: Vec<String> = text
                            .lines()
                            .map(tidy_error)
                            .filter(|l| !l.is_empty() && !l.starts_with("Terminating thread") && !l.starts_with("Task finished"))
                            .collect();
                        Err(if why.is_empty() { "failed".into() } else { why[why.len().saturating_sub(4)..].join(" | ") })
                    };
                }
                // first AMF start-up can take several seconds while the driver loads its runtime
                Ok(None) if t.elapsed() < Duration::from_secs(10) => std::thread::sleep(Duration::from_millis(50)),
                _ => {
                    let _ = c.kill();
                    return Err("timed out".into());
                }
            }
        }
    }

    pub fn encoder_label(e: &str) -> &'static str {
        match e {
            "h264_nvenc" => "NVENC",
            "h264_amf" => "AMF",
            "h264_qsv" => "Quick Sync",
            "h264_amf+mem" => "AMF (copy)",
            "h264_nvenc+mem" => "NVENC (copy)",
            "h264_qsv+mem" => "Quick Sync (copy)",
            "h264_mf" => "GPU (Windows)",
            "libx264" => "x264 CPU",
            "native_nvenc" => "NVENC",
            "native_amf" => "AMF",
            "native_qsv" => "Quick Sync",
            "native_gpu" => "GPU",
            _ => "detecting",
        }
    }

    #[allow(dead_code)]
    fn _game_marker() -> &'static str {
        GAME
    }
}

// ================================================================================================
// badge
// ================================================================================================

mod badge {
    //! The "Saving clip / Rendering clip / Clip saved" notification in the top-right corner.
    //!
    //! Its own Win32 window on its own thread (not egui), so it works while Ferrocap sits in the tray.
    //! It never takes focus (WS_EX_NOACTIVATE + SW_SHOWNOACTIVATE) and clicks pass through
    //! (WS_EX_TRANSPARENT), so it can't interrupt a game. Drawn with tiny-skia (anti-aliased shapes,
    //! a soft shadow) and ab_glyph (Segoe UI text), handed to Windows as a per-pixel-alpha layered
    //! window, and redrawn in step with the display (DwmFlush) for smooth motion.

    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use ab_glyph::{Font, FontVec, PxScale, ScaleFont, point};
    use eframe::egui::Color32;
    use tiny_skia::{FillRule, LineCap, Paint, PathBuilder, Pixmap, PixmapPaint, Stroke, Transform};
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Graphics::Dwm::DwmFlush;
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    use crate::app::{Hud, HudPhase, core};

    static RUNNING: AtomicBool = AtomicBool::new(false);
    const CARD_W: f32 = 352.0;
    const CARD_H: f32 = 80.0;
    const SHADOW: f32 = 18.0; // room around the card for the shadow
    const DONE_MS: f32 = 3000.0;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct Fonts {
        regular: FontVec,
        semibold: FontVec,
    }

    fn fonts() -> Option<&'static Fonts> {
        static F: OnceLock<Option<Fonts>> = OnceLock::new();
        F.get_or_init(|| {
            let dir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
            let load = |n: &str| std::fs::read(format!("{dir}\\Fonts\\{n}")).ok().and_then(|b| FontVec::try_from_vec(b).ok());
            let regular = load("segoeui.ttf")?;
            let semibold = load("seguisb.ttf").or_else(|| load("segoeuib.ttf"))?;
            Some(Fonts { regular, semibold })
        })
        .as_ref()
    }

    /// The rounded app logo in the current theme's colours, premultiplied.
    fn logo() -> Option<std::sync::Arc<Pixmap>> {
        static L: std::sync::Mutex<Option<(u8, std::sync::Arc<Pixmap>)>> = std::sync::Mutex::new(None);
        let theme = crate::theme::current_theme_index();
        let mut g = L.lock().unwrap();
        if let Some((t, p)) = g.as_ref() {
            if *t == theme {
                return Some(p.clone());
            }
        }
        let p = std::sync::Arc::new((|| {
            let (data, w, h) = crate::theme::logo_rgba(256, true);
            let mut data = data;
            for px in data.chunks_exact_mut(4) {
                let a = px[3] as u32;
                for c in &mut px[..3] {
                    *c = ((*c as u32 * a + 127) / 255) as u8;
                }
            }
            Pixmap::from_vec(data, tiny_skia::IntSize::from_wh(w, h)?)
        })()?);
        *g = Some((theme, p.clone()));
        Some(p)
    }

    pub fn ensure_running() {
        if RUNNING.swap(true, Ordering::SeqCst) {
            return;
        }
        std::thread::Builder::new().name("badge".into()).spawn(run).ok();
    }

    fn run() {
        unsafe {
            let class = wide("FerrocapBadge");
            let wc = WNDCLASSW { lpfnWndProc: Some(proc_), lpszClassName: class.as_ptr(), ..std::mem::zeroed() };
            RegisterClassW(&wc);
            let title = wide("Ferrocap badge");
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            if hwnd.is_null() {
                RUNNING.store(false, Ordering::SeqCst);
                return;
            }
            let mut anim = Anim::default();
            let mut shown = false;
            let mut raised_at = std::time::Instant::now();
            loop {
                let mut msg: MSG = std::mem::zeroed();
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&msg);
                }
                let hud = core().hud.lock().unwrap().clone();
                match frame(hwnd, hud, &mut anim) {
                    true => {
                        // Put it at the very top of the always-on-top windows each time it appears, and
                        // again a few times a second while it's up: a fullscreen game (Rocket League) is
                        // always-on-top too, and the newest one wins, so the card sat hidden behind it.
                        // Never activated, so the game keeps focus and stays fullscreen.
                        if !shown || raised_at.elapsed() >= Duration::from_millis(250) {
                            SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOOWNERZORDER);
                            raised_at = std::time::Instant::now();
                        }
                        if !shown {
                            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                            shown = true;
                        }
                        // wait for the next composition frame: moves at the display's refresh rate
                        if DwmFlush() < 0 {
                            std::thread::sleep(Duration::from_millis(8));
                        }
                    }
                    false => {
                        if shown {
                            ShowWindow(hwnd, SW_HIDE);
                            shown = false;
                        }
                        std::thread::sleep(Duration::from_millis(30));
                    }
                }
            }
        }
    }

    unsafe extern "system" fn proc_(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe {
            match msg {
                WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
                _ => DefWindowProcW(hwnd, msg, w, l),
            }
        }
    }

    /// Smoothed values carried between frames.
    #[derive(Default)]
    struct Anim {
        /// the hud it's animating (by start time), to restart animations on a new one
        since: Option<Instant>,
        shown_at: Option<Instant>,
        progress: f32,
        done_at: Option<Instant>,
        /// the monitor it appeared on (picked once, so it doesn't jump if focus changes)
        monitor: Option<(i32, i32, i32, i32)>,
    }

    fn ease_out(t: f32) -> f32 {
        1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
    }

    fn ease_out_back(t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        let c1 = 1.70158;
        let c3 = c1 + 1.0;
        1.0 + c3 * (t - 1.0).powi(3) + c1 * (t - 1.0).powi(2)
    }

    /// Draw one frame. Returns false when nothing should be on screen.
    unsafe fn frame(hwnd: HWND, hud: Option<Hud>, anim: &mut Anim) -> bool {
        unsafe {
            let Some(h) = hud else {
                *anim = Anim::default();
                return false;
            };
            if anim.since != Some(h.since) {
                // a new notification: keep the slide-in if one is already up, restart the rest
                let keep_shown = anim.shown_at.filter(|_| anim.since.is_some());
                let keep_mon = anim.monitor.filter(|_| anim.since.is_some());
                *anim = Anim { since: Some(h.since), shown_at: keep_shown.or(Some(Instant::now())), monitor: keep_mon, ..Default::default() };
            }
            let now = Instant::now();
            let in_t = now.duration_since(anim.shown_at.unwrap_or(now)).as_secs_f32();
            // never leave a "working" card up for good, whatever happened to the job behind it
            if matches!(h.phase, HudPhase::Working { .. }) && h.since.elapsed() > Duration::from_secs(600) {
                *core().hud.lock().unwrap() = None;
                *anim = Anim::default();
                return false;
            }
            let done = !matches!(h.phase, HudPhase::Working { .. });
            if done && anim.done_at.is_none() {
                anim.done_at = Some(h.since);
            }
            let done_t = anim.done_at.map(|t| now.duration_since(t).as_secs_f32() * 1000.0).unwrap_or(0.0);
            if done && done_t >= DONE_MS {
                *core().hud.lock().unwrap() = None;
                *anim = Anim::default();
                return false;
            }
            // visibility: ease in over 260 ms, out over the last 320 ms
            let appear = ease_out(in_t / 0.26);
            let leave = if done { ease_out((DONE_MS - done_t) / 320.0) } else { 1.0 };
            let vis = appear.min(leave);

            let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
            let w = ((CARD_W + SHADOW * 2.0) * scale).ceil() as u32;
            let hh = ((CARD_H + SHADOW * 2.0) * scale).ceil() as u32;
            let Some(mut pm) = Pixmap::new(w, hh) else { return false };
            let target = match &h.phase {
                HudPhase::Working { progress, .. } => progress.unwrap_or(0.0),
                _ => 1.0,
            };
            anim.progress += (target - anim.progress) * 0.18; // glide toward the real value
            paint(&mut pm, &h, anim, scale, in_t, done_t / 1000.0);

            // position: top-right of the monitor the game is on, sliding in from the right
            if anim.monitor.is_none() {
                anim.monitor = crate::sys::foreground_monitor();
            }
            let (mx, my, mw, _) = anim.monitor.unwrap_or_else(|| {
                let m = crate::sys::monitors()[0];
                (m.x, m.y, m.w, m.h)
            });
            let margin = (14.0 * scale) as i32;
            let slide = ((1.0 - vis) * 26.0 * scale) as i32;
            let x = mx + mw - w as i32 - margin + slide + (SHADOW * scale * 0.5) as i32;
            let y = my + margin - (SHADOW * scale * 0.5) as i32;
            present(hwnd, &pm, x, y, (vis * 255.0) as u8);
            true
        }
    }

    fn rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
        let r = r.min(w / 2.0).min(h / 2.0);
        let k = 0.552_284_8 * r;
        let mut pb = PathBuilder::new();
        pb.move_to(x + r, y);
        pb.line_to(x + w - r, y);
        pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
        pb.line_to(x + w, y + h - r);
        pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
        pb.line_to(x + r, y + h);
        pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
        pb.line_to(x, y + r);
        pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
        pb.close();
        pb.finish()
    }

    fn solid(c: Color32, a: f32) -> Paint<'static> {
        let mut p = Paint::default();
        p.set_color_rgba8(c.r(), c.g(), c.b(), (a.clamp(0.0, 1.0) * 255.0) as u8);
        p.anti_alias = true;
        p
    }

    fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
        let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t.clamp(0.0, 1.0)) as u8;
        Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
    }

    fn paint(pm: &mut Pixmap, h: &Hud, anim: &Anim, s: f32, in_t: f32, done_s: f32) {
        let p = crate::theme::pal();
        let o = SHADOW * s;
        let (cw, ch) = (CARD_W * s, CARD_H * s);
        let id = Transform::identity();
        // soft shadow: stacked, slightly offset rounded rects
        for i in 0..14 {
            let g = i as f32 * s;
            if let Some(path) = rounded(o - g, o - g + 4.0 * s, cw + 2.0 * g, ch + 2.0 * g, 16.0 * s + g) {
                pm.fill_path(&path, &solid(Color32::BLACK, 0.035 * (1.0 - i as f32 / 14.0)), FillRule::Winding, id, None);
            }
        }
        let bg = mix(p.panel, p.panel2, 0.55);
        if let Some(card) = rounded(o, o, cw, ch, 16.0 * s) {
            pm.fill_path(&card, &solid(bg, 0.985), FillRule::Winding, id, None);
            let edge = Stroke { width: 1.0 * s, ..Default::default() };
            pm.stroke_path(&card, &solid(mix(bg, p.text, 0.14), 1.0), &edge, id, None);
        }

        let (accent, title, detail, progress) = match &h.phase {
            HudPhase::Working { title, detail, progress } => (p.accent, title.clone(), detail.clone(), *progress),
            HudPhase::Done { title, detail } => (p.good, title.clone(), detail.clone(), Some(1.0)),
            HudPhase::Failed { detail } => (p.warn, "Couldn't save clip".to_string(), detail.clone(), None),
        };

        // logo
        let isz = 44.0 * s;
        let (ix, iy) = (o + 16.0 * s, o + (ch - isz) / 2.0 - 3.0 * s);
        if let Some(l) = logo() {
            let k = isz / l.width() as f32;
            let t = Transform::from_row(k, 0.0, 0.0, k, ix, iy);
            pm.draw_pixmap(0, 0, l.as_ref().as_ref(), &PixmapPaint { quality: tiny_skia::FilterQuality::Bicubic, ..Default::default() }, t, None);
        }

        // text
        let tx = ix + isz + 14.0 * s;
        let max_w = o + cw - 58.0 * s - tx;
        if let Some(f) = fonts() {
            let mut title = title;
            if let (HudPhase::Working { .. }, Some(pr)) = (&h.phase, progress) {
                title = format!("{title}  {:.0}%", (anim.progress.max(pr * 0.0)) * 100.0);
            }
            text(pm, &f.semibold, &title, 15.5 * s, tx, o + 33.0 * s, max_w, p.text);
            text(pm, &f.regular, &detail, 12.5 * s, tx, o + 52.0 * s, max_w, p.muted);
        }

        // status: spinner while working, a check (or !) that pops in
        let (cx, cy) = (o + cw - 30.0 * s, o + ch / 2.0 - 3.0 * s);
        let r = 10.5 * s;
        match &h.phase {
            HudPhase::Working { .. } => {
                let track = Stroke { width: 2.6 * s, ..Default::default() };
                if let Some(c) = PathBuilder::from_circle(cx, cy, r) {
                    pm.stroke_path(&c, &solid(mix(bg, p.text, 0.12), 1.0), &track, id, None);
                }
                // arc that grows and shrinks while it turns (like Windows' own spinner)
                let t = in_t;
                let head = t * 5.2;
                let len = 0.9 + 3.2 * (0.5 + 0.5 * (t * 2.2).sin());
                let mut pb = PathBuilder::new();
                let steps = 40;
                for i in 0..=steps {
                    let a = head - len + len * i as f32 / steps as f32;
                    let (x, y) = (cx + a.cos() * r, cy + a.sin() * r);
                    if i == 0 { pb.move_to(x, y) } else { pb.line_to(x, y) }
                }
                if let Some(arc) = pb.finish() {
                    let st = Stroke { width: 2.6 * s, line_cap: LineCap::Round, ..Default::default() };
                    pm.stroke_path(&arc, &solid(accent, 1.0), &st, id, None);
                }
            }
            _ => {
                let pop = ease_out_back(done_s / 0.32);
                let rr = r * (0.55 + 0.45 * pop) + 1.0 * s;
                if let Some(c) = PathBuilder::from_circle(cx, cy, rr) {
                    pm.fill_path(&c, &solid(accent, (done_s / 0.12).min(1.0)), FillRule::Winding, id, None);
                }
                let st = Stroke { width: 2.4 * s, line_cap: LineCap::Round, line_join: tiny_skia::LineJoin::Round, ..Default::default() };
                let k = rr / (11.5 * s);
                let mut pb = PathBuilder::new();
                if matches!(h.phase, HudPhase::Done { .. }) {
                    // the check draws itself
                    let d = ((done_s - 0.08) / 0.28).clamp(0.0, 1.0);
                    let (p0, p1, p2) = ((-4.6, 0.4), (-1.3, 3.8), (4.9, -3.6));
                    pb.move_to(cx + p0.0 * s * k, cy + p0.1 * s * k);
                    if d <= 0.4 {
                        let t = d / 0.4;
                        pb.line_to(cx + (p0.0 + (p1.0 - p0.0) * t) * s * k, cy + (p0.1 + (p1.1 - p0.1) * t) * s * k);
                    } else {
                        let t = (d - 0.4) / 0.6;
                        pb.line_to(cx + p1.0 * s * k, cy + p1.1 * s * k);
                        pb.line_to(cx + (p1.0 + (p2.0 - p1.0) * t) * s * k, cy + (p1.1 + (p2.1 - p1.1) * t) * s * k);
                    }
                } else {
                    pb.move_to(cx, cy - 5.0 * s * k);
                    pb.line_to(cx, cy + 1.0 * s * k);
                    pb.move_to(cx, cy + 4.6 * s * k);
                    pb.line_to(cx, cy + 4.8 * s * k);
                }
                if let Some(mark) = pb.finish() {
                    pm.stroke_path(&mark, &solid(p.bg, 1.0), &st, id, None);
                }
            }
        }

        // progress bar under the text
        let (bx, by, bw, bh) = (tx, o + ch - 13.0 * s, o + cw - 16.0 * s - tx, 3.0 * s);
        if let Some(track) = rounded(bx, by, bw, bh, bh / 2.0) {
            pm.fill_path(&track, &solid(mix(bg, p.text, 0.10), 1.0), FillRule::Winding, id, None);
        }
        let fill = match (&h.phase, progress) {
            (HudPhase::Working { .. }, None) => {
                // indeterminate: a soft segment sweeping across
                let t = (in_t * 0.75).fract();
                let seg = bw * 0.32;
                let x0 = bx - seg + ease_out(t) * (bw + seg);
                Some((x0.max(bx), (x0 + seg).min(bx + bw)))
            }
            (HudPhase::Working { .. }, Some(_)) => Some((bx, bx + bw * anim.progress.clamp(0.0, 1.0))),
            // once done: the bar empties as the notification counts down
            (_, _) => Some((bx, bx + bw * (1.0 - done_s * 1000.0 / DONE_MS).clamp(0.0, 1.0))),
        };
        if let Some((a, b)) = fill {
            if b - a > 0.5 {
                if let Some(bar) = rounded(a, by, b - a, bh, bh / 2.0) {
                    pm.fill_path(&bar, &solid(accent, 1.0), FillRule::Winding, id, None);
                }
            }
        }
    }

    /// Draw a line of text with its baseline at `y`, cut with "…" to fit `max_w`.
    fn text(pm: &mut Pixmap, font: &FontVec, s: &str, px: f32, x: f32, y: f32, max_w: f32, c: Color32) {
        let sf = font.as_scaled(PxScale::from(px));
        let width = |t: &str| {
            let mut w = 0.0;
            let mut prev = None;
            for ch in t.chars() {
                let g = font.glyph_id(ch);
                if let Some(pg) = prev {
                    w += sf.kern(pg, g);
                }
                w += sf.h_advance(g);
                prev = Some(g);
            }
            w
        };
        let mut t = s.to_string();
        if width(&t) > max_w {
            while !t.is_empty() && width(&format!("{t}…")) > max_w {
                t.pop();
            }
            t = format!("{}…", t.trim_end());
        }
        let (w, h) = (pm.width() as i32, pm.height() as i32);
        let data = pm.data_mut();
        let mut pen = x;
        let mut prev = None;
        for ch in t.chars() {
            let gid = font.glyph_id(ch);
            if let Some(pg) = prev {
                pen += sf.kern(pg, gid);
            }
            let glyph = gid.with_scale_and_position(PxScale::from(px), point(pen, y));
            if let Some(og) = font.outline_glyph(glyph) {
                let b = og.px_bounds();
                og.draw(|gx, gy, cov| {
                    let (px_, py_) = (b.min.x as i32 + gx as i32, b.min.y as i32 + gy as i32);
                    if px_ < 0 || py_ < 0 || px_ >= w || py_ >= h {
                        return;
                    }
                    let i = ((py_ * w + px_) * 4) as usize;
                    let a = cov.clamp(0.0, 1.0);
                    let inv = 1.0 - a;
                    data[i] = (c.r() as f32 * a + data[i] as f32 * inv) as u8;
                    data[i + 1] = (c.g() as f32 * a + data[i + 1] as f32 * inv) as u8;
                    data[i + 2] = (c.b() as f32 * a + data[i + 2] as f32 * inv) as u8;
                    data[i + 3] = (255.0 * a + data[i + 3] as f32 * inv) as u8;
                });
            }
            pen += sf.h_advance(gid);
            prev = Some(gid);
        }
    }

    /// Hand the premultiplied RGBA pixmap to Windows as the window's image (per-pixel alpha).
    unsafe fn present(hwnd: HWND, pm: &Pixmap, x: i32, y: i32, alpha: u8) {
        unsafe {
            let (w, h) = (pm.width() as i32, pm.height() as i32);
            let screen = GetDC(std::ptr::null_mut());
            let mem = CreateCompatibleDC(screen);
            let mut bi: BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = w;
            bi.bmiHeader.biHeight = -h; // top-down
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            bi.bmiHeader.biCompression = BI_RGB;
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(mem, &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if !dib.is_null() && !bits.is_null() {
                let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
                for (d, s) in dst.chunks_exact_mut(4).zip(pm.data().chunks_exact(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
                let old = SelectObject(mem, dib as _);
                let pos = POINT { x, y };
                let size = SIZE { cx: w, cy: h };
                let src = POINT { x: 0, y: 0 };
                let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 };
                UpdateLayeredWindow(hwnd, screen, &pos, &size, mem, &src, 0, &blend, ULW_ALPHA);
                SelectObject(mem, old);
                DeleteObject(dib as _);
            }
            DeleteDC(mem);
            ReleaseDC(std::ptr::null_mut(), screen);
            // Fullscreen games often make themselves topmost too: re-take the top spot every frame. (A
            // window on top also makes Windows compose a borderless/optimized fullscreen game again
            // instead of flipping it straight to the screen, so the notification really shows.)
            SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
    }
}

// ================================================================================================
// hotkeys
// ================================================================================================

mod hotkeys {
    //! Global hotkeys on a dedicated thread (RegisterHotKey works in fullscreen games and
    //! doesn't install a keyboard hook, so it adds no input latency).

    use std::sync::atomic::{AtomicU32, Ordering};

    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    use crate::app::core;
    use crate::settings::Hotkey;

    static THREAD: AtomicU32 = AtomicU32::new(0);
    static SNIP_SWALLOW_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    const SNIP: u32 = WM_APP + 3;
    const RELOAD: u32 = WM_APP + 1;
    const SUSPEND: u32 = WM_APP + 2;
    const ID_CLIP: i32 = 1;
    const ID_SHOT: i32 = 2;
    const ID_REC: i32 = 3;

    fn mods(k: &Hotkey) -> HOT_KEY_MODIFIERS {
        let mut m = MOD_NOREPEAT;
        if k.ctrl {
            m |= MOD_CONTROL;
        }
        if k.shift {
            m |= MOD_SHIFT;
        }
        if k.alt {
            m |= MOD_ALT;
        }
        m
    }

    unsafe fn register_all() {
        unsafe {
            UnregisterHotKey(std::ptr::null_mut(), ID_CLIP);
            UnregisterHotKey(std::ptr::null_mut(), ID_SHOT);
            UnregisterHotKey(std::ptr::null_mut(), ID_REC);
            let s = core().settings();
            set_keyhook(s.snip_override);
            let mut errs = Vec::new();
            if RegisterHotKey(std::ptr::null_mut(), ID_CLIP, mods(&s.clip_key), s.clip_key.vk) == 0 {
                errs.push(format!("{} is already used by another app", s.clip_key.label()));
            }
            if s.shot_key != s.clip_key
                && RegisterHotKey(std::ptr::null_mut(), ID_SHOT, mods(&s.shot_key), s.shot_key.vk) == 0
            {
                errs.push(format!("{} is already used by another app", s.shot_key.label()));
            }
            if s.record_key != s.clip_key
                && s.record_key != s.shot_key
                && RegisterHotKey(std::ptr::null_mut(), ID_REC, mods(&s.record_key), s.record_key.vk) == 0
            {
                errs.push(format!("{} is already used by another app", s.record_key.label()));
            }
            *core().hotkey_error.lock().unwrap() = if errs.is_empty() { None } else { Some(errs.join(" · ")) };
            core().repaint();
        }
    }

    fn down(vk: u16) -> bool {
        unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
    }

    thread_local! {
        static KEYHOOK: std::cell::RefCell<Option<std::process::Child>> = const { std::cell::RefCell::new(None) };
    }

    /// Start or stop the Win+Shift+S helper process (see `run_keyhook`).
    fn set_keyhook(on: bool) {
        KEYHOOK.with(|k| {
            let mut k = k.borrow_mut();
            if let Some(c) = k.as_mut() {
                if !on || c.try_wait().ok().flatten().is_some() {
                    let _ = c.kill();
                    let _ = c.wait();
                    *k = None;
                }
            }
            if on && k.is_none() {
                let tid = THREAD.load(Ordering::SeqCst);
                match std::env::current_exe().and_then(|exe| std::process::Command::new(exe).arg(format!("--keyhook={tid}")).spawn()) {
                    Ok(c) => {
                        crate::sys::adopt_child(&c);
                        *k = Some(c);
                    }
                    Err(e) => log::warn!("could not start the Win+Shift+S helper: {e}"),
                }
            }
        });
    }

    /// Entry point of `Ferrocap.exe --keyhook=<thread id>`: a windowless helper process that owns the
    /// low-level keyboard hook. Windows doesn't call a process's low-level hook while one of that
    /// process's own windows is in the foreground, so with the hook inside Ferrocap, Win+Shift+S
    /// fell through to the Snipping Tool whenever Ferrocap was focused. The helper never has a
    /// window, so its hook always runs. It lives in Ferrocap's job object and dies with it.
    pub fn run_keyhook(tid: u32) {
        HOOK_TARGET.store(tid, Ordering::SeqCst);
        unsafe {
            use windows_sys::Win32::System::Threading::{
                GetCurrentProcess, GetCurrentThread, HIGH_PRIORITY_CLASS, SetPriorityClass, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
            };
            // Windows silently and permanently removes a low-level hook that answers too slowly even
            // once (e.g. while a game keeps every core busy), after which Win+Shift+S goes to the
            // Snipping Tool again. This process sleeps almost all the time and does a few comparisons
            // per key, so running it at high priority costs nothing and keeps it answering on time.
            SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            let module = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null());
            let mut hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard), module, 0);
            if hook.is_null() {
                return;
            }
            // and in case it gets dropped anyway: put a fresh hook in place every few seconds (new one
            // first, then remove the old one, so there's never a moment without a hook)
            SetTimer(std::ptr::null_mut(), 0, 3000, None);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                if msg.message == WM_TIMER {
                    let fresh = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard), module, 0);
                    if !fresh.is_null() {
                        UnhookWindowsHookEx(hook);
                        hook = fresh;
                    }
                }
            }
        }
    }

    static HOOK_TARGET: AtomicU32 = AtomicU32::new(0);

    /// Low-level keyboard hook (in the helper process): catches Win+Shift+S before Windows' Snipping
    /// Tool does. Only does work for the S key, and only posts a message, so typing stays instant.
    unsafe extern "system" fn ll_keyboard(code: i32, w: windows_sys::Win32::Foundation::WPARAM, l: windows_sys::Win32::Foundation::LPARAM) -> windows_sys::Win32::Foundation::LRESULT {
        unsafe {
            if code == HC_ACTION as i32 {
                let k = &*(l as *const KBDLLHOOKSTRUCT);
                if k.vkCode == 0x53 {
                    let msg = w as u32;
                    if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                        let win = down(VK_LWIN) || down(VK_RWIN);
                        if win && down(VK_SHIFT) && !down(VK_CONTROL) && !down(VK_MENU) {
                            if !SNIP_SWALLOW_UP.swap(true, Ordering::SeqCst)
                                && PostThreadMessageW(HOOK_TARGET.load(Ordering::SeqCst), SNIP, 0, 0) == 0
                            {
                                std::process::exit(0); // Ferrocap is gone: let Windows have the key back
                            }
                            return 1;
                        }
                    } else if (msg == WM_KEYUP || msg == WM_SYSKEYUP) && SNIP_SWALLOW_UP.swap(false, Ordering::SeqCst) {
                        return 1;
                    }
                }
            }
            CallNextHookEx(std::ptr::null_mut(), code, w, l)
        }
    }

    /// Tap an unassigned key while Win is still held, so letting go of Win doesn't open Start.
    fn cancel_start_menu() {
        unsafe {
            let mut inputs: [INPUT; 2] = std::mem::zeroed();
            for (i, up) in [(0usize, false), (1, true)] {
                inputs[i].r#type = INPUT_KEYBOARD;
                inputs[i].Anonymous.ki.wVk = 0xE8;
                inputs[i].Anonymous.ki.dwFlags = if up { KEYEVENTF_KEYUP } else { 0 };
            }
            SendInput(2, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub fn spawn() {
        std::thread::Builder::new()
            .name("hotkeys".into())
            .spawn(|| unsafe {
                let mut msg: MSG = std::mem::zeroed();
                // make sure the thread has a message queue before publishing its id
                PeekMessageW(&mut msg, std::ptr::null_mut(), WM_USER, WM_USER, PM_NOREMOVE);
                THREAD.store(GetCurrentThreadId(), Ordering::SeqCst);
                register_all();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    match msg.message {
                        WM_HOTKEY => match msg.wParam as i32 {
                            ID_CLIP => core().save_clip(),
                            ID_SHOT => core().screenshot(),
                            ID_REC => core().toggle_recording(),
                            _ => {}
                        },
                        RELOAD => register_all(),
                        SNIP => {
                            cancel_start_menu();
                            crate::snip::trigger(0, false);
                        }
                        SUSPEND => {
                            if msg.wParam != 0 {
                                UnregisterHotKey(std::ptr::null_mut(), ID_CLIP);
                                UnregisterHotKey(std::ptr::null_mut(), ID_SHOT);
                            } else {
                                register_all();
                            }
                        }
                        _ => {}
                    }
                }
            })
            .unwrap();
    }

    fn post(msg: u32, w: usize) {
        let t = THREAD.load(Ordering::SeqCst);
        if t != 0 {
            unsafe {
                PostThreadMessageW(t, msg, w, 0);
            }
        }
    }

    pub fn reload() {
        post(RELOAD, 0);
    }

    /// Temporarily release the hotkeys while the user is picking a new one.
    pub fn suspend(on: bool) {
        post(SUSPEND, on as usize);
    }
}

// ================================================================================================
// tray
// ================================================================================================

mod tray {
    //! System tray icon. Lives on the main (UI) thread. Right-click opens Ferrocap's own menu
    //! (drawn by the UI as a small borderless window), left-click opens the app.

    use std::cell::RefCell;

    use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    use crate::app::core;

    thread_local! {
        static TRAY: RefCell<Option<TrayIcon>> = const { RefCell::new(None) };
    }

    /// The black logo with rounded corners (taskbar, tray, File Explorer).
    pub fn rounded_rgba(size: u32) -> (Vec<u8>, u32, u32) {
        crate::theme::logo_rgba(size, true)
    }

    /// Put the tray icon in the current theme's colours.
    pub fn update_icon() {
        TRAY.with(|t| {
            if let Some(icon) = t.borrow().as_ref() {
                let (rgba, w, h) = rounded_rgba(32);
                if let Ok(i) = tray_icon::Icon::from_rgba(rgba, w, h) {
                    let _ = icon.set_icon(Some(i));
                }
            }
        });
    }

    /// The transparent logo, scaled to `fill` of a `size`×`size` canvas (no background).
    #[allow(dead_code)]
    pub fn logo_rgba(size: u32, fill: f32) -> (Vec<u8>, u32, u32) {
        let inner = ((size as f32) * fill).round().max(8.0) as u32;
        let (raw, _, _) = crate::theme::logo_rgba(inner, false);
        let small = image::RgbaImage::from_raw(inner, inner, raw).unwrap_or_else(|| image::RgbaImage::new(inner, inner));
        let mut canvas = image::RgbaImage::new(size, size);
        let off = ((size - inner) / 2) as i64;
        image::imageops::overlay(&mut canvas, &small, off, off);
        (canvas.into_raw(), size, size)
    }

    #[allow(dead_code)]
    pub fn icon_rgba(size: u32) -> (Vec<u8>, u32, u32) {
        crate::theme::logo_rgba(size, true)
    }

    pub fn create() {
        let (rgba, w, h) = rounded_rgba(32);
        let Ok(icon) = TrayIconBuilder::new()
            .with_tooltip("Ferrocap")
            .with_icon(tray_icon::Icon::from_rgba(rgba, w, h).expect("tray icon"))
            .build()
        else {
            return;
        };
        TrayIconEvent::set_event_handler(Some(|e: TrayIconEvent| match e {
            TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
            | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => core().request_show(),
            TrayIconEvent::Click { button: MouseButton::Right, button_state: MouseButtonState::Up, position, .. } => {
                let c = core();
                *c.tray_menu.lock().unwrap() = Some((position.x as f32, position.y as f32));
                c.repaint();
            }
            _ => {}
        }));
        TRAY.with(|t| *t.borrow_mut() = Some(icon));
        refresh();
    }

    /// Update the tooltip. No-op when called off the main thread.
    pub fn refresh() {
        TRAY.with(|t| {
            if let Some(icon) = t.borrow().as_ref() {
                let s = core().settings();
                let tip = if s.paused {
                    "Ferrocap · paused".to_string()
                } else {
                    format!("Ferrocap · last {} s · {} to save", s.buffer_secs, s.clip_key.label())
                };
                let _ = icon.set_tooltip(Some(tip));
            }
        });
    }
}

// ================================================================================================
// shots
// ================================================================================================

mod shots {
    //! Lossless PNG screenshots via a one-frame Desktop Duplication grab.

    use std::path::PathBuf;
    use std::process::Stdio;

    use crate::settings::Settings;
    use crate::sys;

    pub fn take(s: &Settings, window: Option<(i32, i32, i32, i32)>, hint: Option<String>) -> Result<PathBuf, String> {
        let ffmpeg = sys::ffmpeg_path().ok_or("ffmpeg.exe not found")?;
        std::fs::create_dir_all(&s.shots_dir).map_err(|e| e.to_string())?;
        let mons = sys::monitors();
        let mut idx = (s.monitor as usize).min(mons.len() - 1);
        let mut crop = None;
        if let Some((x, y, w, h)) = window {
            let (cx, cy) = (x + w / 2, y + h / 2);
            if let Some(i) = mons.iter().position(|m| cx >= m.x && cx < m.x + m.w && cy >= m.y && cy < m.y + m.h) {
                idx = i;
            }
            let m = mons[idx];
            let x0 = (x - m.x).clamp(0, m.w);
            let y0 = (y - m.y).clamp(0, m.h);
            let x1 = (x + w - m.x).clamp(0, m.w);
            let y1 = (y + h - m.y).clamp(0, m.h);
            if x1 - x0 >= 16 && y1 - y0 >= 16 && !(x0 == 0 && y0 == 0 && x1 == m.w && y1 == m.h) {
                crop = Some((x1 - x0, y1 - y0, x0, y0));
            }
        }
        let mut vf = "hwdownload,format=bgra".to_string();
        if let Some((w, h, x, y)) = crop {
            vf += &format!(",crop={w}:{h}:{x}:{y}");
        }
        let _ = hint;
        let stem = format!("Ferrocap_Screenshot_{}", sys::timestamp());
        let path = sys::unique_path(&s.shots_dir, &stem, "png");
        let src = format!("ddagrab=output_idx={idx}:framerate=30:draw_mouse=0");
        let mut cmd = sys::quiet(&ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", &src, "-vf", &vf, "-frames:v", "1", "-y"])
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let child = cmd.spawn().map_err(|e| e.to_string())?;
        sys::adopt_child(&child);
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if !out.status.success() || !path.exists() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(err.lines().last().unwrap_or("capture failed").chars().take(140).collect());
        }
        if s.copy_shot {
            if let Err(e) = copy_to_clipboard(&path) {
                eprintln!("clipboard: {e}");
            }
        }
        Ok(path)
    }

    fn copy_to_clipboard(path: &PathBuf) -> Result<(), String> {
        let img = image::open(path).map_err(|e| e.to_string())?.to_rgba8();
        let (w, h) = img.dimensions();
        let mut cb = arboard::Clipboard::new().map_err(|e| e.to_string())?;
        cb.set_image(arboard::ImageData { width: w as usize, height: h as usize, bytes: img.into_raw().into() })
            .map_err(|e| e.to_string())
    }
}

// ================================================================================================
// library
// ================================================================================================

mod library {
    //! Clip & screenshot library with cached thumbnails (generated off-thread, only while the window is open).

    use std::collections::{HashMap, HashSet};
    use std::hash::{Hash, Hasher};
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::SystemTime;

    use crate::settings::cache_dir;
    use crate::sys;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Kind {
        Clip,
        Shot,
    }

    #[derive(Clone)]
    pub struct Item {
        pub path: PathBuf,
        pub name: String,
        pub bytes: u64,
        pub modified: SystemTime,
        pub kind: Kind,
        /// subfolder of the clips / screenshots folder the file sits in (its category)
        pub category: Option<String>,
        key: String,
    }

    #[derive(Clone)]
    pub struct Meta {
        pub thumb: Option<PathBuf>,
        pub duration: Option<f32>,
        pub game: Option<String>,
    }

    pub struct Library {
        pub clips: Vec<Item>,
        pub shots: Vec<Item>,
        /// category names (subfolders of the clips and screenshots folders), sorted
        pub categories: Vec<String>,
        meta: Arc<Mutex<HashMap<String, Meta>>>,
        queued: HashSet<String>,
        /// item key -> its large picture (None = asked for)
        large: HashMap<String, Option<PathBuf>>,
        tx: mpsc::Sender<Job>,
        /// a background rescan's result: (its generation, clips, shots, categories)
        pending: Arc<Mutex<Option<(u64, Scan)>>>,
        /// bumped by every rescan, so an older background result never replaces a newer one
        scan_gen: u64,
        scanned: bool,
        /// removed while a background rescan was running: keep them out of its result
        removed: HashSet<PathBuf>,
    }

    /// A picture for the worker threads to make.
    struct Job {
        item: Item,
        large: bool,
    }

    type Scan = (Vec<Item>, Vec<Item>, Vec<String>);

    impl Library {
        pub fn new() -> Self {
            let meta: Arc<Mutex<HashMap<String, Meta>>> = Arc::default();
            let (tx, rx) = mpsc::channel::<Job>();
            let m2 = meta.clone();
            // two at a time: filling a new library takes half as long
            let rx = Arc::new(Mutex::new(rx));
            for _ in 0..2 {
                let (rx, m2) = (rx.clone(), m2.clone());
                std::thread::Builder::new()
                    .name("thumbs".into())
                    .spawn(move || loop {
                        let next = rx.lock().unwrap().recv();
                        let Ok(item) = next else { break };
                        if item.large {
                            make_large(&item.item);
                        } else {
                            let m = make_thumb(&item.item);
                            m2.lock().unwrap().insert(item.item.key.clone(), m);
                        }
                        crate::app::core().repaint();
                    })
                    .unwrap();
            }
            Self {
                clips: vec![],
                shots: vec![],
                categories: vec![],
                meta,
                queued: HashSet::new(),
                large: HashMap::new(),
                tx,
                pending: Arc::default(),
                scan_gen: 0,
                scanned: false,
                removed: HashSet::new(),
            }
        }

        /// Rescan now, on this thread (after the user changed something and expects to see it at once).
        pub fn rescan(&mut self, clips_dir: &Path, shots_dir: &Path) {
            self.scan_gen += 1;
            self.removed.clear();
            self.apply(scan_all(clips_dir, shots_dir));
        }

        /// Rescan on a background thread; `poll_rescan` picks the result up. Listing the folders and
        /// reading every file's size and date ran on the UI thread each time the window was shown,
        /// and with a big library (or a hard drive) the window froze for a moment as it opened.
        /// The very first scan still runs right away, so the Library never flashes "Nothing here yet".
        pub fn rescan_async(&mut self, clips_dir: &Path, shots_dir: &Path) {
            if !self.scanned {
                self.rescan(clips_dir, shots_dir);
                return;
            }
            self.scan_gen += 1;
            let (gen_, slot) = (self.scan_gen, self.pending.clone());
            let (c, s) = (clips_dir.to_path_buf(), shots_dir.to_path_buf());
            std::thread::Builder::new()
                .name("library-scan".into())
                .spawn(move || {
                    let r = scan_all(&c, &s);
                    *slot.lock().unwrap() = Some((gen_, r));
                    crate::app::core().repaint();
                })
                .ok();
        }

        /// Apply a finished background rescan, if there's one.
        pub fn poll_rescan(&mut self) {
            let Some((gen_, r)) = self.pending.lock().unwrap().take() else { return };
            if gen_ == self.scan_gen {
                let (mut clips, mut shots, cats) = r;
                if !self.removed.is_empty() {
                    clips.retain(|i| !self.removed.contains(&i.path));
                    shots.retain(|i| !self.removed.contains(&i.path));
                    self.removed.clear();
                }
                self.apply((clips, shots, cats));
            }
        }

        fn apply(&mut self, (clips, shots, cats): Scan) {
            self.clips = clips;
            self.shots = shots;
            self.categories = cats;
            self.scanned = true;
        }

        /// Cached metadata; queues thumbnail generation on first request.
        pub fn meta(&mut self, item: &Item) -> Option<Meta> {
            if let Some(m) = self.meta.lock().unwrap().get(&item.key) {
                return Some(m.clone());
            }
            if self.queued.insert(item.key.clone()) {
                // fast path: already on disk from an earlier run
                let dir = thumbs_dir();
                let jpg = dir.join(format!("{}.jpg", item.key));
                if jpg.exists() {
                    let txt = std::fs::read_to_string(dir.join(format!("{}.txt", item.key))).unwrap_or_default();
                    let mut lines = txt.lines();
                    let duration = lines.next().and_then(|s| s.trim().parse().ok());
                    let game = lines.next().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                    let m = Meta { thumb: Some(jpg), duration, game };
                    self.meta.lock().unwrap().insert(item.key.clone(), m.clone());
                    return Some(m);
                }
                let _ = self.tx.send(Job { item: item.clone(), large: false });
            }
            None
        }

        /// A 960 px wide picture for the big card, made on first request (None until then).
        pub fn large_thumb(&mut self, item: &Item) -> Option<PathBuf> {
            if let Some(v) = self.large.get(&item.key) {
                if v.is_some() {
                    return v.clone();
                }
            }
            let f = thumbs_dir().join(format!("{}-l.jpg", item.key));
            if f.exists() {
                self.large.insert(item.key.clone(), Some(f.clone()));
                return Some(f);
            }
            if self.large.insert(item.key.clone(), None).is_none() {
                let _ = self.tx.send(Job { item: item.clone(), large: true });
            }
            None
        }

        pub fn remove(&mut self, path: &Path) {
            self.clips.retain(|i| i.path != path);
            self.shots.retain(|i| i.path != path);
            self.removed.insert(path.to_path_buf());
        }
    }

    fn scan_all(clips_dir: &Path, shots_dir: &Path) -> Scan {
        let mut clips = scan(clips_dir, Kind::Clip, &["mp4", "mkv", "mov"], None);
        let mut shots = scan(shots_dir, Kind::Shot, &["png", "jpg", "jpeg"], None);
        let mut cats: Vec<String> = Vec::new();
        for (dir, kind, exts, out) in [
            (clips_dir, Kind::Clip, &["mp4", "mkv", "mov"][..], &mut clips),
            (shots_dir, Kind::Shot, &["png", "jpg", "jpeg"][..], &mut shots),
        ] {
            for c in subfolders(dir) {
                out.extend(scan(&dir.join(&c), kind, exts, Some(c.clone())));
                if !cats.iter().any(|x| x.eq_ignore_ascii_case(&c)) {
                    cats.push(c);
                }
            }
            out.sort_by(|a, b| b.modified.cmp(&a.modified));
            out.truncate(600);
        }
        cats.sort_by_key(|c| c.to_lowercase());
        (clips, shots, cats)
    }

    fn thumbs_dir() -> PathBuf {
        cache_dir().join("thumbs")
    }

    /// Category folders inside `dir` (skips hidden / dot folders).
    fn subfolders(dir: &Path) -> Vec<String> {
        let mut v = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    let n = e.file_name().to_string_lossy().to_string();
                    if !n.starts_with('.') {
                        v.push(n);
                    }
                }
            }
        }
        v
    }

    fn clean_name(s: &str) -> Result<String, String> {
        let n = sys::sanitize_filename(s.trim()).trim().trim_matches('.').to_string();
        if n.is_empty() {
            return Err("Type a name first.".into());
        }
        Ok(n.chars().take(120).collect())
    }

    /// Rename a file (keeps its extension). Returns the new path.
    pub fn rename_file(path: &Path, new_name: &str) -> Result<PathBuf, String> {
        let stem = clean_name(new_name)?;
        let ext = path.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default();
        let target = path.with_file_name(if ext.is_empty() { stem } else { format!("{stem}.{ext}") });
        if target == path {
            return Ok(target);
        }
        if target.exists() {
            return Err("A file with that name already exists.".into());
        }
        std::fs::rename(path, &target).map_err(|e| format!("Couldn't rename: {e}"))?;
        Ok(target)
    }

    /// Move a file into `base/category` (or back to `base` for None). Returns the new path.
    pub fn move_to_category(path: &Path, base: &Path, category: Option<&str>) -> Result<PathBuf, String> {
        let dir = match category {
            Some(c) => base.join(clean_name(c)?),
            None => base.to_path_buf(),
        };
        if path.parent() == Some(dir.as_path()) {
            return Ok(path.to_path_buf());
        }
        std::fs::create_dir_all(&dir).map_err(|e| format!("Couldn't create the folder: {e}"))?;
        let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let ext = path.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default();
        let target = sys::unique_path(&dir, &stem, &ext);
        std::fs::rename(path, &target).map_err(|e| format!("Couldn't move: {e}"))?;
        Ok(target)
    }

    /// Create a category (a folder in the clips folder).
    pub fn create_category(base: &Path, name: &str) -> Result<String, String> {
        let n = clean_name(name)?;
        std::fs::create_dir_all(base.join(&n)).map_err(|e| format!("Couldn't create the folder: {e}"))?;
        Ok(n)
    }

    /// Rename a category in every library folder.
    pub fn rename_category(bases: &[&Path], old: &str, new: &str) -> Result<String, String> {
        let n = clean_name(new)?;
        for b in bases {
            let from = b.join(old);
            if from.is_dir() {
                let to = b.join(&n);
                if to.exists() && !to.eq(&from) {
                    return Err("A collection with that name already exists.".into());
                }
                std::fs::rename(&from, &to).map_err(|e| format!("Couldn't rename: {e}"))?;
            }
        }
        Ok(n)
    }

    /// Remove a category: its files go back to the main folder, then the empty folder is removed.
    pub fn delete_category(bases: &[&Path], name: &str) -> Result<(), String> {
        for b in bases {
            let dir = b.join(name);
            if !dir.is_dir() {
                continue;
            }
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_file() {
                        move_to_category(&p, b, None)?;
                    }
                }
            }
            let _ = std::fs::remove_dir(&dir);
        }
        Ok(())
    }

    fn scan(dir: &Path, kind: Kind, exts: &[&str], category: Option<String>) -> Vec<Item> {
        let mut v = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                let ext = p.extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
                if !exts.contains(&ext.as_str()) {
                    continue;
                }
                let Ok(md) = e.metadata() else { continue };
                let modified = md.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                let mut h = std::collections::hash_map::DefaultHasher::new();
                p.hash(&mut h);
                md.len().hash(&mut h);
                modified.hash(&mut h);
                v.push(Item {
                    name: p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
                    path: p,
                    bytes: md.len(),
                    modified,
                    kind,
                    category: category.clone(),
                    key: format!("{:016x}", h.finish()),
                });
            }
        }
        v.sort_by(|a, b| b.modified.cmp(&a.modified));
        v.truncate(300);
        v
    }

    fn parse_duration(stderr: &str) -> Option<f32> {
        let i = stderr.find("Duration: ")? + 10;
        let t = stderr.get(i..i + 11)?;
        let mut parts = t.split(':');
        let h: f32 = parts.next()?.parse().ok()?;
        let m: f32 = parts.next()?.parse().ok()?;
        let s: f32 = parts.next()?.parse().ok()?;
        Some(h * 3600.0 + m * 60.0 + s)
    }

    /// Written under another name first, so a half-written picture is never picked up.
    fn make_large(item: &Item) {
        let Some(ffmpeg) = sys::ffmpeg_path() else { return };
        let dir = thumbs_dir();
        let _ = std::fs::create_dir_all(&dir);
        let tmp = dir.join(format!("{}-l.tmp.jpg", item.key));
        let mut c = sys::quiet(&ffmpeg);
        c.args(["-hide_banner", "-loglevel", "error"]);
        if item.kind == Kind::Clip {
            c.args(["-ss", "1.5"]);
        }
        c.arg("-i").arg(&item.path);
        c.args(["-frames:v", "1", "-vf", "scale='min(960,iw)':-2:flags=lanczos", "-q:v", "3", "-y"]).arg(&tmp);
        c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if c.status().is_ok_and(|s| s.success()) && tmp.exists() {
            let _ = std::fs::rename(&tmp, dir.join(format!("{}-l.jpg", item.key)));
        }
    }

    fn make_thumb(item: &Item) -> Meta {
        let Some(ffmpeg) = sys::ffmpeg_path() else {
            return Meta { thumb: None, duration: None, game: None };
        };
        let dir = thumbs_dir();
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join(format!("{}.jpg", item.key));
        let run = |seek: Option<&str>| {
            use std::os::windows::process::CommandExt;
            let mut c = sys::quiet(&ffmpeg);
            c.args(["-hide_banner"]);
            if let Some(s) = seek {
                c.args(["-ss", s]);
            }
            c.arg("-i").arg(&item.path);
            c.args(["-frames:v", "1", "-vf", "scale=480:-2:flags=bicubic", "-q:v", "4", "-y"]).arg(&out);
            c.creation_flags(sys::CREATE_NO_WINDOW | sys::BELOW_NORMAL); // a game may be running
            c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
            c.output().ok()
        };
        let o = if item.kind == Kind::Clip { run(Some("1.5")) } else { run(None) };
        let text = o.as_ref().map(|o| String::from_utf8_lossy(&o.stderr).to_string()).unwrap_or_default();
        let duration = parse_duration(&text);
        let game = parse_title(&text);
        if item.kind == Kind::Clip && !out.exists() {
            run(None);
        }
        let _ = std::fs::write(
            dir.join(format!("{}.txt", item.key)),
            format!("{}
    {}", duration.map(|d| d.to_string()).unwrap_or_default(), game.clone().unwrap_or_default()),
        );
        Meta { thumb: out.exists().then_some(out), duration: if item.kind == Kind::Clip { duration } else { None }, game }
    }

    /// Format-level `title` from ffmpeg's banner (the first Metadata block, before any stream).
    fn parse_title(text: &str) -> Option<String> {
        let head = text.split("Stream #").next()?;
        head.lines()
            .map(str::trim)
            .find(|l| l.starts_with("title") && l.contains(':'))
            .and_then(|l| l.split_once(':'))
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }

    pub fn ago(t: SystemTime) -> String {
        let s = SystemTime::now().duration_since(t).map(|d| d.as_secs()).unwrap_or(0);
        match s {
            0..=59 => "just now".into(),
            60..=3599 => format!("{} min ago", s / 60),
            3600..=86_399 => format!("{} h ago", s / 3600),
            86_400..=604_799 => format!("{} d ago", s / 86_400),
            _ => format!("{} wk ago", s / 604_800),
        }
    }

    pub fn fmt_duration(d: f32) -> String {
        let s = d.round() as u32;
        format!("{}:{:02}", s / 60, s % 60)
    }
}

// ================================================================================================
// editor
// ================================================================================================

mod editor {
    //! Lightweight clip editor: preview player, trim / split / cut, crop with aspect presets,
    //! per-track mute + volume, frame blending, and export (lossless copy when possible).

    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Read};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Instant;

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use eframe::egui::{self, Align2, Color32, CornerRadius, Key, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, pos2, vec2};

    use crate::app::{ToastKind, core};
    use crate::settings::Blend;
    use crate::sys;
    use crate::theme::*;

    // ====================================================================== probe

    #[derive(Clone, Debug, Default)]
    pub struct Probe {
        pub duration: f64,
        pub width: u32,
        pub height: u32,
        pub fps: f64,
        pub tracks: Vec<String>,
        /// display aspect ratio when the pixels aren't square (stretched clips)
        pub dar: Option<f32>,
    }

    pub fn probe(path: &Path) -> Option<Probe> {
        let ff = sys::ffmpeg_path()?;
        let o = sys::quiet(&ff).args(["-hide_banner", "-i"]).arg(path).stdin(Stdio::null()).output().ok()?;
        let text = String::from_utf8_lossy(&o.stderr).to_string();
        let mut p = Probe::default();
        if let Some(i) = text.find("Duration: ") {
            let t = &text[i + 10..i + 21];
            let mut it = t.split(':');
            let h: f64 = it.next()?.parse().ok()?;
            let m: f64 = it.next()?.parse().ok()?;
            let s: f64 = it.next()?.parse().ok()?;
            p.duration = h * 3600.0 + m * 60.0 + s;
        }
        let mut in_audio = false;
        for line in text.lines() {
            let l = line.trim();
            if l.starts_with("Stream #") {
                in_audio = false;
                if l.contains("Video:") && p.width == 0 {
                    for tok in l.split([',', ' ']) {
                        if let Some((a, b)) = tok.split_once('x') {
                            if let (Ok(w), Ok(h)) = (a.parse::<u32>(), b.parse::<u32>()) {
                                if w >= 16 && h >= 16 {
                                    p.width = w;
                                    p.height = h;
                                }
                            }
                        }
                    }
                    if let Some(i) = l.find("DAR ") {
                        let t: String = l[i + 4..].chars().take_while(|c| c.is_ascii_digit() || *c == ':').collect();
                        if let Some((a, b)) = t.split_once(':') {
                            if let (Ok(a), Ok(b)) = (a.parse::<f32>(), b.parse::<f32>()) {
                                if b > 0.0 && l.contains("SAR ") && !l.contains("SAR 1:1") {
                                    p.dar = Some(a / b);
                                }
                            }
                        }
                    }
                    if let Some(i) = l.find(" fps") {
                        let before = &l[..i];
                        if let Some(n) = before.rsplit([' ', ',']).next() {
                            p.fps = n.parse().unwrap_or(60.0);
                        }
                    }
                } else if l.contains("Audio:") {
                    in_audio = true;
                    p.tracks.push(format!("Track {}", p.tracks.len() + 1));
                }
            } else if in_audio && (l.starts_with("title") || l.starts_with("handler_name")) {
                if let Some((_, v)) = l.split_once(':') {
                    let v = v.trim();
                    if !v.is_empty() && v != "SoundHandler" {
                        if let Some(last) = p.tracks.last_mut() {
                            *last = v.to_string();
                        }
                    }
                }
            }
        }
        if p.fps <= 0.0 {
            p.fps = 60.0;
        }
        (p.duration > 0.0).then_some(p)
    }

    // ====================================================================== player

    struct Dec {
        stop: Arc<AtomicBool>,
        pid: Arc<AtomicU32>,
    }

    struct SetOnDrop(Arc<AtomicBool>);

    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl Drop for Dec {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            kill_pid(self.pid.load(Ordering::SeqCst));
        }
    }

    fn kill_pid(pid: u32) {
        if pid == 0 {
            return;
        }
        unsafe {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Threading::*;
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !h.is_null() {
                TerminateProcess(h, 1);
                CloseHandle(h);
            }
        }
    }

    fn spawn_ff(args: &[String]) -> Option<Child> {
        let ff = sys::ffmpeg_path()?;
        let c = sys::quiet(&ff).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        sys::adopt_child(&c);
        Some(c)
    }

    type Frame = (f64, Vec<u8>);

    pub struct Player {
        path: PathBuf,
        pub dur: f64,
        pf: f64,
        src_w: u32,
        src_h: u32,
        pw: u32,
        ph: u32,
        pub playing: bool,
        pub pos: f64,
        clock_start: Instant,
        clock_pos: f64,
        vrx: Option<mpsc::Receiver<Frame>>,
        vdec: Option<Dec>,
        pending: Option<Frame>,
        still: Arc<Mutex<Option<Frame>>>,
        still_busy: Arc<AtomicBool>,
        still_want: Option<f64>,
        pub tex: Option<egui::TextureHandle>,
        audio_q: Arc<Mutex<VecDeque<f32>>>,
        audio_dec: Option<Dec>,
        stream: Option<cpal::Stream>,
        out_rate: u32,
        pub audio_filter: Option<String>,
        /// decodes on the graphics card (see `viddec`); None when that doesn't work here: ffmpeg then
        fast: Option<crate::viddec::Preview>,
        /// play was pressed, but the first picture and the first sound aren't both here yet
        waiting: bool,
        /// the audio decoder has nothing more to give
        audio_done: Arc<AtomicBool>,
        /// where playing is now (seconds, as f64 bits), for the decoder thread
        clock: Arc<AtomicU64>,
    }

    impl Player {
        pub fn new(path: &Path, p: &Probe) -> Self {
            // display width (accounts for stretched / non-square pixels)
            let disp_w = p.dar.map(|d| (p.height.max(2) as f32 * d).round() as u32).unwrap_or(p.width.max(2));
            let pw = 960u32.min(disp_w) & !1;
            let ph = ((pw as f64 * p.height.max(2) as f64 / disp_w as f64).round() as u32).max(2) & !1;
            let audio_q: Arc<Mutex<VecDeque<f32>>> = Arc::default();
            let (stream, out_rate) = open_output(audio_q.clone()).map(|(s, r)| (Some(s), r)).unwrap_or((None, 48_000));
            let mut me = Self {
                path: path.to_path_buf(),
                dur: p.duration,
                pf: p.fps.max(1.0),
                src_w: p.dar.map(|d| (p.height.max(2) as f32 * d).round() as u32).unwrap_or(p.width.max(2)),
                src_h: p.height.max(2),
                pw,
                ph,
                playing: false,
                pos: 0.0,
                clock_start: Instant::now(),
                clock_pos: 0.0,
                vrx: None,
                vdec: None,
                pending: None,
                still: Arc::default(),
                still_busy: Arc::default(),
                still_want: Some(0.0),
                tex: None,
                audio_q,
                audio_dec: None,
                stream,
                out_rate,
                audio_filter: None,
                fast: None,
                waiting: false,
                audio_done: Arc::default(),
                clock: Arc::default(),
            };
            if path.is_file() {
                // every frame of the clip, up to what the screen shows (at most 120 a second)
                let cap = sys::primary_hz().clamp(60, 120) as f64;
                let step = if me.pf <= cap * 1.1 { 0.0 } else { 1.0 / cap };
                me.fast = Some(crate::viddec::Preview::new(path, pw, ph, step, me.still.clone(), crate::app::poke));
            }
            me.audio_filter = default_audio_filter(p.tracks.len());
            me
        }

        /// Decode at the size the video is actually shown at (in physical pixels, capped at the
        /// source size), so the preview is pixel-for-pixel sharp instead of stretched.
        pub fn fit_to(&mut self, px_w: f32) {
            let w = (px_w.round() as u32).clamp(160, self.src_w) & !1;
            if (w as i64 - self.pw as i64).abs() < 24 {
                return;
            }
            self.pw = w;
            self.ph = ((w as f64 * self.src_h as f64 / self.src_w as f64).round() as u32).max(2) & !1;
            // (the picture on show stays, stretched to fit, until the sharper one is there)
            if let Some(f) = &self.fast {
                f.size(self.pw, self.ph);
            }
            if self.playing {
                self.play();
            } else {
                self.still_want = Some(self.pos);
            }
        }

        pub fn aspect(&self) -> f32 {
            self.pw as f32 / self.ph as f32
        }

        pub fn play(&mut self) {
            if self.pos >= self.dur - 0.05 {
                self.pos = 0.0;
            }
            self.playing = true;
            self.clock_pos = self.pos;
            self.clock_start = Instant::now();
            self.pending = None;
            // a few frames of slack, so a decoding hiccup at 240 fps doesn't show as a stutter
            let (tx, rx) = mpsc::sync_channel::<Frame>(if self.fast.is_some() { crate::viddec::QUEUE } else { 12 });
            self.vrx = Some(rx);
            match &self.fast {
                Some(f) => {
                    self.vdec = None;
                    self.clock = Arc::new(AtomicU64::new(self.pos.to_bits()));
                    f.play(self.pos, tx, self.clock.clone());
                }
                None => self.vdec = Some(self.start_video(self.pos, tx)),
            }
            // the clock (and the sound) start in `tick`, once picture and sound are both ready: the sound
            // used to come in 0.1-0.2 s behind the picture
            self.waiting = true;
            if let Some(s) = &self.stream {
                let _ = s.pause();
            }
            self.restart_audio();
        }

        pub fn pause(&mut self) {
            self.playing = false;
            self.waiting = false;
            self.vdec = None;
            self.vrx = None;
            self.audio_dec = None;
            self.audio_q.lock().unwrap().clear();
            if let Some(s) = &self.stream {
                let _ = s.pause();
            }
        }

        pub fn seek(&mut self, t: f64) {
            let t = t.clamp(0.0, (self.dur - 0.01).max(0.0));
            self.pos = t;
            if self.playing {
                self.play();
            } else {
                self.still_want = Some(t);
            }
        }

        pub fn restart_audio(&mut self) {
            self.audio_dec = None;
            self.audio_q.lock().unwrap().clear();
            if !self.playing {
                return;
            }
            let Some(filter) = self.audio_filter.clone() else { return };
            let stop = Arc::new(AtomicBool::new(false));
            let pid = Arc::new(AtomicU32::new(0));
            let args: Vec<String> = [
                "-hide_banner", "-loglevel", "error", "-ss", &format!("{:.3}", self.pos), "-i",
                &self.path.to_string_lossy(), "-filter_complex", &filter, "-map", "[aout]", "-f", "f32le", "-ac", "2",
                "-ar", &self.out_rate.to_string(), "pipe:1",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            let q = self.audio_q.clone();
            let (s2, p2) = (stop.clone(), pid.clone());
            let max = self.out_rate as usize; // 0.5 s stereo
            self.audio_done = Arc::new(AtomicBool::new(false));
            let done = self.audio_done.clone();
            // a track switched on or off while playing: the picture kept going while this started
            let (asked, mut catch_up, rate) = (Instant::now(), !self.waiting, self.out_rate as f64);
            std::thread::spawn(move || {
                let _done = SetOnDrop(done);
                let Some(mut c) = spawn_ff(&args) else { return };
                p2.store(c.id(), Ordering::SeqCst);
                let mut out = c.stdout.take().unwrap();
                let mut buf = vec![0u8; 8192];
                while !s2.load(Ordering::Relaxed) {
                    if std::mem::take(&mut catch_up) {
                        let mut late = vec![0u8; 8];
                        if out.read_exact(&mut late).is_err() {
                            break;
                        }
                        late.resize((asked.elapsed().as_secs_f64() * rate) as usize * 8, 0);
                        if out.read_exact(&mut late).is_err() {
                            break;
                        }
                    }
                    let n = match out.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n & !3,
                    };
                    loop {
                        if s2.load(Ordering::Relaxed) {
                            break;
                        }
                        let len = q.lock().unwrap().len();
                        if len < max {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    let mut g = q.lock().unwrap();
                    for c in buf[..n].chunks_exact(4) {
                        g.push_back(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
                    }
                }
                let _ = c.kill();
            });
            self.audio_dec = Some(Dec { stop, pid });
        }

        fn start_video(&self, t: f64, tx: mpsc::SyncSender<Frame>) -> Dec {
            let stop = Arc::new(AtomicBool::new(false));
            let pid = Arc::new(AtomicU32::new(0));
            // Decode at the rate the preview is actually shown (Ferrocap draws at most 60 fps): decoding a
            // 240 fps clip at 240 pushed ~0.9 GB/s of pictures to the app for frames nobody saw, and with
            // a game running the player fell behind and the preview stuttered. The saved clip keeps all
            // of its frames; this is only the preview.
            let (pw, ph, pf) = (self.pw, self.ph, self.pf.min(60.0));
            let flags = "area";
            let args: Vec<String> = [
                // (no -hwaccel: for a preview-sized picture the CPU decoder starts twice as fast, 0.24 s
                // instead of 0.53 s to the first frame, and keeps up better: copying each frame back from
                // the graphics card cost more than decoding it)
                "-hide_banner", "-loglevel", "error", "-threads", "0", "-ss", &format!("{t:.3}"), "-i",
                &self.path.to_string_lossy(), "-map", "0:v:0", "-vf", &format!("fps={pf},scale={pw}:{ph}:flags={flags}"),
                "-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            let (s2, p2) = (stop.clone(), pid.clone());
            std::thread::spawn(move || {
                let Some(mut c) = spawn_ff(&args) else { return };
                p2.store(c.id(), Ordering::SeqCst);
                let mut out = c.stdout.take().unwrap();
                let size = (pw * ph * 4) as usize;
                let mut i = 0u64;
                while !s2.load(Ordering::Relaxed) {
                    let mut f = vec![0u8; size];
                    if out.read_exact(&mut f).is_err() {
                        break;
                    }
                    if tx.send((t + i as f64 / pf, f)).is_err() {
                        break;
                    }
                    i += 1;
                }
                let _ = c.kill();
            });
            Dec { stop, pid }
        }

        fn request_still(&mut self, ctx: &egui::Context) {
            let Some(t) = self.still_want else { return };
            if let Some(f) = &self.fast {
                f.still(t);
                self.still_want = None;
                return;
            }
            if self.still_busy.swap(true, Ordering::SeqCst) {
                return;
            }
            self.still_want = None;
            let (pw, ph) = (self.pw, self.ph);
            let args: Vec<String> = [
                "-hide_banner", "-loglevel", "error", "-ss", &format!("{t:.3}"), "-i", &self.path.to_string_lossy(),
                "-map", "0:v:0", "-frames:v", "1", "-vf", &format!("scale={pw}:{ph}:flags=lanczos"), "-f", "rawvideo",
                "-pix_fmt", "rgba", "pipe:1",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            let (slot, busy, ctx) = (self.still.clone(), self.still_busy.clone(), ctx.clone());
            std::thread::spawn(move || {
                if let Some(mut c) = spawn_ff(&args) {
                    let mut f = vec![0u8; (pw * ph * 4) as usize];
                    if c.stdout.as_mut().unwrap().read_exact(&mut f).is_ok() {
                        *slot.lock().unwrap() = Some((t, f));
                    }
                    let _ = c.kill();
                }
                busy.store(false, Ordering::SeqCst);
                ctx.request_repaint();
            });
        }

        fn upload(&mut self, ctx: &egui::Context, rgba: &[u8]) {
            // a frame decoded before a resize has the old size: skip it, the next one will match
            if rgba.len() != (self.pw * self.ph * 4) as usize {
                if !self.playing {
                    self.still_want = Some(self.pos);
                }
                return;
            }
            // video frames are fully opaque, so they're already "premultiplied": no per-pixel conversion
            let img = egui::ColorImage::from_rgba_premultiplied([self.pw as usize, self.ph as usize], rgba);
            match &mut self.tex {
                Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                None => self.tex = Some(ctx.load_texture("preview", img, egui::TextureOptions::LINEAR)),
            }
        }

        /// Advance playback. `segs` are the kept ranges: playback skips cut parts and stops at the end.
        pub fn tick(&mut self, ctx: &egui::Context, segs: &[(f64, f64)]) {
            if self.fast.as_ref().is_some_and(|f| !f.ok()) {
                // can't decode on this graphics card: carry on with ffmpeg
                self.fast = None;
                if self.playing { self.play() } else { self.still_want = Some(self.pos) }
            }
            if self.playing && self.waiting {
                if self.pending.is_none() {
                    self.pending = self.vrx.as_ref().and_then(|rx| rx.try_recv().ok());
                }
                let sound = self.stream.is_none()
                    || self.audio_filter.is_none()
                    || self.audio_done.load(Ordering::SeqCst)
                    || self.audio_q.lock().unwrap().len() >= self.out_rate as usize / 12;
                ctx.request_repaint();
                if !(self.pending.is_some() && sound) && self.clock_start.elapsed().as_millis() < 900 {
                    return;
                }
                self.waiting = false;
                self.clock_start = Instant::now();
                if let Some(s) = &self.stream {
                    let _ = s.play();
                }
            }
            if self.playing {
                let clock = self.clock_pos + self.clock_start.elapsed().as_secs_f64();
                self.clock.store(clock.to_bits(), Ordering::Relaxed);
                // skip removed ranges
                if let Some(next) = next_kept(segs, clock) {
                    if next > clock + 0.02 {
                        self.seek(next);
                        return;
                    }
                } else {
                    self.pos = segs.last().map(|s| s.1).unwrap_or(self.dur).min(self.dur);
                    self.pause();
                    return;
                }
                let mut latest: Option<Frame> = None;
                if let Some(p) = self.pending.take() {
                    if p.0 <= clock { latest = Some(p) } else { self.pending = Some(p) }
                }
                if self.pending.is_none() {
                    if let Some(rx) = &self.vrx {
                        while let Ok(f) = rx.try_recv() {
                            if f.0 <= clock {
                                latest = Some(f);
                            } else {
                                self.pending = Some(f);
                                break;
                            }
                        }
                    }
                }
                if let Some((t, f)) = latest {
                    self.upload(ctx, &f);
                    self.pos = t;
                } else {
                    self.pos = clock.min(self.dur);
                }
                ctx.request_repaint();
            } else {
                self.request_still(ctx);
                let still = self.still.lock().unwrap().take();
                if let Some((_, f)) = still {
                    self.upload(ctx, &f);
                }
            }
        }
    }

    /// Troubleshooting: `--play-test=CLIP|SECS`: play a clip silently, without a window, and report how soon it
    /// starts, how many different pictures it shows and how far they are from the clock (the sound's).
    pub fn play_test(spec: &str) -> String {
        let (path, secs) = spec.split_once('|').unwrap_or((spec, "5"));
        let (path, secs) = (Path::new(path), secs.parse::<f64>().unwrap_or(5.0));
        let Some(pr) = probe(path) else { return "can't read the clip".into() };
        let (ctx, segs) = (egui::Context::default(), vec![(0.0, pr.duration)]);
        let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
        let mut p = Player::new(path, &pr);
        p.audio_filter = p.audio_filter.map(|f| f.replace("anull", "volume=0"));
        p.fit_to(1200.0);
        let t0 = Instant::now();
        while p.tex.is_none() && ms(t0) < 5000.0 {
            p.tick(&ctx, &segs);
            sys::sleep_precise(std::time::Duration::from_millis(1));
        }
        let mut rep = format!("first picture after {:.0} ms, {}x{} fast {}\n", ms(t0), p.pw, p.ph, p.fast.is_some());
        for from in [6.0, 14.0] {
            p.seek(from);
            let t0 = Instant::now();
            p.play();
            while p.waiting && ms(t0) < 5000.0 {
                p.tick(&ctx, &segs);
                sys::sleep_precise(std::time::Duration::from_millis(1));
            }
            rep += &format!("play from {from}: starts after {:.0} ms with {} ms of sound ready", ms(t0), p.audio_q.lock().unwrap().len() * 500 / p.out_rate as usize);
            let (t1, mut last, mut shown, mut late, mut gaps, mut at) = (Instant::now(), p.pos, 0, Vec::new(), Vec::new(), Instant::now());
            let mut dry = 0;
            while t1.elapsed().as_secs_f64() < secs / 2.0 {
                p.tick(&ctx, &segs);
                let clock = p.clock_pos + p.clock_start.elapsed().as_secs_f64();
                if p.pos != last && p.pos < clock - 0.0005 {
                    late.push((clock - p.pos) * 1000.0);
                    gaps.push(ms(at));
                    at = Instant::now();
                    last = p.pos;
                    shown += 1;
                }
                dry += (p.audio_q.lock().unwrap().len() < 200) as u32;
                sys::sleep_precise(std::time::Duration::from_micros(3500));
            }
            late.sort_by(f64::total_cmp);
            gaps.sort_by(f64::total_cmp);
            let n = late.len().max(1);
            rep += &format!(
                ", {:.0} pictures/s, behind the clock: median {:.1} ms, worst {:.1} ms; longest gap {:.1} ms; sound ran dry {dry} times\n",
                shown as f64 / t1.elapsed().as_secs_f64(), late.get(n / 2).unwrap_or(&0.0), late.last().unwrap_or(&0.0), gaps.last().unwrap_or(&0.0)
            );
            p.pause();
        }
        rep
    }

    fn next_kept(segs: &[(f64, f64)], t: f64) -> Option<f64> {
        for &(a, b) in segs {
            if t < b {
                return Some(t.max(a));
            }
        }
        None
    }

    fn default_audio_filter(n: usize) -> Option<String> {
        (n > 0).then(|| "[0:a:0]anull[aout]".to_string())
    }

    fn open_output(q: Arc<Mutex<VecDeque<f32>>>) -> Option<(cpal::Stream, u32)> {
        let host = cpal::default_host();
        let dev = host.default_output_device()?;
        let cfg = dev.default_output_config().ok()?;
        let rate = cfg.sample_rate();
        let ch = cfg.channels() as usize;
        let sc = cfg.config();
        let stream = match cfg.sample_format() {
            cpal::SampleFormat::F32 => dev
                .build_output_stream(
                    sc,
                    move |out: &mut [f32], _: &_| {
                        let mut g = q.lock().unwrap();
                        for f in out.chunks_mut(ch.max(1)) {
                            let l = g.pop_front().unwrap_or(0.0);
                            let r = g.pop_front().unwrap_or(l);
                            for (i, s) in f.iter_mut().enumerate() {
                                *s = if i % 2 == 0 { l } else { r };
                            }
                        }
                    },
                    |_| {},
                    None,
                )
                .ok()?,
            cpal::SampleFormat::I16 => dev
                .build_output_stream(
                    sc,
                    move |out: &mut [i16], _: &_| {
                        let mut g = q.lock().unwrap();
                        for f in out.chunks_mut(ch.max(1)) {
                            let l = g.pop_front().unwrap_or(0.0);
                            let r = g.pop_front().unwrap_or(l);
                            for (i, s) in f.iter_mut().enumerate() {
                                *s = ((if i % 2 == 0 { l } else { r }).clamp(-1.0, 1.0) * 32767.0) as i16;
                            }
                        }
                    },
                    |_| {},
                    None,
                )
                .ok()?,
            _ => return None,
        };
        let _ = stream.pause();
        Some((stream, rate))
    }

    // ====================================================================== editor state

    #[derive(Clone, Copy, PartialEq)]
    pub enum Aspect {
        Original,
        Free,
        Wide,
        Tall,
        Square,
        Portrait,
    }

    impl Aspect {
        fn ratio(self) -> Option<f32> {
            match self {
                Aspect::Wide => Some(16.0 / 9.0),
                Aspect::Tall => Some(9.0 / 16.0),
                Aspect::Square => Some(1.0),
                Aspect::Portrait => Some(4.0 / 5.0),
                _ => None,
            }
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Tool {
        Trim,
        Crop,
        Audio,
        Export,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Res {
        Original,
        P720,
        P1080,
        P1440,
        P2160,
    }

    impl Res {
        fn target_short(self) -> Option<f32> {
            match self {
                Res::Original => None,
                Res::P720 => Some(720.0),
                Res::P1080 => Some(1080.0),
                Res::P1440 => Some(1440.0),
                Res::P2160 => Some(2160.0),
            }
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Enhance {
        Off,
        Crisp,
        Ultra,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Size {
        Original,
        Mb25,
        Mb10,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Drag {
        Playhead,
        Edge(usize, bool),
        CropMove(Pos2, [f32; 4]),
        CropCorner(usize),
    }

    struct Job {
        progress: Arc<AtomicU32>,
        result: Arc<Mutex<Option<Result<std::path::PathBuf, String>>>>,
        pid: Arc<AtomicU32>,
        lossless: bool,
    }

    pub struct Editor {
        pub path: PathBuf,
        pub probe: Probe,
        player: Player,
        segs: Vec<(f64, f64)>,
        sel: Option<usize>,
        aspect: Aspect,
        /// normalized x, y, w, h
        crop: [f32; 4],
        tracks: Vec<(bool, f32)>,
        blend: Blend,
        blend_fps: u32,
        res: Res,
        enhance: Enhance,
        size: Size,
        tool: Tool,
        name: String,
        drag: Option<Drag>,
        strip: Arc<Mutex<Option<egui::ColorImage>>>,
        strip_tex: Option<egui::TextureHandle>,
        wave: Arc<Mutex<Option<Vec<f32>>>>,
        job: Option<Job>,
    }

    /// Pictures in the timeline's film strip.
    const STRIP_PICS: usize = 16;

    impl Editor {
        pub fn open(path: &Path) -> Result<Self, String> {
            let probe = probe(path).ok_or("Couldn't read that video")?;
            let player = Player::new(path, &probe);
            let s = core().settings();
                    let mut e = Self {
                path: path.to_path_buf(),
                segs: vec![(0.0, probe.duration)],
                sel: None,
                aspect: Aspect::Original,
                crop: [0.0, 0.0, 1.0, 1.0],
                tracks: probe.tracks.iter().enumerate().map(|(i, _)| (i == 0, 1.0)).collect(),
                blend: s.blend,
                blend_fps: s.blend_fps,
                res: Res::Original,
                enhance: Enhance::Off,
                size: Size::Original,
                tool: Tool::Trim,
                name: format!("Ferrocap_Edit_{}", sys::timestamp()),
                drag: None,
                strip: Arc::default(),
                strip_tex: None,
                wave: Arc::default(),
                job: None,
                    player,
                probe,
            };
            e.spawn_strip();
            e.spawn_wave();
            e.update_audio_filter();
            Ok(e)
        }

        fn spawn_strip(&self) {
            let (path, dur, slot) = (self.path.clone(), self.probe.duration, self.strip.clone());
            let ar = self.player.aspect();
            std::thread::spawn(move || {
                let n = STRIP_PICS;
                let w = ((90.0 * ar).round() as u32).clamp(16, 320) & !1;
                if let Ok((w, h, px)) = crate::viddec::strip(&path, dur, n, w, 90) {
                    *slot.lock().unwrap() = Some(egui::ColorImage::from_rgba_premultiplied([w, h], &px));
                    core().repaint();
                    return;
                }
                let args: Vec<String> = [
                    "-hide_banner", "-loglevel", "error", "-i", &path.to_string_lossy(), "-vf",
                    &format!("fps={:.5},scale=-2:90,tile={n}x1", n as f64 / dur.max(0.5)), "-frames:v", "1", "-f",
                    "image2pipe", "-c:v", "png", "pipe:1",
                ]
                .iter()
                .map(|s| s.to_string())
                .collect();
                if let Some(mut c) = spawn_ff(&args) {
                    let mut bytes = Vec::new();
                    let _ = c.stdout.as_mut().unwrap().read_to_end(&mut bytes);
                    let _ = c.wait();
                    if let Ok(img) = image::load_from_memory(&bytes) {
                        let img = img.to_rgba8();
                        let size = [img.width() as usize, img.height() as usize];
                        *slot.lock().unwrap() = Some(egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()));
                        core().repaint();
                    }
                }
            });
        }

        fn spawn_wave(&self) {
            if self.probe.tracks.is_empty() {
                return;
            }
            let (path, slot) = (self.path.clone(), self.wave.clone());
            std::thread::spawn(move || {
                let args: Vec<String> = [
                    "-hide_banner", "-loglevel", "error", "-i", &path.to_string_lossy(), "-map", "0:a:0", "-ac", "1",
                    "-ar", "8000", "-f", "f32le", "pipe:1",
                ]
                .iter()
                .map(|s| s.to_string())
                .collect();
                if let Some(mut c) = spawn_ff(&args) {
                    let mut bytes = Vec::new();
                    let _ = c.stdout.as_mut().unwrap().read_to_end(&mut bytes);
                    let _ = c.wait();
                    // 100 peaks per second
                    let peaks: Vec<f32> = bytes
                        .chunks(80 * 4)
                        .map(|ch| {
                            ch.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]).abs()).fold(0.0, f32::max)
                        })
                        .collect();
                    *slot.lock().unwrap() = Some(peaks);
                    core().repaint();
                }
            });
        }

        fn update_audio_filter(&mut self) {
            let on: Vec<(usize, f32)> = self.tracks.iter().enumerate().filter(|(_, t)| t.0).map(|(i, t)| (i, t.1)).collect();
            self.player.audio_filter = if on.is_empty() {
                None
            } else {
                let mut parts: Vec<String> = on.iter().map(|(i, v)| format!("[0:a:{i}]volume={v:.2}[t{i}]")).collect();
                let ins: String = on.iter().map(|(i, _)| format!("[t{i}]")).collect();
                if on.len() == 1 {
                    parts.push(format!("{ins}anull[aout]"));
                } else {
                    parts.push(format!("{ins}amix=inputs={}:normalize=0:duration=longest[aout]", on.len()));
                }
                Some(parts.join(";"))
            };
            self.player.restart_audio();
        }

        pub fn stop(&mut self) {
            self.player.pause();
        }

        fn kept_duration(&self) -> f64 {
            self.segs.iter().map(|(a, b)| b - a).sum()
        }

        fn is_lossless(&self) -> bool {
            self.size == Size::Original && self.only_trimmed()
        }

        /// Nothing changed but the start and the end: the video can be copied as it is.
        fn only_trimmed(&self) -> bool {
            self.segs.len() == 1
                && self.aspect == Aspect::Original
                && self.blend == Blend::Off
                && self.res == Res::Original
                && self.enhance == Enhance::Off
                && self.tracks.iter().enumerate().all(|(i, t)| t.0 == (i == 0) && (t.1 - 1.0).abs() < 0.01)
        }

        /// Returns `(src_w, src_h, out_w, out_h)` after crop and resolution scaling (supports both
        /// upscaling and downscaling, clamped to even H.264-compatible dimensions <= 4096).
        fn output_dims(&self) -> (u32, u32, u32, u32) {
            let (sw, sh) = (self.probe.width.max(2), self.probe.height.max(2));
            let (cw, ch) = if self.aspect != Aspect::Original {
                (
                    ((self.crop[2] * sw as f32) as u32 & !1).max(16),
                    ((self.crop[3] * sh as f32) as u32 & !1).max(16),
                )
            } else {
                (sw & !1, sh & !1)
            };
            let Some(th) = self.res.target_short() else {
                return (cw, ch, cw, ch);
            };
            let (ow, oh) = (cw as f32, ch as f32);
            let short = ow.min(oh);
            if (short - th).abs() < 2.0 {
                return (cw, ch, cw, ch);
            }
            let mut k = th / short;
            // keep within hardware H.264 4096-px dimension limit (e.g. 21:9 ultrawide at 4K)
            let max_edge = (ow * k).max(oh * k);
            if max_edge > 4096.0 {
                k *= 4096.0 / max_edge;
            }
            let tw = (((ow * k).round() as u32).max(16) + 1) & !1;
            let th_out = (((oh * k).round() as u32).max(16) + 1) & !1;
            (cw, ch, tw.min(4096), th_out.min(4096))
        }

        fn split(&mut self) {
            let t = self.player.pos;
            if let Some(i) = self.segs.iter().position(|&(a, b)| t > a + 0.1 && t < b - 0.1) {
                let (a, b) = self.segs[i];
                self.segs[i] = (a, t);
                self.segs.insert(i + 1, (t, b));
                self.sel = Some(i + 1);
            }
        }

        fn delete_sel(&mut self) {
            if let Some(i) = self.sel {
                if self.segs.len() > 1 && i < self.segs.len() {
                    self.segs.remove(i);
                    self.sel = None;
                }
            }
        }

        // ------------------------------------------------------------------ export

        fn start_export(&mut self) {
            let Some(ff) = sys::ffmpeg_path() else { return };
            let s = core().settings();
            let dir = self.path.parent().map(Path::to_path_buf).unwrap_or_else(|| s.clips_dir.clone());
            let stem = sys::sanitize_filename(&self.name);
            let out = sys::unique_path(&dir, if stem.is_empty() { "Edit" } else { &stem }, "mp4");
            let src = self.path.to_string_lossy().to_string();
            let total = self.kept_duration().max(0.1);
            let lossless = self.is_lossless();
            // A size limit: make the edit first at full quality (just a copy when it's only trimmed), then
            // fit that into the size the careful way (see `share::shrink`)
            let limit: Option<u64> = match self.size {
                Size::Mb25 => Some(24_700_000),
                Size::Mb10 => Some(9_880_000),
                Size::Original => None,
            };
            // (written under another name and renamed when it's complete, so an export that gets interrupted
            // never shows up in the library as a broken clip)
            let part = out.with_extension(crate::share::PART);
            let made = if limit.is_some() { crate::share::temp_mp4("edit") } else { part.clone() };
            let mut args: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into(), "-nostats".into()];
            if self.only_trimmed() {
                let (a, b) = self.segs[0];
                args.extend(["-ss".into(), format!("{a:.3}"), "-to".into(), format!("{b:.3}"), "-i".into(), src]);
                args.extend(["-map".into(), "0".into(), "-c".into(), "copy".into(), "-avoid_negative_ts".into(), "make_zero".into()]);
            } else {
                args.extend(["-hwaccel".into(), "auto".into(), "-i".into(), src]);
                let mut g: Vec<String> = Vec::new();
                let on: Vec<(usize, f32)> =
                    self.tracks.iter().enumerate().filter(|(_, t)| t.0).map(|(i, t)| (i, t.1)).collect();
                let mut concat_in = String::new();
                for (k, (a, b)) in self.segs.iter().enumerate() {
                    g.push(format!("[0:v]trim=start={a:.3}:end={b:.3},setpts=PTS-STARTPTS[v{k}]"));
                    concat_in += &format!("[v{k}]");
                    if !on.is_empty() {
                        let mut ins = String::new();
                        for (i, v) in &on {
                            g.push(format!("[0:a:{i}]atrim=start={a:.3}:end={b:.3},asetpts=PTS-STARTPTS,volume={v:.2}[a{k}_{i}]"));
                            ins += &format!("[a{k}_{i}]");
                        }
                        if on.len() == 1 {
                            g.push(format!("{ins}anull[a{k}]"));
                        } else {
                            g.push(format!("{ins}amix=inputs={}:normalize=0:duration=longest[a{k}]", on.len()));
                        }
                        concat_in += &format!("[a{k}]");
                    }
                }
                let n = self.segs.len();
                let has_a = !on.is_empty();
                g.push(format!("{concat_in}concat=n={n}:v=1:a={}[vc]{}", has_a as u8, if has_a { "[ac]" } else { "" }));
                // crop / upscale / enhance / blend
                let (sw, sh) = (self.probe.width as f32, self.probe.height as f32);
                let mut post: Vec<String> = Vec::new();
                if self.aspect != Aspect::Original {
                    let [x, y, w, h] = self.crop;
                    let cw = ((w * sw) as u32 & !1).max(16);
                    let chh = ((h * sh) as u32 & !1).max(16);
                    post.push(format!("crop={cw}:{chh}:{}:{}", (x * sw) as u32, (y * sh) as u32));
                }
                let (cw, ch, tw, th_out) = self.output_dims();
                let scaling = tw != cw || th_out != ch;
                let upscaling = tw > cw || th_out > ch;
                if self.enhance == Enhance::Ultra {
                    // Gently clean compression noise/blocking before upscaling or sharpening so artifacts aren't amplified.
                    post.push("hqdn3d=1.2:1.2:3:3".into());
                }
                if scaling {
                    post.push(format!("scale={tw}:{th_out}:flags=lanczos+accurate_rnd+full_chroma_int"));
                }
                match self.enhance {
                    Enhance::Off => {}
                    Enhance::Crisp => post.push("cas=0.35".into()),
                    Enhance::Ultra => post.push("cas=0.50".into()),
                }
                let (ow, oh) = (tw as f32, th_out as f32);
                let mut out_fps = self.probe.fps;
                if self.blend != Blend::Off {
                    out_fps = blend_out_fps(self.probe.fps, self.blend_fps);
                    let frames = blend_frames(self.blend, self.probe.fps, out_fps);
                    post.push(format!("tmix=frames={frames}"));
                    post.push(format!("fps={out_fps}"));
                }
                post.push("format=yuv420p".into());
                g.push(format!("[vc]{}[vout]", post.join(",")));
                args.extend(["-filter_complex".into(), g.join(";"), "-map".into(), "[vout]".into()]);
                if has_a {
                    args.extend(["-map".into(), "[ac]".into()]);
                }
                // bitrate & quality preset
                let exp_q = match self.enhance {
                    Enhance::Ultra => crate::settings::Quality::Ultra,
                    Enhance::Crisp => match s.quality {
                        crate::settings::Quality::Ultra => crate::settings::Quality::Ultra,
                        _ => crate::settings::Quality::High,
                    },
                    Enhance::Off if upscaling => match s.quality {
                        crate::settings::Quality::Ultra => crate::settings::Quality::Ultra,
                        _ => crate::settings::Quality::High,
                    },
                    Enhance::Off => s.quality,
                };
                let base_kbps = match self.enhance {
                    Enhance::Ultra => 48_000.0,
                    Enhance::Crisp => 32_000.0,
                    Enhance::Off if upscaling => 28_000.0,
                    Enhance::Off => 18_000.0,
                };
                let px = (ow * oh) as f64;
                let mut kbps = (base_kbps * (px / 2_073_600.0).powf(0.8) * (out_fps / 60.0).powf(0.6)) as u32;
                if s.bitrate_mbps > 0 && self.size == Size::Original && !upscaling && self.enhance == Enhance::Off {
                    kbps = kbps.max(s.bitrate_mbps * 1000);
                }
                kbps = kbps.clamp(1_000, 160_000);
                if limit.is_some() {
                    // only a step on the way: keep it close to the original
                    kbps = (kbps * 3 / 2).clamp(30_000, 160_000);
                }
                let enc = s.encoder_pref.codec().map(String::from).or(s.encoder.clone()).unwrap_or_else(|| "libx264".into());
                let gop = (out_fps.round() as u32 * 2).to_string();
                let k = format!("{kbps}k");
                let max = format!("{}k", (kbps * 3 / 2).min(200_000));
                let buf = format!("{}k", (kbps * 2).min(250_000));
                args.extend(crate::engine::encoder_args(&enc, &k, &max, &buf, &gop, false, exp_q, out_fps.round() as u32, 0));
                if has_a {
                    args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "192k".into()]);
                }
                args.extend(["-movflags".into(), "+faststart".into()]);
            }
            args.extend(["-map_metadata".into(), "0".into()]);
            args.extend(["-progress".into(), "pipe:1".into(), "-f".into(), "mp4".into(), "-y".into(), made.to_string_lossy().to_string()]);

            let progress = Arc::new(AtomicU32::new(0));
            let result: Arc<Mutex<Option<Result<std::path::PathBuf, String>>>> = Arc::default();
            let pid = Arc::new(AtomicU32::new(0));
            let (p2, r2, pid2) = (progress.clone(), result.clone(), pid.clone());
            std::thread::spawn(move || {
                let mut cmd = sys::quiet(&ff);
                {
                    use std::os::windows::process::CommandExt;
                    cmd.creation_flags(sys::CREATE_NO_WINDOW | sys::BELOW_NORMAL);
                }
                let child = cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
                let mut child = match child {
                    Ok(c) => c,
                    Err(e) => {
                        *r2.lock().unwrap() = Some(Err(e.to_string()));
                        return;
                    }
                };
                sys::adopt_child(&child);
                pid2.store(child.id(), Ordering::SeqCst);
                let mut err = child.stderr.take().unwrap();
                let et = std::thread::spawn(move || {
                    let mut s = String::new();
                    let _ = err.read_to_string(&mut s);
                    s
                });
                for line in BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
                    if let Some(v) = line.strip_prefix("out_time_us=") {
                        if let Ok(us) = v.trim().parse::<f64>() {
                            let share = if limit.is_some() { 250.0 } else { 1000.0 };
                            p2.store(((us / 1e6 / total).clamp(0.0, 1.0) * share) as u32, Ordering::Relaxed);
                            core().repaint();
                        }
                    }
                }
                let st = child.wait();
                let errtxt = et.join().unwrap_or_default();
                let r = match st {
                    Ok(s) if s.success() => match limit {
                        // it fits as it is: nothing to gain by encoding it again
                        Some(l) if std::fs::metadata(&made).is_ok_and(|m| m.len() <= l) => {
                            std::fs::copy(&made, &part).map(|_| ()).map_err(|e| format!("Couldn't save it: {e}"))
                        }
                        Some(l) => crate::share::shrink(&made, l, 1440, &part, &pid2, &|p| {
                            p2.store(250 + (p * 750.0) as u32, Ordering::Relaxed);
                            core().repaint();
                        }),
                        None => Ok(()),
                    },
                    _ => Err(crate::engine::tidy_error(errtxt.lines().last().unwrap_or("export failed"))),
                };
                if limit.is_some() {
                    let _ = std::fs::remove_file(&made);
                }
                let r = r.and_then(|_| std::fs::rename(&part, &out).map_err(|e| format!("Couldn't save it: {e}")));
                *r2.lock().unwrap() = Some(match r {
                    Ok(()) => Ok(out),
                    Err(e) => {
                        let _ = std::fs::remove_file(&part);
                        Err(e)
                    }
                });
                core().repaint();
            });
            self.job = Some(Job { progress, result, pid, lossless });
        }

        // ------------------------------------------------------------------ ui

        /// Returns true when the editor should close.
        pub fn ui(&mut self, ui: &mut Ui) -> bool {
            let p = pal();
            let ctx = ui.ctx().clone();
            let mut close = false;
            self.player.tick(&ctx, &self.segs);
            if self.strip_tex.is_none() {
                if let Some(img) = self.strip.lock().unwrap().take() {
                    self.strip_tex = Some(ctx.load_texture("strip", img, egui::TextureOptions::LINEAR));
                }
            }
            // finished export?
            let finished = self.job.as_ref().and_then(|j| j.result.lock().unwrap().take());
            if let Some(r) = finished {
                self.job = None;
                match r {
                    Ok(path) => {
                        core().library_dirty.store(true, Ordering::SeqCst);
                        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        core().toast(ToastKind::Clip, "Export finished", sys::human_bytes(bytes), Some(path));
                    }
                    Err(e) => core().toast(ToastKind::Error, "Export failed", e, None),
                }
            }

            // keyboard
            let typing = ctx.memory(|m| m.focused().is_some());
            if !typing {
                ctx.input(|i| {
                    if i.key_pressed(Key::Space) {
                        if self.player.playing { self.player.pause() } else { self.player.play() }
                    }
                    if i.key_pressed(Key::S) {
                        self.split();
                    }
                    if i.key_pressed(Key::Delete) || i.key_pressed(Key::Backspace) {
                        self.delete_sel();
                    }
                    if i.key_pressed(Key::ArrowLeft) {
                        let t = self.player.pos - 1.0 / self.probe.fps.max(1.0) * if i.modifiers.shift { 30.0 } else { 1.0 };
                        self.player.seek(t);
                    }
                    if i.key_pressed(Key::ArrowRight) {
                        let t = self.player.pos + 1.0 / self.probe.fps.max(1.0) * if i.modifiers.shift { 30.0 } else { 1.0 };
                        self.player.seek(t);
                    }
                });
            }

            let full = ui.available_rect_before_wrap();
            let side_w = 330.0;
            let gap = 18.0;
            let tl_h = 190.0;
            let preview_area = Rect::from_min_max(full.min, pos2(full.right() - side_w - gap, full.bottom() - tl_h - gap));
            let side = Rect::from_min_max(pos2(full.right() - side_w, full.top()), pos2(full.right(), full.bottom() - tl_h - gap));
            let tl = Rect::from_min_max(pos2(full.left(), full.bottom() - tl_h), full.max);
            ui.allocate_rect(full, Sense::hover());

            // ---------------- preview
            let painter = ui.painter().clone();
            frame_box(&painter, preview_area);
            let inner = preview_area.shrink(14.0);
            let ar = self.player.aspect();
            let mut vw = inner.width();
            let mut vh = vw / ar;
            if vh > inner.height() - 40.0 {
                vh = inner.height() - 40.0;
                vw = vh * ar;
            }
            let vid = Rect::from_center_size(pos2(inner.center().x, inner.top() + vh / 2.0), vec2(vw, vh));
            if self.drag.is_none() {
                self.player.fit_to(vid.width() * ctx.pixels_per_point());
            }
            painter.rect_filled(vid, CornerRadius::same(4), Color32::BLACK);
            if let Some(t) = &self.player.tex {
                painter.image(t.id(), vid, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
            } else {
                painter.text(vid.center(), Align2::CENTER_CENTER, "loading…", mono(12.0), p.dim);
            }
            let vresp = ui.interact(vid, ui.scope_id().with("vid"), Sense::click_and_drag());
            if self.aspect != Aspect::Original {
                self.crop_overlay(ui, vid, &vresp);
            } else if vresp.clicked() {
                if self.player.playing { self.player.pause() } else { self.player.play() }
            }
            // transport row
            let tr = Rect::from_min_max(pos2(inner.left(), vid.bottom() + 10.0), pos2(inner.right(), vid.bottom() + 38.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(tr).layout(egui::Layout::left_to_right(egui::Align::Center)), |ui| {
                if play_button(ui, self.player.playing).clicked() {
                    if self.player.playing { self.player.pause() } else { self.player.play() }
                }
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(format!("{}  /  {}", fmt_t(self.player.pos), fmt_t(self.probe.duration)))
                        .font(mono(12.5))
                        .color(p.text),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "{}×{} · {:.0} fps · {} track{}",
                            self.probe.width,
                            self.probe.height,
                            self.probe.fps,
                            self.probe.tracks.len(),
                            if self.probe.tracks.len() == 1 { "" } else { "s" }
                        ))
                        .font(mono(11.5))
                        .color(p.dim),
                    );
                });
            });

            // ---------------- side panel
            frame_box(&painter, side);
            let side_inner = side.shrink2(vec2(18.0, 16.0));
            let back_h = 50.0;
            let body_r = Rect::from_min_max(side_inner.min, pos2(side_inner.right(), (side_inner.bottom() - back_h).max(side_inner.top() + 80.0)));
            let back_r = Rect::from_min_max(pos2(side_inner.left(), body_r.bottom() + 10.0), side_inner.max);
            ui.scope_builder(egui::UiBuilder::new().max_rect(body_r), |ui| {
                ui.horizontal(|ui| {
                    let mut t = self.tool;
                    segmented(ui, &mut t, &[(Tool::Trim, "Trim"), (Tool::Crop, "Crop"), (Tool::Audio, "Audio"), (Tool::Export, "Export")], 72.0);
                    self.tool = t;
                });
                ui.add_space(12.0);
                egui::ScrollArea::vertical().id_salt("editor-side").auto_shrink([false, false]).show(ui, |ui| {
                    match self.tool {
                        Tool::Trim => self.panel_trim(ui),
                        Tool::Crop => self.panel_crop(ui),
                        Tool::Audio => self.panel_audio(ui),
                        Tool::Export => self.panel_export(ui),
                    }
                });
            });
            ui.scope_builder(egui::UiBuilder::new().max_rect(back_r), |ui| {
                ui.horizontal(|ui| {
                    if button(ui, "← Library").clicked() {
                        close = true;
                    }
                    self.export_bar(ui);
                });
            });

            // ---------------- timeline
            self.timeline(ui, tl);
            close
        }

        fn panel_trim(&mut self, ui: &mut Ui) {
            let p = pal();
            section_title(ui, "Trim & cut");
            hint(ui, "Drag the edges on the timeline. Split at the playhead (S), select a piece and Delete it to cut it out.");
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if button(ui, "Split  S").clicked() {
                    self.split();
                }
                let can_del = self.sel.is_some() && self.segs.len() > 1;
                if button_enabled(ui, "Delete piece", can_del).clicked() {
                    self.delete_sel();
                }
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if button(ui, "Set start here").clicked() {
                    let t = self.player.pos;
                    if let Some(f) = self.segs.first_mut() {
                        if t < f.1 - 0.2 {
                            f.0 = t;
                        }
                    }
                }
                if button(ui, "Set end here").clicked() {
                    let t = self.player.pos;
                    if let Some(l) = self.segs.last_mut() {
                        if t > l.0 + 0.2 {
                            l.1 = t;
                        }
                    }
                }
            });
            ui.add_space(8.0);
            if button(ui, "Reset").clicked() {
                self.segs = vec![(0.0, self.probe.duration)];
                self.sel = None;
            }
            ui.add_space(16.0);
            stat_line(ui, "Kept", &fmt_t(self.kept_duration()), p.text);
            stat_line(ui, "Pieces", &self.segs.len().to_string(), p.text);
            stat_line(ui, "Removed", &fmt_t(self.probe.duration - self.kept_duration()), p.muted);
        }

        fn panel_crop(&mut self, ui: &mut Ui) {
            section_title(ui, "Crop");
            hint(ui, "Pick a shape, then drag the box on the video. 9:16 is ready for TikTok, Shorts and Reels.");
            ui.add_space(10.0);
            let opts = [
                (Aspect::Original, "Original"),
                (Aspect::Free, "Free"),
                (Aspect::Wide, "16:9"),
                (Aspect::Tall, "9:16"),
                (Aspect::Square, "1:1"),
                (Aspect::Portrait, "4:5"),
            ];
            for row in opts.chunks(3) {
                ui.horizontal(|ui| {
                    for (a, label) in row {
                        let on = self.aspect == *a;
                        if pill(ui, label, on, 92.0).clicked() && !on {
                            self.aspect = *a;
                            self.reset_crop();
                        }
                    }
                });
                ui.add_space(4.0);
            }
            if self.aspect != Aspect::Original {
                ui.add_space(10.0);
                let w = (self.crop[2] * self.probe.width as f32) as u32 & !1;
                let h = (self.crop[3] * self.probe.height as f32) as u32 & !1;
                stat_line(ui, "Output", &format!("{w} × {h}"), pal().text);
                ui.add_space(6.0);
                if button(ui, "Center").clicked() {
                    self.crop[0] = (1.0 - self.crop[2]) / 2.0;
                    self.crop[1] = (1.0 - self.crop[3]) / 2.0;
                }
            }
        }

        fn reset_crop(&mut self) {
            let src_ar = self.probe.width as f32 / self.probe.height.max(1) as f32;
            self.crop = match self.aspect.ratio() {
                None => [0.05, 0.05, 0.9, 0.9],
                Some(r) => {
                    // largest centered box with aspect r, in normalized units
                    let (w, h) = if r < src_ar { (r / src_ar, 1.0) } else { (1.0, src_ar / r) };
                    [(1.0 - w) / 2.0, (1.0 - h) / 2.0, w, h]
                }
            };
            if self.aspect == Aspect::Original {
                self.crop = [0.0, 0.0, 1.0, 1.0];
            }
        }

        fn panel_audio(&mut self, ui: &mut Ui) {
            let p = pal();
            section_title(ui, "Audio tracks");
            hint(ui, "Mute what you don't want: Discord, your mic, the whole desktop. Mix and System already contain the app tracks.");
            ui.add_space(10.0);
            if self.probe.tracks.is_empty() {
                ui.label(egui::RichText::new("This clip has no audio.").font(body(13.0)).color(p.muted));
                return;
            }
            let mut changed = false;
            let names = self.probe.tracks.clone();
            for (i, name) in names.iter().enumerate() {
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 58.0), Sense::hover());
                let pt = ui.painter();
                pt.rect_filled(rect, CornerRadius::same(6), p.panel2);
                pt.rect_stroke(rect, CornerRadius::same(6), Stroke::new(1.0, p.line), StrokeKind::Inside);
                let on = self.tracks[i].0;
                pt.text(rect.min + vec2(14.0, 18.0), Align2::LEFT_CENTER, name, semibold(13.5), if on { p.text } else { p.dim });
                pt.text(
                    rect.min + vec2(14.0, 40.0),
                    Align2::LEFT_CENTER,
                    format!("{:.0}%", self.tracks[i].1 * 100.0),
                    mono(11.0),
                    p.muted,
                );
                let tg = Rect::from_min_size(pos2(rect.right() - 58.0, rect.center().y - 12.0), vec2(44.0, 24.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(tg), |ui| {
                    if toggle(ui, &mut self.tracks[i].0).changed() {
                        changed = true;
                    }
                });
                let sl = Rect::from_min_size(pos2(rect.left() + 64.0, rect.top() + 30.0), vec2(rect.width() - 140.0, 20.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(sl), |ui| {
                    if value_slider(ui, &mut self.tracks[i].1, 0.0, 2.0, sl.width()) {
                        changed = true;
                    }
                });
                ui.add_space(6.0);
            }
            if changed {
                self.update_audio_filter();
            }
        }

        fn panel_export(&mut self, ui: &mut Ui) {
            let p = pal();
            section_title(ui, "Export");
            ui.add_space(4.0);
            ui.label(egui::RichText::new("Name").font(mono_bold(10.5)).color(p.dim));
            ui.add(egui::TextEdit::singleline(&mut self.name).font(body(13.5)).desired_width(f32::INFINITY));
            ui.add_space(10.0);
            ui.label(egui::RichText::new("RESOLUTION").font(mono_bold(10.5)).color(p.dim));
            segmented(
                ui,
                &mut self.res,
                &[(Res::Original, "Source"), (Res::P720, "720p"), (Res::P1080, "1080p"), (Res::P1440, "1440p"), (Res::P2160, "4K")],
                55.0,
            );
            ui.add_space(10.0);
            ui.label(egui::RichText::new("UPSCALE & QUALITY").font(mono_bold(10.5)).color(p.dim));
            segmented(ui, &mut self.enhance, &[(Enhance::Off, "Standard"), (Enhance::Crisp, "Crisp"), (Enhance::Ultra, "Ultra")], 92.0);
            let (cw, ch, tw, th_out) = self.output_dims();
            let upscaling = tw > cw || th_out > ch;
            let qual_note = match (upscaling, self.enhance) {
                (true, Enhance::Off) => Some(format!("Upscales {cw}×{ch} → {tw}×{th_out} with Lanczos scaling.")),
                (true, Enhance::Crisp) => Some(format!("Upscales {cw}×{ch} → {tw}×{th_out} with Lanczos + adaptive sharpening.")),
                (true, Enhance::Ultra) => Some(format!("Upscales {cw}×{ch} → {tw}×{th_out} with denoise, Lanczos, CAS sharpening & Ultra bitrate.")),
                (false, Enhance::Crisp) => Some("Adds adaptive edge sharpening & higher export bitrate.".into()),
                (false, Enhance::Ultra) => Some("Cleans compression noise, sharpens detail & exports at Ultra quality.".into()),
                (false, Enhance::Off) => None,
            };
            if let Some(note) = qual_note {
                ui.add_space(4.0);
                hint(ui, &note);
            }
            ui.add_space(10.0);
            ui.label(egui::RichText::new("FILE SIZE").font(mono_bold(10.5)).color(p.dim));
            segmented(ui, &mut self.size, &[(Size::Original, "Best"), (Size::Mb25, "≤ 25 MB"), (Size::Mb10, "≤ 10 MB")], 92.0);
            ui.add_space(10.0);
            ui.label(egui::RichText::new("FRAME BLENDING").font(mono_bold(10.5)).color(p.dim));
            segmented(ui, &mut self.blend, &[(Blend::Off, "Off"), (Blend::Light, "Light"), (Blend::Strong, "Strong")], 92.0);
            if self.blend != Blend::Off {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Output").font(body(12.5)).color(p.muted));
                    segmented(ui, &mut self.blend_fps, &[(0, "Original"), (60, "60 fps"), (30, "30 fps")], 70.0);
                });
                let src = self.probe.fps;
                let out = blend_out_fps(src, self.blend_fps);
                let note = if (out - src).abs() < 0.5 {
                    format!("Stays {src:.0} fps, smooth as recorded, with a soft motion trail.")
                } else {
                    format!("{src:.0} → {out:.0} fps, frames merged for motion blur.")
                };
                hint(ui, &note);
            }
            ui.add_space(14.0);
            let lossless = self.is_lossless();
            let mode = if lossless {
                "Lossless copy · instant"
            } else if self.size != Size::Original {
                "Fitted to size · two passes"
            } else if upscaling || self.enhance != Enhance::Off {
                "Upscale & re-encode on GPU"
            } else {
                "Re-encode on the GPU"
            };
            stat_line(ui, "Output", &format!("{tw} × {th_out}"), if upscaling { p.accent } else { p.text });
            stat_line(ui, "Length", &fmt_t(self.kept_duration()), p.text);
            stat_line(ui, "Mode", mode, if lossless { p.accent } else { p.muted });
        }

        /// Always in view under the side panel (the export button used to be below the fold): export, or how
        /// far it is.
        fn export_bar(&mut self, ui: &mut Ui) {
            let p = pal();
            if let Some(j) = &self.job {
                let f = j.progress.load(Ordering::Relaxed) as f32 / 1000.0;
                let (r, _) = ui.allocate_exact_size(vec2(ui.available_width() - 56.0, 40.0), Sense::hover());
                let pt = ui.painter();
                pt.rect_filled(r, CornerRadius::same(10), p.panel2);
                let fr = Rect::from_min_size(r.min, vec2(r.width() * if j.lossless { 0.5 } else { f }, r.height()));
                pt.with_clip_rect(fr).rect_filled(r, CornerRadius::same(10), alpha(p.accent, 0.45));
                pt.text(r.center(), Align2::CENTER_CENTER, format!("Exporting {:.0}%", f * 100.0), semibold(13.0), p.text);
                if link(ui, "Cancel", p.muted).clicked() {
                    kill_pid(j.pid.load(Ordering::SeqCst));
                }
                return;
            }
            let here = self.tool == Tool::Export;
            if primary(ui, if here { "Export clip" } else { "Export…" }, ui.available_width()).clicked() {
                if here {
                    self.player.pause();
                    self.start_export();
                } else {
                    self.tool = Tool::Export;
                }
            }
        }

        fn crop_overlay(&mut self, ui: &mut Ui, vid: Rect, resp: &egui::Response) {
            let p = pal();
            let [x, y, w, h] = self.crop;
            let r = Rect::from_min_size(
                pos2(vid.left() + x * vid.width(), vid.top() + y * vid.height()),
                vec2(w * vid.width(), h * vid.height()),
            );
            let pt = ui.painter();
            let shade = alpha(Color32::BLACK, 0.62);
            pt.rect_filled(Rect::from_min_max(vid.min, pos2(vid.right(), r.top())), CornerRadius::ZERO, shade);
            pt.rect_filled(Rect::from_min_max(pos2(vid.left(), r.bottom()), vid.max), CornerRadius::ZERO, shade);
            pt.rect_filled(Rect::from_min_max(pos2(vid.left(), r.top()), pos2(r.left(), r.bottom())), CornerRadius::ZERO, shade);
            pt.rect_filled(Rect::from_min_max(pos2(r.right(), r.top()), pos2(vid.right(), r.bottom())), CornerRadius::ZERO, shade);
            pt.rect_stroke(r, CornerRadius::ZERO, Stroke::new(1.5, p.accent), StrokeKind::Middle);
            for i in 1..3 {
                let fx = r.left() + r.width() * i as f32 / 3.0;
                let fy = r.top() + r.height() * i as f32 / 3.0;
                pt.line_segment([pos2(fx, r.top()), pos2(fx, r.bottom())], Stroke::new(1.0, alpha(Color32::WHITE, 0.18)));
                pt.line_segment([pos2(r.left(), fy), pos2(r.right(), fy)], Stroke::new(1.0, alpha(Color32::WHITE, 0.18)));
            }
            let corners = [r.left_top(), r.right_top(), r.left_bottom(), r.right_bottom()];
            for c in corners {
                pt.rect_filled(Rect::from_center_size(c, vec2(10.0, 10.0)), CornerRadius::same(2), p.accent);
            }
            if let Some(pos) = resp.interact_pointer_pos() {
                if resp.drag_started() {
                    self.drag = corners
                        .iter()
                        .position(|c| c.distance(pos) < 14.0)
                        .map(Drag::CropCorner)
                        .or_else(|| r.contains(pos).then_some(Drag::CropMove(pos, self.crop)));
                }
                if resp.dragged() {
                    match self.drag {
                        Some(Drag::CropMove(start, orig)) => {
                            let d = pos - start;
                            self.crop[0] = (orig[0] + d.x / vid.width()).clamp(0.0, 1.0 - orig[2]);
                            self.crop[1] = (orig[1] + d.y / vid.height()).clamp(0.0, 1.0 - orig[3]);
                        }
                        Some(Drag::CropCorner(i)) => {
                            let nx = ((pos.x - vid.left()) / vid.width()).clamp(0.0, 1.0);
                            let ny = ((pos.y - vid.top()) / vid.height()).clamp(0.0, 1.0);
                            let (mut x0, mut y0, mut x1, mut y1) = (x, y, x + w, y + h);
                            match i {
                                0 => { x0 = nx; y0 = ny; }
                                1 => { x1 = nx; y0 = ny; }
                                2 => { x0 = nx; y1 = ny; }
                                _ => { x1 = nx; y1 = ny; }
                            }
                            let mut nw = (x1 - x0).max(0.05);
                            let mut nh = (y1 - y0).max(0.05);
                            if let Some(ar) = self.aspect.ratio() {
                                let src_ar = vid.width() / vid.height();
                                // keep aspect: height follows width
                                nh = nw * src_ar / ar;
                                if nh > 1.0 {
                                    nh = 1.0;
                                    nw = nh * ar / src_ar;
                                }
                            }
                            let ax = if i == 0 || i == 2 { x + w - nw } else { x };
                            let ay = if i == 0 || i == 1 { y + h - nh } else { y };
                            self.crop = [ax.clamp(0.0, 1.0 - nw), ay.clamp(0.0, 1.0 - nh), nw.min(1.0), nh.min(1.0)];
                        }
                        _ => {}
                    }
                }
            }
            if resp.drag_stopped() {
                self.drag = None;
            }
        }

        fn timeline(&mut self, ui: &mut Ui, rect: Rect) {
            let p = pal();
            let pt = ui.painter().clone();
            frame_box(&pt, rect);
            let inner = rect.shrink2(vec2(18.0, 14.0));
            let dur = self.probe.duration.max(0.01);
            let ruler = Rect::from_min_size(inner.min, vec2(inner.width(), 18.0));
            let strip = Rect::from_min_size(pos2(inner.left(), ruler.bottom() + 6.0), vec2(inner.width(), 84.0));
            let wave_r = Rect::from_min_size(pos2(inner.left(), strip.bottom() + 6.0), vec2(inner.width(), 40.0));
            let x_of = |t: f64| strip.left() + (t / dur) as f32 * strip.width();
            let t_of = |x: f32| (((x - strip.left()) / strip.width()) as f64 * dur).clamp(0.0, dur);

            // ruler
            let step = [0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0]
                .into_iter()
                .find(|s| strip.width() / (dur / s) as f32 > 70.0)
                .unwrap_or(60.0);
            let mut t = 0.0;
            while t <= dur + 0.001 {
                let x = x_of(t);
                pt.line_segment([pos2(x, ruler.bottom() - 5.0), pos2(x, ruler.bottom())], Stroke::new(1.0, p.line2));
                let label = pt.layout_no_wrap(fmt_t(t), mono(10.0), p.dim);
                if x + 3.0 + label.size().x <= rect.right() - 6.0 {
                    pt.galley(pos2(x + 3.0, ruler.center().y - 2.0 - label.size().y / 2.0), label, p.dim);
                }
                t += step;
            }

            // filmstrip
            pt.rect_filled(strip, CornerRadius::same(4), p.bg2);
            if let Some(tex) = &self.strip_tex {
                // every picture keeps its shape: the middle of it fills its share of the strip
                let n = STRIP_PICS as f32;
                let size = tex.size_vec2();
                let (pic, cell) = (size.x / n / size.y.max(1.0), strip.width() / n / strip.height());
                let part = if cell < pic { vec2(cell / pic, 1.0) } else { vec2(1.0, pic / cell) };
                for i in 0..STRIP_PICS {
                    let at = Rect::from_min_size(pos2(strip.left() + strip.width() * i as f32 / n, strip.top()), vec2(strip.width() / n, strip.height()));
                    let uv = Rect::from_center_size(pos2((i as f32 + 0.5) / n, 0.5), vec2(part.x / n, part.y));
                    pt.image(tex.id(), at, uv, alpha(Color32::WHITE, 0.75));
                }
            }
            // dim removed parts
            let mut last = 0.0;
            for &(a, b) in self.segs.iter().chain(std::iter::once(&(dur, dur))) {
                if a > last + 0.001 {
                    let r = Rect::from_min_max(pos2(x_of(last), strip.top()), pos2(x_of(a), strip.bottom()));
                    pt.rect_filled(r, CornerRadius::ZERO, alpha(p.bg, 0.82));
                    // hatching
                    let clip = pt.with_clip_rect(r);
                    let mut hx = r.left() - r.height();
                    while hx < r.right() {
                        clip.line_segment([pos2(hx, r.bottom()), pos2(hx + r.height(), r.top())], Stroke::new(1.0, alpha(p.warn, 0.25)));
                        hx += 9.0;
                    }
                }
                last = b;
            }
            // kept segments
            for (i, &(a, b)) in self.segs.iter().enumerate() {
                let r = Rect::from_min_max(pos2(x_of(a), strip.top()), pos2(x_of(b), strip.bottom()));
                let sel = self.sel == Some(i);
                pt.rect_stroke(r, CornerRadius::same(4), Stroke::new(if sel { 2.0 } else { 1.2 }, if sel { p.accent2 } else { p.accent }), StrokeKind::Inside);
                for (x, left) in [(r.left(), true), (r.right(), false)] {
                    let hr = Rect::from_center_size(pos2(if left { x + 5.0 } else { x - 5.0 }, r.center().y), vec2(10.0, 40.0));
                    pt.rect_filled(hr, CornerRadius::same(4), p.accent);
                    pt.line_segment([hr.center() - vec2(0.0, 9.0), hr.center() + vec2(0.0, 9.0)], Stroke::new(1.5, on(p.accent)));
                }
            }

            // waveform
            pt.rect_filled(wave_r, CornerRadius::same(4), p.bg2);
            if let Some(w) = self.wave.lock().unwrap().as_ref() {
                let n = w.len().max(1);
                let cols = wave_r.width() as usize / 2;
                for c in 0..cols {
                    let i0 = c * n / cols;
                    let i1 = ((c + 1) * n / cols).max(i0 + 1).min(n);
                    let v = w[i0..i1].iter().cloned().fold(0.0, f32::max).min(1.0).sqrt();
                    let x = wave_r.left() + c as f32 * 2.0 + 1.0;
                    let t = t_of(x);
                    let kept = self.segs.iter().any(|&(a, b)| t >= a && t <= b);
                    let h = (v * wave_r.height() * 0.9).max(1.0);
                    pt.line_segment(
                        [pos2(x, wave_r.center().y - h / 2.0), pos2(x, wave_r.center().y + h / 2.0)],
                        Stroke::new(1.2, if kept { alpha(p.accent2, 0.8) } else { alpha(p.dim, 0.5) }),
                    );
                }
            } else {
                pt.text(wave_r.center(), Align2::CENTER_CENTER, "reading audio…", mono(10.5), p.dim);
            }

            // interaction: hit-test where the button went DOWN (not where the drag was recognised),
            // so grabbing a trim handle always resizes instead of moving the playhead
            let area = Rect::from_min_max(ruler.min, wave_r.max);
            let resp = ui.interact(area, ui.scope_id().with("timeline"), Sense::click_and_drag());
            let edge_at = |segs: &[(f64, f64)], pos: Pos2| -> Option<Drag> {
                if pos.y < strip.top() - 6.0 || pos.y > wave_r.bottom() + 4.0 {
                    return None;
                }
                let mut best: Option<(f32, Drag)> = None;
                for (i, &(a, b)) in segs.iter().enumerate() {
                    for (x, left) in [(x_of(a), true), (x_of(b), false)] {
                        let d = (x - pos.x).abs();
                        if d <= 12.0 && best.map(|(bd, _)| d < bd).unwrap_or(true) {
                            best = Some((d, Drag::Edge(i, left)));
                        }
                    }
                }
                best.map(|(_, d)| d)
            };
            let timeline_drag = matches!(self.drag, Some(Drag::Playhead) | Some(Drag::Edge(..)));
            if resp.is_pointer_button_down_on() && !timeline_drag {
                if let Some(o) = ui.input(|i| i.pointer.press_origin()) {
                    if area.contains(o) {
                        let hit = edge_at(&self.segs, o);
                        self.drag = Some(hit.unwrap_or(Drag::Playhead));
                        if hit.is_none() {
                            let t = t_of(o.x);
                            if strip.contains(o) {
                                self.sel = self.segs.iter().position(|&(a, b)| t >= a && t <= b);
                            }
                            self.player.seek(t);
                        }
                    }
                }
            }
            let timeline_drag = matches!(self.drag, Some(Drag::Playhead) | Some(Drag::Edge(..)));
            if timeline_drag && ui.input(|i| i.pointer.primary_down()) {
                if let Some(pos) = ui.ctx().pointer_interact_pos() {
                    let t = t_of(pos.x);
                    match self.drag {
                        Some(Drag::Playhead) => {
                            if (t - self.player.pos).abs() > 0.02 {
                                self.player.seek(t);
                            }
                        }
                        Some(Drag::Edge(i, left)) if i < self.segs.len() => {
                            let lo = if i > 0 { self.segs[i - 1].1 } else { 0.0 };
                            let hi = if i + 1 < self.segs.len() { self.segs[i + 1].0 } else { dur };
                            if left {
                                self.segs[i].0 = t.clamp(lo, self.segs[i].1 - 0.2);
                                self.player.seek(self.segs[i].0);
                            } else {
                                self.segs[i].1 = t.clamp(self.segs[i].0 + 0.2, hi);
                                self.player.seek((self.segs[i].1 - 0.03).max(self.segs[i].0));
                            }
                            self.sel = Some(i);
                        }
                        _ => {}
                    }
                }
            }
            if timeline_drag && !ui.input(|i| i.pointer.primary_down()) {
                self.drag = None;
            }
            // cursor + handle highlight
            let grabbing = matches!(self.drag, Some(Drag::Edge(..)));
            let hover_edge = resp.hover_pos().and_then(|h| edge_at(&self.segs, h));
            if grabbing || hover_edge.is_some() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            } else if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if let Some(Drag::Edge(i, left)) = if grabbing { self.drag } else { hover_edge } {
                if let Some(&(a, b)) = self.segs.get(i) {
                    let x = if left { x_of(a) } else { x_of(b) };
                    let hr = Rect::from_center_size(pos2(if left { x + 5.0 } else { x - 5.0 }, strip.center().y), vec2(10.0, 44.0));
                    pt.rect_filled(hr.expand(4.0), CornerRadius::same(5), alpha(p.accent, 0.25));
                    pt.rect_filled(hr, CornerRadius::same(4), p.accent);
                    pt.line_segment([hr.center() - vec2(0.0, 9.0), hr.center() + vec2(0.0, 9.0)], Stroke::new(1.5, on(p.accent)));
                    let tt = if left { a } else { b };
                    let lab = fmt_t(tt);
                    let g = pt.layout_no_wrap(lab, semibold(11.5), on(p.accent));
                    let tr = Rect::from_center_size(pos2(x, strip.top() - 12.0), g.size() + vec2(12.0, 6.0));
                    pt.rect_filled(tr, CornerRadius::same(5), p.accent);
                    pt.galley(tr.min + vec2(6.0, 3.0), g, on(p.accent));
                }
            }

            // playhead
            let x = x_of(self.player.pos);
            pt.line_segment([pos2(x, ruler.top()), pos2(x, wave_r.bottom())], Stroke::new(1.5, p.text));
            let tri = vec![pos2(x - 6.0, ruler.top()), pos2(x + 6.0, ruler.top()), pos2(x, ruler.top() + 8.0)];
            pt.add(egui::Shape::convex_polygon(tri, p.text, Stroke::NONE));
        }
    }

    // ====================================================================== small ui helpers

    fn fmt_t(t: f64) -> String {
        let t = t.max(0.0);
        let m = (t / 60.0).floor() as u32;
        let s = t - m as f64 * 60.0;
        format!("{m}:{s:05.2}")
    }

    fn frame_box(p: &egui::Painter, r: Rect) {
        card(p, r);
    }

    fn section_title(ui: &mut Ui, t: &str) {
        ui.label(egui::RichText::new(t).font(semibold(18.0)).color(pal().text));
    }

    fn hint(ui: &mut Ui, t: &str) {
        ui.label(egui::RichText::new(t).font(body(12.5)).color(pal().muted));
    }

    fn stat_line(ui: &mut Ui, k: &str, v: &str, c: Color32) {
        let p = pal();
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
        ui.painter().text(r.left_center(), Align2::LEFT_CENTER, k, body(12.5), p.muted);
        ui.painter().text(r.right_center(), Align2::RIGHT_CENTER, v, mono_bold(12.5), c);
        hline(ui, r.bottom(), r.left(), r.right());
    }

    fn play_button(ui: &mut Ui, playing: bool) -> egui::Response {
        let p = pal();
        let (r, resp) = ui.allocate_exact_size(vec2(34.0, 28.0), Sense::click());
        let pt = ui.painter();
        pt.rect_filled(r, CornerRadius::same(4), if resp.hovered() { p.accent } else { p.panel2 });
        pt.rect_stroke(r, CornerRadius::same(4), Stroke::new(1.0, p.line2), StrokeKind::Inside);
        let c = r.center();
        let col = if resp.hovered() { p.ink } else { p.text };
        if playing {
            for dx in [-4.0, 1.5] {
                pt.rect_filled(Rect::from_min_size(c + vec2(dx, -6.0), vec2(3.0, 12.0)), CornerRadius::ZERO, col);
            }
        } else {
            pt.add(egui::Shape::convex_polygon(vec![c + vec2(-4.0, -7.0), c + vec2(7.0, 0.0), c + vec2(-4.0, 7.0)], col, Stroke::NONE));
        }
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    fn pill(ui: &mut Ui, label: &str, on: bool, w: f32) -> egui::Response {
        let p = pal();
        let (r, resp) = ui.allocate_exact_size(vec2(w, 32.0), Sense::click());
        let pt = ui.painter();
        pt.rect_filled(r, CornerRadius::same(8), if on { p.text } else if resp.hovered() { p.panel3 } else { p.panel2 });
        pt.rect_stroke(r, CornerRadius::same(8), Stroke::new(1.0, if on { p.text } else { p.line2 }), StrokeKind::Inside);
        pt.text(r.center(), Align2::CENTER_CENTER, label, semibold(12.5), if on { p.bg } else { p.text });
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    fn button_enabled(ui: &mut Ui, label: &str, enabled: bool) -> egui::Response {
        if enabled {
            button(ui, label)
        } else {
            let p = pal();
            let font = semibold(13.0);
            let w = ui.painter().layout_no_wrap(label.to_string(), font.clone(), p.dim).size().x + 28.0;
            let (r, resp) = ui.allocate_exact_size(vec2(w, 34.0), Sense::hover());
            ui.painter().rect_stroke(r, CornerRadius::same(4), Stroke::new(1.0, p.line), StrokeKind::Inside);
            ui.painter().text(r.center(), Align2::CENTER_CENTER, label, font, p.dim);
            resp
        }
    }

    /// How many recorded frames go into each blended frame, like a camera shutter: Light keeps the
    /// shutter open for half of each output frame (subtle blur, stays sharp), Strong for the whole
    /// frame (cinematic). The old settings averaged a full frame (Light) and two full frames (Strong),
    /// which smeared motion into ghosts.
    pub fn blend_frames(blend: Blend, src_fps: f64, out_fps: f64) -> u32 {
        let ratio = (src_fps / out_fps.max(1.0)).round().max(1.0) as u32;
        match blend {
            Blend::Off => 1,
            // same frame rate out as in: a soft trail, every frame kept (smooth as the recording)
            Blend::Light if ratio == 1 => 2,
            Blend::Strong if ratio == 1 => 4,
            Blend::Light => ratio.div_ceil(2).max(2),
            Blend::Strong => ratio.max(3),
        }
    }

    /// Output frame rate for blending. 0 = keep the recording's rate. Otherwise the closest rate that
    /// divides the recording evenly (144 -> 72, not 60), so frames drop in an even pattern instead of
    /// the uneven cadence that made blended clips judder.
    pub fn blend_out_fps(src_fps: f64, setting: u32) -> f64 {
        let src = src_fps.max(1.0);
        if setting == 0 || setting as f64 >= src - 0.5 {
            return src;
        }
        src / (src / setting as f64).round().max(1.0)
    }

    /// Post-process a freshly saved clip with frame blending, replacing it in place. Runs in the background.
    pub fn blend_in_place(path: PathBuf) {
        std::thread::spawn(move || {
            let Some(pr) = probe(&path) else { return };
            let s = core().settings();
            let Some(ff) = sys::ffmpeg_path() else { return };
            let out_fps = blend_out_fps(pr.fps, s.blend_fps);
            let frames = blend_frames(s.blend, pr.fps, out_fps);
            let tmp = path.with_extension("blend.mp4");
            let enc = s.encoder_pref.codec().map(String::from).or(s.encoder.clone()).unwrap_or_else(|| "libx264".into());
            let kbps = s.video_kbps(pr.width, pr.height);
            let gop = (out_fps.round() as u32 * 2).to_string();
            let mut cmd = sys::quiet(&ff);
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(sys::CREATE_NO_WINDOW | sys::BELOW_NORMAL);
            }
            cmd.args(["-hide_banner", "-loglevel", "error", "-hwaccel", "auto", "-i"]).arg(&path);
            cmd.args(["-map", "0:v:0", "-map", "0:a?", "-vf", &format!("tmix=frames={frames},fps={out_fps},format=yuv420p")]);
            cmd.args(crate::engine::encoder_args(&enc, &format!("{kbps}k"), &format!("{}k", kbps * 3 / 2), &format!("{}k", kbps * 2), &gop, false, s.quality, out_fps.round() as u32, 0));
            cmd.args(["-c:a", "copy", "-map_metadata", "0", "-movflags", "+faststart", "-y"]).arg(&tmp);
            cmd.args(["-progress", "pipe:1", "-nostats"]);
            cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
            crate::app::hud_set(crate::app::HudPhase::Working { title: "Adding motion blur".into(), detail: format!("{:.0} s clip", pr.duration), progress: Some(0.0) });
            if let Ok(c) = cmd.spawn() {
                sys::adopt_child(&c);
                let mut c = c;
                if let Some(o) = c.stdout.take() {
                    use std::io::BufRead;
                    for line in std::io::BufReader::new(o).lines().map_while(Result::ok) {
                        if let Some(v) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) {
                            crate::app::hud_progress((v / 1e6 / pr.duration.max(0.1)) as f32);
                        }
                    }
                }
                if c.wait().map(|s| s.success()).unwrap_or(false) && std::fs::rename(&tmp, &path).is_ok() {
                    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    crate::app::hud_set(crate::app::HudPhase::Done { title: "Clip saved".into(), detail: format!("Motion blur · {:.0} s · {}", pr.duration, sys::human_bytes(bytes)) });
                    core().library_dirty.store(true, Ordering::SeqCst);
                    core().repaint();
                } else {
                    let _ = std::fs::remove_file(&tmp);
                    crate::app::hud_set(crate::app::HudPhase::Done { title: "Clip saved".into(), detail: "Motion blur didn't work, kept the original".into() });
                }
            }
        });
    }
}

// ================================================================================================
// app
// ================================================================================================

mod app {
    //! Shared app state used by the UI, tray, and hotkey thread.

    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Instant;

    use crate::engine::{Engine, Saved};
    use crate::settings::{Settings, ShotMode};
    use crate::{hotkeys, shots, sys};

    #[derive(Clone, Copy, PartialEq)]
    pub enum ToastKind {
        Clip,
        Shot,
        Error,
    }

    /// The on-screen saving badge.
    #[derive(Clone)]
    pub enum HudPhase {
        /// saving / rendering; progress 0..1 when known (rendered clips), None = indeterminate
        Working { title: String, detail: String, progress: Option<f32> },
        Done { title: String, detail: String },
        Failed { detail: String },
    }

    /// Report progress of the work the badge is showing (ignored if it isn't showing work).
    pub fn hud_progress(p: f32) {
        if let Some(c) = CORE.get() {
            if let Some(h) = c.hud.lock().unwrap().as_mut() {
                if let HudPhase::Working { progress, .. } = &mut h.phase {
                    *progress = Some(p.clamp(0.0, 1.0));
                }
            }
        }
    }

    /// Show the badge (when the setting is on).
    pub fn hud_set(phase: HudPhase) {
        if let Some(c) = CORE.get() {
            // looking at Ferrocap itself: its own in-app notification says it, no need for both. But a
            // notification already up always gets its next step (it used to stay on "Rendering clip"
            // forever when Ferrocap was in front by the time the clip finished).
            let mut hud = c.hud.lock().unwrap();
            if hud.is_some() || (c.settings().save_hud && !sys::own_window_foreground()) {
                *hud = Some(Hud { phase, since: Instant::now() });
                drop(hud);
                crate::badge::ensure_running();
            }
        }
    }

    #[derive(Clone)]
    pub struct Hud {
        pub phase: HudPhase,
        pub since: Instant,
    }

    #[derive(Clone)]
    pub struct Toast {
        pub kind: ToastKind,
        pub title: String,
        pub detail: String,
        pub path: Option<PathBuf>,
        pub born: Instant,
    }

    pub struct Core {
        pub settings: Mutex<Settings>,
        pub engine: Arc<Engine>,
        pub ctx: OnceLock<eframe::egui::Context>,
        pub toasts: Mutex<Vec<Toast>>,
        pub hud: Mutex<Option<Hud>>,
        pub show_request: AtomicBool,
        pub quit_request: AtomicBool,
        pub library_dirty: AtomicBool,
        pub hotkey_error: Mutex<Option<String>>,
        pub shot_busy: AtomicBool,
        pub open_in_editor: Mutex<Option<PathBuf>>,
        /// physical screen position of a tray right-click, waiting for the UI to open the menu
        pub tray_menu: Mutex<Option<(f32, f32)>>,
        /// page the UI should switch to when shown (from the tray menu)
        pub goto: Mutex<Option<u8>>,
    }

    static CORE: OnceLock<Arc<Core>> = OnceLock::new();

    pub fn init(settings: Settings) -> Arc<Core> {
        let engine = Engine::new(settings.clone());
        let core = Arc::new(Core {
            settings: Mutex::new(settings),
            engine,
            ctx: OnceLock::new(),
            toasts: Mutex::new(Vec::new()),
            hud: Mutex::new(None),
            show_request: AtomicBool::new(false),
            quit_request: AtomicBool::new(false),
            library_dirty: AtomicBool::new(true),
            hotkey_error: Mutex::new(None),
            shot_busy: AtomicBool::new(false),
            open_in_editor: Mutex::new(None),
            tray_menu: Mutex::new(None),
            goto: Mutex::new(None),
        });
        let _ = CORE.set(core.clone());
        core
    }

    pub fn core_ready() -> bool {
        CORE.get().is_some()
    }

    pub fn core() -> &'static Arc<Core> {
        CORE.get().expect("core not initialised")
    }

    /// Something to show changed: draw again (does nothing before the app is up).
    pub fn poke() {
        if let Some(c) = CORE.get() {
            c.repaint();
        }
    }

    /// Called from the engine thread once the encoder has been auto-detected.
    pub fn on_encoder_detected(enc: &str) {
        if let Some(c) = CORE.get() {
            let mut s = c.settings.lock().unwrap();
            s.encoder = Some(enc.to_string());
            s.save();
            c.repaint();
        }
    }

    impl Core {
        pub fn repaint(&self) {
            if let Some(ctx) = self.ctx.get() {
                ctx.request_repaint();
            }
        }

        pub fn settings(&self) -> Settings {
            self.settings.lock().unwrap().clone()
        }

        pub fn request_show(&self) {
            self.show_request.store(true, Ordering::SeqCst);
            self.repaint();
            sys::wake_main_window();
        }

        pub fn request_quit(&self) {
            self.quit_request.store(true, Ordering::SeqCst);
            self.repaint();
            sys::wake_main_window();
        }

        pub fn toast(&self, kind: ToastKind, title: impl Into<String>, detail: impl Into<String>, path: Option<PathBuf>) {
            let mut t = self.toasts.lock().unwrap();
            t.push(Toast { kind, title: title.into(), detail: detail.into(), path, born: Instant::now() });
            if t.len() > 4 {
                t.remove(0);
            }
            drop(t);
            self.repaint();
        }

        pub fn apply(&self, new: Settings) {
            let old = {
                let mut s = self.settings.lock().unwrap();
                let old = s.clone();
                *s = new.clone();
                old
            };
            if old == new {
                return;
            }
            new.save();
            self.engine.update_settings(&new);
            if old.clip_key != new.clip_key || old.shot_key != new.shot_key || old.record_key != new.record_key || old.snip_override != new.snip_override {
                hotkeys::reload();
            }
            if old.start_with_windows != new.start_with_windows {
                sys::set_start_with_windows(new.start_with_windows);
            }
            if old.clips_dir != new.clips_dir || old.shots_dir != new.shots_dir {
                self.library_dirty.store(true, Ordering::SeqCst);
            }
            crate::tray::refresh();
        }

        pub fn save_clip(&'static self) {
            if self.engine.saving.swap(true, Ordering::SeqCst) {
                return;
            }
            // Grab the game's window title now, before anything can steal focus.
            let hint = crate::procs::game_name();
            // Feedback right away: the clip's content is fixed the moment F8 is pressed, and saving a
            // big (or stitched) clip can take a few seconds.
            {
                let s = self.settings();
                if s.sound {
                    sys::play(sys::Sound::Clip);
                }
                let secs = self.engine.stats().held_secs.min(s.buffer_secs as f32).round() as u32;
                hud_set(HudPhase::Working {
                    title: "Saving clip".into(),
                    detail: match &hint {
                        Some(g) => format!("{g} · last {secs} s"),
                        None => format!("Last {secs} s"),
                    },
                    progress: None,
                });
                self.repaint();
            }
            let game_name = hint.clone();
            std::thread::spawn(move || {
                sys::background_thread();
                let s = self.settings();
                let r = self.engine.save_clip(&s.clips_dir, hint);
                self.engine.saving.store(false, Ordering::SeqCst);
                match r {
                    Saved::Ok { path, secs, bytes } => {
                        let will_blend = s.blend_on_save && s.blend != crate::settings::Blend::Off;
                        if !will_blend {
                            hud_set(HudPhase::Done {
                                title: "Clip saved".into(),
                                detail: match &game_name {
                                    Some(g) => format!("{g} · {:.0} s · {}", secs, sys::human_bytes(bytes)),
                                    None => format!("{:.0} s · {}", secs, sys::human_bytes(bytes)),
                                },
                            });
                        }
                        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                        self.toast(
                            ToastKind::Clip,
                            "Clip saved",
                            format!("{:.0} s · {} · {}", secs, sys::human_bytes(bytes), name),
                            Some(path.clone()),
                        );
                        self.library_dirty.store(true, Ordering::SeqCst);
                        if s.blend_on_save && s.blend != crate::settings::Blend::Off {
                            crate::editor::blend_in_place(path);
                        }
                    }
                    Saved::Err(e) => {
                        if s.sound {
                            sys::play(sys::Sound::Error);
                        }
                        hud_set(HudPhase::Failed { detail: e.clone() });
                        self.toast(ToastKind::Error, "Couldn't save clip", e, None);
                    }
                }
            });
        }

        pub fn screenshot(&'static self) {
            if self.shot_busy.swap(true, Ordering::SeqCst) {
                return;
            }
            let rect = {
                let s = self.settings.lock().unwrap();
                if s.shot_mode == ShotMode::Window { sys::foreground_rect() } else { None }
            };
            let hint = sys::foreground_title();
            std::thread::spawn(move || {
                let s = self.settings();
                let r = shots::take(&s, rect, hint);
                self.shot_busy.store(false, Ordering::SeqCst);
                match r {
                    Ok(path) => {
                        if s.sound {
                            sys::play(sys::Sound::Shot);
                        }
                        let what = if s.copy_shot { "Saved + copied to clipboard" } else { "Saved as PNG" };
                        if s.shot_editor {
                            crate::snip::open_file(path.clone());
                        }
                        self.toast(ToastKind::Shot, "Screenshot", what, Some(path));
                        self.library_dirty.store(true, Ordering::SeqCst);
                    }
                    Err(e) => self.toast(ToastKind::Error, "Screenshot failed", e, None),
                }
            });
        }

        /// Folder recordings go to: a "Recordings" collection in the clips folder.
        pub fn recordings_dir(&self) -> PathBuf {
            self.settings().clips_dir.join("Recordings")
        }

        /// Start a recording, or stop the one in progress and save it.
        pub fn toggle_recording(&'static self) {
            let s = self.settings();
            if self.engine.recording_secs().is_some() {
                let Some(r) = self.engine.stop_recording() else { return };
                if s.sound {
                    sys::play(sys::Sound::Clip);
                }
                hud_set(HudPhase::Working { title: "Saving recording".into(), detail: format!("{:.0} s", r.parts.iter().map(|p| p.1).sum::<f32>()), progress: None });
                self.repaint();
                std::thread::spawn(move || match crate::engine::finish_recording(r) {
                    Ok((files, secs, bytes)) => {
                        let len = format!("{}:{:02}", secs as u32 / 60, secs as u32 % 60);
                        hud_set(HudPhase::Done { title: "Recording saved".into(), detail: format!("{len} · {}", sys::human_bytes(bytes)) });
                        let name = files[0].file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                        self.toast(ToastKind::Clip, "Recording saved", format!("{len} · {} · {name}", sys::human_bytes(bytes)), files.first().cloned());
                        self.library_dirty.store(true, Ordering::SeqCst);
                    }
                    Err(e) => {
                        if s.sound {
                            sys::play(sys::Sound::Error);
                        }
                        hud_set(HudPhase::Failed { detail: e.clone() });
                        self.toast(ToastKind::Error, "Couldn't save the recording", e, None);
                    }
                });
            } else {
                let game = crate::procs::game_name();
                match self.engine.start_recording(&self.recordings_dir(), game) {
                    Ok(()) => {
                        if s.sound {
                            sys::play(sys::Sound::Shot);
                        }
                        hud_set(HudPhase::Done { title: "Recording".into(), detail: format!("Press {} again to stop", s.record_key.label()) });
                    }
                    Err(e) => {
                        hud_set(HudPhase::Failed { detail: e.clone() });
                        self.toast(ToastKind::Error, "Couldn't start recording", e, None);
                    }
                }
            }
            self.repaint();
        }

        pub fn toggle_pause(&self) {
            let mut s = self.settings();
            s.paused = !s.paused;
            self.apply(s);
        }
    }
}

// ================================================================================================
// theme
// ================================================================================================

mod theme {
    //! Look & feel: graphite palettes with one accent each, a hand-made 5×7 pixel font, pixel-art icons,
    //! and the widget kit. Clean, rounded cards; pixels for the details that give it character.

    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering};

    use eframe::egui::{
        self, Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Pos2, Rect, Response, Sense,
        Stroke, StrokeKind, Ui, Vec2, pos2, text::LayoutJob, vec2,
    };

    use crate::settings::{CustomTheme, ThemeId};

    #[derive(Clone, Copy)]
    pub struct Pal {
        pub bg: Color32,
        pub bg2: Color32,
        pub panel: Color32,
        pub panel2: Color32,
        pub panel3: Color32,
        pub line: Color32,
        pub line2: Color32,
        pub text: Color32,
        pub muted: Color32,
        pub dim: Color32,
        pub accent: Color32,
        /// the accent, lightened as far as needed to be readable as text or an icon on the dark surfaces
        /// (a deep red or blue accent is fine as a fill, but nearly vanishes as text)
        pub hot: Color32,
        pub accent2: Color32,
        pub warn: Color32,
        pub good: Color32,
        pub ink: Color32,
        pub glow: [Color32; 3],
    }

    const fn rgb(h: u32) -> Color32 {
        Color32::from_rgb((h >> 16) as u8, (h >> 8) as u8, h as u8)
    }

    static THEME: AtomicU8 = AtomicU8::new(0);
    static CUSTOM: std::sync::RwLock<CustomTheme> = std::sync::RwLock::new(CustomTheme {
        accent: [0x8b, 0x5c, 0xf6],
        surface: [0x8b, 0x5c, 0xf6],
        tint: 0.30,
        lift: 0.35,
    });

    pub fn set_custom(c: CustomTheme) {
        if let Ok(mut g) = CUSTOM.write() {
            *g = c;
        }
    }

    pub fn current_custom() -> CustomTheme {
        CUSTOM.read().map(|g| *g).unwrap_or_default()
    }

    pub fn rgb_to_hsv(c: [u8; 3]) -> (f32, f32, f32) {
        let (r, g, b) = (c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0);
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let d = max - min;
        let h = if d < 1e-6 {
            0.0
        } else if (max - r).abs() < 1e-6 {
            ((g - b) / d).rem_euclid(6.0) / 6.0
        } else if (max - g).abs() < 1e-6 {
            ((b - r) / d + 2.0) / 6.0
        } else {
            ((r - g) / d + 4.0) / 6.0
        };
        let s = if max < 1e-6 { 0.0 } else { d / max };
        (h.clamp(0.0, 1.0), s.clamp(0.0, 1.0), max.clamp(0.0, 1.0))
    }

    pub fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [u8; 3] {
        let h = h.rem_euclid(1.0) * 6.0;
        let s = s.clamp(0.0, 1.0);
        let v = v.clamp(0.0, 1.0);
        let c = v * s;
        let x = c * (1.0 - (h % 2.0 - 1.0).abs());
        let m = v - c;
        let (r, g, b) = match h as u32 {
            0 => (c, x, 0.0),
            1 => (x, c, 0.0),
            2 => (0.0, c, x),
            3 => (0.0, x, c),
            4 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        [((r + m) * 255.0).round() as u8, ((g + m) * 255.0).round() as u8, ((b + m) * 255.0).round() as u8]
    }

    pub fn parse_hex_rgb(s: &str) -> Option<[u8; 3]> {
        let s = s.trim().trim_start_matches('#');
        if s.len() == 6 {
            let r = u8::from_str_radix(&s[0..2], 16).ok()?;
            let g = u8::from_str_radix(&s[2..4], 16).ok()?;
            let b = u8::from_str_radix(&s[4..6], 16).ok()?;
            Some([r, g, b])
        } else if s.len() == 3 {
            let r = u8::from_str_radix(&s[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&s[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&s[2..3], 16).ok()? * 17;
            Some([r, g, b])
        } else {
            None
        }
    }

    pub fn current_theme_index() -> u8 {
        THEME.load(Ordering::Relaxed)
    }

    /// The Ferrocap logo in the current theme's colours: on the dark rounded tile (`tile`) or just the
    /// mark. The F runs from white at the top into the theme's accent (neutral silver on the default
    /// theme); the record dot stays red. Straight RGBA, `size` x `size`. Cached per theme and size.
    pub fn logo_rgba(size: u32, tile: bool) -> (Vec<u8>, u32, u32) {
        use std::collections::HashMap;
        use std::sync::Mutex;
        static CACHE: std::sync::OnceLock<Mutex<HashMap<(u8, [u8; 3], u32, bool), Vec<u8>>>> = std::sync::OnceLock::new();
        let theme = THEME.load(Ordering::Relaxed);
        let size = size.max(8);
        let id = ThemeId::ALL[theme as usize % ThemeId::ALL.len()];
        let accent = palette(id).accent;
        let accent_key = if id == ThemeId::Custom { [accent.r(), accent.g(), accent.b()] } else { [0, 0, 0] };
        let key = (theme, accent_key, size, tile);
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Some(v) = cache.lock().unwrap().get(&key) {
            return (v.clone(), size, size);
        }
        let lerp = |a: [f32; 3], b: [f32; 3], t: f32| [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t];
        let c3 = |c: Color32| [c.r() as f32, c.g() as f32, c.b() as f32];
        let white = [255.0f32, 255.0, 255.0];
        // gradient stops along the F (canvas fraction): white, light, accent, deeper accent
        let (mid, main, deep, glow) = if id == ThemeId::Ferro {
            ([232.0, 232.0, 236.0], [178.0, 178.0, 186.0], [128.0, 128.0, 136.0], [200.0, 200.0, 210.0])
        } else {
            let a = c3(accent);
            (lerp(white, a, 0.45), a, [a[0] * 0.86, a[1] * 0.86, a[2] * 0.86], a)
        };
        let stops: [(f32, [f32; 3]); 5] = [(0.0, white), (0.24, white), (0.47, mid), (0.66, main), (1.0, deep)];
        let grad = |t: f32| {
            for w in stops.windows(2) {
                if t <= w[1].0 {
                    return lerp(w[0].1, w[1].1, ((t - w[0].0) / (w[1].0 - w[0].0)).clamp(0.0, 1.0));
                }
            }
            deep
        };
        let load = |b: &[u8]| {
            let img = image::load_from_memory(b).map(|i| i.to_rgba8()).unwrap_or_else(|_| image::RgbaImage::new(1, 1));
            image::imageops::resize(&img, size, size, image::imageops::FilterType::Lanczos3)
        };
        let (mask, dot) = if tile {
            (load(include_bytes!("../assets/tile-mask.png")), load(include_bytes!("../assets/tile-dot.png")))
        } else {
            (load(include_bytes!("../assets/logo-mask.png")), load(include_bytes!("../assets/logo-dot.png")))
        };
        let mut out = if tile { load(include_bytes!("../assets/tile-bg.png")) } else { image::RgbaImage::new(size, size) };
        // straight-alpha "over"
        let over = |d: &mut image::Rgba<u8>, c: [f32; 3], a: f32| {
            if a <= 0.0 {
                return;
            }
            let da = d[3] as f32 / 255.0;
            let oa = a + da * (1.0 - a);
            for i in 0..3 {
                d[i] = ((c[i] * a + d[i] as f32 * da * (1.0 - a)) / oa).round().clamp(0.0, 255.0) as u8;
            }
            d[3] = (oa * 255.0).round() as u8;
        };
        if tile {
            let g = load(include_bytes!("../assets/tile-glow.png"));
            for (d, s) in out.pixels_mut().zip(g.pixels()) {
                if d[3] > 0 {
                    over(d, glow, s[3] as f32 / 255.0 * if id == ThemeId::Ferro { 0.6 } else { 1.0 });
                }
            }
        }
        // the F's own height, so the gradient sits the same on the tile and the bare mark
        let rows: Vec<u32> = (0..size).filter(|&y| (0..size).any(|x| mask.get_pixel(x, y)[3] > 24)).collect();
        let (y0, y1) = (rows.first().copied().unwrap_or(0) as f32, rows.last().copied().unwrap_or(size - 1) as f32);
        for y in 0..size {
            let tf = ((y as f32 - y0) / (y1 - y0).max(1.0)).clamp(0.0, 1.0);
            let base = grad(0.19 + 0.62 * tf);
            for x in 0..size {
                let m = mask.get_pixel(x, y);
                if m[3] == 0 {
                    continue;
                }
                let lit = lerp(base, white, m[0] as f32 / 255.0 * 0.9);
                over(out.get_pixel_mut(x, y), lit, m[3] as f32 / 255.0);
            }
        }
        for (d, s) in out.pixels_mut().zip(dot.pixels()) {
            over(d, [s[0] as f32, s[1] as f32, s[2] as f32], s[3] as f32 / 255.0);
        }
        let v = out.into_raw();
        let mut g = cache.lock().unwrap();
        if g.len() > 64 {
            g.clear();
        }
        g.insert(key, v.clone());
        (v, size, size)
    }

    pub fn set_theme(t: ThemeId) {
        THEME.store(t as u8, Ordering::Relaxed);
    }

    /// Track colors for audio sources (green, blue, yellow, coral, violet, cyan).
    pub const TRACK_COLORS: [Color32; 6] =
        [rgb(0x22c55e), rgb(0x3b82f6), rgb(0xfacc15), rgb(0xff7a59), rgb(0xa78bfa), rgb(0x22d3ee)];

    pub fn current_theme() -> ThemeId {
        ThemeId::ALL[THEME.load(Ordering::Relaxed) as usize % ThemeId::ALL.len()]
    }

    pub fn palette(t: ThemeId) -> Pal {
        let base = |bg: u32, bg2: u32, panel: u32, panel2: u32, panel3: u32, line: u32, line2: u32| {
            (rgb(bg), rgb(bg2), rgb(panel), rgb(panel2), rgb(panel3), rgb(line), rgb(line2))
        };
        let mut text = rgb(0xededf0);
        let mut muted = rgb(0xa6a6b0);
        let mut dim = rgb(0x7b7b86);
        let (bg, bg2, panel, panel2, panel3, line, line2, accent, accent2, ink, glow) = match t {
            ThemeId::Ferro => {
                let b = base(0x0c0a09, 0x0f0d0c, 0x151312, 0x1b1817, 0x25211f, 0x211e1c, 0x2d2926);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0xff7a2e), rgb(0xffb26b), rgb(0x170802), [rgb(0x9c2408), rgb(0xff5b14), rgb(0xffe2b0)])
            }
            ThemeId::Sable => {
                let b = base(0x0e0e0f, 0x111112, 0x171718, 0x1c1c1e, 0x262628, 0x222224, 0x2e2e31);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0xf4f4f4), rgb(0xd9f99d), rgb(0x0e0e0e), [rgb(0x4b38d8), rgb(0xb05ad0), rgb(0xffffff)])
            }
            ThemeId::Cobalt => {
                let b = base(0x0c0d10, 0x101216, 0x16181d, 0x1c1f25, 0x262a32, 0x23272e, 0x313641);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0x3b82f6), rgb(0x7dd3fc), rgb(0x020814), [rgb(0x1a2f8a), rgb(0x3b82f6), rgb(0xd2f1ff)])
            }
            ThemeId::Verdant => {
                let b = base(0x0d0e0d, 0x111311, 0x171917, 0x1d201d, 0x272b27, 0x242824, 0x323732);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0x22c55e), rgb(0xbef264), rgb(0x04130a), [rgb(0x15603a), rgb(0x22c55e), rgb(0xecfccb)])
            }
            ThemeId::Crimson => {
                let b = base(0x0e0a0b, 0x120d0e, 0x191213, 0x201718, 0x2b1f21, 0x261b1d, 0x352629);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0xef3b4a), rgb(0xff9aa2), rgb(0x160305), [rgb(0x7a0d1c), rgb(0xef3b4a), rgb(0xffd6da)])
            }
            ThemeId::Amethyst => {
                let b = base(0x0d0b10, 0x110e15, 0x17141d, 0x1e1a26, 0x2a2434, 0x25202e, 0x342d40);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0xa855f7), rgb(0xd8b4fe), rgb(0x0f0518), [rgb(0x4c1d95), rgb(0xa855f7), rgb(0xf3e8ff)])
            }
            ThemeId::Sakura => {
                let b = base(0x100b0e, 0x140e12, 0x1b1419, 0x231a20, 0x30232c, 0x2a1f27, 0x3a2a35);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0xf472b6), rgb(0xfbcfe8), rgb(0x1a0510), [rgb(0x9d174d), rgb(0xf472b6), rgb(0xfdf2f8)])
            }
            ThemeId::Gold => {
                let b = base(0x0e0d0a, 0x12110d, 0x191713, 0x201e18, 0x2c2920, 0x26231b, 0x363126);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0xfbbf24), rgb(0xfde68a), rgb(0x150f00), [rgb(0x854d0e), rgb(0xfbbf24), rgb(0xfef9c3)])
            }
            ThemeId::Lagoon => {
                let b = base(0x0a0d0e, 0x0d1213, 0x12191a, 0x182022, 0x212c2e, 0x1d2628, 0x2a3638);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0x14b8a6), rgb(0x99f6e4), rgb(0x01110f), [rgb(0x115e59), rgb(0x14b8a6), rgb(0xccfbf1)])
            }
            ThemeId::Frost => {
                let b = base(0x0b0d11, 0x0f1217, 0x151920, 0x1b2029, 0x262d39, 0x212733, 0x2f3746);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0x88c0ff), rgb(0xe0f2fe), rgb(0x04101e), [rgb(0x2b4c7e), rgb(0x88c0ff), rgb(0xf0f9ff)])
            }
            ThemeId::Synthwave => {
                let b = base(0x0b0714, 0x100a1c, 0x160f26, 0x1e1533, 0x2a1e47, 0x271d3d, 0x3b2c5c);
                text = rgb(0xf5ecff);
                muted = rgb(0xb09dc9);
                dim = rgb(0x8a76a6);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0xff2e97), rgb(0x22d3ee), rgb(0x180412), [rgb(0x9d174d), rgb(0xff2e97), rgb(0x22d3ee)])
            }
            ThemeId::Aurora => {
                let b = base(0x070b11, 0x0a1018, 0x0f1722, 0x15202e, 0x1e2c3e, 0x1a2738, 0x26384f);
                text = rgb(0xedf7fb);
                muted = rgb(0x8faab8);
                dim = rgb(0x6d8797);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0x2dd4bf), rgb(0xa78bfa), rgb(0x031412), [rgb(0x0f766e), rgb(0x38bdf8), rgb(0xc084fc)])
            }
            ThemeId::Phosphor => {
                let b = base(0x050906, 0x070d08, 0x0b140d, 0x101c13, 0x17281b, 0x142619, 0x1f3a26);
                text = rgb(0xd9ffe0);
                muted = rgb(0x76b884);
                dim = rgb(0x548a61);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0x39ff14), rgb(0xffb000), rgb(0x031104), [rgb(0x14532d), rgb(0x39ff14), rgb(0xbbf7d0)])
            }
            ThemeId::Matcha => {
                let b = base(0x0c0f0c, 0x101410, 0x161b16, 0x1d241d, 0x273027, 0x222b22, 0x303c30);
                text = rgb(0xf0efe8);
                muted = rgb(0xa1ab9e);
                dim = rgb(0x7b8778);
                (b.0, b.1, b.2, b.3, b.4, b.5, b.6, rgb(0x8fd19e), rgb(0xeadfc4), rgb(0x09130b), [rgb(0x2f5e3d), rgb(0x8fd19e), rgb(0xf5f0e1)])
            }
            ThemeId::Custom => {
                let ct = current_custom();
                let acc = Color32::from_rgb(ct.accent[0], ct.accent[1], ct.accent[2]);
                let (ah, asat, aval) = rgb_to_hsv(ct.accent);
                let a2 = hsv_to_rgb((ah + 0.08) % 1.0, (asat * 0.62).clamp(0.12, 0.85), (aval + 0.25).min(1.0));
                let acc2 = Color32::from_rgb(a2[0], a2[1], a2[2]);
                let (sh, ssat, _) = rgb_to_hsv(ct.surface);
                let srgb = hsv_to_rgb(sh, ssat.max(0.25), 0.55);
                let sc = Color32::from_rgb(srgb[0], srgb[1], srgb[2]);
                let tint = ct.tint.clamp(0.0, 1.0);
                let lift = ct.lift.clamp(0.0, 1.0);
                let step = |l: f32, t_mul: f32| -> Color32 {
                    let g = (l * 255.0).round().clamp(0.0, 255.0) as u8;
                    mix(Color32::from_rgb(g, g, g), sc, tint * t_mul)
                };
                let b0 = 0.025 + lift * 0.055;
                let bg = step(b0, 0.14);
                let bg2 = step(b0 + 0.015, 0.16);
                let panel = step(b0 + 0.036, 0.19);
                let panel2 = step(b0 + 0.062, 0.22);
                let panel3 = step(b0 + 0.098, 0.25);
                let line = step(b0 + 0.088, 0.26);
                let line2 = step(b0 + 0.135, 0.30);
                text = mix(rgb(0xf0f0f3), mix(sc, Color32::WHITE, 0.86), tint * 0.30);
                muted = mix(rgb(0xa6a6b0), mix(sc, rgb(0xc4c4ce), 0.72), tint * 0.32);
                dim = mix(rgb(0x7b7b86), mix(sc, rgb(0x8c8c98), 0.68), tint * 0.35);
                let g0 = mix(bg, acc, 0.45);
                let g2 = mix(acc, Color32::WHITE, 0.72);
                (bg, bg2, panel, panel2, panel3, line, line2, acc, acc2, on(acc), [g0, acc, g2])
            }
        };
        Pal {
            bg,
            bg2,
            panel,
            panel2,
            panel3,
            line,
            line2,
            text,
            muted,
            dim,
            accent,
            hot: readable(accent, panel2),
            accent2,
            warn: rgb(0xf05252),
            good: rgb(0x22c55e),
            ink,
            glow,
        }
    }

    fn luminance(c: Color32) -> f32 {
        let f = |v: u8| {
            let v = v as f32 / 255.0;
            if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
    }

    /// `c` moved towards white until it has 4.5:1 contrast on `surface`.
    fn readable(c: Color32, surface: Color32) -> Color32 {
        let ls = luminance(surface);
        // first at full strength (keeps the hue vivid), then mixed with white
        let k = 255.0 / c.r().max(c.g()).max(c.b()).max(1) as f32;
        let vivid = Color32::from_rgb((c.r() as f32 * k) as u8, (c.g() as f32 * k) as u8, (c.b() as f32 * k) as u8);
        (0..=6)
            .map(|i| mix(c, vivid, i as f32 / 6.0))
            .chain((1..=12).map(|i| mix(vivid, Color32::WHITE, i as f32 / 14.0)))
            .find(|x| (luminance(*x) + 0.05) / (ls + 0.05) >= 4.5)
            .unwrap_or(Color32::WHITE)
    }

    pub fn pal() -> Pal {
        // asked for by every widget, every frame: worked out once per theme
        thread_local!(static LAST: std::cell::Cell<Option<(ThemeId, CustomTheme, Pal)>> = const { std::cell::Cell::new(None) });
        let id = current_theme();
        let custom = current_custom();
        let mut p = match LAST.get() {
            Some((i, c, p)) if i == id && c == custom => p,
            _ => {
                let p = palette(id);
                LAST.set(Some((id, custom, p)));
                p
            }
        };
        if id == ThemeId::Aurora {
            static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            let s = T0.get_or_init(std::time::Instant::now).elapsed().as_secs_f32() * 0.35;
            let k1 = s.sin() * 0.5 + 0.5;
            let k2 = (s + 2.1).sin() * 0.5 + 0.5;
            let teal = rgb(0x2dd4bf);
            let sky = rgb(0x38bdf8);
            let violet = rgb(0xa78bfa);
            p.accent = if k1 < 0.5 { mix(teal, sky, k1 * 2.0) } else { mix(sky, violet, (k1 - 0.5) * 2.0) };
            p.hot = readable(p.accent, p.panel2);
            p.accent2 = if k2 < 0.5 { mix(violet, teal, k2 * 2.0) } else { mix(teal, sky, (k2 - 0.5) * 2.0) };
        }
        p
    }

    /// Subtle theme-specific signature atmosphere (Aurora northern-lights ribbon, Phosphor CRT scanlines,
    /// Synthwave neon edge) — cheap GPU mesh, zero layout impact.
    pub fn theme_ambient(p: &egui::Painter, full: Rect, t: f32) {
        use egui::epaint::{Mesh, Vertex, WHITE_UV};
        match current_theme() {
            ThemeId::Aurora => {
                let c = pal();
                let h = 110.0f32.min(full.height() * 0.25);
                let steps = 16usize;
                let mut m = Mesh::default();
                for i in 0..=steps {
                    let u = i as f32 / steps as f32;
                    let x = full.left() + full.width() * u;
                    let wave = (u * 4.5 + t * 0.55).sin() * 0.5 + 0.5;
                    let col = mix(c.accent, c.accent2, wave);
                    let a = 0.09 + 0.06 * (u * 3.14159).sin();
                    m.vertices.push(Vertex { pos: pos2(x, full.top()), uv: WHITE_UV, color: alpha(col, a) });
                    m.vertices.push(Vertex { pos: pos2(x, full.top() + h * (0.7 + 0.3 * wave)), uv: WHITE_UV, color: Color32::TRANSPARENT });
                    if i > 0 {
                        let k = (i * 2) as u32;
                        m.add_triangle(k - 2, k - 1, k);
                        m.add_triangle(k - 1, k + 1, k);
                    }
                }
                p.add(egui::Shape::mesh(m));
            }
            ThemeId::Synthwave => {
                let mut m = Mesh::default();
                let (c1, c2) = (alpha(rgb(0xff2e97), 0.10), alpha(rgb(0x22d3ee), 0.09));
                let y1 = full.top() + 72.0;
                m.vertices.push(Vertex { pos: full.left_top(), uv: WHITE_UV, color: c1 });
                m.vertices.push(Vertex { pos: full.right_top(), uv: WHITE_UV, color: c2 });
                m.vertices.push(Vertex { pos: pos2(full.right(), y1), uv: WHITE_UV, color: Color32::TRANSPARENT });
                m.vertices.push(Vertex { pos: pos2(full.left(), y1), uv: WHITE_UV, color: Color32::TRANSPARENT });
                m.add_triangle(0, 1, 2);
                m.add_triangle(0, 2, 3);
                p.add(egui::Shape::mesh(m));
            }
            ThemeId::Phosphor => {
                // crisp subtle CRT scanlines drawn as one batched mesh
                let step = 4.0;
                let col = alpha(rgb(0x39ff14), 0.025);
                let mut m = Mesh::default();
                let mut y = full.top();
                while y < full.bottom() {
                    let i = m.vertices.len() as u32;
                    m.vertices.push(Vertex { pos: pos2(full.left(), y), uv: WHITE_UV, color: col });
                    m.vertices.push(Vertex { pos: pos2(full.right(), y), uv: WHITE_UV, color: col });
                    m.vertices.push(Vertex { pos: pos2(full.right(), y + 1.0), uv: WHITE_UV, color: col });
                    m.vertices.push(Vertex { pos: pos2(full.left(), y + 1.0), uv: WHITE_UV, color: col });
                    m.add_triangle(i, i + 1, i + 2);
                    m.add_triangle(i, i + 2, i + 3);
                    y += step;
                }
                p.add(egui::Shape::mesh(m));
            }
            _ => {}
        }
    }

    pub fn alpha(c: Color32, a: f32) -> Color32 {
        Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (a.clamp(0.0, 1.0) * 255.0) as u8)
    }

    /// Multiply a (possibly translucent) color's opacity by `k`.
    pub fn alpha_mul(c: Color32, k: f32) -> Color32 {
        let [r, g, b, a] = c.to_srgba_unmultiplied();
        Color32::from_rgba_unmultiplied(r, g, b, (a as f32 * k.clamp(0.0, 1.0)) as u8)
    }

    pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
        let t = t.clamp(0.0, 1.0);
        let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t) as u8;
        Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
    }

    /// Readable ink on top of `c` (dark on bright accents, white on dark ones).
    pub fn on(c: Color32) -> Color32 {
        let l = 0.299 * c.r() as f32 + 0.587 * c.g() as f32 + 0.114 * c.b() as f32;
        if l > 150.0 { rgb(0x0b0b0b) } else { Color32::WHITE }
    }

    // ------------------------------------------------------------------ fonts

    pub fn display(size: f32) -> FontId {
        FontId::new(size, FontFamily::Name("display".into()))
    }
    pub fn semibold(size: f32) -> FontId {
        FontId::new(size, FontFamily::Name("semibold".into()))
    }
    pub fn body(size: f32) -> FontId {
        FontId::proportional(size)
    }
    pub fn mono(size: f32) -> FontId {
        FontId::monospace(size)
    }
    pub fn mono_bold(size: f32) -> FontId {
        FontId::new(size, FontFamily::Name("monob".into()))
    }

    pub fn install_fonts(ctx: &egui::Context) {
        let mut fonts = FontDefinitions::default();
        let dp = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
        let dm = fonts.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();
        let mut load = |key: &str, files: &[&str]| -> bool {
            for f in files {
                if let Ok(bytes) = std::fs::read(format!("C:\\Windows\\Fonts\\{f}")) {
                    fonts.font_data.insert(key.to_string(), Arc::new(FontData::from_owned(bytes)));
                    return true;
                }
            }
            false
        };
        let ok = [
            ("ui", load("ui", &["segoeui.ttf"])),
            ("ui-sb", load("ui-sb", &["seguisb.ttf", "segoeuib.ttf"])),
            // Bahnschrift (every Windows 10 / 11): the DIN road-sign face, for titles and big numbers
            ("display", load("display", &["bahnschrift.ttf", "seguisb.ttf", "segoeuib.ttf"])),
            // Windows' own icon font (Segoe Fluent Icons on 11, Segoe MDL2 Assets on 10)
            ("icons", load("icons", &["SegoeIcons.ttf", "segmdl2.ttf"])),
            ("mono", load("mono", &["consola.ttf", "CascadiaMono.ttf"])),
            ("mono-b", load("mono-b", &["consolab.ttf", "consola.ttf"])),
        ];
        if let Some(d) = fonts.font_data.get_mut("display") {
            // variable font: semibold (ignored by the fixed-weight fallbacks)
            Arc::make_mut(d).tweak.coords = egui::epaint::text::VariationCoords::new([(b"wght", 600.0)]);
        }
        let has = |k: &str| ok.iter().any(|(n, o)| *n == k && *o);
        let fam = |first: &[&str], rest: &Vec<String>| -> Vec<String> {
            let mut v: Vec<String> = first.iter().filter(|k| has(k)).map(|s| s.to_string()).collect();
            v.extend(rest.iter().cloned());
            v
        };
        fonts.families.insert(FontFamily::Proportional, fam(&["ui"], &dp));
        fonts.families.insert(FontFamily::Monospace, fam(&["mono"], &dm));
        fonts.families.insert(FontFamily::Name("semibold".into()), fam(&["ui-sb", "ui"], &dp));
        fonts.families.insert(FontFamily::Name("display".into()), fam(&["display", "ui-sb", "ui"], &dp));
        // small caps labels ("COLLECTIONS", "FRAME BLENDING") read better in the UI face than Consolas Bold
        fonts.families.insert(FontFamily::Name("monob".into()), fam(&["ui-sb", "ui"], &dp));
        if has("icons") {
            fonts.families.insert(FontFamily::Name("icons".into()), vec!["icons".into()]);
            if let Some(data) = fonts.font_data.get("icons") {
                if let Ok(f) = ab_glyph::FontRef::try_from_slice((*data.font).as_ref()) {
                    use ab_glyph::Font as _;
                    let mut have = 0u64;
                    for (i, ic) in Icon::ALL.iter().enumerate() {
                        if let Some(cp) = icon_glyph(*ic) {
                            if f.glyph_id(cp).0 != 0 {
                                have |= 1 << i;
                            }
                        }
                    }
                    ICON_GLYPHS.store(have, Ordering::Relaxed);
                }
            }
        }
        ctx.set_fonts(fonts);
    }

    pub fn apply_visuals(ctx: &egui::Context) {
        let p = pal();
        let mut style = (*ctx.global_style()).clone();
        let v = &mut style.visuals;
        *v = egui::Visuals::dark();
        v.panel_fill = p.bg;
        v.window_fill = p.panel2;
        v.extreme_bg_color = p.bg2;
        v.faint_bg_color = p.panel;
        v.override_text_color = Some(p.text);
        v.selection.bg_fill = alpha(p.accent, 0.35);
        v.selection.stroke = Stroke::new(1.0, p.accent);
        v.hyperlink_color = p.accent2;
        v.window_stroke = Stroke::new(1.0, p.line2);
        v.window_corner_radius = CornerRadius::same(10);
        v.menu_corner_radius = CornerRadius::same(10);
        v.text_cursor.stroke = Stroke::new(1.5, p.accent);
        for (w, fill, stroke) in [
            (&mut v.widgets.noninteractive, p.panel, p.line),
            (&mut v.widgets.inactive, p.panel2, p.line2),
            (&mut v.widgets.hovered, p.panel3, p.line2),
            (&mut v.widgets.active, p.panel3, p.accent),
            (&mut v.widgets.open, p.panel3, p.line2),
        ] {
            w.bg_fill = fill;
            w.weak_bg_fill = fill;
            w.bg_stroke = Stroke::new(1.0, stroke);
            w.corner_radius = CornerRadius::same(8);
            w.fg_stroke = Stroke::new(1.0, p.text);
        }
        style.spacing.item_spacing = vec2(8.0, 8.0);
        style.spacing.button_padding = vec2(12.0, 6.0);
        style.spacing.scroll.bar_width = 6.0;
        style.spacing.scroll.floating = true;
        style.animation_time = 0.14;
        style.interaction.selectable_labels = false;
        ctx.set_global_style(style);
    }

    // ------------------------------------------------------------------ pixel font



    fn snap(v: f32, ppp: f32) -> f32 {
        (v * ppp).round() / ppp
    }

    /// Cell size in points snapped to whole physical pixels (so the pixels stay crisp).
    pub fn pixel_cell(ctx: &egui::Context, cell: f32) -> f32 {
        let ppp = ctx.pixels_per_point();
        ((cell * ppp).round().max(1.0)) / ppp
    }




    /// Big number with a dimmed tail, like "$11.55M" in the reference: `head` bright, `tail` muted.
    /// `pos` is the left of the baseline-ish bottom edge.
    pub fn big_value(p: &egui::Painter, left_bottom: Pos2, head: &str, tail: &str, size: f32) -> Rect {
        let c = pal();
        let g1 = p.layout_no_wrap(head.to_string(), semibold(size), c.text);
        let g2 = p.layout_no_wrap(tail.to_string(), semibold(size), alpha(c.text, 0.38));
        let h = g1.size().y;
        let top = left_bottom.y - h;
        let w1 = g1.size().x;
        let w2 = g2.size().x;
        p.galley(pos2(left_bottom.x, top), g1, c.text);
        p.galley(pos2(left_bottom.x + w1, top), g2, c.text);
        Rect::from_min_size(pos2(left_bottom.x, top), vec2(w1 + w2, h))
    }

    // ------------------------------------------------------------------ pixel icons

    #[derive(Clone, Copy, PartialEq)]
    pub enum Icon {
        Live,
        Library,
        Editor,
        Settings,
        Clip,
        Cpu,
        Memory,
        Wave,
        Stream,
        Gamepad,
        Audio,
        Key,
        Folder,
        Palette,
        Chip,
        Arrow,
        Search,
        Calendar,
        Power,
        Plus,
        Check,
        Sidebar,
        Chevron,
        Cursor,
        Camera,
        Pen,
        Highlighter,
        LineTool,
        RectTool,
        EllipseTool,
        TextTool,
        Pixelate,
        Crop,
        Eraser,
        Undo,
        Redo,
        Copy,
        Save,
        Trash,
        More,
        Heart,
        Eye,
        Trophy,
        Clock,
        User,
        Play,
        Pause,
    }

    impl Icon {
        pub const ALL: [Icon; 47] = [
            Icon::Live, Icon::Library, Icon::Editor, Icon::Settings, Icon::Clip, Icon::Cpu, Icon::Memory, Icon::Wave,
            Icon::Stream, Icon::Gamepad, Icon::Audio, Icon::Key, Icon::Folder, Icon::Palette, Icon::Chip, Icon::Arrow,
            Icon::Search, Icon::Calendar, Icon::Power, Icon::Plus, Icon::Check, Icon::Sidebar, Icon::Chevron, Icon::Cursor,
            Icon::Camera, Icon::Pen, Icon::Highlighter, Icon::LineTool, Icon::RectTool, Icon::EllipseTool, Icon::TextTool,
            Icon::Pixelate, Icon::Crop, Icon::Eraser, Icon::Undo, Icon::Redo, Icon::Copy, Icon::Save, Icon::Trash, Icon::More,
            Icon::Heart, Icon::Eye, Icon::Trophy, Icon::Clock, Icon::User, Icon::Play, Icon::Pause,
        ];
    }

    /// Which icons the installed icon font really has (bit per `Icon::ALL` index), checked at startup.
    static ICON_GLYPHS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// Segoe Fluent Icons / MDL2 code point for an icon (None = keep the pixel-art / custom vector one).
    fn icon_glyph(i: Icon) -> Option<char> {
        let cp = match i {
            Icon::Live => 0xE80F,
            Icon::Library => 0xE8F1,
            Icon::Editor => 0xE70F,
            Icon::Settings => 0xE713,
            Icon::Clip => 0xE714,
            Icon::Cpu | Icon::Chip => 0xE950,
            Icon::Memory => 0xEEA1,
            Icon::Wave | Icon::Audio => 0xE995,
            Icon::Stream => 0xE9D2,
            Icon::Gamepad => 0xE7FC,
            Icon::Key => 0xE765,
            Icon::Folder => 0xE8B7,
            Icon::Palette => 0xE790,
            Icon::Arrow => 0xE8A7,
            Icon::Search => 0xE721,
            Icon::Calendar => 0xE787,
            Icon::Power => 0xE7E8,
            Icon::Plus => 0xE710,
            Icon::Check => 0xE73E,
            Icon::Sidebar => 0xE700,
            Icon::Chevron => 0xE70D,
            Icon::Cursor => 0xE962,
            Icon::Camera => 0xE722,
            Icon::Pen => 0xEDFB,
            Icon::Highlighter => 0xE7E6,
            Icon::LineTool => 0xE738,
            Icon::RectTool => 0xE739,
            Icon::EllipseTool => 0xEA3A,
            Icon::TextTool => 0xE8D2,
            Icon::Pixelate => return None, // a pixel icon is the right picture for "pixelate"
            Icon::Crop => 0xE7A8,
            Icon::Eraser => 0xE75C,
            Icon::Undo => 0xE7A7,
            Icon::Redo => 0xE7A6,
            Icon::Copy => 0xE8C8,
            Icon::Save => 0xE74E,
            Icon::Trash => 0xE74D,
            Icon::More => 0xE712,
            Icon::Heart => return None, // drawn with our smooth vector heart
            Icon::Eye => 0xE7B3,
            Icon::Trophy => 0xE734,
            Icon::Clock => 0xE823,
            Icon::User => 0xE77B,
            Icon::Play => 0xE768,
            Icon::Pause => 0xE769,
        };
        char::from_u32(cp)
    }

    fn icon_rows(i: Icon) -> [&'static str; 8] {
        match i {
            Icon::Live => ["..####..", ".#....#.", "#..##..#", "#.####.#", "#.####.#", "#..##..#", ".#....#.", "..####.."],
            Icon::Library => ["###..###", "#.#..#.#", "###..###", "........", "........", "###..###", "#.#..#.#", "###..###"],
            Icon::Editor => ["##....##", "##...##.", "..#.##..", "...##...", "..#.##..", "##...##.", "##....##", "........"],
            Icon::Settings => ["...##...", ".#.##.#.", "..####..", "###..###", "###..###", "..####..", ".#.##.#.", "...##..."],
            Icon::Clip => ["########", "#.#..#.#", "########", "#..#...#", "#..##..#", "########", "#.#..#.#", "########"],
            Icon::Cpu | Icon::Chip => [".#.##.#.", "########", ".#....#.", "##.##.##", "##.##.##", ".#....#.", "########", ".#.##.#."],
            Icon::Memory => ["........", "########", "#.#..#.#", "#.#..#.#", "########", ".#.#.#.#", "........", "........"],
            Icon::Wave | Icon::Audio => ["....#...", "..#.#...", "..#.#.#.", "#.#.#.#.", "#.#.#.#.", "..#.#.#.", "..#.#...", "....#..."],
            Icon::Stream => ["#.......", "#.....##", "#....#..", "#.#.#...", "#..#....", "#.......", "########", "........"],
            Icon::Gamepad => ["........", ".######.", "#.#....#", "###..#.#", "#.#.#..#", "#......#", ".##..##.", "........"],
            Icon::Key => ["########", "#.#.#.##", "########", "##.##.##", "########", "#......#", "########", "........"],
            Icon::Folder => ["###.....", "#..#####", "#......#", "#......#", "#......#", "#......#", "########", "........"],
            Icon::Palette => ["..####..", ".#....#.", "#.#..#.#", "#......#", "#.#...##", "#....#..", ".#..#...", "..##...."],
            Icon::Arrow => ["..######", ".....###", "....#.##", "...#..##", "..#....#", ".#......", "#.......", "........"],
            Icon::Search => [".####...", "#....#..", "#....#..", "#....#..", "#....#..", ".####...", ".....##.", "......##"],
            Icon::Calendar => [".#...#..", "#######.", "#.....#.", "#######.", "#.#.#.#.", "#.....#.", "#######.", "........"],
            Icon::Power => ["...#....", ".#.#.#..", "#..#..#.", "#.....#.", "#.....#.", ".#...#..", "..###...", "........"],
            Icon::Plus => ["........", "...#....", "...#....", ".#####..", "...#....", "...#....", "........", "........"],
            Icon::Check => ["........", "......#.", ".....##.", "#...##..", "##.##...", ".###....", "..#.....", "........"],
            Icon::Sidebar => ["########", "#..#...#", "#..#...#", "#..#...#", "#..#...#", "#..#...#", "########", "........"],
            Icon::Chevron => ["........", "........", "#.....#.", ".#...#..", "..#.#...", "...#....", "........", "........"],
            Icon::Cursor => ["#.......", "##......", "#.#.....", "#..#....", "#...#...", "#..###..", "##.#....", "#...#..."],
            Icon::Camera => ["..###...", "########", "#..##..#", "#.#..#.#", "#.#..#.#", "#..##..#", "########", "........"],
            Icon::Pen => [".....##.", "....#..#", "...#..#.", "..#..#..", ".#..#...", "#..#....", "##......", "#......."],
            Icon::Highlighter => ["....###.", "...#####", "..#####.", ".#####..", "#####...", ".###....", "..#.....", "########"],
            Icon::LineTool => ["......##", ".....##.", "....##..", "...##...", "..##....", ".##.....", "##......", "#......."],
            Icon::RectTool => ["########", "#......#", "#......#", "#......#", "#......#", "#......#", "#......#", "########"],
            Icon::EllipseTool => ["..####..", ".#....#.", "#......#", "#......#", "#......#", "#......#", ".#....#.", "..####.."],
            Icon::TextTool => ["########", "#..##..#", "...##...", "...##...", "...##...", "...##...", "...##...", "..####.."],
            Icon::Pixelate => ["##..##..", "##..##..", "..##..##", "..##..##", "##..##..", "##..##..", "..##..##", "..##..##"],
            Icon::Crop => [".#......", ".#######", ".#....#.", ".#....#.", ".#....#.", ".#....#.", "#######.", "......#."],
            Icon::Eraser => ["....###.", "...#####", "..#####.", ".#.###..", "#...#...", "#..#....", "####....", "........"],
            Icon::Undo => ["..#.....", ".##.....", "#######.", ".##....#", "..#....#", ".......#", "..#####.", "........"],
            Icon::Redo => [".....#..", ".....##.", ".#######", "#....##.", "#....#..", "#.......", ".#####..", "........"],
            Icon::Copy => ["#####...", "#...#...", "#.######", "#.#....#", "###....#", "..#....#", "..######", "........"],
            Icon::Save => ["#######.", "#.###.##", "#.###..#", "#......#", "#.####.#", "#.####.#", "########", "........"],
            Icon::Trash => ["..####..", "########", ".#....#.", ".#.##.#.", ".#.##.#.", ".#.##.#.", ".######.", "........"],
            Icon::More => ["........", "........", "........", "##.##.##", "##.##.##", "........", "........", "........"],
            Icon::Heart => ["........", ".##..##.", "########", "########", ".######.", "..####..", "...##...", "........"],
            Icon::Eye => ["........", "..####..", ".#.##.#.", "#.#..#.#", ".#.##.#.", "..####..", "........", "........"],
            Icon::Trophy => ["########", "#.####.#", "#.####.#", "..####..", "...##...", "...##...", "..####..", "........"],
            Icon::Clock => ["..####..", ".#....#.", "#..#...#", "#..###.#", "#......#", ".#....#.", "..####..", "........"],
            Icon::User => ["...##...", "..####..", "..####..", "...##...", ".######.", "########", "#......#", "........"],
            Icon::Play => [".#......", ".##.....", ".####...", ".######.", ".####...", ".##.....", ".#......", "........"],
            Icon::Pause => [".##..##.", ".##..##.", ".##..##.", ".##..##.", ".##..##.", ".##..##.", ".##..##.", "........"],
        }
    }

    /// Clean, modern Lucide-style vector heart centred at `c` (`size` points wide).
    /// Built from four cubic Bézier arcs with rounded upper lobes and a soft tapered tip — no pointy
    /// parametric spikes or odd font emoji.
    pub fn heart(p: &egui::Painter, c: Pos2, size: f32, col: Color32, filled: bool) {
        let rx = size * 0.50;
        let ry = size * 0.48;
        let cubic = |p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), p3: (f32, f32), n: usize, out: &mut Vec<Pos2>| {
            for i in 0..n {
                let t = i as f32 / n as f32;
                let u = 1.0 - t;
                let (u2, u3) = (u * u, u * u * u);
                let (t2, t3) = (t * t, t * t * t);
                let x = u3 * p0.0 + 3.0 * u2 * t * p1.0 + 3.0 * u * t2 * p2.0 + t3 * p3.0;
                let y = u3 * p0.1 + 3.0 * u2 * t * p1.1 + 3.0 * u * t2 * p2.1 + t3 * p3.1;
                out.push(pos2(c.x + x * rx, c.y + y * ry));
            }
        };
        let mut pts = Vec::with_capacity(48);
        // smooth classic icon proportions: cleft -> left lobe -> soft bottom tip -> right lobe -> cleft
        cubic((0.0, -0.44), (-0.24, -0.92), (-0.96, -0.88), (-0.98, -0.26), 12, &mut pts);
        cubic((-0.98, -0.26), (-1.00, 0.24), (-0.42, 0.58), (0.0, 0.90), 12, &mut pts);
        cubic((0.0, 0.90), (0.42, 0.58), (1.00, 0.24), (0.98, -0.26), 12, &mut pts);
        cubic((0.98, -0.26), (0.96, -0.88), (0.24, -0.92), (0.0, -0.44), 12, &mut pts);
        if filled {
            let mut m = egui::Mesh::default();
            m.colored_vertex(pos2(c.x, c.y + 0.06 * ry), col);
            for q in &pts {
                m.colored_vertex(*q, col);
            }
            let n = pts.len() as u32;
            for i in 0..n {
                m.add_triangle(0, 1 + i, 1 + (i + 1) % n);
            }
            p.add(egui::Shape::mesh(m));
            // subtle soft highlight on the upper-left lobe at larger sizes for depth
            if size >= 16.0 {
                p.circle_filled(pos2(c.x - rx * 0.42, c.y - ry * 0.36), size * 0.08, alpha(Color32::WHITE, 0.22));
            }
        } else {
            let sw = (size * 0.125).clamp(1.3, 2.2);
            // draw as connected smooth segments with tiny joint circles so cleft & tip never produce miter spikes
            for i in 0..pts.len() {
                p.line_segment([pts[i], pts[(i + 1) % pts.len()]], Stroke::new(sw, col));
            }
            p.circle_filled(pts[0], sw * 0.45, col);
            p.circle_filled(pts[pts.len() / 2], sw * 0.45, col);
        }
    }

    /// "<pre> ♥ <likes><post>" on one line with a drawn heart; returns the width used.
    pub fn text_with_heart(p: &egui::Painter, left_center: Pos2, pre: &str, likes: impl std::fmt::Display, post: &str, font: FontId, col: Color32, liked: bool) -> f32 {
        let fs = font.size;
        let mut x = left_center.x;
        if !pre.is_empty() {
            let g = p.layout_no_wrap(pre.to_string(), font.clone(), col);
            let w = g.size().x;
            p.galley(pos2(x, left_center.y - g.size().y / 2.0), g, col);
            x += w;
        }
        let hs = (fs * 0.92).max(11.0);
        let heart_col = if liked { Color32::from_rgb(0xf4, 0x3f, 0x5e) } else { col };
        heart(p, pos2(x + hs / 2.0 + 1.0, left_center.y + 0.5), hs, heart_col, liked);
        x += hs + 5.0;
        let g = p.layout_no_wrap(format!("{likes}{post}"), font, col);
        let w = g.size().x;
        p.galley(pos2(x, left_center.y - g.size().y / 2.0), g, col);
        x + w - left_center.x
    }

    pub fn draw_icon(p: &egui::Painter, icon: Icon, c: Pos2, col: Color32, k: f32) {
        if icon == Icon::Heart {
            let size = (14.0 + (k - 0.6) * 11.0).round().clamp(11.0, 28.0);
            heart(p, c, size, col, false);
            return;
        }
        let idx = Icon::ALL.iter().position(|x| *x == icon).unwrap_or(0);
        if ICON_GLYPHS.load(Ordering::Relaxed) & (1 << idx) != 0 {
            if let Some(ch) = icon_glyph(icon) {
                // icon-font glyphs read smaller than the old 8x8 pixel art at the same k: scale them up
                let size = (14.0 + (k - 0.6) * 11.0).round().clamp(11.0, 30.0);
                let g = p.layout_no_wrap(ch.to_string(), FontId::new(size, FontFamily::Name("icons".into())), col);
                // center the glyph's ink box, not the line box (icon fonts sit high in the line)
                let ink = g.rows.first().map(|r| r.rect()).unwrap_or(Rect::ZERO);
                let off = vec2(-g.size().x / 2.0, -(ink.top() + ink.height() / 2.0));
                let _ = off;
                p.galley(c - vec2(g.size().x / 2.0, size * 0.5), g, col);
                return;
            }
        }
        let cell = pixel_cell(p.ctx(), (2.0 * k).round().max(2.0));
        let ppp = p.ctx().pixels_per_point();
        let origin = pos2(snap(c.x - 4.0 * cell, ppp), snap(c.y - 4.0 * cell, ppp));
        for (row, line) in icon_rows(icon).iter().enumerate() {
            let b = line.as_bytes();
            let mut x = 0;
            while x < b.len() {
                if b[x] == b'#' {
                    let s = x;
                    while x < b.len() && b[x] == b'#' {
                        x += 1;
                    }
                    let r = Rect::from_min_size(origin + vec2(s as f32 * cell, row as f32 * cell), vec2((x - s) as f32 * cell, cell));
                    p.rect_filled(r, CornerRadius::ZERO, col);
                } else {
                    x += 1;
                }
            }
        }
    }

    /// Rounded square holding a pixel icon (card header style).
    pub fn icon_box(p: &egui::Painter, r: Rect, icon: Icon, color: Color32) {
        let c = pal();
        p.rect_filled(r, CornerRadius::same(8), c.panel2);
        p.rect_stroke(r, CornerRadius::same(8), Stroke::new(1.0, c.line2), StrokeKind::Inside);
        draw_icon(p, icon, r.center(), color, 0.75);
    }

    // ------------------------------------------------------------------ text helpers


    pub fn truncate(ui: &Ui, text: &str, font: &FontId, max_w: f32) -> String {
        let w = |s: &str| ui.painter().layout_no_wrap(s.to_string(), font.clone(), Color32::WHITE).size().x;
        if w(text) <= max_w {
            return text.to_string();
        }
        let chars: Vec<char> = text.chars().collect();
        let (mut lo, mut hi) = (0usize, chars.len());
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let s: String = chars[..mid].iter().collect::<String>() + "…";
            if w(&s) <= max_w { lo = mid } else { hi = mid - 1 }
        }
        chars[..lo].iter().collect::<String>() + "…"
    }

    // ------------------------------------------------------------------ surfaces

    /// The basic surface: rounded card with a hairline border, slightly see-through so the backdrop glows show.
    pub fn card(p: &egui::Painter, r: Rect) {
        let c = pal();
        p.rect_filled(r, CornerRadius::same(12), c.panel);
        p.rect_stroke(r, CornerRadius::same(12), Stroke::new(1.0, c.line), StrokeKind::Inside);
    }


    pub fn hline(ui: &Ui, y: f32, x0: f32, x1: f32) {
        ui.painter().line_segment([pos2(x0, y), pos2(x1, y)], Stroke::new(1.0, pal().line));
    }

    pub fn dashed(p: &egui::Painter, a: Pos2, b: Pos2, dash: f32, gap: f32, stroke: Stroke) {
        let d = b - a;
        let len = d.length();
        if len < 0.5 {
            return;
        }
        let dir = d / len;
        let mut t = 0.0;
        while t < len {
            let e = (t + dash).min(len);
            p.line_segment([a + dir * t, a + dir * e], stroke);
            t += dash + gap;
        }
    }

    pub fn glow_dot(p: &egui::Painter, c: Pos2, r: f32, color: Color32, pulse: f32) {
        p.circle_filled(c, r + 4.0 * pulse, alpha(color, 0.14 * pulse));
        p.circle_filled(c, r, color);
    }

    /// Three tiny animated activity bars (unique live gaming indicator).
    pub fn live_bars(p: &egui::Painter, left_center: Pos2, col: Color32, t: f32) {
        for (i, (freq, phase)) in [(4.2f32, 0.0f32), (5.5, 1.9), (3.8, 3.6)].iter().enumerate() {
            let v = (t * freq + phase).sin() * 0.5 + 0.5;
            let h = 4.0 + v * 7.5;
            let x = left_center.x + i as f32 * 4.0;
            let r = Rect::from_min_max(pos2(x, left_center.y + 5.5 - h), pos2(x + 2.4, left_center.y + 5.5));
            p.rect_filled(r, CornerRadius::same(1), col);
        }
    }

    /// Tiny pixel "chip" like the reference's +12.20% badges: tinted background, pixel text.
    pub fn pixel_chip(p: &egui::Painter, left_center: Pos2, text: &str, color: Color32) -> Rect {
        let cell = pixel_cell(p.ctx(), 2.0);
        let _ = cell;
        let g = p.layout_no_wrap(text.to_string(), semibold(11.5), color);
        let w = g.size().x;
        let r = Rect::from_min_size(left_center - vec2(0.0, 11.0), vec2(w + 18.0, 22.0));
        p.rect_filled(r, CornerRadius::same(11), alpha(color, 0.14));
        p.galley(pos2(r.left() + 9.0, r.center().y - g.size().y / 2.0), g, color);
        r
    }

    /// Outlined pill with body text (table "stage" tags).
    pub fn tag_at(p: &egui::Painter, left_center: Pos2, text: &str, fg: Color32) -> Rect {
        let c = pal();
        let g = p.layout_no_wrap(text.to_string(), body(12.0), fg);
        let r = Rect::from_min_size(left_center - vec2(0.0, (g.size().y + 8.0) / 2.0), g.size() + vec2(18.0, 8.0));
        p.rect_filled(r, CornerRadius::same(6), c.panel2);
        p.rect_stroke(r, CornerRadius::same(6), Stroke::new(1.0, c.line2), StrokeKind::Inside);
        p.galley(r.min + vec2(9.0, 4.0), g, fg);
        r
    }

    pub fn chip_at(p: &egui::Painter, anchor: Pos2, text: &str, fg: Color32, bg: Color32) -> Rect {
        let g = p.layout_no_wrap(text.to_string(), semibold(11.5), fg);
        let size = g.size() + vec2(14.0, 6.0);
        let rect = Rect::from_min_size(anchor - size, size);
        p.rect_filled(rect, CornerRadius::same(((size.y / 2.0) as u8).max(4)), bg);
        p.galley(rect.min + vec2(7.0, 3.0), g, fg);
        rect
    }

    /// Pill anchored by its top-left corner (for badges placed in the top-left of thumbnails).
    pub fn chip_top_left(p: &egui::Painter, top_left: Pos2, text: &str, fg: Color32, bg: Color32) -> Rect {
        let g = p.layout_no_wrap(text.to_string(), semibold(11.5), fg);
        let size = g.size() + vec2(14.0, 6.0);
        let rect = Rect::from_min_size(top_left, size);
        p.rect_filled(rect, CornerRadius::same(((size.y / 2.0) as u8).max(4)), bg);
        p.galley(rect.min + vec2(7.0, 3.0), g, fg);
        rect
    }

    /// Kept for the old look; draws nothing heavy.
    pub fn claws(p: &egui::Painter, r: Rect, color: Color32, strength: f32) {
        let clip = p.with_clip_rect(r);
        for (i, a) in [(0.0f32, 1.0f32), (12.0, 0.6), (24.0, 0.3)] {
            let x = r.right() - r.height() * 0.9 - 30.0 + i;
            clip.line_segment(
                [pos2(x, r.bottom() + 6.0), pos2(x + r.height() * 0.9, r.top() - 6.0)],
                Stroke::new(1.4, alpha(color, 0.35 * a * strength)),
            );
        }
    }

    /// Background art: slowly drifting soft glows (true radial gradients), a fine grid that fades out
    /// from the light, and a few twinkling pixels.
    pub fn backdrop(p: &egui::Painter, r: Rect, c: &Pal, t: f32) {
        if FLAT_BACKDROP {
            return;
        }
        let p = p.with_clip_rect(r);
        let light = r.right_top() + vec2(-220.0 + (t * 0.05).sin() * 60.0, 140.0 + (t * 0.04).cos() * 40.0);
        // glows
        radial(&p, light, r.width() * 0.55, c.accent, 0.11);
        radial(&p, r.left_bottom() + vec2(240.0 + (t * 0.035).cos() * 80.0, -120.0), r.width() * 0.42, c.glow[0], 0.09);
        radial(&p, r.center() + vec2(220.0 + (t * 0.03).sin() * 120.0, 160.0), r.width() * 0.28, c.accent2, 0.045);
        // grid, brightest near the light
        let step = 46.0;
        let reach = r.width() * 0.75;
        let fade = |q: Pos2| (1.0 - (q.distance(light) / reach)).clamp(0.0, 1.0).powf(1.6);
        let mut x = r.left() + (r.width() % step) / 2.0;
        while x < r.right() {
            let mut y = r.top();
            while y < r.bottom() {
                let a = fade(pos2(x, y + step / 2.0));
                if a > 0.01 {
                    p.line_segment([pos2(x, y), pos2(x, y + step)], Stroke::new(1.0, alpha(c.text, 0.07 * a)));
                }
                y += step;
            }
            x += step;
        }
        let mut y = r.top() + (r.height() % step) / 2.0;
        while y < r.bottom() {
            let mut x = r.left();
            while x < r.right() {
                let a = fade(pos2(x + step / 2.0, y));
                if a > 0.01 {
                    p.line_segment([pos2(x, y), pos2(x + step, y)], Stroke::new(1.0, alpha(c.text, 0.07 * a)));
                }
                x += step;
            }
            y += step;
        }
        // twinkling pixels on grid crossings near the light
        let ppp = p.ctx().pixels_per_point();
        let sz = (2.0 * ppp).round().max(2.0) / ppp;
        for i in 0..28u32 {
            let h = |k: u32| (((i.wrapping_mul(2_654_435_761) ^ k.wrapping_mul(40503)).wrapping_mul(2_246_822_519)) >> 8) as f32 / 16_777_216.0;
            let gx = r.left() + (r.width() % step) / 2.0 + (h(1) * (r.width() / step)).floor() * step;
            let gy = r.top() + (r.height() % step) / 2.0 + (h(2) * (r.height() / step)).floor() * step;
            let q = pos2(gx, gy);
            let a = fade(q) * ((t * (0.5 + h(3)) + h(4) * 6.28).sin().max(0.0)).powf(3.0);
            if a > 0.02 {
                p.rect_filled(Rect::from_center_size(q, vec2(sz, sz)), CornerRadius::ZERO, alpha(c.accent2, 0.7 * a));
            }
        }
    }

    /// The new look is flat: plain surfaces, no glows.
    const FLAT_BACKDROP: bool = true;

    /// Smooth radial gradient: `color` at `a` in the middle fading to nothing at `radius`.
    pub fn radial(p: &egui::Painter, center: Pos2, radius: f32, color: Color32, a: f32) {
        if FLAT_BACKDROP {
            return;
        }
        use egui::epaint::{Mesh, Vertex, WHITE_UV};
        let mut m = Mesh::default();
        let rings = [(0.0f32, 1.0f32), (0.3, 0.62), (0.6, 0.25), (1.0, 0.0)];
        let seg = 48u32;
        m.vertices.push(Vertex { pos: center, uv: WHITE_UV, color: alpha(color, a) });
        for (k, &(rr, f)) in rings.iter().enumerate().skip(1) {
            for j in 0..seg {
                let ang = j as f32 / seg as f32 * std::f32::consts::TAU;
                let pos = center + vec2(ang.cos(), ang.sin()) * radius * rr;
                m.vertices.push(Vertex { pos, uv: WHITE_UV, color: alpha(color, a * f) });
            }
            let ring = 1 + (k as u32 - 1) * seg;
            for j in 0..seg {
                let n = (j + 1) % seg;
                if k == 1 {
                    m.add_triangle(0, ring + j, ring + n);
                } else {
                    let inner = ring - seg;
                    m.add_triangle(inner + j, ring + j, ring + n);
                    m.add_triangle(inner + j, ring + n, inner + n);
                }
            }
        }
        p.add(egui::Shape::mesh(m));
    }

    /// The periodic-table tile from the website: 26 / Fe.
    pub fn element_tile(p: &egui::Painter, r: Rect, pulse: f32) {
        let c = pal();
        p.rect_filled(r.expand(3.0 * pulse), CornerRadius::same(10), alpha(c.accent, 0.08 * pulse));
        p.rect_filled(r, CornerRadius::same(9), mix(c.panel2, c.accent, 0.10));
        p.rect_stroke(r, CornerRadius::same(9), Stroke::new(1.0, alpha(c.accent, 0.5)), StrokeKind::Inside);
        let small = pixel_cell(p.ctx(), 1.0);
        let _ = small;
        p.text(r.min + vec2(5.0, 3.0), Align2::LEFT_TOP, "26", body(8.5), c.accent);
        let big = pixel_cell(p.ctx(), (r.height() / 12.0).max(2.0));
        let _ = big;
        p.text(r.center() + vec2(1.0, 2.0), Align2::CENTER_CENTER, "Fe", display(r.height() * 0.42), c.text);
    }

    /// Thin-bar sparkline.
    pub fn mini_bars(p: &egui::Painter, r: Rect, vals: &[f32], hot: Color32) {
        let c = pal();
        let n = vals.len().max(1);
        let bw = 2.0;
        let gap = (r.width() - bw * n as f32) / (n as f32 - 1.0).max(1.0);
        for (i, v) in vals.iter().enumerate() {
            let h = (v.clamp(0.0, 1.0) * r.height()).max(3.0);
            let x = r.left() + i as f32 * (bw + gap);
            let col = if i + 1 == n { hot } else { mix(c.line2, c.muted, i as f32 / n as f32) };
            p.rect_filled(Rect::from_min_max(pos2(x, r.bottom() - h), pos2(x + bw, r.bottom())), CornerRadius::same(1), col);
        }
    }

    // ------------------------------------------------------------------ widgets

    pub fn toggle(ui: &mut Ui, on: &mut bool) -> Response {
        let c = pal();
        let (rect, mut resp) = ui.allocate_exact_size(vec2(40.0, 22.0), Sense::click());
        if resp.clicked() {
            *on = !*on;
            resp.mark_changed();
        }
        let t = ui.ctx().animate_bool_with_time(resp.id, *on, 0.14);
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(11), mix(c.panel3, c.accent, t));
        p.rect_stroke(rect, CornerRadius::same(11), Stroke::new(1.0, mix(c.line2, c.accent, t)), StrokeKind::Inside);
        let x = egui::lerp(rect.left() + 11.0..=rect.right() - 11.0, t);
        p.circle_filled(pos2(x, rect.center().y), 7.5, mix(c.muted, self::on(c.accent), t));
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    /// Segmented control: one track, the selected cell is raised.
    pub fn segmented<T: PartialEq + Copy>(ui: &mut Ui, value: &mut T, options: &[(T, &str)], cell_w: f32) -> bool {
        let c = pal();
        let h = 36.0;
        let (rect, _) = ui.allocate_exact_size(vec2(cell_w * options.len() as f32 + 6.0, h), Sense::hover());
        let p = ui.painter().clone();
        p.rect_filled(rect, CornerRadius::same(10), c.panel2);
        let mut changed = false;
        let sel = options.iter().position(|(v, _)| v == value);
        let id = ui.scope_id().with(("seg", options.len(), options[0].1));
        let anim = ui.ctx().animate_value_with_time(id, sel.unwrap_or(0) as f32, 0.16);
        if sel.is_some() {
            let cell = Rect::from_min_size(pos2(rect.left() + 3.0 + anim * cell_w, rect.top() + 3.0), vec2(cell_w, h - 6.0));
            p.rect_filled(cell, CornerRadius::same(7), mix(c.panel3, c.text, 0.10));
        }
        for (i, (v, label)) in options.iter().enumerate() {
            let r = Rect::from_min_size(pos2(rect.left() + 3.0 + i as f32 * cell_w, rect.top()), vec2(cell_w, h));
            let resp = ui.interact(r, id.with(i), Sense::click());
            if resp.clicked() && v != value {
                *value = *v;
                changed = true;
            }
            let on = sel == Some(i);
            let col = if on || resp.hovered() { c.text } else { c.muted };
            p.text(r.center(), Align2::CENTER_CENTER, *label, if on { semibold(13.0) } else { body(13.0) }, col);
            resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        }
        changed
    }

    /// Segmented pill with pixel-font labels (for short labels like 15S / 30S / 1M).
    pub fn pixel_segmented<T: PartialEq + Copy>(ui: &mut Ui, value: &mut T, options: &[(T, &str)], cell_w: f32) -> bool {
        let c = pal();
        let h = 32.0;
        let (rect, _) = ui.allocate_exact_size(vec2(cell_w * options.len() as f32 + 4.0, h), Sense::hover());
        let p = ui.painter().clone();
        p.rect_filled(rect, CornerRadius::same(9), c.bg2);
        p.rect_stroke(rect, CornerRadius::same(9), Stroke::new(1.0, c.line2), StrokeKind::Inside);
        let id = ui.scope_id().with(("pseg", options.len(), options[0].1));
        let sel_idx = options.iter().position(|(v, _)| v == value).unwrap_or(0) as f32;
        let anim = ui.ctx().animate_value_with_time(id, sel_idx, 0.16);
        p.rect_filled(
            Rect::from_min_size(pos2(rect.left() + 2.0 + anim * cell_w, rect.top() + 2.0), vec2(cell_w, h - 4.0)),
            CornerRadius::same(7),
            c.text,
        );
        let mut changed = false;
        for (i, (v, label)) in options.iter().enumerate() {
            let r = Rect::from_min_size(pos2(rect.left() + 2.0 + i as f32 * cell_w, rect.top()), vec2(cell_w, h));
            if i > 0 {
                p.line_segment([r.left_top() + vec2(0.0, 8.0), r.left_bottom() - vec2(0.0, 8.0)], Stroke::new(1.0, c.line));
            }
            let resp = ui.interact(r, id.with(i), Sense::click());
            if resp.clicked() && v != value {
                *value = *v;
                changed = true;
            }
            let near = 1.0 - (anim - i as f32).abs().min(1.0);
            let col = if near > 0.5 { c.bg } else if resp.hovered() { c.text } else { c.muted };
            p.text(r.center(), Align2::CENTER_CENTER, *label, semibold(12.5), col);
            resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        }
        changed
    }

    pub fn keycaps(ui: &mut Ui, parts: &[String], listening: bool) -> Response {
        let c = pal();
        let plus_w = 14.0;
        let cell = pixel_cell(ui.ctx(), 2.0);
        let widths: Vec<f32> = parts
            .iter()
            .map(|t| (ui.painter().layout_no_wrap(t.clone(), semibold(12.5), c.text).size().x + 24.0).max(38.0))
            .collect();
        let _ = cell;
        let total: f32 = if listening { 150.0 } else { widths.iter().sum::<f32>() + plus_w * (parts.len() as f32 - 1.0) };
        let (rect, resp) = ui.allocate_exact_size(vec2(total, 34.0), Sense::click());
        let p = ui.painter();
        let time = ui.input(|i| i.time) as f32;
        let draw_cap = |r: Rect, label: &str, hovered: bool, glow: f32| {
            let base = Rect::from_min_max(r.min + vec2(0.0, 3.0), r.max);
            p.rect_filled(base, CornerRadius::same(7), Color32::from_rgb(4, 4, 4));
            let top = Rect::from_min_max(r.min, r.max - vec2(0.0, 3.0));
            p.rect_filled(top, CornerRadius::same(7), if hovered { c.panel3 } else { c.panel2 });
            let sc = if glow > 0.0 { alpha(c.accent, 0.4 + 0.6 * glow) } else { c.line2 };
            p.rect_stroke(top, CornerRadius::same(7), Stroke::new(1.0, sc), StrokeKind::Inside);
            p.text(top.center(), Align2::CENTER_CENTER, label, semibold(12.5), if glow > 0.0 { c.hot } else { c.text });
        };
        if listening {
            draw_cap(rect, "Press a key…", false, (time * 4.0).sin() * 0.5 + 0.5);
            ui.ctx().request_repaint();
        } else {
            let mut x = rect.left();
            for (i, (t, w)) in parts.iter().zip(&widths).enumerate() {
                if i > 0 {
                    p.text(pos2(x + plus_w / 2.0, rect.center().y - 1.0), Align2::CENTER_CENTER, "+", body(12.0), c.dim);
                    x += plus_w;
                }
                draw_cap(Rect::from_min_size(pos2(x, rect.top()), vec2(*w, 34.0)), t, resp.hovered(), 0.0);
                x += w;
            }
        }
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    pub fn button(ui: &mut Ui, label: &str) -> Response {
        let c = pal();
        let font = semibold(12.5);
        let w = ui.painter().layout_no_wrap(label.to_string(), font.clone(), c.text).size().x + 26.0;
        let (rect, resp) = ui.allocate_exact_size(vec2(w, 32.0), Sense::click());
        let p = ui.painter();
        let hov = resp.hovered();
        p.rect_filled(rect, CornerRadius::same(8), if resp.is_pointer_button_down_on() { c.panel2 } else if hov { mix(c.panel3, c.text, 0.08) } else { c.panel3 });
        p.text(rect.center(), Align2::CENTER_CENTER, label, font, c.text);
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    /// Light call-to-action with a pixel arrow.
    pub fn cta(ui: &mut Ui, label: &str) -> Response {
        let c = pal();
        let font = semibold(13.0);
        let tw = ui.painter().layout_no_wrap(label.to_string(), font.clone(), c.bg).size().x;
        let (rect, resp) = ui.allocate_exact_size(vec2(tw + 52.0, 38.0), Sense::click());
        let p = ui.painter();
        let hov = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.12);
        let fill = mix(c.text, c.accent, hov);
        p.rect_filled(rect, CornerRadius::same(10), fill);
        let ink = on(fill);
        p.text(pos2(rect.left() + 16.0, rect.center().y), Align2::LEFT_CENTER, label, font, ink);
        draw_icon(p, Icon::Arrow, pos2(rect.right() - 18.0 + hov * 1.5, rect.center().y - hov * 1.5), ink, 0.6);
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    pub fn primary(ui: &mut Ui, label: &str, width: f32) -> Response {
        let c = pal();
        let (rect, resp) = ui.allocate_exact_size(vec2(width, 40.0), Sense::click());
        let p = ui.painter();
        let fill = if resp.hovered() { mix(c.accent, Color32::WHITE, 0.15) } else { c.accent };
        p.rect_filled(rect, CornerRadius::same(10), fill);
        p.text(rect.center(), Align2::CENTER_CENTER, label, semibold(13.5), on(fill));
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    pub fn link(ui: &mut Ui, label: &str, color: Color32) -> Response {
        let c = pal();
        let g = ui.painter().layout_no_wrap(label.to_string(), semibold(12.5), color);
        let (rect, resp) = ui.allocate_exact_size(g.size() + vec2(4.0, 4.0), Sense::click());
        let col = if resp.hovered() { c.text } else { color };
        ui.painter().galley_with_override_text_color(rect.min + vec2(2.0, 2.0), g, col);
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    /// Stepped slider. Fixed size, so it never moves under the cursor while dragging.
    pub fn step_slider(ui: &mut Ui, idx: &mut usize, steps: usize, width: f32) -> bool {
        let c = pal();
        let (rect, resp) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click_and_drag());
        let track = Rect::from_center_size(rect.center(), vec2(width - 18.0, 6.0));
        let n = (steps - 1).max(1) as f32;
        let mut changed = false;
        if resp.is_pointer_button_down_on() || resp.dragged() {
            if let Some(pos) = ui.ctx().pointer_interact_pos() {
                let t = ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0);
                let ni = (t * n).round() as usize;
                if ni != *idx {
                    *idx = ni;
                    changed = true;
                }
            }
        }
        let anim = ui.ctx().animate_value_with_time(resp.id, *idx as f32 / n, 0.08);
        let p = ui.painter();
        let track = Rect::from_center_size(track.center(), vec2(track.width(), 4.0));
        p.rect_filled(track, CornerRadius::same(2), c.panel3);
        p.rect_filled(Rect::from_min_max(track.min, pos2(track.left() + track.width() * anim, track.bottom())), CornerRadius::same(2), c.accent);
        for i in 0..steps {
            let x = track.left() + track.width() * i as f32 / n;
            p.circle_filled(pos2(x, track.bottom() + 7.0), 1.0, c.line2);
        }
        let kx = track.left() + track.width() * anim;
        if resp.hovered() || resp.dragged() {
            p.circle_filled(pos2(kx, track.center().y), 13.0, alpha(c.accent, 0.18));
        }
        p.circle_filled(pos2(kx, track.center().y), 8.0, c.text);
        resp.on_hover_cursor(egui::CursorIcon::Grab);
        changed
    }

    pub fn value_slider(ui: &mut Ui, v: &mut f32, min: f32, max: f32, width: f32) -> bool {
        let c = pal();
        let (rect, resp) = ui.allocate_exact_size(vec2(width, 18.0), Sense::click_and_drag());
        let track = Rect::from_center_size(rect.center(), vec2(width - 12.0, 4.0));
        let mut changed = false;
        if resp.is_pointer_button_down_on() || resp.dragged() {
            if let Some(pos) = ui.ctx().pointer_interact_pos() {
                let t = ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0);
                let mut nv = min + t * (max - min);
                if (nv - 1.0).abs() < 0.04 {
                    nv = 1.0;
                }
                if (nv - *v).abs() > 0.001 {
                    *v = nv;
                    changed = true;
                }
            }
        }
        let t = (*v - min) / (max - min);
        let p = ui.painter();
        p.rect_filled(track, CornerRadius::same(2), c.panel3);
        p.rect_filled(Rect::from_min_max(track.min, pos2(track.left() + track.width() * t, track.bottom())), CornerRadius::same(2), c.accent);
        let one = track.left() + track.width() * (1.0 - min) / (max - min);
        p.line_segment([pos2(one, track.top() - 4.0), pos2(one, track.bottom() + 4.0)], Stroke::new(1.0, c.dim));
        p.circle_filled(pos2(track.left() + track.width() * t, track.center().y), 6.5, c.text);
        changed
    }
}

// ================================================================================================
// ui
// ================================================================================================

mod ui {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant, SystemTime};

    use eframe::egui::{
        self, Align, Align2, Color32, CornerRadius, Layout, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, UiBuilder,
        ViewportCommand, pos2, vec2,
    };

    use crate::app::{Core, ToastKind, core};
    use crate::editor::Editor;
    use crate::engine::{State, Stats, encoder_label};
    use crate::library::{self, Kind, Library};
    use crate::settings::{
        AppTrack, BITRATE_STEPS, BUFFER_STEPS, Blend, EncoderPref, FPS_STEPS, GAME, Quality, Settings, ShotMode, Source, ThemeId,
    };
    use crate::theme::*;
    use crate::{procs, sys};

    #[derive(Clone, Copy, PartialEq)]
    enum Page {
        Live,
        Library,
        Social,
        Editor,
        Settings,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Which {
        Clip,
        Shot,
        Rec,
    }

    struct Hist {
        at: Instant,
        held: VecDeque<f32>,
        mem: VecDeque<f32>,
        cpu: VecDeque<f32>,
        rate: VecDeque<f32>,
    }

    impl Hist {
        fn push(q: &mut VecDeque<f32>, v: f32) {
            q.push_back(v);
            while q.len() > 14 {
                q.pop_front();
            }
        }
    }

    struct CpuMeter {
        at: Instant,
        pid: Option<u32>,
        ff: u64,
        own: u64,
        pct: f32,
    }

    pub struct FerrocapApp {
        core: &'static Arc<Core>,
        page: Page,
        page_changed: Instant,
        /// the page the interface sounds last saw (a change = page-switch tick)
        sfx_page: Page,
        logo: egui::TextureHandle,
        library: Library,
        /// Library view: None = all, or just clips / screenshots
        lib_tab: Option<Kind>,
        /// Library category filter (None = all)
        lib_cat: Option<String>,
        lib_dialog: Option<LibDialog>,
        rebinding: Option<(Which, sys::KeyCapture)>,
        cpu: CpuMeter,
        hist: Hist,
        mics: Option<Vec<String>>,
        editor: Option<Editor>,
        editor_err: Option<String>,
        quitting: bool,
        /// frames since quitting started (the window is hidden first, then closed)
        quit_frames: u32,
        styled_window: u32,
        hide_frames: u32,
        theme: ThemeId,
        custom_theme: crate::settings::CustomTheme,
        color_wheel: Option<egui::TextureHandle>,
        custom_target: u8,
        custom_hex: String,
        icon_refresh_at: Option<Instant>,
        levels: Vec<f32>,
        last_frame: Instant,
        menu: Option<TrayMenu>,
        viewer: Option<Viewer>,
        view_req: Option<std::path::PathBuf>,
        snip: crate::snip::SnipUi,
        /// main window was hidden when a snip started: parked off-screen meanwhile (outer rect, in points)
        parked: Option<Rect>,
        reveal_t0: Option<Instant>,
        /// where to put the main window back once it's hidden after a snip
        move_back: Option<Pos2>,
        /// frames left to keep the parked main window marked as a tool window (the window framework
        /// rewrites its style right after showing it)
        park_tool: u8,
        snip_seen_pending: Option<()>,
        /// the snip was started from Ferrocap's own button: show the window again afterwards
        snip_restore: bool,
        snip_restore_at: Option<Instant>,
        /// library category the video preview was opened in
        viewer_cat: Option<String>,
        social: crate::social::SocialUi,
        viewer_tab: Option<library::Kind>,
        /// the main window as Windows sees it, read once per frame
        win_visible: bool,
        /// start of the last frame, for the frame-rate cap
        frame_start: Instant,
        /// being shown: drawing off-screen first (target position, frames drawn), then moved into place
        reveal: Option<(Pos2, u32)>,
        /// show the window once the first frame can be drawn (normal launch, not --tray)
        reveal_on_start: bool,
        icons: std::collections::HashMap<String, Option<egui::TextureHandle>>,
        /// halftone (dot-matrix) versions of clip thumbnails, by thumb path + size + color
        halftones: std::collections::HashMap<String, Option<egui::TextureHandle>>,
        /// hero picture as a brightness grid (thumb path, cols, rows, values 0..1), drawn live as dots
        hero_grid: Option<(std::path::PathBuf, usize, usize, Vec<f32>)>,
        /// thumbnails on the GPU and when each was last drawn (they're freed again when unused)
        thumbs: std::collections::HashMap<String, Instant>,
        thumbs_checked: Instant,
        /// Library sort: 0 newest, 1 oldest, 2 largest
        lib_sort: u8,
        /// Settings: the section shown on the right
        settings_section: &'static str,
        settings_query: String,
        search: String,
        /// smooth fade-out before hiding to tray when the user presses close
        hiding_at: Option<Instant>,
        /// smooth fade-in when revealing the main window from tray
        reveal_fade: Option<Instant>,
        /// track focus transitions for zero-latency Alt+Tab redraws
        was_focused: bool,
        /// FC_SHOTS: (screen being captured, when it was opened, screenshot asked for)
        shots: Option<(usize, Instant, bool)>,
    }

    /// Full-window player for clips (and viewer for screenshots).
    struct Viewer {
        /// a clip from Ferrocap Social (played from its link) instead of a file
        remote: Option<crate::social::Clip>,
        /// the online clip is being opened (reading it over the network takes a moment)
        remote_probe: Option<std::sync::Arc<std::sync::Mutex<Option<Option<crate::editor::Probe>>>>>,
        /// start playing on the first frame drawn (once the player knows its on-screen size)
        autoplay: bool,
        /// the clip's thumbnail, shown until the first frame is decoded
        thumb: Option<std::path::PathBuf>,
        path: std::path::PathBuf,
        shot: bool,
        player: Option<crate::editor::Player>,
        dur: f64,
        opened: Instant,
        closing: Option<Instant>,
        scrubbing: bool,
        err: Option<String>,
        game: Option<String>,
    }

    struct TrayMenu {
        pos: Pos2,
        opened: Instant,
        seen_focus: bool,
    }

    impl FerrocapApp {
        pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
            let s = core().settings();
            set_custom(s.custom_theme);
            set_theme(s.theme);
            install_fonts(&cc.egui_ctx);
            apply_visuals(&cc.egui_ctx);
            egui_extras::install_image_loaders(&cc.egui_ctx);
            sys::gpu_priority_self();
            sys::style_own_window();
            let (raw, lw, lh) = crate::theme::logo_rgba(128, false);
            let logo = cc.egui_ctx.load_texture("logo", egui::ColorImage::from_rgba_unmultiplied([lw as usize, lh as usize], &raw), egui::TextureOptions::LINEAR);
            let page = match std::env::args().find_map(|a| a.strip_prefix("--page=").map(str::to_owned)).as_deref() {
                Some("settings") => Page::Settings,
                Some("library") => Page::Library,
                Some("social") | Some("profile") => Page::Social,
                _ => Page::Live,
            };
            let mut me = Self {
                core: core(),
                page,
                page_changed: Instant::now(),
                sfx_page: page,
                logo,
                library: Library::new(),
                lib_tab: None,
                lib_cat: None,
                lib_dialog: None,
                rebinding: None,
                cpu: CpuMeter { at: Instant::now(), pid: None, ff: 0, own: 0, pct: 0.0 },
                hist: Hist { at: Instant::now(), held: VecDeque::new(), mem: VecDeque::new(), cpu: VecDeque::new(), rate: VecDeque::new() },
                mics: None,
                editor: None,
                editor_err: None,
                quitting: false,
                quit_frames: 0,
                styled_window: 0,
                hide_frames: if crate::START_HIDDEN.load(Ordering::SeqCst) { 3 } else { 0 },
                theme: s.theme,
                custom_theme: s.custom_theme,
                color_wheel: None,
                custom_target: 0,
                custom_hex: format!("#{:02X}{:02X}{:02X}", s.custom_theme.accent[0], s.custom_theme.accent[1], s.custom_theme.accent[2]),
                icon_refresh_at: None,
                levels: vec![],
                last_frame: Instant::now(),
                menu: None,
                viewer: None,
                view_req: None,
                snip: crate::snip::SnipUi::new(),
                parked: None,
                reveal_t0: None,
                move_back: None,
                park_tool: 0,
                snip_seen_pending: None,
                snip_restore: false,
                snip_restore_at: None,
                viewer_cat: None,
                social: crate::social::SocialUi::default(),
                viewer_tab: None,
                win_visible: true,
                frame_start: Instant::now(),
                reveal: None,
                reveal_on_start: !crate::START_HIDDEN.load(Ordering::SeqCst),
                icons: std::collections::HashMap::new(),
                halftones: std::collections::HashMap::new(),
                hero_grid: None,
                thumbs: std::collections::HashMap::new(),
                thumbs_checked: Instant::now(),
                lib_sort: 0,
                settings_section: "Capture",
                settings_query: String::new(),
                search: String::new(),
                hiding_at: None,
                reveal_fade: Some(Instant::now()),
                was_focused: true,
                shots: crate::shots_dir().map(|_| (0, Instant::now(), false)),
            };
            if let Some(path) = std::env::args().find_map(|a| a.strip_prefix("--play=").map(std::path::PathBuf::from)) {
                me.view_req = Some(path);
            }
            if std::env::args().any(|a| a == "--maximized") {
                cc.egui_ctx.send_viewport_cmd(ViewportCommand::Maximized(true));
            }
            if let Some(path) = std::env::args().find_map(|a| a.strip_prefix("--edit=").map(std::path::PathBuf::from)) {
                me.open_editor(&path);
            }
            me
        }

        /// Icon of the detected game's exe, extracted once and cached.
        fn game_icon(&mut self, ctx: &egui::Context, g: &procs::Game) -> Option<egui::TextureId> {
            // games hosted by a generic exe (Minecraft Java = javaw.exe) would show that exe's icon
            if g.name.eq_ignore_ascii_case("Minecraft") {
                let entry = self.icons.entry("game:minecraft".into()).or_insert_with(|| {
                    image::load_from_memory(include_bytes!("../assets/game_icons/minecraft.png")).ok().map(|img| {
                        let img = img.to_rgba8();
                        let size = [img.width() as usize, img.height() as usize];
                        ctx.load_texture("icon:minecraft", egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()), egui::TextureOptions::LINEAR)
                    })
                });
                return entry.as_ref().map(|t| t.id());
            }
            let key = g.exe_path.clone()?;
            let entry = self.icons.entry(key.clone()).or_insert_with(|| {
                sys::exe_icon(&key, 64).map(|(rgba, w, h)| {
                    ctx.load_texture(format!("icon:{key}"), egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba), egui::TextureOptions::LINEAR)
                })
            });
            entry.as_ref().map(|t| t.id())
        }

        fn open_viewer(&mut self, path: &std::path::Path) {
            if let Some(v) = self.viewer.as_mut() {
                if let Some(p) = v.player.as_mut() {
                    p.pause();
                }
            }
            let shot = path.extension().map(|e| e.eq_ignore_ascii_case("png") || e.eq_ignore_ascii_case("jpg")).unwrap_or(false);
            let item = self.library.clips.iter().find(|i| i.path == path).cloned();
            let meta = item.and_then(|i| self.library.meta(&i));
            let game = meta.as_ref().and_then(|m| m.game.clone());
            let thumb = meta.and_then(|m| m.thumb);
            let mut v = Viewer { remote: None, remote_probe: None, autoplay: false, thumb, path: path.to_path_buf(), shot, player: None, dur: 0.0, opened: Instant::now(), closing: None, scrubbing: false, err: None, game };
            if !shot {
                // read the file in the background: the window stays responsive and shows the thumbnail meanwhile
                let job: std::sync::Arc<std::sync::Mutex<Option<Option<crate::editor::Probe>>>> = Default::default();
                let (j2, p2) = (job.clone(), path.to_path_buf());
                std::thread::spawn(move || {
                    let pr = crate::editor::probe(&p2);
                    *j2.lock().unwrap() = Some(pr);
                    crate::app::core().repaint();
                });
                v.remote_probe = Some(job);
            }
            self.viewer = Some(v);
        }

        /// Open a Ferrocap Social clip in the viewer (its link is read in the background).
        fn open_remote(&mut self, c: crate::social::Clip) {
            self.close_viewer();
            let job: std::sync::Arc<std::sync::Mutex<Option<Option<crate::editor::Probe>>>> = Default::default();
            let (j2, url) = (job.clone(), c.url.clone());
            std::thread::spawn(move || {
                let pr = crate::editor::probe(std::path::Path::new(&url));
                *j2.lock().unwrap() = Some(pr);
                crate::app::core().repaint();
            });
            let game = Some(c.game.clone());
            self.viewer = Some(Viewer {
                path: std::path::PathBuf::from(&c.url),
                remote: Some(c),
                remote_probe: Some(job),
                autoplay: false,
                thumb: None,
                shot: false,
                player: None,
                dur: 0.0,
                opened: Instant::now(),
                closing: None,
                scrubbing: false,
                err: None,
                game,
            });
        }

        fn close_viewer(&mut self) {
            if let Some(mut v) = self.viewer.take() {
                if let Some(p) = v.player.as_mut() {
                    p.pause();
                }
            }
        }

        fn start_close_viewer(&mut self) {
            if let Some(v) = self.viewer.as_mut() {
                if v.closing.is_none() {
                    if let Some(p) = v.player.as_mut() {
                        p.pause();
                    }
                    v.closing = Some(Instant::now());
                }
            }
        }

        fn viewer_ui(&mut self, ui: &mut Ui, area: Rect) {
            let p = pal();
            let ctx = ui.ctx().clone();
            let Some(v) = self.viewer.as_mut() else { return };
            if let Some(job) = v.remote_probe.clone() {
                if let Some(pr) = job.lock().unwrap().take() {
                    v.remote_probe = None;
                    match pr {
                        Some(pr) => {
                            // started below, once its on-screen size is known (starting at a default size
                            // and restarting at the real one decoded the start twice)
                            v.dur = pr.duration;
                            v.player = Some(crate::editor::Player::new(&v.path, &pr));
                            v.autoplay = true;
                        }
                        None => v.err = Some(if v.remote.is_some() { "Couldn't load this clip".into() } else { "Couldn't read this video".into() }),
                    }
                } else {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            }
            let (fade, closing_done) = match v.closing {
                Some(t0) => {
                    let f = (1.0 - t0.elapsed().as_secs_f32() / 0.16).clamp(0.0, 1.0);
                    (f, f <= 0.0)
                }
                None => ((v.opened.elapsed().as_secs_f32() / 0.22).min(1.0), false),
            };
            if closing_done {
                self.close_viewer();
                return;
            }
            let ease = if v.closing.is_some() { fade * fade } else { 1.0 - (1.0 - fade).powi(3) };
            if fade < 1.0 || v.closing.is_some() {
                ctx.request_repaint();
            }
            let pt = ui.painter().clone();
            // dim everything behind; clicking outside closes
            let bg = ui.interact(area, ui.scope_id().with("viewer-bg"), Sense::click());
            pt.rect_filled(area, CornerRadius::ZERO, alpha(Color32::from_rgb(4, 4, 4), 0.78 * ease));
            let card_r = area.shrink2(vec2(36.0 + (1.0 - ease) * 10.0, 30.0 + (1.0 - ease) * 8.0)).translate(vec2(0.0, (1.0 - ease) * 18.0));
            pt.rect_filled(card_r, CornerRadius::same(16), alpha(p.panel, ease));
            pt.rect_stroke(card_r, CornerRadius::same(16), Stroke::new(1.0, alpha(p.line2, ease)), StrokeKind::Inside);
            if v.closing.is_some() {
                ui.set_opacity(ease);
            }

            // header
            let (kind, when) = split_name(&v.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default());
            let (title, when) = match &v.remote {
                Some(c) => (if c.title.is_empty() { "Untitled clip".to_string() } else { c.title.clone() }, format!("{} · {} · ", c.user.display_name, c.game)),
                None => (if v.shot { "Screenshot".to_string() } else { v.game.clone().unwrap_or(kind.clone()) }, when),
            };
            pt.text(card_r.min + vec2(22.0, 30.0), Align2::LEFT_CENTER, &title, semibold(17.0), p.text);
            let tw = pt.layout_no_wrap(title.clone(), semibold(17.0), p.text).size().x;
            match &v.remote {
                Some(c) => {
                    text_with_heart(&pt, card_r.min + vec2(34.0 + tw, 31.0), &when, c.likes, "", body(13.0), p.muted, c.liked);
                }
                None => {
                    pt.text(card_r.min + vec2(34.0 + tw, 31.0), Align2::LEFT_CENTER, when, body(13.0), p.muted);
                }
            }
            let mut close = false;
            let mut edit = false;
            let hb = Rect::from_min_max(pos2(card_r.right() - 560.0, card_r.top() + 12.0), pos2(card_r.right() - 16.0, card_r.top() + 48.0));
            let mut post_local = false;
            let mut remote_deleted = false;
            ui.scope_builder(UiBuilder::new().max_rect(hb).layout(Layout::right_to_left(Align::Center)), |ui| {
                if button(ui, "Close  Esc").clicked() {
                    close = true;
                }
                if let Some(c) = v.remote.as_mut() {
                    if c.can_delete && button(ui, "Delete").clicked() {
                        match crate::social::delete_clip(&c.id) {
                            Ok(()) => {
                                crate::app::core().toast(ToastKind::Shot, "Clip deleted", c.title.clone(), None);
                                remote_deleted = true;
                            }
                            Err(e) => crate::app::core().toast(ToastKind::Error, "Couldn't delete", e, None),
                        }
                    }
                    if button(ui, "Open on web").clicked() {
                        sys::open_path(std::path::Path::new(&c.page));
                    }
                    if button(ui, "Copy link").clicked() {
                        ui.ctx().copy_text(c.page.clone());
                        crate::app::core().toast(ToastKind::Clip, "Link copied", c.page.clone(), None);
                    }
                    let lr = button(ui, &format!("      {}", c.likes));
                    heart(ui.painter(), pos2(lr.rect.left() + 17.0, lr.rect.center().y), 14.0, if c.liked { p.accent } else { p.text }, c.liked);
                    if lr.on_hover_text(if c.liked { "Unlike" } else { "Like" }).clicked() {
                        match crate::social::like(&c.id) {
                            Ok((liked, n)) => {
                                c.liked = liked;
                                c.likes = n;
                            }
                            Err(e) => crate::app::core().toast(ToastKind::Error, "Couldn't like", e, None),
                        }
                    }
                    return;
                }
                if button(ui, "Show in folder").clicked() {
                    sys::reveal(&v.path);
                }
                if button(ui, "Send to Discord").clicked() {
                    crate::share::send_to_discord(v.path.clone(), v.game.clone());
                }
                if !v.shot && button(ui, "Post to Social").clicked() {
                    post_local = true;
                }
                if cta(ui, "Edit").clicked() {
                    edit = true;
                }
            });
            if post_local {
                self.social.post = Some(crate::social::PostDialog::new(v.path.clone(), v.game.clone()));
            }
            if remote_deleted {
                close = true;
            }

            let media = Rect::from_min_max(pos2(card_r.left() + 18.0, card_r.top() + 60.0), pos2(card_r.right() - 18.0, card_r.bottom() - if v.shot { 18.0 } else { 74.0 }));
            pt.rect_filled(media, CornerRadius::same(10), Color32::BLACK);
            let fit = |aspect: f32| {
                let mut w = media.width();
                let mut h = w / aspect;
                if h > media.height() {
                    h = media.height();
                    w = h * aspect;
                }
                Rect::from_center_size(media.center(), vec2(w, h))
            };
            if v.shot {
                let uri = format!("file:///{}", v.path.display().to_string().replace('\\', "/"));
                let img = egui::Image::new(uri).fit_to_exact_size(media.size()).maintain_aspect_ratio(true);
                ui.put(media, img);
            } else if let Some(err) = &v.err {
                pt.text(media.center(), Align2::CENTER_CENTER, err, body(14.0), p.muted);
            } else if v.player.is_none() && v.remote_probe.is_some() {
                if let Some(t) = &v.thumb {
                    let uri = format!("file:///{}", t.display().to_string().replace('\\', "/"));
                    ui.put(media, egui::Image::new(uri).fit_to_exact_size(media.size()).maintain_aspect_ratio(true));
                } else {
                    pt.text(media.center(), Align2::CENTER_CENTER, "Loading clip…", body(14.0), p.muted);
                }
            } else if let Some(pl) = v.player.as_mut() {
                if v.autoplay {
                    v.autoplay = false;
                    let vr = fit(pl.aspect());
                    pl.fit_to(vr.width() * ctx.pixels_per_point());
                    pl.play();
                }
                pl.tick(&ctx, &[(0.0, v.dur)]);
                let vr = fit(pl.aspect());
                if !v.scrubbing {
                    pl.fit_to(vr.width() * ctx.pixels_per_point());
                }
                if let Some(t) = &pl.tex {
                    pt.image(t.id(), vr, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
                } else if let Some(t) = &v.thumb {
                    let uri = format!("file:///{}", t.display().to_string().replace('\\', "/"));
                    egui::Image::new(uri).paint_at(ui, vr);
                } else {
                    pt.text(vr.center(), Align2::CENTER_CENTER, "loading…", body(13.0), p.dim);
                }
                let click = ui.interact(media, ui.scope_id().with("viewer-media"), Sense::click());
                let toggle_play = click.clicked() || (ui.input(|i| i.key_pressed(egui::Key::Space)) && ui.ctx().memory(|m| m.focused().is_none()));
                if toggle_play {
                    if pl.playing { pl.pause() } else { pl.play() }
                }
                // big play glyph when paused
                if !pl.playing {
                    let c = vr.center();
                    pt.circle_filled(c, 34.0, alpha(Color32::BLACK, 0.55));
                    pt.add(egui::Shape::convex_polygon(vec![c + vec2(-10.0, -15.0), c + vec2(16.0, 0.0), c + vec2(-10.0, 15.0)], Color32::WHITE, Stroke::NONE));
                }
                if ui.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
                    pl.seek(pl.pos + 5.0);
                }
                if ui.input(|i| i.key_pressed(egui::Key::ArrowLeft)) {
                    pl.seek(pl.pos - 5.0);
                }

                // controls
                let cy = card_r.bottom() - 37.0;
                let pb = Rect::from_center_size(pos2(card_r.left() + 40.0, cy), vec2(38.0, 38.0));
                let pr = ui.interact(pb, ui.scope_id().with("viewer-play"), Sense::click());
                let hv = ctx.animate_bool_with_time(pr.id, pr.hovered(), 0.12);
                pt.rect_filled(pb, CornerRadius::same(10), mix(p.text, p.accent, hv));
                let c = pb.center();
                let ink = on(mix(p.text, p.accent, hv));
                if pl.playing {
                    for dx in [-5.0, 1.5] {
                        pt.rect_filled(Rect::from_min_size(c + vec2(dx, -7.0), vec2(3.5, 14.0)), CornerRadius::same(1), ink);
                    }
                } else {
                    pt.add(egui::Shape::convex_polygon(vec![c + vec2(-5.0, -8.0), c + vec2(8.0, 0.0), c + vec2(-5.0, 8.0)], ink, Stroke::NONE));
                }
                if pr.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    if pl.playing { pl.pause() } else { pl.play() }
                }
                let tlabel = format!("{}  /  {}", fmt_clock(pl.pos), fmt_clock(v.dur));
                let tg = pt.layout_no_wrap(tlabel, body(13.0), p.muted);
                pt.galley(pos2(card_r.right() - 24.0 - tg.size().x, cy - tg.size().y / 2.0), tg.clone(), p.muted);
                let bar = Rect::from_min_max(pos2(pb.right() + 18.0, cy - 14.0), pos2(card_r.right() - 40.0 - tg.size().x, cy + 14.0));
                let br = ui.interact(bar, ui.scope_id().with("viewer-scrub"), Sense::click_and_drag());
                let track = Rect::from_center_size(bar.center(), vec2(bar.width(), 4.0));
                let hover_t = br.hover_pos().map(|h| (((h.x - track.left()) / track.width()).clamp(0.0, 1.0) as f64) * v.dur);
                if br.is_pointer_button_down_on() || br.dragged() {
                    if let Some(h) = ctx.pointer_interact_pos() {
                        let t = (((h.x - track.left()) / track.width()).clamp(0.0, 1.0) as f64) * v.dur;
                        if !v.scrubbing {
                            v.scrubbing = true;
                        }
                        if (t - pl.pos).abs() > 0.05 {
                            pl.seek(t);
                        }
                    }
                } else {
                    v.scrubbing = false;
                }
                let grow = ctx.animate_bool_with_time(br.id, br.hovered() || v.scrubbing, 0.12);
                let track = Rect::from_center_size(bar.center(), vec2(bar.width(), 4.0 + 2.0 * grow));
                let f = if v.dur > 0.0 { (pl.pos / v.dur).clamp(0.0, 1.0) as f32 } else { 0.0 };
                pt.rect_filled(track, CornerRadius::same(3), p.panel3);
                pt.rect_filled(Rect::from_min_size(track.min, vec2(track.width() * f, track.height())), CornerRadius::same(3), p.accent);
                pt.circle_filled(pos2(track.left() + track.width() * f, track.center().y), 5.0 + 2.0 * grow, p.text);
                if let (Some(ht), true) = (hover_t, br.hovered()) {
                    let x = track.left() + track.width() * (ht / v.dur.max(0.001)) as f32;
                    let lab = fmt_clock(ht);
                    let g = pt.layout_no_wrap(lab, semibold(11.5), p.text);
                    let r = Rect::from_center_size(pos2(x, track.top() - 16.0), g.size() + vec2(12.0, 6.0));
                    pt.rect_filled(r, CornerRadius::same(5), p.panel3);
                    pt.galley(r.min + vec2(6.0, 3.0), g, p.text);
                }
            }

            if ui.input(|i| i.key_pressed(egui::Key::Escape)) || (bg.clicked() && !card_r.contains(bg.interact_pointer_pos().unwrap_or(card_r.center()))) {
                close = true;
            }
            let path = v.path.clone();
            let is_shot = v.shot;
            if edit && is_shot {
                self.close_viewer();
                crate::snip::open_file(path);
            } else if edit {
                self.close_viewer();
                self.open_editor(&path);
            } else if close {
                self.start_close_viewer();
            }
        }

        /// Interface sounds, once per frame after the UI ran: a tick when the page changed, a softer one
        /// when a click lands on something clickable (everything clickable here shows the hand cursor).
        /// Only while the window is shown and focused, and with "Interface sounds" on.
        fn ui_sfx(&mut self, ctx: &egui::Context) {
            let switched = self.page != self.sfx_page;
            self.sfx_page = self.page;
            let released = ctx.input(|i| i.pointer.primary_released());
            let sound = if switched {
                sys::UiSound::Tab
            } else if released && ctx.output(|o| o.cursor_icon == egui::CursorIcon::PointingHand) {
                sys::UiSound::Click
            } else {
                return;
            };
            let focused = ctx.input(|i| i.viewport().focused).unwrap_or(false);
            if self.win_visible && focused && self.parked.is_none() && self.core.settings().ui_sounds {
                sys::play_ui(sound);
            }
        }

        fn go(&mut self, page: Page) {
            if self.page != page {
                // leaving the page closes the video preview
                self.close_viewer();
                if self.page == Page::Editor {
                    if let Some(e) = self.editor.as_mut() {
                        e.stop();
                    }
                }
                self.page = page;
                self.page_changed = Instant::now();
                if page == Page::Library {
                    self.core.library_dirty.store(true, Ordering::SeqCst);
                }
            }
        }

        fn open_editor(&mut self, path: &std::path::Path) {
            match Editor::open(path) {
                Ok(e) => {
                    self.editor = Some(e);
                    self.editor_err = None;
                }
                Err(e) => self.editor_err = Some(e),
            }
            self.go(Page::Editor);
        }
    }

    impl eframe::App for FerrocapApp {
        /// Test sandbox only: mouse and keys from the file "input" in FC_SHOTS, one line per frame.
        fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
            let (Some(dir), true) = (crate::shots_dir(), self.shots.is_some()) else { return };
            let f = dir.join("input");
            let Ok(t) = std::fs::read_to_string(&f) else { return };
            let (line, rest) = t.split_once('\n').unwrap_or((&t, ""));
            let v: Vec<&str> = line.split_whitespace().collect();
            let n = |i: usize| v.get(i).and_then(|x| x.parse::<f32>().ok()).unwrap_or(0.0);
            let button = if v.first().is_some_and(|c| c.starts_with('r')) { egui::PointerButton::Secondary } else { egui::PointerButton::Primary };
            raw.events.retain(|e| !matches!(e, egui::Event::PointerGone | egui::Event::PointerMoved(_)));
            match v.first().copied() {
                Some("move") => raw.events.push(egui::Event::PointerMoved(pos2(n(1), n(2)))),
                Some("down" | "rdown") => raw.events.push(egui::Event::PointerButton { pos: pos2(n(1), n(2)), button, pressed: true, modifiers: Default::default() }),
                Some("up" | "rup") => raw.events.push(egui::Event::PointerButton { pos: pos2(n(1), n(2)), button, pressed: false, modifiers: Default::default() }),
                Some("text") => raw.events.push(egui::Event::Text(v[1..].join(" "))),
                _ => {}
            }
            if rest.trim().is_empty() {
                let _ = std::fs::remove_file(&f);
            } else {
                let _ = std::fs::write(&f, rest);
            }
        }

        fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
            pal().bg.to_normalized_gamma_f32()
        }

        fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
            crate::prof::add("dt", ctx.input(|i| i.unstable_dt) as f64 * 1000.0);
            if crate::snip::has_pending() && self.snip_seen_pending.is_none() {
                crate::snip::snip_event("app sees it");
                self.snip_seen_pending = Some(());
            } else if !crate::snip::has_pending() {
                self.snip_seen_pending = None;
            }
            if ctx.input(|i| i.unstable_dt) > 0.06 { crate::prof::add("slow_frame", ctx.input(|i| i.unstable_dt) as f64 * 1000.0); }
            self.win_visible = sys::main_window_visible();
            // Native-refresh-rate frame pacing: silky smooth at up to 165 Hz while Ferrocap is focused,
            // light 30 fps while unfocused on desktop, and zero-latency wake on Alt+Tab focus regain.
            {
                let focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
                let regained = focused && !self.was_focused;
                self.was_focused = focused;
                if regained {
                    ctx.request_repaint();
                } else {
                    let shown = self.win_visible && !ctx.input(|i| i.viewport().minimized).unwrap_or(false);
                    let busy = crate::snip::has_pending() || self.snip.active() || self.menu.is_some();
                    if shown || busy {
                        let native_us = (1_000_000u64 / sys::primary_hz().max(60) as u64).max(5_800);
                        let cap = Duration::from_micros(if self.snip.overlay_open() {
                            4_160 // snip crosshair follows the mouse at up to 240 fps
                        } else if focused || busy {
                            native_us
                        } else {
                            33_300
                        });
                        let el = self.frame_start.elapsed();
                        // Focused, and no snip overlay or menu: start the next frame right after a
                        // screen refresh (timing from DWM), so every refresh shows exactly one new
                        // frame. A plain timer at "1/Hz" drifts against the real refresh (59.94 vs 60,
                        // or a 280 Hz screen under the 165 fps cap) and every so often two frames land
                        // in one refresh and none in the next: microstutter in scrolling and animations.
                        // Still a timer sleep, never a blocking vsync wait (those stalled the snip
                        // overlay, see NativeOptions).
                        let aligned = if focused && !busy {
                            sys::until_next_refresh((cap * 17 / 20).saturating_sub(el)).filter(|w| *w <= cap * 2)
                        } else {
                            None
                        };
                        match aligned {
                            Some(w) => sys::sleep_precise(w),
                            // High-resolution Windows waitable timer: silky frame pacing with 0% CPU spin.
                            None if el < cap => sys::sleep_precise(cap - el),
                            None => {}
                        }
                    }
                }
            }
            self.frame_start = Instant::now();
            crate::prof::time("logic", || self.logic_inner(ctx, frame));
            crate::prof::flush();
        }

        fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
            crate::prof::time("ui", || self.ui_inner(ui, frame));
            self.ui_sfx(ui.ctx());
        }
    }

    impl FerrocapApp {
        /// Return a guaranteed on-screen logical window position (centered on the primary monitor if
        /// `candidate` is missing, off-screen like `-32000,-32000`, or on a disconnected display).
        fn safe_window_pos(ctx: &egui::Context, candidate: Option<Pos2>, size: egui::Vec2) -> Pos2 {
            let ppp = ctx.pixels_per_point().max(0.5);
            let sz = if size.x > 400.0 && size.y > 300.0 { size } else { vec2(1360.0, 860.0) };
            let mons = sys::monitors();
            if let Some(p) = candidate {
                if p.x.is_finite() && p.y.is_finite() && p.x > -10000.0 && p.y > -10000.0 {
                    let (px, py) = ((p.x * ppp) as i32, (p.y * ppp) as i32);
                    let (pw, ph) = ((sz.x * ppp) as i32, (sz.y * ppp) as i32);
                    let on_any = mons.iter().any(|m| {
                        let ox = ((px + pw).min(m.x + m.w) - px.max(m.x)).max(0);
                        let oy = ((py + ph).min(m.y + m.h) - py.max(m.y)).max(0);
                        ox >= 200 && oy >= 120
                    });
                    if on_any {
                        return p;
                    }
                }
            }
            let m = mons[0];
            let mx = m.x as f32 / ppp;
            let my = m.y as f32 / ppp;
            let mw = m.w as f32 / ppp;
            let mh = m.h as f32 / ppp;
            pos2(mx + ((mw - sz.x) * 0.5).max(0.0), my + ((mh - sz.y) * 0.5).max(0.0))
        }

        /// Show the main window without a blank (white) first frame: darken its class brush, put it
        /// off-screen, let it draw three frames, then move it to a guaranteed on-screen `target`.
        fn start_reveal(&mut self, ctx: &egui::Context, target: Pos2) {
            let cur_sz = ctx.input(|i| i.viewport().outer_rect).map(|r| r.size()).unwrap_or(vec2(1360.0, 860.0));
            let safe = Self::safe_window_pos(ctx, Some(target), cur_sz);
            sys::style_own_window();
            sys::cloak_own_window("Ferrocap", false);
            sys::taskbar_button("Ferrocap", true);
            self.hiding_at = None;
            self.move_back = None;
            self.hide_frames = 0;
            self.reveal = Some((safe, 0));
            self.reveal_t0 = Some(Instant::now());
            // drawn off-screen first, then moved into place (not cloaked: Windows sends a cloaked window no
            // redraws, and everything in Ferrocap is drawn through this window)
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos2(-32000.0, -32000.0)));
            ctx.send_viewport_cmd(ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            // ask for focus while showing (Windows only lets a just-shown window take the foreground)
            ctx.send_viewport_cmd(ViewportCommand::Focus);
            ctx.request_repaint();
        }

        /// FC_SHOTS: open the next screen, let it settle, save it. The window never leaves its off-screen spot.
        fn shots_step(&mut self, ctx: &egui::Context) {
            const SCREENS: [&str; 15] = [
                "overview", "library", "library-clips", "social", "editor", "viewer", "Appearance", "Hotkeys", "Capture", "Games", "Audio",
                "Encoder", "Saving & editing", "Social", "General",
            ];
            static SHOT: std::sync::Mutex<Option<std::sync::Arc<egui::ColorImage>>> = std::sync::Mutex::new(None);
            let (Some((i, t0, asked)), Some(dir)) = (self.shots, crate::shots_dir()) else { return };
            ctx.request_repaint();
            // FC_SHOTS_HOLD: stay open off-screen; a file "snap" in the folder names the next picture
            if std::env::var_os("FC_SHOTS_HOLD").is_some() && self.win_visible {
                let f = dir.join("snap");
                if let Some(img) = SHOT.lock().unwrap().take() {
                    let name = std::fs::read_to_string(&f).unwrap_or_default();
                    let raw: Vec<u8> = img.pixels.iter().flat_map(|c| [c.r(), c.g(), c.b()]).collect();
                    let _ = image::save_buffer(dir.join(format!("{}.png", name.trim())), &raw, img.width() as u32, img.height() as u32, image::ColorType::Rgb8);
                    let _ = std::fs::remove_file(&f);
                    self.shots = Some((i, t0, false));
                } else if f.exists() && !asked {
                    ctx.send_viewport_cmd(ViewportCommand::Screenshot(egui::ScreenshotCallback::new(|img| *SHOT.lock().unwrap() = Some(img))));
                    self.shots = Some((i, t0, true));
                } else if dir.join("quit").exists() {
                    self.core.request_quit();
                }
                return;
            }
            if i == 0 && !self.win_visible {
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos2(-32000.0, -32000.0)));
                ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                self.shots = Some((0, Instant::now(), false));
                return;
            }
            if asked {
                let img = SHOT.lock().unwrap().take();
                if img.as_ref().is_some_and(|i| i.width() < 400) {
                    // Windows minimized the window (Win+D): bring it back (still off-screen) and try again
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    self.shots = Some((i, Instant::now(), false));
                    return;
                }
                if let Some(img) = img {
                    let _ = std::fs::create_dir_all(dir);
                    let raw: Vec<u8> = img.pixels.iter().flat_map(|c| [c.r(), c.g(), c.b()]).collect();
                    let _ = image::save_buffer(dir.join(format!("{i:02}-{}.png", SCREENS[i])), &raw, img.width() as u32, img.height() as u32, image::ColorType::Rgb8);
                    self.viewer = None;
                    // FC_SHOTS_RANGE=a-b: only these screens (after the first), so two copies can share the work
                    let range = std::env::var("FC_SHOTS_RANGE").unwrap_or_default();
                    let (a, b) = range.split_once('-').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))).unwrap_or((1usize, SCREENS.len() - 1));
                    let next = (i + 1).max(a);
                    if next > b {
                        self.shots = None;
                        self.core.request_quit();
                        return;
                    }
                    match SCREENS[next] {
                        "library" => self.go(Page::Library),
                        "library-clips" => self.lib_tab = Some(Kind::Clip),
                        "social" => self.go(Page::Social),
                        "editor" => {
                            if let Some(c) = self.library.clips.first().cloned() {
                                self.open_editor(&c.path);
                            }
                        }
                        "viewer" => {
                            self.go(Page::Library);
                            self.view_req = self.library.clips.first().map(|c| c.path.clone());
                        }
                        sec => {
                            self.go(Page::Settings);
                            self.settings_section = sec;
                        }
                    }
                    self.shots = Some((next, Instant::now(), false));
                }
                return;
            }
            let settle = if i == 0 { if std::env::var("FC_SHOTS_RANGE").is_ok_and(|r| !r.starts_with("1-")) { 2500 } else { 9000 } } else if matches!(SCREENS[i], "editor" | "social" | "viewer") { 3500 } else { 1200 };
            if t0.elapsed() > Duration::from_millis(settle) {
                ctx.send_viewport_cmd(ViewportCommand::Screenshot(egui::ScreenshotCallback::new(|img| *SHOT.lock().unwrap() = Some(img))));
                self.shots = Some((i, t0, true));
            }
        }

        fn logic_inner(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            if self.shots.is_some() {
                self.reveal_on_start = false;
                self.shots_step(ctx);
            }
            if std::mem::take(&mut self.reveal_on_start) {
                let r = ctx.input(|i| i.viewport().outer_rect);
                let target = Self::safe_window_pos(ctx, r.map(|r| r.min), r.map(|r| r.size()).unwrap_or(vec2(1360.0, 860.0)));
                self.start_reveal(ctx, target);
            }
            if let Some((target, n)) = self.reveal {
                // normally three drawn frames; never leave the window stuck off-screen if those don't come
                let late = self.reveal_t0.is_some_and(|t| t.elapsed() > Duration::from_millis(350));
                if n >= 3 || late {
                    self.reveal = None;
                    if let Some(t0) = self.reveal_t0.take() {
                        crate::prof::add("reveal_ms", t0.elapsed().as_secs_f64() * 1000.0);
                    }
                    self.reveal_fade = Some(Instant::now());
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::OuterPosition(target));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                    sys::ensure_main_window_foreground();
                }
                ctx.request_repaint();
            }
            if let Some((x, y)) = self.core.tray_menu.lock().unwrap().take() {
                let ppp = ctx.pixels_per_point().max(0.5);
                self.menu = Some(TrayMenu { pos: pos2(x / ppp, y / ppp), opened: Instant::now(), seen_focus: false });
            }
            // Snip windows can only be created while the main window is "visible". If Ferrocap is in the
            // tray, park the main window off-screen for the duration instead.
            // minimized counts as hidden: extra windows can't be drawn while the main window is minimized
            let hidden = !self.win_visible || ctx.input(|i| i.viewport().minimized).unwrap_or(false);
            // (the tray menu needs this too: drawing it from a hidden main window crashed Ferrocap)
            let want_park = crate::snip::has_pending() || self.menu.is_some();
            // the main window was hidden off-screen after a snip: now move it back to its spot (still hidden)
            if let Some(p) = self.move_back {
                if self.parked.is_some() {
                    self.move_back = None; // parked again meanwhile: it stays off-screen
                } else if !self.win_visible {
                    self.move_back = None;
                    ctx.send_viewport_cmd(ViewportCommand::OuterPosition(p));
                } else {
                    ctx.request_repaint();
                }
            }
            // We think the main window is parked, but it's hidden: the park got undone (a snip right as the
            // previous one was closing). Forget it, so it's parked again now; otherwise the snip waited
            // forever for a visible window and Win+Shift+S seemed to do nothing.
            if self.parked.is_some() && !self.win_visible && self.reveal.is_none() {
                crate::snip::snip_event("park lost, redo");
                self.parked = None;
                }
            if want_park && hidden && self.parked.is_none() {
                let r = ctx.input(|i| i.viewport().outer_rect).unwrap_or(Rect::from_min_size(pos2(100.0, 100.0), vec2(1360.0, 860.0)));
                crate::snip::snip_event("park");
                self.parked = Some(r);
                // only hosting the snip editor / tray menu: no taskbar button (it showed as a second, blank
                // "Ferrocap" window next to the snip editor). Removed once it's shown, below.
                self.park_tool = 3;
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos2(-32000.0, -32000.0)));
                ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            }
            if self.parked.is_some() && self.park_tool > 0 {
                self.park_tool -= 1;
                if self.win_visible {
                    self.park_tool = 0;
                    sys::taskbar_button("Ferrocap", false);
                } else {
                    ctx.request_repaint();
                }
            }
            if self.parked.is_some() && !crate::snip::has_pending() && !self.snip.active() && self.menu.is_none() && !crate::closing_viewports(ctx) {
                let r = self.parked.take().unwrap();
                self.park_tool = 0;
                if std::mem::take(&mut self.snip_restore) {
                    // coming back for real without being hidden first: put its taskbar button back
                    sys::taskbar_button("Ferrocap", true);
                    // snip started from Ferrocap's own button: come back where it was (it used to stay
                    // hidden here, which looked like the app had closed)
                    self.start_reveal(ctx, r.min);
                } else {
                    // Hide it first, while it's still off-screen (Windows' fade-out then happens where
                    // nobody sees it), and move it back on a later frame once it's hidden. Moving first
                    // showed a blank white window fading out. All through winit, so it always knows the
                    // window's real state (hiding it behind winit's back made later snips stall or not open).
                    crate::snip::snip_event("unpark");
                            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                    self.move_back = Some(r.min);
                }
            }
            if crate::snip::has_pending() || self.snip.active() {
                ctx.request_repaint();
                self.snip_restore_at = None;
            }
            if crate::snip::overlay_busy() {
                self.snip_restore_at = None; // the overlay window is up: the snip did come up
            }
            // the snip button hid the window but no snip came up (the screen grab failed): don't leave
            // Ferrocap invisible, as if it had closed
            if self.snip_restore && self.parked.is_none() && self.snip_restore_at.is_some_and(|t| t.elapsed() > Duration::from_secs(2)) {
                self.snip_restore = false;
                self.snip_restore_at = None;
                self.core.request_show();
            }
            if self.snip_restore_at.is_some() {
                ctx.request_repaint_after(Duration::from_millis(200));
            }
            if self.menu.is_some() {
                ctx.request_repaint();
            }
            if self.core.show_request.swap(false, Ordering::SeqCst) {
                self.hide_frames = 0;
                self.hiding_at = None;
                self.move_back = None;
                let minimized = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
                let r = ctx.input(|i| i.viewport().outer_rect);
                let cur_sz = r.map(|r| r.size()).unwrap_or(vec2(1360.0, 860.0));
                if let Some(pr) = self.parked.take() {
                    self.park_tool = 0;
                    let target = Self::safe_window_pos(ctx, Some(pr.min), pr.size());
                    self.start_reveal(ctx, target);
                } else if !self.win_visible || minimized || sys::main_window_offscreen() {
                    if self.reveal.is_none() {
                        let target = Self::safe_window_pos(ctx, r.map(|r| r.min), cur_sz);
                        self.start_reveal(ctx, target);
                    } else {
                        ctx.request_repaint();
                    }
                } else {
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                    sys::ensure_main_window_foreground();
                }
                self.core.library_dirty.store(true, Ordering::SeqCst);
            }
            if self.core.quit_request.load(Ordering::SeqCst) && !self.quitting {
                self.quitting = true;
                // a recording in progress is saved before Ferrocap closes
                if let Some(r) = self.core.engine.stop_recording() {
                    let _ = crate::engine::finish_recording(r);
                }
                if let Some(e) = self.editor.as_mut() {
                    e.stop();
                }
                self.core.engine.shutdown();
                // Release single-instance lock now so an incoming auto-update or immediate relaunch
                // can claim it without colliding with this exiting process.
                sys::release_single_instance();
                // never linger as an invisible process if closing hangs (a driver, a stuck thread)
                std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_secs(10));
                    sys::terminate_self();
                });
                // hide first: destroying a visible window made Windows flash it white
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            }
            if self.quitting {
                self.quit_frames += 1;
                if self.quit_frames >= 3 {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                ctx.request_repaint();
            }
            if self.reveal.is_some() {
                self.hiding_at = None;
            }
            if let Some(t0) = self.hiding_at {
                if t0.elapsed() >= Duration::from_millis(130) {
                    self.hiding_at = None;
                    ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                } else {
                    ctx.request_repaint();
                }
            }
            if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                if self.hiding_at.is_none() {
                    self.hiding_at = Some(Instant::now());
                    ctx.request_repaint();
                }
                if let Some(e) = self.editor.as_mut() {
                    e.stop();
                }
                if self.rebinding.take().is_some() {
                    crate::hotkeys::suspend(false);
                }
            }
        }

        fn ui_inner(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
            let ctx = ui.ctx().clone();
            if self.hide_frames > 0 {
                self.hide_frames -= 1;
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                ctx.request_repaint();
            }
            let s = self.core.settings();
            if let Some(g) = self.core.goto.lock().unwrap().take() {
                self.go(match g {
                    1 => Page::Library,
                    3 => Page::Settings,
                    _ => Page::Live,
                });
            }
            if self.menu.is_some() && self.win_visible {
                self.tray_menu(&ctx);
            }
            if self.win_visible {
                self.snip.poll(&ctx);
                self.snip.ui(&ctx);
                crate::pump_closing_viewports(&ctx);
            }
            if self.parked.is_some() {
                // the main window is only parked off-screen to host the snip / menu windows: nobody can
                // see it, so don't spend the GPU drawing the whole app behind the snip overlay
                ctx.request_repaint();
                return;
            }
            // hidden in the tray: draw nothing (egui still thought the window was visible here and redrew
            // the whole Overview ~9 times a second while you were in a game)
            if !self.win_visible || !ui.input(|i| i.viewport().visible()).unwrap_or(true) || ui.input(|i| i.viewport().minimized).unwrap_or(false) {
                self.free_unused_thumbs(&ctx, Duration::ZERO);
                return; // hidden: only the tray menu needed this pass
            }
            if self.styled_window < 3 {
                sys::style_own_window();
                self.styled_window += 1;
            }
            if s.theme != self.theme || s.custom_theme != self.custom_theme {
                let theme_changed = s.theme != self.theme;
                let accent_changed = s.custom_theme.accent != self.custom_theme.accent;
                self.theme = s.theme;
                self.custom_theme = s.custom_theme;
                set_custom(s.custom_theme);
                set_theme(s.theme);
                apply_visuals(&ctx);
                if theme_changed || (s.theme == ThemeId::Custom && accent_changed) {
                    // Refresh sidebar logo & schedule window/tray icon refresh (debounced while dragging the color wheel)
                    let (raw, lw, lh) = crate::theme::logo_rgba(128, false);
                    self.logo = ctx.load_texture("logo", egui::ColorImage::from_rgba_unmultiplied([lw as usize, lh as usize], &raw), egui::TextureOptions::LINEAR);
                    self.icon_refresh_at = Some(Instant::now() + Duration::from_millis(if theme_changed { 0 } else { 220 }));
                }
            }
            if let Some(at) = self.icon_refresh_at {
                if Instant::now() >= at {
                    self.icon_refresh_at = None;
                    let (rgba, width, height) = crate::tray::rounded_rgba(64);
                    ctx.send_viewport_cmd(ViewportCommand::Icon(Some(std::sync::Arc::new(egui::IconData { rgba, width, height }))));
                    crate::tray::update_icon();
                } else {
                    ctx.request_repaint_after(Duration::from_millis(60));
                }
            }
            if self.core.library_dirty.swap(false, Ordering::SeqCst) {
                crate::prof::time("rescan", || self.library.rescan_async(&s.clips_dir, &s.shots_dir));
            }
            self.library.poll_rescan();
            if let Some(p) = self.core.open_in_editor.lock().unwrap().take() {
                self.open_editor(&p);
            }
            let stats = crate::prof::time("stats", || self.core.engine.stats());
            crate::prof::time("sample", || self.sample(&stats));

            let p = pal();
            let full = ui.max_rect();
            // Always paint the solid opaque canvas FIRST so transitions never expose the raw surface.
            let root_pt = ui.painter().clone();
            root_pt.rect_filled(full, CornerRadius::ZERO, p.bg);
            theme_ambient(&root_pt, full, ui.input(|i| i.time) as f32);

            let side_w = 88.0;
            let side = Rect::from_min_max(full.min, pos2(full.left() + side_w, full.bottom()));
            let main = Rect::from_min_max(pos2(side.right(), full.top()), full.max);

            // smooth open / close-to-tray transition opacity applied only to foreground content
            let fade_opacity = if let Some(t0) = self.hiding_at {
                let k = (1.0 - t0.elapsed().as_secs_f32() / 0.13).clamp(0.0, 1.0);
                ctx.request_repaint();
                k * k
            } else if let Some(t0) = self.reveal_fade {
                let k = (t0.elapsed().as_secs_f32() / 0.16).min(1.0);
                if k >= 1.0 {
                    self.reveal_fade = None;
                    1.0
                } else {
                    ctx.request_repaint();
                    1.0 - (1.0 - k).powi(3)
                }
            } else {
                1.0
            };

            // keep social session / avatar fresh so the top bar always reflects the signed-in account
            self.social.tick(&ctx);
            // --page=profile (troubleshooting): your own profile, once signed in
            if self.page == Page::Social && self.social.view != crate::social::View::Profile && self.social.signed_in().is_some() && std::env::args().any(|a| a == "--page=profile") {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| self.social.open_profile(None));
            }

            ui.scope_builder(UiBuilder::new().max_rect(full), |ui| {
                if fade_opacity < 1.0 {
                    ui.set_opacity(fade_opacity);
                }
                let pt = ui.painter().clone();
                pt.rect_filled(side, CornerRadius::ZERO, p.bg2);
                pt.line_segment([side.right_top(), side.right_bottom()], Stroke::new(1.0, p.line));
                crate::prof::time("sidebar", || ui.scope_builder(UiBuilder::new().max_rect(side), |ui| self.sidebar(ui)));
                ui.scope_builder(UiBuilder::new().max_rect(main), |ui| {
                    let top = Rect::from_min_size(main.min + vec2(28.0, 0.0), vec2(main.width() - 44.0, 68.0));
                    crate::prof::time("topbar", || self.topbar(ui, top, &stats));
                    let fade = (self.page_changed.elapsed().as_secs_f32() / 0.18).min(1.0);
                    let ease = 1.0 - (1.0 - fade).powi(3);
                    let content = Rect::from_min_max(pos2(main.left() + 28.0, top.bottom() + 6.0), main.max - vec2(28.0, 22.0))
                        .translate(vec2(0.0, (1.0 - ease) * 8.0));
                    ui.scope_builder(UiBuilder::new().max_rect(content), |ui| {
                        if fade < 1.0 {
                            ui.set_opacity(ease);
                            ui.ctx().request_repaint();
                        }
                        match self.page {
                            Page::Live => crate::prof::time("page_live", || self.page_live(ui, content, &stats, &s)),
                            Page::Library => crate::prof::time("page_library", || self.page_library(ui, content, &s)),
                            Page::Social => self.social.ui(ui, content),
                            Page::Editor => self.page_editor(ui, content),
                            Page::Settings => self.page_settings(ui, content, &stats),
                        }
                    });
                });
            });
            root_pt.rect_stroke(full, CornerRadius::ZERO, Stroke::new(1.0, p.line), StrokeKind::Inside);

            // switching category (or leaving the library) closes the video preview
            if self.lib_cat != self.viewer_cat || self.lib_tab != self.viewer_tab {
                self.viewer_cat = self.lib_cat.clone();
                self.viewer_tab = self.lib_tab;
                if self.viewer.is_some() {
                    self.close_viewer();
                }
            }
            if let Some(p) = self.view_req.take() {
                self.open_viewer(&p);
            }
            if let Some(c) = self.social.open.take() {
                self.open_remote(c);
            }
            if self.social.post.is_some() {
                self.social.tick(&ctx);
                if self.social.post_dialog_ui(&ctx) {
                    self.go(Page::Social);
                    self.social.view = crate::social::View::Account;
                }
            }
            if self.viewer.is_some() {
                let area = Rect::from_min_max(pos2(main.left(), main.top()), main.max);
                ui.scope_builder(UiBuilder::new().max_rect(area), |ui| self.viewer_ui(ui, area));
            }
            self.free_unused_thumbs(&ctx, Duration::from_secs(20));
            crate::prof::time("toasts", || self.toasts(&ctx));
            if let Some((_, n)) = self.reveal.as_mut() {
                *n += 1;
            }
            let focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
            let in_game_bg = !focused && procs::game_name().is_some();
            let native_ms = (1000 / sys::primary_hz().max(60)).clamp(6, 16) as u64;
            // Live only has slow, self-timed motion (the bitrate curve asks for 60 fps itself); Editor
            // playback and scrubbing ask for their own frames. Neither needs the monitor's full rate when idle.
            let every = if in_game_bg {
                // game is running while Ferrocap sits unfocused (e.g. on a second monitor):
                // throttle UI redraws to ~5 fps so Ferrocap uses virtually zero GPU/CPU
                200
            } else {
                match self.page {
                    // the tape creeps along by a few dozen pixels a second: 30 fps is as smooth as it gets
                    Page::Live if focused => 33,
                    Page::Live => 66,
                    Page::Editor if focused => 33,
                    Page::Editor => 50,
                    _ if self.rebinding.is_some() => native_ms,
                    _ if focused => 60,
                    _ => 120,
                }
            };
            if crate::snip::has_pending() || self.snip.active() {
                // a snip is open: draw the next frame right away (a repaint asked for in `logic` is cleared
                // when the frame starts, so this "in 33 ms" alone held the snip at 30 fps whenever
                // Ferrocap's own window was open behind it)
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(Duration::from_millis(every));
            }
        }
    }

    impl FerrocapApp {
        fn sample(&mut self, stats: &Stats) {
            // audio levels: fast attack, smooth release
            let lv: Vec<f32> = stats.info.levels.iter().map(|l| f32::from_bits(l.level.load(Ordering::Relaxed))).collect();
            if self.levels.len() != lv.len() {
                self.levels = lv.clone();
            }
            let now = Instant::now();
            let dt = now.duration_since(self.last_frame).as_secs_f32().clamp(0.0, 0.25);
            self.last_frame = now;
            // fast attack, smooth release (~0.9 per 1/30 s, whatever the frame rate)
            let keep = 0.9f32.powf(dt * 30.0);
            for (a, b) in self.levels.iter_mut().zip(lv) {
                *a = if b > *a { b } else { *a * keep + b * (1.0 - keep) };
            }
            let dt = now.duration_since(self.cpu.at).as_secs_f64();
            if dt >= 1.0 || self.cpu.pid != stats.ffmpeg_pid {
                let ff = stats.ffmpeg_pid.and_then(|p| sys::process_cpu_time(Some(p))).unwrap_or(0);
                let own = sys::process_cpu_time(None).unwrap_or(0);
                if self.cpu.pid == stats.ffmpeg_pid && dt > 0.0 {
                    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
                    let used = ff.saturating_sub(self.cpu.ff) + own.saturating_sub(self.cpu.own);
                    self.cpu.pct = (used as f64 / (dt * 1e7) / cores * 100.0) as f32;
                }
                self.cpu = CpuMeter { at: now, pid: stats.ffmpeg_pid, ff, own, pct: self.cpu.pct };
            }
            if now.duration_since(self.hist.at) >= Duration::from_millis(1000) {
                self.hist.at = now;
                let s = self.core.settings();
                Hist::push(&mut self.hist.held, stats.held_secs / s.buffer_secs.max(1) as f32);
                Hist::push(&mut self.hist.mem, stats.bytes as f32);
                Hist::push(&mut self.hist.cpu, self.cpu.pct);
                let last_rate = stats.chunks.iter().rev().nth(1).map(|c| c.1 as f32 * 8.0 / 1000.0).unwrap_or(0.0);
                Hist::push(&mut self.hist.rate, last_rate);
            }
        }

        // ------------------------------------------------------------------ chrome

        fn topbar(&mut self, ui: &mut Ui, r: Rect, stats: &Stats) {
            let p = pal();
            let pt = ui.painter().clone();
            let cy = r.center().y;
            let maximized = ui.input(|i| i.viewport().maximized).unwrap_or(false);
            // drag anywhere empty on the bar, double-click to maximize
            let drag = ui.interact(r, ui.scope_id().with("drag"), Sense::click_and_drag());
            if drag.drag_started() {
                ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
            }
            if drag.double_clicked() {
                ui.ctx().send_viewport_cmd(ViewportCommand::Maximized(!maximized));
            }

            // where you are
            let (title, detail) = match self.page {
                Page::Live => ("Overview", String::new()),
                Page::Library => ("Library", String::new()),
                Page::Editor => ("Editor", self.editor.as_ref().and_then(|e| e.path.file_stem()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default()),
                Page::Settings => ("Settings", String::new()),
                Page::Social => ("Social", String::new()),
            };
            let g = pt.layout_no_wrap(title.to_string(), display(23.0), p.text);
            let title_end = r.left() + g.size().x;
            pt.galley(pos2(r.left(), cy - g.size().y / 2.0), g, p.text);
            let mut left_end = title_end + 14.0;
            if !detail.is_empty() {
                let txt = truncate(ui, &detail, &body(13.0), 230.0);
                let g = pt.layout_no_wrap(txt, body(13.0), p.muted);
                let w = g.size().x;
                pt.galley(pos2(left_end, cy - g.size().y / 2.0 + 2.0), g, p.muted);
                left_end += w + 14.0;
            }
            // capture status, on every page but the one that is all about it
            if self.page != Page::Live {
                let (txt, col) = match &stats.state {
                    State::Recording => (format!("{} buffered", fmt_mmss(stats.held_secs.min(self.core.settings().buffer_secs as f32))), p.good),
                    other => state_label(other, &p),
                };
                let g = pt.layout_no_wrap(txt, body(12.5), p.muted);
                let sr = Rect::from_min_size(pos2(left_end, cy - 14.0), vec2(g.size().x + 32.0, 28.0));
                let resp = ui.interact(sr, ui.scope_id().with("top-status"), Sense::click());
                if resp.hovered() {
                    pt.rect_filled(sr, CornerRadius::same(8), p.panel2);
                }
                pt.circle_filled(pos2(sr.left() + 12.0, cy), 3.5, col);
                pt.galley(pos2(sr.left() + 22.0, cy - g.size().y / 2.0), g, p.muted);
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Open Overview").clicked() {
                    self.go(Page::Live);
                }
                left_end = sr.right() + 8.0;
            }

            // right side, right to left: window buttons, account pill, Save clip, record, snip, search
            let mut x = r.right();
            for (k, kind) in [(0, "close"), (1, "max"), (2, "min")] {
                let rr = Rect::from_min_size(pos2(x - 32.0, cy - 16.0), vec2(32.0, 32.0));
                x = rr.left() - 2.0;
                let resp = ui.interact(rr, ui.scope_id().with(("wb", k)), Sense::click());
                let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.12);
                let target = if k == 0 { Color32::from_rgb(0xd9, 0x34, 0x2b) } else { p.panel3 };
                if h > 0.0 {
                    pt.rect_filled(rr, CornerRadius::same(8), alpha(target, h));
                }
                let c = rr.center();
                let hover_fg = if k == 0 { Color32::WHITE } else { p.text };
                let st = Stroke::new(1.2, mix(p.muted, hover_fg, h));
                match kind {
                    "close" => {
                        pt.line_segment([c + vec2(-4.5, -4.5), c + vec2(4.5, 4.5)], st);
                        pt.line_segment([c + vec2(-4.5, 4.5), c + vec2(4.5, -4.5)], st);
                    }
                    "max" => {
                        if maximized {
                            pt.rect_stroke(Rect::from_center_size(c + vec2(-1.5, 1.5), vec2(8.0, 8.0)), CornerRadius::same(2), st, StrokeKind::Middle);
                            pt.line_segment([c + vec2(-0.5, -4.5), c + vec2(4.5, -4.5)], st);
                            pt.line_segment([c + vec2(4.5, -4.5), c + vec2(4.5, 0.5)], st);
                        } else {
                            pt.rect_stroke(Rect::from_center_size(c, vec2(9.0, 9.0)), CornerRadius::same(2), st, StrokeKind::Middle);
                        }
                    }
                    _ => {
                        pt.line_segment([c + vec2(-5.0, 0.0), c + vec2(5.0, 0.0)], st);
                    }
                }
                if resp.clicked() {
                    ui.ctx().send_viewport_cmd(match kind {
                        "close" => ViewportCommand::Close,
                        "max" => ViewportCommand::Maximized(!maximized),
                        _ => ViewportCommand::Minimized(true),
                    });
                }
            }
            x -= 12.0;

            // account pill: signed-in avatar + name, or clean Sign in button
            {
                let playing = procs::game_name().is_some();
                if let Some(me) = self.social.signed_in().cloned() {
                    let dn = truncate(ui, &me.display_name, &semibold(13.0), 110.0);
                    let gn = pt.layout_no_wrap(dn, semibold(13.0), p.text);
                    let aw = (36.0 + gn.size().x + 14.0).clamp(84.0, 170.0);
                    let ar = Rect::from_min_size(pos2(x - aw, cy - 18.0), vec2(aw, 36.0));
                    let resp = ui.interact(ar, ui.scope_id().with("top-account"), Sense::click());
                    let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.14);
                    pt.rect_filled(ar, CornerRadius::same(10), mix(p.panel2, p.panel3, h));
                                        let ac = pos2(ar.left() + 18.0, cy);
                    self.social.draw_avatar(&pt, ac, 12.0, &me.display_name, &me.avatar_color, me.avatar_url.as_deref());
                    if playing {
                        pt.circle_filled(ac + vec2(8.5, 8.5), 4.2, p.panel);
                        pt.circle_filled(ac + vec2(8.5, 8.5), 2.8, p.good);
                    }
                    pt.galley(pos2(ar.left() + 36.0, cy - gn.size().y / 2.0), gn, p.text);
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(format!("View @{}'s profile", me.username)).clicked() {
                        self.go(Page::Social);
                        self.social.open_profile(None);
                    }
                    x = ar.left() - 12.0;
                } else {
                    let gn = pt.layout_no_wrap("Sign in".to_string(), semibold(13.0), p.text);
                    let aw = gn.size().x + 42.0;
                    let ar = Rect::from_min_size(pos2(x - aw, cy - 18.0), vec2(aw, 36.0));
                    let resp = ui.interact(ar, ui.scope_id().with("top-signin"), Sense::click());
                    let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.14);
                    pt.rect_filled(ar, CornerRadius::same(10), mix(p.panel2, p.panel3, h));
                                        draw_icon(&pt, Icon::User, pos2(ar.left() + 18.0, cy), mix(p.muted, p.text, h), 0.65);
                    pt.galley(pos2(ar.left() + 30.0, cy - gn.size().y / 2.0), gn, p.text);
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Sign in to Ferrocap Social").clicked() {
                        self.go(Page::Social);
                        self.social.view = crate::social::View::Account;
                    }
                    x = ar.left() - 12.0;
                }
                // subtle separator between account and capture controls
                pt.line_segment([pos2(x + 2.0, cy - 11.0), pos2(x + 2.0, cy + 11.0)], Stroke::new(1.0, p.line));
                x -= 10.0;
            }

            let s = self.core.settings();
            // primary: Save clip (Overview has its own, bigger one)
            if self.page != Page::Live {
                let key = s.clip_key.label();
                let g = pt.layout_no_wrap("Save clip".to_string(), semibold(13.5), on(p.accent));
                let gk = pt.layout_no_wrap(key.clone(), semibold(11.5), on(p.accent));
                let bw = g.size().x + gk.size().x + 54.0;
                let br = Rect::from_min_size(pos2(x - bw, cy - 18.0), vec2(bw, 36.0));
                let resp = ui.interact(br, ui.scope_id().with("savebtn"), Sense::click());
                let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.12);
                let fill = mix(p.accent, p.hot, h * 0.35);
                let fg = on(fill);
                pt.rect_filled(br, CornerRadius::same(10), fill);
                let c = pos2(br.left() + 19.0, cy);
                let ink = Stroke::new(1.8, fg);
                pt.line_segment([c + vec2(-4.0, 0.5), c + vec2(-1.2, 3.3)], ink);
                pt.line_segment([c + vec2(-1.2, 3.3), c + vec2(4.4, -3.3)], ink);
                pt.galley(pos2(br.left() + 31.0, cy - g.size().y / 2.0), g.clone(), fg);
                pt.galley(pos2(br.left() + 39.0 + g.size().x, cy - gk.size().y / 2.0), gk, alpha(fg, 0.65));
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(format!("Save the last {} s ({})", s.buffer_secs, s.clip_key.label())).clicked() {
                    self.core.save_clip();
                }
                x = br.left() - 8.0;
            }
            // record: compact round button (expands smoothly to a live timer pill while recording)
            {
                let rec = self.core.engine.recording_secs();
                let (bw, label) = match rec {
                    Some(t) => (90.0, format!("{}:{:02}", t as u32 / 60, t as u32 % 60)),
                    None => (36.0, String::new()),
                };
                let br = Rect::from_min_size(pos2(x - bw, cy - 18.0), vec2(bw, 36.0));
                let resp = ui.interact(br, ui.scope_id().with("recbtn"), Sense::click());
                let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.12);
                let red = Color32::from_rgb(0xe5, 0x48, 0x3d);
                if rec.is_some() {
                    let t = ui.input(|i| i.time) as f32;
                    pt.rect_filled(br, CornerRadius::same(10), mix(alpha(red, 0.18), alpha(red, 0.30), h));
                    pt.rect_stroke(br, CornerRadius::same(10), Stroke::new(1.0, alpha(red, 0.6)), StrokeKind::Inside);
                    pt.rect_filled(Rect::from_center_size(pos2(br.left() + 18.0, cy), vec2(10.0, 10.0)), CornerRadius::same(2), red);
                    pt.circle_filled(pos2(br.left() + 33.0, cy), 3.0, alpha(red, 0.5 + 0.5 * (t * 3.0).sin().abs()));
                    pt.text(pos2(br.left() + 43.0, cy), Align2::LEFT_CENTER, label, semibold(13.0), p.text);
                    ui.ctx().request_repaint_after(Duration::from_millis(250));
                } else {
                    pt.rect_filled(br, CornerRadius::same(10), mix(p.panel2, p.panel3, h));
                    pt.circle_filled(br.center(), 6.0, mix(alpha(red, 0.85), red, h));
                }
                let tip = if rec.is_some() { format!("Stop and save the recording ({})", s.record_key.label()) } else { format!("Record the screen until you stop ({})", s.record_key.label()) };
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tip).clicked() {
                    self.core.toggle_recording();
                }
                x = br.left() - 8.0;
            }
            // snip: compact round icon button
            {
                let br = Rect::from_center_size(pos2(x - 18.0, cy), vec2(36.0, 36.0));
                let resp = ui.interact(br, ui.scope_id().with("snipbtn"), Sense::click());
                let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.12);
                pt.rect_filled(br, CornerRadius::same(10), mix(p.panel2, p.panel3, h));
                draw_icon(&pt, Icon::Crop, br.center(), mix(p.muted, p.text, h), 0.72);
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Snip part of the screen (Win+Shift+S)").clicked() {
                    sys::hide_own_window("Ferrocap");
                    ui.ctx().send_viewport_cmd(ViewportCommand::Visible(false));
                    self.snip_restore = true;
                    self.snip_restore_at = Some(Instant::now());
                    crate::snip::trigger(250, true);
                }
                x = br.left() - 10.0;
            }
            // search with a Ctrl K hint (smoothly widens on focus)
            {
                let sid = ui.scope_id().with("search-box");
                let focused = ui.ctx().memory(|m| m.has_focus(sid));
                if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::K)) {
                    ui.ctx().memory_mut(|m| m.request_focus(sid));
                }
                let focus = ui.ctx().animate_bool_with_time(ui.scope_id().with("sfocus"), focused || !self.search.is_empty(), 0.16);
                let max_sw = (x - left_end - 12.0).max(120.0);
                let sw = egui::lerp(210.0..=270.0, focus).min(max_sw);
                let sr = Rect::from_min_size(pos2(x - sw, cy - 18.0), vec2(sw, 36.0));
                pt.rect_filled(sr, CornerRadius::same(10), p.panel2);
                if focused {
                    pt.rect_stroke(sr, CornerRadius::same(10), Stroke::new(1.0, p.hot), StrokeKind::Inside);
                }
                draw_icon(&pt, Icon::Search, pos2(sr.left() + 18.0, cy), mix(p.muted, p.text, focus), 0.72);
                let kr = Rect::from_min_size(pos2(sr.right() - 48.0, cy - 10.0), vec2(38.0, 20.0));
                if self.search.is_empty() {
                    pt.rect_filled(kr, CornerRadius::same(6), p.panel3);
                    pt.text(kr.center(), Align2::CENTER_CENTER, "Ctrl K", body(10.5), p.muted);
                }
                let te = Rect::from_min_max(pos2(sr.left() + 34.0, cy - 10.0), pos2(kr.left() - 4.0, cy + 10.0));
                let before = self.search.clone();
                ui.scope_builder(UiBuilder::new().max_rect(te), |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.search)
                            .id(sid)
                            .frame(egui::Frame::NONE)
                            .hint_text(egui::RichText::new("Search clips").color(p.dim))
                            .font(body(13.5))
                            .desired_width(te.width())
                            .align(Align2::LEFT_CENTER),
                    );
                });
                if self.search != before && !self.search.is_empty() && self.page != Page::Library {
                    self.go(Page::Library);
                }
            }
        }

        /// Navigation rail: icon over label, everything one click away.
        fn sidebar(&mut self, ui: &mut Ui) {
            let p = pal();
            let full = ui.max_rect();
            let pt = ui.painter().clone();
            let s = self.core.settings();
            let brand = Rect::from_min_size(full.min, vec2(full.width(), 68.0));
            if ui.interact(brand, ui.scope_id().with("brand"), Sense::click_and_drag()).drag_started() {
                ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
            }
            pt.image(self.logo.id(), Rect::from_center_size(brand.center(), vec2(30.0, 30.0)), Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);

            let items = [
                (Page::Live, "Overview", Icon::Live),
                (Page::Library, "Library", Icon::Library),
                (Page::Social, "Social", Icon::User),
                (Page::Editor, "Editor", Icon::Editor),
                (Page::Settings, "Settings", Icon::Settings),
            ];
            let (x0, w, row_h, gap) = (full.left() + 8.0, full.width() - 16.0, 58.0, 4.0);
            let top = brand.bottom() + 8.0;
            let active_i = items.iter().position(|c| c.0 == self.page).unwrap_or(0) as f32;
            let anim = ui.ctx().animate_value_with_time(ui.scope_id().with("navsel"), active_i, 0.16);
            let sel = Rect::from_min_size(pos2(x0, top + anim * (row_h + gap)), vec2(w, row_h));
            pt.rect_filled(sel, CornerRadius::same(10), p.panel3);
            for (i, (page, label, icon)) in items.into_iter().enumerate() {
                let r = Rect::from_min_size(pos2(x0, top + i as f32 * (row_h + gap)), vec2(w, row_h));
                let resp = ui.interact(r, ui.scope_id().with(label), Sense::click());
                let active = self.page == page;
                if resp.clicked() {
                    if page == Page::Library {
                        self.lib_cat = None;
                    }
                    match self.library.clips.first().cloned() {
                        Some(c) if page == Page::Editor && self.editor.is_none() => self.open_editor(&c.path),
                        _ => self.go(page),
                    }
                }
                let hv = ui.ctx().animate_bool_with_time(resp.id, resp.hovered() && !active, 0.12);
                if hv > 0.0 {
                    pt.rect_filled(r, CornerRadius::same(10), alpha(p.panel3, 0.55 * hv));
                }
                let fg = if active { p.text } else { mix(p.muted, p.text, hv) };
                draw_icon(&pt, icon, pos2(r.center().x, r.top() + 22.0), if active { p.hot } else { fg }, 0.95);
                pt.text(pos2(r.center().x, r.bottom() - 13.0), Align2::CENTER_CENTER, label, if active { semibold(11.5) } else { body(11.5) }, fg);
                resp.on_hover_cursor(egui::CursorIcon::PointingHand);
            }

            // bottom: quit, clips folder, and the update when there is one
            let mut y = full.bottom() - 14.0;
            let mut small = |ui: &mut Ui, id: &str, icon: Icon, tip: &str, col: Color32, hover: Color32| -> bool {
                let r = Rect::from_center_size(pos2(full.center().x, y - 20.0), vec2(40.0, 40.0));
                y -= 44.0;
                let resp = ui.interact(r, ui.scope_id().with(id), Sense::click());
                if resp.hovered() {
                    pt.rect_filled(r, CornerRadius::same(10), alpha(p.panel3, 0.7));
                }
                draw_icon(&pt, icon, r.center(), if resp.hovered() { hover } else { col }, 0.75);
                resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tip).clicked()
            };
            if small(ui, "quit", Icon::Power, "Quit Ferrocap", p.dim, p.warn) {
                self.core.request_quit();
            }
            if small(ui, "folder", Icon::Folder, "Open the clips folder", p.muted, p.text) {
                let _ = std::fs::create_dir_all(&s.clips_dir);
                sys::open_path(&s.clips_dir);
            }
            use crate::update::Status;
            if matches!(crate::update::status_for_card(), Status::Available { .. } | Status::Error(_) | Status::Downloading(_)) {
                let tip = match crate::update::status() {
                    Status::Downloading(b) => format!("Downloading the update: {:.1} MB", b as f64 / 1e6),
                    Status::Error(e) => e,
                    Status::Available { version, .. } => format!("Version {version} is ready. Click to install it."),
                    _ => "Update Ferrocap".into(),
                };
                let r = Rect::from_min_size(pos2(x0, y - 54.0), vec2(w, 50.0));
                let resp = ui.interact(r, ui.scope_id().with("update-card"), Sense::click());
                pt.rect_filled(r, CornerRadius::same(10), if resp.hovered() { mix(p.accent, p.hot, 0.35) } else { p.accent });
                draw_icon(&pt, Icon::Save, pos2(r.center().x, r.top() + 18.0), on(p.accent), 0.75);
                pt.text(pos2(r.center().x, r.bottom() - 12.0), Align2::CENTER_CENTER, "Update", semibold(11.5), on(p.accent));
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tip).clicked() {
                    crate::update::install();
                }
                ui.ctx().request_repaint_after(Duration::from_millis(250));
            }
        }

        /// A clip's picture. Remembers when it was last drawn, see `free_unused_thumbs`.
        fn paint_thumb(&mut self, ui: &mut Ui, file: &std::path::Path, r: Rect, radius: u8) {
            let uri = format!("file:///{}", file.display().to_string().replace('\\', "/"));
            // fill the box: crop what doesn't fit instead of stretching
            let img = egui::Image::new(uri.clone()).corner_radius(CornerRadius::same(radius));
            let size = img.load_for_size(ui.ctx(), r.size()).ok().and_then(|t| t.size());
            let uv = match size {
                Some(sz) if sz.x > 0.0 && sz.y > 0.0 => {
                    let k = (r.width() / sz.x).max(r.height() / sz.y);
                    Rect::from_center_size(pos2(0.5, 0.5), vec2(r.width() / (sz.x * k), r.height() / (sz.y * k)))
                }
                _ => Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
            };
            img.uv(uv).paint_at(ui, r);
            self.thumbs.insert(uri, Instant::now());
        }

        /// Every thumbnail ever scrolled past used to stay in memory (about half a MB each) for as long as
        /// Ferrocap ran. Drop the ones not drawn for `unused`; they load again from disk when needed.
        fn free_unused_thumbs(&mut self, ctx: &egui::Context, unused: Duration) {
            if self.thumbs.is_empty() || (!unused.is_zero() && self.thumbs_checked.elapsed() < Duration::from_secs(2)) {
                return;
            }
            self.thumbs_checked = Instant::now();
            self.thumbs.retain(|uri, seen| {
                let keep = seen.elapsed() < unused;
                if !keep {
                    ctx.forget_image(uri);
                }
                keep
            });
        }


        // ------------------------------------------------------------------ live

        /// Overview: your latest clip large, with the replay buffer and its controls beside it, and the
        /// clips before it in an even grid.
        fn page_live(&mut self, ui: &mut Ui, main: Rect, stats: &Stats, s: &Settings) {
            let p = pal();
            let pt = ui.painter().clone();
            let latest = self.library.clips.first().cloned();
            let gap = 16.0;
            // one row of earlier clips (two when the window is tall); the hero takes the height that's left
            let mut cols = (((main.width() + gap) / (250.0 + gap)).floor() as usize).clamp(3, 6);
            let size = |c: usize| {
                let cw = (main.width() - gap * (c as f32 - 1.0)) / c as f32;
                (cw, cw * 9.0 / 16.0 + CARD_TEXT)
            };
            const BELOW: f32 = 92.0; // the info line and the heading
            while main.height() - BELOW - size(cols).1 < 320.0 && cols < 8 {
                cols += 1;
            }
            let (cw, ch) = size(cols);
            let rest = main.height() - BELOW;
            let rows = if rest - 2.0 * ch - gap >= 400.0 { 2 } else { 1 };
            let grid_h = rows as f32 * (ch + gap) - gap;
            let hero_h = if self.library.clips.len() < 2 { main.height() * 0.6 } else { rest - grid_h + 8.0 };
            let hero = Rect::from_min_size(main.min, vec2(main.width(), hero_h.clamp(320.0, 620.0)));
            pt.rect_filled(hero, CornerRadius::same(14), p.panel);
            let left_w = 400.0;
            let pic = Rect::from_min_max(pos2((hero.left() + left_w - 16.0).max(hero.right() - hero.height() * 16.0 / 9.0 * 1.15), hero.top()), hero.max);
            match &latest {
                Some(item) => self.media_card_ex(ui, pic, item, Some(p.panel)),
                None => {
                    draw_icon(&pt, Icon::Clip, pic.center() - vec2(0.0, 34.0), p.dim, 1.6);
                    pt.text(pic.center() + vec2(0.0, 8.0), Align2::CENTER_CENTER, "No clips yet", display(20.0), p.text);
                    pt.text(pic.center() + vec2(0.0, 34.0), Align2::CENTER_CENTER, format!("Press {} in a game to save your first one.", s.clip_key.label()), body(13.5), p.muted);
                }
            }

            // ---------------- the replay buffer
            let x = hero.left() + 28.0;
            let w = left_w - 56.0;
            // the block sits in the middle of the hero's height
            let mut y = hero.center().y - 135.0;
            let game = procs::state().lock().unwrap().game.clone();
            // FC_SHOTS_GAME (page renders for the website, which record a desktop standing still): name the
            // demo game, and show the memory a real game needs at these settings
            let demo = crate::shots_dir().and_then(|_| std::env::var("FC_SHOTS_GAME").ok());
            let setup = if let State::Setup { done, total, trouble } = &stats.state { Some(((*done, *total), trouble.as_deref())) } else { None };
            if let Some((size, trouble)) = setup {
                setup_block(&pt, x, y, w, size, trouble);
            } else {
                let (state, col) = state_label(&stats.state, &p);
                pt.circle_filled(pos2(x + 4.0, y + 8.0), 4.0, col);
                let what = match &game {
                    _ if demo.is_some() => format!("{state}: {}", demo.as_deref().unwrap_or_default()),
                    Some(g) => format!("{state}: {}", g.name),
                    None if matches!(stats.state, State::Recording) => "Capturing your screen".into(),
                    None => state,
                };
                pt.text(pos2(x + 17.0, y + 8.0), Align2::LEFT_CENTER, truncate(ui, &what, &body(14.0), w - 20.0), body(14.0), p.muted);
                y += 26.0;
                let held = stats.held_secs.min(s.buffer_secs as f32);
                let ink = if s.paused { p.dim } else { p.text };
                let num = pt.layout_no_wrap(fmt_mmss(held), display(68.0), ink);
                let nw = num.size().x;
                pt.galley(pos2(x - 3.0, y), num, ink);
                pt.text(pos2(x + nw + 10.0, y + 60.0), Align2::LEFT_BOTTOM, format!("of the last {}", secs_long(s.buffer_secs)), body(14.0), p.muted);
                y += 86.0;
                let bar = Rect::from_min_size(pos2(x, y), vec2(w, 6.0));
                pt.rect_filled(bar, CornerRadius::same(3), p.panel3);
                let f = (held / s.buffer_secs.max(1) as f32).clamp(0.0, 1.0);
                if f > 0.0 {
                    let fill = Rect::from_min_size(bar.min, vec2((bar.width() * f).max(6.0), bar.height()));
                    pt.rect_filled(fill, CornerRadius::same(3), if s.paused { p.dim } else { p.accent });
                }
                y += 26.0;
                // save, pause
                let save = Rect::from_min_size(pos2(x, y), vec2(w - 58.0, 48.0));
                let resp = ui.interact(save, ui.scope_id().with("hero-save"), Sense::click());
                let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.12);
                let fill = if resp.is_pointer_button_down_on() { mix(p.accent, Color32::BLACK, 0.18) } else { mix(p.accent, p.hot, h * 0.35) };
                pt.rect_filled(save, CornerRadius::same(10), fill);
                pt.text(save.left_center() + vec2(20.0, 0.0), Align2::LEFT_CENTER, "Save clip", semibold(16.0), on(fill));
                pt.text(save.right_center() - vec2(20.0, 0.0), Align2::RIGHT_CENTER, s.clip_key.label(), semibold(13.5), alpha(on(fill), 0.7));
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    self.core.save_clip();
                }
                let pr = Rect::from_min_size(pos2(save.right() + 10.0, y), vec2(48.0, 48.0));
                let resp = ui.interact(pr, ui.scope_id().with("hero-pause"), Sense::click());
                pt.rect_filled(pr, CornerRadius::same(10), if resp.hovered() { mix(p.panel3, p.text, 0.08) } else { p.panel3 });
                draw_icon(&pt, if s.paused { Icon::Play } else { Icon::Pause }, pr.center(), p.text, 0.8);
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(if s.paused { "Resume the replay buffer" } else { "Pause the replay buffer" }).clicked() {
                    self.core.toggle_pause();
                }
                y += 64.0;
                // the usual lengths; one set to something else in Settings takes the nearest one's place
                let mut steps = [15u32, 30, 60, 120, 300];
                if !steps.contains(&s.buffer_secs) {
                    let i = (0..steps.len()).min_by_key(|i| steps[*i].abs_diff(s.buffer_secs)).unwrap_or(0);
                    steps[i] = s.buffer_secs;
                }
                let labels = steps.map(secs_short);
                let opts: Vec<(u32, &str)> = steps.iter().zip(&labels).map(|(v, l)| (*v, l.as_str())).collect();
                let mut len = s.buffer_secs;
                ui.scope_builder(UiBuilder::new().max_rect(Rect::from_min_size(pos2(x, y), vec2(w, 36.0))), |ui| {
                    if segmented(ui, &mut len, &opts, (w - 6.0) / opts.len() as f32) {
                        let mut ns = s.clone();
                        ns.buffer_secs = len;
                        self.core.apply(ns);
                    }
                });
            }

            // ---------------- one quiet line: how it's captured, and what is being heard
            let line = Rect::from_min_size(pos2(main.left(), hero.bottom() + 8.0), vec2(main.width(), 24.0));
            let quality = if s.bitrate_mbps > 0 { format!("{} Mb/s", s.bitrate_mbps) } else { format!("{} quality", s.quality.name()) };
            let fps = if stats.info.fps > 0 { stats.info.fps } else { s.fps };
            let kept = if demo.is_some() { s.buffer_bytes(1920, 1080) } else { stats.bytes };
            if setup.is_none() {
                pt.text(
                    line.left_center() + vec2(2.0, 0.0),
                    Align2::LEFT_CENTER,
                    format!("{fps} fps, {quality}, {}. {} of video in memory, {:.1}% CPU.", encoder_label(&stats.info.encoder), sys::human_bytes(kept), self.cpu.pct),
                    body(12.5),
                    p.dim,
                );
            }
            let mut x = line.right();
            for (k, l) in stats.info.levels.iter().enumerate().rev() {
                let v = self.levels.get(k).copied().unwrap_or(0.0).max(0.0);
                let db = if v > 0.001 { 20.0 * v.log10() } else { -60.0 };
                let f = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
                let m = Rect::from_min_max(pos2(x - 40.0, line.center().y - 1.5), pos2(x, line.center().y + 1.5));
                pt.rect_filled(m, CornerRadius::same(1), p.panel3);
                if f > 0.0 {
                    pt.rect_filled(Rect::from_min_size(m.min, vec2(m.width() * f, m.height())), CornerRadius::same(1), p.good);
                }
                let g = pt.layout_no_wrap(l.name.clone(), body(12.5), p.dim);
                let gw = g.size().x;
                pt.galley(pos2(m.left() - 8.0 - gw, line.center().y - g.size().y / 2.0), g, p.dim);
                x = m.left() - gw - 28.0;
                if x < line.center().x + 60.0 {
                    break;
                }
            }

            // ---------------- the clips before it
            if self.library.clips.len() < 2 {
                return;
            }
            let hr = Rect::from_min_size(pos2(main.left(), line.bottom() + 12.0), vec2(main.width(), 36.0));
            pt.text(hr.left_center(), Align2::LEFT_CENTER, "Earlier clips", display(18.0), p.text);
            ui.scope_builder(UiBuilder::new().max_rect(hr).layout(Layout::right_to_left(Align::Center)), |ui| {
                if button(ui, &format!("See all {}", self.library.clips.len())).clicked() {
                    self.lib_cat = None;
                    self.lib_tab = Some(Kind::Clip);
                    self.go(Page::Library);
                }
            });
            let area = Rect::from_min_max(pos2(main.left(), hr.bottom() + 12.0), main.max);
            let clips: Vec<library::Item> = self.library.clips.iter().skip(1).take(cols * rows).cloned().collect();
            for (i, item) in clips.iter().enumerate() {
                let at = area.min + vec2((i % cols) as f32 * (cw + gap), (i / cols) as f32 * (ch + gap));
                self.media_card(ui, Rect::from_min_size(at, vec2(cw, ch)), item);
            }
        }





        /// The hero picture as a 128 x 72 brightness grid (cached per clip).
        fn hero_grid(&mut self, thumb: &std::path::Path) -> Option<(usize, usize, Vec<f32>)> {
            if self.hero_grid.as_ref().map(|g| g.0.as_path()) != Some(thumb) {
                let img = image::open(thumb).ok()?.to_rgba8();
                let (cols, rows) = (128u32, 72u32);
                // cover 16:9, centered
                let (sw, sh) = (img.width().max(1) as f32, img.height().max(1) as f32);
                let k = (cols as f32 / sw).max(rows as f32 / sh);
                let small = image::imageops::resize(&img, ((sw * k).ceil() as u32).max(cols), ((sh * k).ceil() as u32).max(rows), image::imageops::FilterType::Triangle);
                let (ox, oy) = ((small.width() - cols) / 2, (small.height() - rows) / 2);
                let mut v = Vec::with_capacity((cols * rows) as usize);
                for y in 0..rows {
                    for x in 0..cols {
                        let px = small.get_pixel(x + ox, y + oy);
                        let l = (0.2126 * px[0] as f32 + 0.7152 * px[1] as f32 + 0.0722 * px[2] as f32) / 255.0;
                        v.push(((l - 0.06) / 0.88).clamp(0.0, 1.0).powf(0.85));
                    }
                }
                self.hero_grid = Some((thumb.to_path_buf(), cols as usize, rows as usize, v));
            }
            self.hero_grid.as_ref().map(|g| (g.1, g.2, g.3.clone()))
        }

        /// A clip thumbnail redrawn as a halftone dot pattern in the accent color (cached).
        fn halftone(&mut self, ctx: &egui::Context, thumb: &std::path::Path, w: u32, h: u32, cell: f32) -> Option<egui::TextureId> {
            let p = pal();
            let (w, h) = (w.max(16), h.max(16));
            // round sizes so resizing the window doesn't regenerate on every pixel
            let (w, h) = (w.div_ceil(32) * 32, h.div_ceil(32) * 32);
            let key = format!("{}|{w}x{h}|{cell}|{:?}", thumb.display(), p.accent);
            if !self.halftones.contains_key(&key) {
                if self.halftones.len() > 160 {
                    self.halftones.clear();
                }
                let tex = image::open(thumb).ok().map(|img| {
                    let ci = if cell < 0.0 {
                        pixel_tint_image(&img.to_rgba8(), w, h, -cell, p.accent, mix(p.bg, p.accent, 0.12), mix(p.accent, Color32::WHITE, 0.6))
                    } else {
                        halftone_image(&img.to_rgba8(), w, h, cell, p.accent, mix(p.bg, p.accent, 0.10), mix(p.accent, Color32::WHITE, 0.55))
                    };
                    ctx.load_texture(format!("ht:{key}"), ci, egui::TextureOptions::LINEAR)
                });
                self.halftones.insert(key.clone(), tex);
            }
            self.halftones.get(&key).and_then(|t| t.as_ref().map(|t| t.id()))
        }

        /// Smooth curve through points sorted by x (Fritsch–Carlson monotone cubic): no wobble or
        /// overshoot between points, so the line never shows a bitrate that wasn't there.
        fn monotone_curve_impl(k: &[Pos2], per: usize) -> Vec<Pos2> {
            let n = k.len();
            if n < 3 {
                return k.to_vec();
            }
            let h: Vec<f32> = (0..n - 1).map(|i| (k[i + 1].x - k[i].x).max(1e-3)).collect();
            let d: Vec<f32> = (0..n - 1).map(|i| (k[i + 1].y - k[i].y) / h[i]).collect();
            let mut m = vec![0.0f32; n];
            m[0] = d[0];
            m[n - 1] = d[n - 2];
            for i in 1..n - 1 {
                m[i] = if d[i - 1] * d[i] <= 0.0 {
                    0.0
                } else {
                    let (w1, w2) = (2.0 * h[i] + h[i - 1], h[i] + 2.0 * h[i - 1]);
                    (w1 + w2) / (w1 / d[i - 1] + w2 / d[i])
                };
            }
            let mut out = Vec::with_capacity((n - 1) * per + 1);
            for i in 0..n - 1 {
                for j in 0..per {
                    let s = j as f32 / per as f32;
                    let (s2, s3) = (s * s, s * s * s);
                    let y = (2.0 * s3 - 3.0 * s2 + 1.0) * k[i].y
                        + (s3 - 2.0 * s2 + s) * h[i] * m[i]
                        + (-2.0 * s3 + 3.0 * s2) * k[i + 1].y
                        + (s3 - s2) * h[i] * m[i + 1];
                    out.push(pos2(k[i].x + s * h[i], y));
                }
            }
            out.push(k[n - 1]);
            out
        }

        fn stream_chart(&self, ui: &mut Ui, plot: Rect, outer: Rect, stats: &Stats, s: &Settings) {
            let monotone_curve = Self::monotone_curve_impl;
            let p = pal();
            let reveal = (self.page_changed.elapsed().as_secs_f32() / 0.7).min(1.0);
            let reveal = 1.0 - (1.0 - reveal).powi(3);
            let pt = ui.painter().with_clip_rect(Rect::from_min_max(outer.min, pos2(outer.left() + outer.width() * reveal, outer.bottom())).shrink(1.0));
            let t = ui.input(|i| i.time) as f32;
            let span = s.buffer_secs as f32;
            let target_kbps = if stats.info.kbps > 0 { stats.info.kbps as f32 } else { s.video_kbps(1920, 1080) as f32 };
            // One point per finished chunk, placed where that chunk ENDED and rated over its real length.
            // Ages run on the wall clock (since_chunk), so the line scrolls smoothly instead of jumping
            // a second at a time; the chunk still being recorded isn't drawn yet.
            let sc = stats.since_chunk;
            let data: Vec<(f32, f32)> = stats
                .chunks
                .windows(2)
                .map(|w| {
                    let dur = (w[0].0 - w[1].0).max(0.2);
                    (w[1].0 + sc, w[0].1 as f32 * 8.0 / 1000.0 / dur)
                })
                .filter(|c| c.0 <= span + 1.0)
                .collect();
            // linear axis with round steps (in Mb/s), fitted to what's actually in the buffer
            let peak = data.iter().map(|d| d.1).fold(0.0f32, f32::max).max(if data.is_empty() { target_kbps } else { 500.0 });
            let step_mb = [0.5f32, 1.0, 2.0, 5.0, 10.0, 20.0, 25.0, 50.0, 100.0]
                .into_iter()
                .find(|st| peak * 1.15 / 1000.0 / st <= 4.0)
                .unwrap_or(200.0);
            let ticks = ((peak * 1.15 / 1000.0) / step_mb).ceil().max(1.0) as u32;
            // the scale glides to its new size instead of jumping (and the labels glide with it)
            let ymax = ui.ctx().animate_value_with_time(egui::Id::new("ferrocap-chart-ymax"), ticks as f32 * step_mb * 1000.0, 0.6);
            let x_of = |ago: f32| plot.right() - (ago / span) * plot.width();
            let y_of = |kbps: f32| plot.bottom() - (kbps / ymax).clamp(0.0, 1.08) * plot.height();

            // grid: round steps; lines above the top fade out while the scale shrinks
            for k in 0..=ticks + 3 {
                let v = k as f32 * step_mb;
                let y = plot.bottom() - (v * 1000.0 / ymax) * plot.height();
                if y < plot.top() - 6.0 {
                    break;
                }
                let fade = ((y - (plot.top() - 6.0)) / 12.0).clamp(0.0, 1.0);
                if k == 0 {
                    pt.line_segment([pos2(plot.left(), y), pos2(plot.right(), y)], Stroke::new(1.0, p.line2));
                } else {
                    dashed(&pt, pos2(plot.left(), y), pos2(plot.right(), y), 3.0, 5.0, Stroke::new(1.0, alpha(p.line2, 0.5 * fade)));
                }
                let lab = if step_mb < 1.0 { format!("{v:.1} Mb/s") } else { format!("{v:.0} Mb/s") };
                pt.text(pos2(outer.left() + 20.0, y), Align2::LEFT_CENTER, lab, body(11.0), alpha(p.muted, fade));
            }
            let step = if span <= 15.0 { 3.0 } else if span <= 30.0 { 5.0 } else if span <= 60.0 { 10.0 } else if span <= 180.0 { 30.0 } else { 60.0 };
            let mut a = 0.0;
            while a <= span + 0.01 {
                let lab = if a == 0.0 { "now".to_string() } else { format!("−{}s", a as u32) };
                pt.text(pos2(x_of(a), plot.bottom() + 20.0), Align2::CENTER_CENTER, lab, body(11.0), p.muted);
                a += step;
            }
            // summary next to the title: what a clip saved right now would hold
            if !data.is_empty() {
                let held = stats.held_secs.min(span);
                let avg = data.iter().map(|d| d.1).sum::<f32>() / data.len() as f32;
                let summary = format!("{:.0} s · {} · avg {:.1} Mb/s", held, sys::human_bytes(stats.bytes), avg / 1000.0);
                pt.text(outer.min + vec2(150.0, 30.0), Align2::LEFT_CENTER, summary, body(12.0), p.muted);
            }
            if data.len() < 2 {
                let msg = match &stats.state {
                    State::Error(e) => e.clone(),
                    State::Paused => "Buffering is paused.".into(),
                    State::WaitingForGame => "Start a game and Ferrocap kicks in on its own.".into(),
                    _ => "Warming up the encoder…".into(),
                };
                pt.text(plot.center(), Align2::CENTER_CENTER, msg, body(13.5), p.muted);
                return;
            }
            // A smooth line through the real 1-second chunks (monotone cubic, so it never overshoots
            // into values that weren't there), a gradient fill under it, and a color that runs from
            // quiet gray for the oldest seconds to the accent at the live edge.
            let knots: Vec<Pos2> = data.iter().map(|&(a, k)| pos2(x_of(a), y_of(k))).collect();
            let mut curve = monotone_curve(&knots, 10);
            // a new second doesn't pop in: the last segment draws in over ~0.35 s
            if knots.len() >= 2 {
                let f = (sc / 0.35).clamp(0.0, 1.0);
                let f = 1.0 - (1.0 - f) * (1.0 - f);
                let (a, b) = (knots[knots.len() - 2], knots[knots.len() - 1]);
                let limit = a.x + (b.x - a.x) * f;
                curve.retain(|q| q.x <= limit + 0.01); // samples are ~2 px apart, so the cut is smooth
            }
            let color_at = |x: f32| {
                let f = ((x - plot.left()) / plot.width()).clamp(0.0, 1.0);
                let f = ((f - 0.45) / 0.45).clamp(0.0, 1.0);
                (mix(mix(p.panel, p.text, 0.62), p.accent2, f * f * (3.0 - 2.0 * f)), 0.05 + 0.25 * f)
            };
            let mut mesh = egui::Mesh::default();
            for w in curve.windows(2) {
                let (a, b) = (w[0], w[1]);
                let (_, fa) = color_at(a.x);
                let (_, fb) = color_at(b.x);
                let i = mesh.vertices.len() as u32;
                mesh.colored_vertex(a, alpha(p.accent2, fa));
                mesh.colored_vertex(b, alpha(p.accent2, fb));
                mesh.colored_vertex(pos2(b.x, plot.bottom()), alpha(p.accent2, 0.0));
                mesh.colored_vertex(pos2(a.x, plot.bottom()), alpha(p.accent2, 0.0));
                mesh.add_triangle(i, i + 1, i + 2);
                mesh.add_triangle(i, i + 2, i + 3);
            }
            pt.add(egui::Shape::mesh(mesh));
            // average line
            let avg = data.iter().map(|d| d.1).sum::<f32>() / data.len() as f32;
            let ay = y_of(avg);
            dashed(&pt, pos2(plot.left(), ay), pos2(plot.right(), ay), 6.0, 5.0, Stroke::new(1.0, alpha(p.accent2, 0.45)));
            pt.text(pos2(plot.left() + 6.0, ay - 9.0), Align2::LEFT_CENTER, "avg", body(10.5), alpha(p.accent2, 0.8));
            // the line: a soft glow underneath, then the colored stroke
            pt.add(egui::Shape::line(curve.clone(), Stroke::new(6.0, alpha(p.accent2, 0.10))));
            for w in curve.windows(2) {
                let (c, _) = color_at((w[0].x + w[1].x) / 2.0);
                pt.line_segment([w[0], w[1]], Stroke::new(2.0, c));
            }
            // live edge: the head of the drawn line
            let hot = *curve.last().unwrap_or(&knots[knots.len() - 1]);
            pt.circle_filled(hot, 7.0 + 2.0 * (t * 2.4).sin(), alpha(p.accent2, 0.18));
            pt.circle_filled(hot, 4.0, p.panel);
            pt.circle_filled(hot, 3.0, p.accent2);

            let hover_ago = ui
                .ctx()
                .pointer_hover_pos()
                .filter(|hp| plot.expand2(vec2(0.0, 20.0)).contains(*hp))
                .map(|hp| ((plot.right() - hp.x) / plot.width() * span).clamp(0.0, span));
            let hovered = hover_ago.and_then(|ago| {
                data.iter().copied().min_by(|a, b| (a.0 - ago).abs().partial_cmp(&(b.0 - ago).abs()).unwrap())
            });

            // hover tooltip
            if hover_ago.is_some() {
                {
                    if let Some((ca, ck)) = hovered {
                        let q = pos2(x_of(ca), y_of(ck));
                        dashed(&pt, pos2(q.x, plot.top()), pos2(q.x, plot.bottom()), 2.0, 3.0, Stroke::new(1.0, alpha(p.text, 0.35)));
                        pt.circle_filled(q, 5.0, p.panel);
                        pt.circle_stroke(q, 4.0, Stroke::new(2.0, p.text));
                        let tip = Rect::from_min_size(q + vec2(-60.0, -86.0), vec2(124.0, 64.0));
                        let tip = tip.translate(vec2((plot.left() - tip.left()).max(0.0) + (plot.right() - tip.right()).min(0.0), (outer.top() + 64.0 - tip.top()).max(0.0)));
                        pt.rect_filled(tip, CornerRadius::same(8), p.panel2);
                        pt.rect_stroke(tip, CornerRadius::same(8), Stroke::new(1.0, p.line2), StrokeKind::Inside);
                        let lines = [
                            format!("{:.0} s ago", ca),
                            format!("Bitrate {:.1} Mb/s", ck / 1000.0),
                            format!("Chunk {}", sys::human_bytes((ck * 125.0) as u64)),
                        ];
                        for (i, l) in lines.iter().enumerate() {
                            pt.text(tip.min + vec2(10.0, 14.0 + i as f32 * 17.0), Align2::LEFT_CENTER, l, body(11.5), if i == 0 { p.muted } else { p.text });
                        }
                    }
                }
            }
        }

        fn levels_panel(&mut self, ui: &mut Ui, r: Rect, stats: &Stats) {
            let p = pal();
            let pt = ui.painter().clone();
            let levels = &stats.info.levels;
            if levels.is_empty() {
                pt.text(r.center(), Align2::CENTER_CENTER, "No audio sources. Turn some on in Settings.", body(13.0), p.dim);
                return;
            }
            let n = levels.len().min(6);
            let top = r.top() + 30.0;
            let bottom = r.bottom() - 46.0;
            let hgt = bottom - top;
            // "loud" reference line at -6 dB
            let ref_y = bottom - hgt * (54.0 / 60.0);
            dashed(&pt, pos2(r.left(), ref_y), pos2(r.right(), ref_y), 3.0, 4.0, Stroke::new(1.0, alpha(p.muted, 0.35)));
            pt.line_segment([pos2(r.left(), bottom), pos2(r.right(), bottom)], Stroke::new(1.0, p.line2));
            let cw = r.width() / n as f32;
            for i in 0..n {
                let v = self.levels.get(i).copied().unwrap_or(0.0).max(0.0);
                let live = levels[i].live.load(Ordering::Relaxed);
                let db = if v > 0.001 { 20.0 * v.log10() } else { -60.0 };
                let frac = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
                let frac = ui.ctx().animate_value_with_time(ui.scope_id().with(("lvl", i)), frac, 0.12);
                let col = TRACK_COLORS[i % TRACK_COLORS.len()];
                let cx = r.left() + cw * (i as f32 + 0.5);
                let bw = (cw * 0.42).clamp(14.0, 34.0);
                let track = Rect::from_min_max(pos2(cx - bw / 2.0, top), pos2(cx + bw / 2.0, bottom));
                pt.rect_filled(track, CornerRadius::same(7), alpha(p.panel3, 0.55));
                let h = (frac * hgt).max(if live { 4.0 } else { 0.0 });
                if h > 0.5 {
                    let bar = Rect::from_min_max(pos2(track.left(), bottom - h), track.max);
                    pt.rect_filled(bar, CornerRadius::same(7), if live { col } else { alpha(col, 0.35) });
                    // soft fade toward the floor
                    use egui::epaint::{Mesh, Vertex, WHITE_UV};
                    let mut m = Mesh::default();
                    let top_c = Color32::TRANSPARENT;
                    let bot_c = alpha(p.panel, 0.55);
                    for (q, c) in [(bar.left_top(), top_c), (bar.right_top(), top_c), (bar.right_bottom(), bot_c), (bar.left_bottom(), bot_c)] {
                        m.vertices.push(Vertex { pos: q, uv: WHITE_UV, color: c });
                    }
                    m.add_triangle(0, 1, 2);
                    m.add_triangle(0, 2, 3);
                    pt.add(egui::Shape::mesh(m));
                }
                let lab = if live { format!("{db:.0} dB") } else { "idle".into() };
                pt.text(pos2(cx, top - 14.0), Align2::CENTER_CENTER, lab, semibold(12.0), if db > -3.0 { p.warn } else { p.muted });
                let nm = truncate(ui, &levels[i].name, &body(13.5), cw - 6.0);
                pt.text(pos2(cx, bottom + 16.0), Align2::CENTER_CENTER, nm, body(13.5), p.text);
                let kind = if levels[i].name == "System" || levels[i].name == "Mic" { "device" } else { "app" };
                pt.text(pos2(cx, bottom + 34.0), Align2::CENTER_CENTER, kind, body(11.5), p.dim);
            }
        }

        fn recent_panel(&mut self, ui: &mut Ui, r: Rect, s: &Settings) {
            let p = pal();
            let pt = ui.painter().clone();
            pt.text(r.min + vec2(20.0, 30.0), Align2::LEFT_CENTER, "Recent Clips", semibold(17.0), p.text);
            let q = self.search.to_lowercase();
            let mut clips: Vec<library::Item> = Vec::new();
            for c in self.library.clips.iter() {
                if q.is_empty() || c.name.to_lowercase().contains(&q) {
                    clips.push(c.clone());
                }
            }
            let total = clips.len();
            clips.truncate(5);
            pt.text(pos2(r.right() - 20.0, r.top() + 30.0), Align2::RIGHT_CENTER, format!("Top {} of {}", clips.len(), total), body(12.5), p.muted);
            pt.line_segment([pos2(r.left() + 20.0, r.top() + 58.0), pos2(r.right() - 20.0, r.top() + 58.0)], Stroke::new(1.0, p.line));
            let cols = [0.0, 0.26, 0.40, 0.55, 0.66, 0.77, 0.92];
            let heads = ["CLIP", "TYPE", "SAVED", "LENGTH", "SIZE", "STATUS", "VIEW"];
            let inner_l = r.left() + 20.0;
            let inner_w = r.width() - 40.0;
            let cx = |k: usize| inner_l + inner_w * cols[k];
            for (k, h) in heads.iter().enumerate() {
                pt.text(pos2(cx(k), r.top() + 82.0), Align2::LEFT_CENTER, *h, body(11.5), p.muted);
            }
            if clips.is_empty() {
                let msg = if total == 0 && q.is_empty() { format!("No clips yet. Press {} in a game.", s.clip_key.label()) } else { "No matches.".into() };
                pt.text(pos2(r.center().x, r.top() + 170.0), Align2::CENTER_CENTER, msg, body(13.5), p.dim);
                return;
            }
            let top = r.top() + 100.0;
            let row_h = ((r.bottom() - top - 10.0) / 5.0).min(38.0);
            for (i, c) in clips.iter().enumerate() {
                let rr = Rect::from_min_size(pos2(r.left() + 10.0, top + i as f32 * row_h), vec2(r.width() - 20.0, row_h));
                let resp = ui.interact(rr, ui.scope_id().with(("recent", i)), Sense::click());
                let hv = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.12);
                if hv > 0.0 {
                    pt.rect_filled(rr, CornerRadius::same(8), alpha(p.panel2, hv));
                }
                let y = rr.center().y;
                let meta = self.library.meta(c);
                let (kind, when) = split_name(&c.name);
                let title = meta.as_ref().and_then(|m| m.game.clone()).unwrap_or_else(|| "Desktop".into());
                let ib = Rect::from_center_size(pos2(cx(0) + 11.0, y), vec2(22.0, 22.0));
                pt.rect_filled(ib, CornerRadius::same(6), p.panel3);
                draw_icon(&pt, Icon::Clip, ib.center(), TRACK_COLORS[i % TRACK_COLORS.len()], 0.5);
                let nm = truncate(ui, &title, &body(14.0), inner_w * 0.24 - 40.0);
                pt.text(pos2(cx(0) + 32.0, y), Align2::LEFT_CENTER, nm, body(14.0), p.text);
                tag_at(&pt, pos2(cx(1), y), if kind == "Edit" { "Edit" } else { "Replay" }, p.muted);
                let when = if when.is_empty() { library::ago(c.modified) } else { when };
                pt.text(pos2(cx(2), y), Align2::LEFT_CENTER, when, body(13.0), p.muted);
                let dur = meta.as_ref().and_then(|m| m.duration).map(library::fmt_duration).unwrap_or_else(|| "…".into());
                pt.text(pos2(cx(3), y), Align2::LEFT_CENTER, dur, body(13.5), p.text);
                pt.text(pos2(cx(4), y), Align2::LEFT_CENTER, sys::human_bytes(c.bytes), body(13.5), p.text);
                let fresh = SystemTime::now().duration_since(c.modified).map(|d| d.as_secs() < 600).unwrap_or(false);
                let chip = pixel_chip(&pt, pos2(cx(5) + 20.0, y), if fresh { "New" } else { "Saved" }, if fresh { p.accent2 } else { p.good });
                draw_icon(&pt, Icon::Check, pos2(chip.left() - 10.0, y), if fresh { p.accent2 } else { p.good }, 0.45);
                let vb = Rect::from_min_size(pos2(cx(6), y - 13.0), vec2(48.0, 26.0));
                let vr = ui.interact(vb, ui.scope_id().with(("view", i)), Sense::click());
                pt.rect_filled(vb, CornerRadius::same(7), if vr.hovered() { p.panel3 } else { p.panel2 });
                pt.rect_stroke(vb, CornerRadius::same(7), Stroke::new(1.0, p.line2), StrokeKind::Inside);
                pt.text(vb.center(), Align2::CENTER_CENTER, "Edit", body(12.5), p.text);
                if vr.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    self.open_editor(&c.path);
                } else if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    self.view_req = Some(c.path.clone());
                }
            }
        }

        // ------------------------------------------------------------------ library

        fn page_library(&mut self, ui: &mut Ui, main: Rect, s: &Settings) {
            let p = pal();
            let collections = collections_of(&self.library.categories);
            if let Some(c) = &self.lib_cat {
                if !collections.iter().any(|x| x == c) {
                    self.lib_cat = None;
                }
            }

            let dir = match (&self.lib_cat, self.lib_tab) {
                (Some(c), _) => s.clips_dir.join(c),
                (None, Some(Kind::Shot)) => s.shots_dir.clone(),
                _ => s.clips_dir.clone(),
            };
            // toolbar: what to show on the left, order and folder on the right
            let bar = Rect::from_min_size(main.min, vec2(main.width(), 36.0));
            ui.scope_builder(UiBuilder::new().max_rect(bar).layout(Layout::left_to_right(Align::Center)), |ui| {
                let (nc, ns) = (self.library.clips.len(), self.library.shots.len());
                let labels = [format!("All  {}", nc + ns), format!("Clips  {nc}"), format!("Screenshots  {ns}")];
                // 3 = nothing selected (a collection is open)
                let mut v = if self.lib_cat.is_some() { 3u8 } else { self.lib_tab.map_or(0, |k| if k == Kind::Clip { 1 } else { 2 }) };
                if segmented(ui, &mut v, &[(0, labels[0].as_str()), (1, labels[1].as_str()), (2, labels[2].as_str())], 122.0) {
                    self.lib_cat = None;
                    self.lib_tab = [None, Some(Kind::Clip), Some(Kind::Shot)][v as usize];
                }
            });
            ui.scope_builder(UiBuilder::new().max_rect(bar).layout(Layout::right_to_left(Align::Center)), |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if button(ui, "Open folder").clicked() {
                    let _ = std::fs::create_dir_all(&dir);
                    sys::open_path(&dir);
                }
                if button(ui, "Refresh").clicked() {
                    self.library.rescan(&s.clips_dir, &s.shots_dir);
                }
                segmented(ui, &mut self.lib_sort, &[(0, "Newest"), (1, "Oldest"), (2, "Largest")], 74.0);
            });
            // collections
            let row = Rect::from_min_size(pos2(main.left(), bar.bottom() + 12.0), vec2(main.width(), 34.0));
            ui.scope_builder(UiBuilder::new().max_rect(row), |ui| {
                egui::ScrollArea::horizontal().id_salt("lib-cols").scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        for c in &collections {
                            let n = self.library.clips.iter().chain(self.library.shots.iter()).filter(|i| i.category.as_deref() == Some(c.as_str())).count();
                            let on = self.lib_cat.as_deref() == Some(c.as_str());
                            let icon = if c == FAVORITES { RowIcon::Star } else { RowIcon::Folder };
                            let label = if n > 0 { format!("{c}  {n}") } else { c.clone() };
                            let resp = collection_chip(ui, icon, &label, on);
                            if resp.clicked() {
                                // a second click closes it again
                                self.lib_cat = if on { None } else { Some(c.clone()) };
                            }
                            egui::Popup::context_menu(&resp).show(|ui| {
                                if ui.button("Rename collection…").clicked() {
                                    self.lib_dialog = Some(LibDialog::RenameCategory { old: c.clone(), text: c.clone(), err: None, opened: Instant::now() });
                                    ui.close();
                                }
                                if ui.button("Delete collection").on_hover_text("Its clips move back to the main folder. Nothing is deleted.").clicked() {
                                    let bases = [s.clips_dir.as_path(), s.shots_dir.as_path()];
                                    match library::delete_category(&bases, c) {
                                        Ok(()) => self.core.toast(ToastKind::Shot, "Collection removed", format!("{c}: its files are back in the main folder."), None),
                                        Err(e) => self.core.toast(ToastKind::Error, "Couldn't remove collection", e, None),
                                    }
                                    self.library.rescan(&s.clips_dir, &s.shots_dir);
                                    ui.close();
                                }
                            });
                        }
                        if collection_chip(ui, RowIcon::Plus, "New collection", false).clicked() {
                            self.lib_dialog = Some(LibDialog::NewCategory { move_item: None, text: String::new(), err: None, opened: Instant::now() });
                        }
                    });
                });
            });
            let body_r = Rect::from_min_max(pos2(main.left(), row.bottom() + 14.0), main.max + vec2(14.0, 0.0));
            let q = self.search.to_lowercase();
            // positions in library.clips / library.shots (true = shots), not copies: only the cards on
            // screen are copied below (copying every item each frame cost time with a big library)
            let items: Vec<(bool, usize)> = {
                let lib = &self.library;
                let get = |&(shot, i): &(bool, usize)| if shot { &lib.shots[i] } else { &lib.clips[i] };
                let clips = (0..lib.clips.len()).map(|i| (false, i));
                let shots = (0..lib.shots.len()).map(|i| (true, i));
                let mut pool: Vec<(bool, usize)> = match (&self.lib_cat, self.lib_tab) {
                    (Some(_), _) | (None, None) => clips.chain(shots).collect(),
                    (None, Some(Kind::Clip)) => clips.collect(),
                    (None, Some(Kind::Shot)) => shots.collect(),
                };
                pool.retain(|k| {
                    let i = get(k);
                    (self.lib_cat.is_none() || i.category == self.lib_cat)
                        && (q.is_empty() || i.name.to_lowercase().contains(&q) || i.category.as_deref().is_some_and(|c| c.to_lowercase().contains(&q)))
                });
                match self.lib_sort {
                    1 => pool.sort_by(|a, b| get(a).modified.cmp(&get(b).modified)),
                    2 => pool.sort_by(|a, b| get(b).bytes.cmp(&get(a).bytes)),
                    _ => pool.sort_by(|a, b| get(b).modified.cmp(&get(a).modified)),
                }
                pool
            };
            ui.scope_builder(UiBuilder::new().max_rect(body_r), |ui| {
                if items.is_empty() {
                    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 260.0), Sense::hover());
                    let pt = ui.painter();
                    pt.rect_filled(r, CornerRadius::same(14), p.bg2);
                    let (a, b) = if !q.is_empty() {
                        ("No matches".to_string(), format!("Nothing matches \"{}\".", self.search))
                    } else if let Some(c) = &self.lib_cat {
                        (format!("{c} is empty"), "Right-click a clip and pick Add to collection.".to_string())
                    } else if self.lib_tab == Some(Kind::Shot) {
                        ("No screenshots yet".to_string(), format!("Press {} for a lossless PNG.", s.shot_key.label()))
                    } else {
                        ("Nothing here yet".to_string(), format!("Press {} and your clip lands here.", s.clip_key.label()))
                    };
                    draw_icon(pt, Icon::Clip, r.center() - vec2(0.0, 44.0), p.dim, 1.4);
                    pt.text(r.center() - vec2(0.0, 2.0), Align2::CENTER_CENTER, a, display(18.0), p.text);
                    pt.text(r.center() + vec2(0.0, 24.0), Align2::CENTER_CENTER, b, body(13.5), p.muted);
                    return;
                }
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    let w = ui.available_width() - 14.0;
                    let gap = 16.0;
                    let cols = (((w + gap) / (270.0 + gap)).floor() as usize).clamp(2, 6);
                    let cw = (w - gap * (cols as f32 - 1.0)) / cols as f32;
                    let ch = cw * 9.0 / 16.0 + CARD_TEXT;
                    // sorted by date: one group per day, with a heading
                    let by_day = self.lib_sort != 2;
                    let head_h = 34.0;
                    let off = local_offset();
                    let today = local_day(SystemTime::now(), off);
                    let mut heads: Vec<(f32, i64)> = Vec::new();
                    let mut spots: Vec<egui::Vec2> = Vec::with_capacity(items.len());
                    let (mut y, mut col, mut cur) = (0.0f32, 0usize, None);
                    for &(shot, i) in &items {
                        let it = if shot { &self.library.shots[i] } else { &self.library.clips[i] };
                        let day = local_day(it.modified, off);
                        if by_day && cur != Some(day) {
                            if col > 0 {
                                y += ch + gap;
                            }
                            if cur.is_some() {
                                y += 8.0;
                            }
                            heads.push((y, day));
                            y += head_h;
                            col = 0;
                            cur = Some(day);
                        } else if col == cols {
                            y += ch + gap;
                            col = 0;
                        }
                        spots.push(vec2(col as f32 * (cw + gap), y));
                        col += 1;
                    }
                    let (area, _) = ui.allocate_exact_size(vec2(w, y + ch + gap), Sense::hover());
                    let clip = ui.clip_rect();
                    for (y, day) in heads {
                        let at = area.min + vec2(0.0, y + 12.0);
                        if at.y > clip.top() - 20.0 && at.y < clip.bottom() + 20.0 {
                            ui.painter().text(at, Align2::LEFT_CENTER, day_name(day, today), display(16.0), p.text);
                        }
                    }
                    for (&(shot, idx), spot) in items.iter().zip(&spots) {
                        let rect = Rect::from_min_size(area.min + *spot, vec2(cw, ch));
                        if rect.intersects(clip) {
                            // a card can remove its item (Delete), which shifts the rest: stop for this frame
                            let item = if shot { self.library.shots.get(idx) } else { self.library.clips.get(idx) }.cloned();
                            let Some(item) = item else { break };
                            let n = self.library.clips.len() + self.library.shots.len();
                            self.media_card(ui, rect, &item);
                            if self.library.clips.len() + self.library.shots.len() != n {
                                break;
                            }
                        }
                    }
                    ui.add_space(24.0);
                });
            });
            // last, on a foreground layer: above the cards, and it takes the clicks while open
            self.lib_dialog_ui(ui, main, s);
        }

        /// A clip or screenshot: the picture, its name and when. Works at any size (the picture is 16:9 and
        /// CARD_TEXT is left below it).
        fn media_card(&mut self, ui: &mut Ui, rect: Rect, item: &library::Item) {
            self.media_card_ex(ui, rect, item, None);
        }

        /// `fade`: the picture fills all of `rect`, melts into this color on its left and carries its own text.
        fn media_card_ex(&mut self, ui: &mut Ui, rect: Rect, item: &library::Item, fade: Option<Color32>) {
            let p = pal();
            let id = ui.scope_id().with(("card", &item.path));
            let thumb = if fade.is_some() { rect } else { Rect::from_min_size(rect.min, vec2(rect.width(), rect.height() - CARD_TEXT)) };
            let big = rect.width() > 420.0;
            let resp = ui.interact(thumb, id, Sense::click());
            let hover = ui.rect_contains_pointer(rect);
            let more_id = id.with("more");
            let more_open = egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&ui.interact(Rect::NOTHING, more_id, Sense::hover())));
            let hv = ui.ctx().animate_bool_with_time(id.with("hv"), hover || more_open, 0.12);
            let th = ui.ctx().animate_bool_with_time(id.with("th"), resp.hovered(), 0.12);
            let pt = ui.painter().clone();
            let radius = if fade.is_some() { 14 } else { 10 };
            let round = CornerRadius::same(radius);
            let meta = self.library.meta(item);
            pt.rect_filled(thumb, round, p.panel);
            // the big card on Overview and high-DPI screens get a sharper picture once it's made
            let need = thumb.width() * ui.ctx().pixels_per_point();
            let sharp = if need > 560.0 { self.library.large_thumb(item) } else { None };
            match sharp.or_else(|| meta.as_ref().and_then(|m| m.thumb.clone())) {
                Some(t) => self.paint_thumb(ui, &t, thumb, radius),
                None => draw_icon(&pt, if item.kind == Kind::Clip { Icon::Clip } else { Icon::Camera }, thumb.center(), p.dim, 1.0),
            }
            if th > 0.0 {
                pt.rect_filled(thumb, round, alpha(Color32::BLACK, 0.30 * th));
                if fade.is_none() {
                    pt.rect_stroke(thumb, round, Stroke::new(2.0, alpha(p.hot, th)), StrokeKind::Inside);
                }
                if item.kind == Kind::Clip {
                    let c = thumb.center();
                    let rr = if big { 30.0 } else { 22.0 };
                    let k = rr / 22.0;
                    pt.circle_filled(c, rr, alpha(p.accent, th));
                    pt.add(egui::Shape::convex_polygon(vec![c + vec2(-5.0, -8.0) * k, c + vec2(9.0, 0.0) * k, c + vec2(-5.0, 8.0) * k], alpha(on(p.accent), th), Stroke::NONE));
                }
            }
            if let Some(bg) = fade {
                let mut m = egui::Mesh::default();
                let mut quad = |r: Rect, c: [Color32; 4]| {
                    let i = m.vertices.len() as u32;
                    for (pos, col) in [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom()].into_iter().zip(c) {
                        m.colored_vertex(pos, col);
                    }
                    m.add_triangle(i, i + 1, i + 2);
                    m.add_triangle(i, i + 2, i + 3);
                };
                // eased in four steps, so there's no visible edge
                let w = thumb.width() * 0.52;
                for k in 0..4 {
                    let at = |k: usize| alpha(bg, (1.0 - k as f32 / 4.0).powf(1.6));
                    let x = |k: usize| thumb.left() + w * k as f32 / 4.0;
                    quad(Rect::from_min_max(pos2(x(k), thumb.top()), pos2(x(k + 1), thumb.bottom())), [at(k), at(k + 1), at(k + 1), at(k)]);
                }
                // dark foot under the text (it stops short of the rounded corners)
                let foot = Rect::from_min_max(pos2(thumb.left(), thumb.bottom() - 150.0), pos2(thumb.right(), thumb.bottom() - 14.0));
                // (and starts from nothing on the left, where the picture melts into the panel)
                let (a, b) = (Color32::TRANSPARENT, alpha(Color32::BLACK, 0.92));
                let mid = thumb.left() + thumb.width() * 0.55;
                quad(Rect::from_min_max(foot.min, pos2(mid, foot.bottom())), [a, a, b, a]);
                quad(Rect::from_min_max(pos2(mid, foot.top()), foot.max), [a, a, b, b]);
                let low = Rect::from_min_max(pos2(thumb.left(), foot.bottom()), pos2(thumb.right() - 14.0, thumb.bottom()));
                quad(Rect::from_min_max(low.min, pos2(mid, low.bottom())), [a, b, b, a]);
                quad(Rect::from_min_max(pos2(mid, low.top()), low.max), [b, b, b, b]);
                pt.add(egui::Shape::mesh(m));
                pt.rect_filled(Rect::from_min_max(pos2(low.right(), low.top()), thumb.max), CornerRadius { nw: 0, ne: 0, sw: 0, se: 14 }, b);
                let title = truncate(ui, &item_title(item, meta.as_ref().and_then(|m| m.game.clone())), &display(20.0), thumb.width() * 0.5);
                let len = meta.as_ref().and_then(|m| m.duration).map(|d| format!("{}, ", library::fmt_duration(d))).unwrap_or_default();
                pt.text(thumb.right_bottom() + vec2(-20.0, -44.0), Align2::RIGHT_CENTER, title, display(20.0), Color32::WHITE);
                pt.text(thumb.right_bottom() + vec2(-20.0, -21.0), Align2::RIGHT_CENTER, format!("Latest clip, {len}{}", library::ago(item.modified)), body(13.0), alpha(Color32::WHITE, 0.78));
            }
            let shade = alpha(Color32::BLACK, 0.72);
            if fade.is_some() {
                // (its text is drawn above)
            } else if let Some(d) = meta.as_ref().and_then(|m| m.duration) {
                chip_at(&pt, thumb.right_bottom() - vec2(8.0, 8.0), &library::fmt_duration(d), Color32::WHITE, shade);
            }
            if self.lib_cat.is_none() && fade.is_none() {
                if let Some(c) = &item.category {
                    let g = pt.layout_no_wrap(c.clone(), semibold(11.5), Color32::WHITE);
                    chip_at(&pt, thumb.left_bottom() + vec2(8.0 + g.size().x + 14.0, -8.0), c, Color32::WHITE, shade);
                }
            }
            if fade.is_none() {
            let title = item_title(item, meta.as_ref().and_then(|m| m.game.clone()));
            let tf = semibold(if big { 16.0 } else { 14.0 });
            let nm = truncate(ui, &title, &tf, rect.width() - 4.0);
            pt.text(pos2(rect.left() + 2.0, thumb.bottom() + 18.0), Align2::LEFT_CENTER, nm, tf, p.text);
            let when = if self.page == Page::Library && self.lib_sort != 2 {
                let t = (item.modified.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) + local_offset()).rem_euclid(86_400);
                format!("{:02}:{:02}", t / 3600, t / 60 % 60)
            } else {
                library::ago(item.modified)
            };
            pt.text(pos2(rect.left() + 2.0, thumb.bottom() + 37.0), Align2::LEFT_CENTER, format!("{when}, {}", sys::human_bytes(item.bytes)), body(12.5), p.muted);
            }
            self.item_menu(egui::Popup::context_menu(&resp), item);

            // round buttons on the picture's top-right, fading in on hover
            let mut clicked_button = false;
            if hv > 0.01 {
                let mut x = thumb.right() - 8.0;
                let mut acts: Vec<(Icon, u8, &str)> = vec![(Icon::More, 9, "More"), (Icon::Trash, 2, "Delete (to the Recycle Bin)")];
                if item.kind == Kind::Clip {
                    acts.push((Icon::Editor, 0, "Edit"));
                }
                for (icon, k, tip) in acts {
                    let r = Rect::from_min_size(pos2(x - 32.0, thumb.top() + 8.0 - (1.0 - hv) * 4.0), vec2(32.0, 32.0));
                    x -= 38.0;
                    let rr = ui.interact(r, if k == 9 { more_id } else { id.with(k) }, Sense::click());
                    if k == 9 {
                        self.item_menu(egui::Popup::menu(&rr), item);
                    }
                    let h = ui.ctx().animate_bool_with_time(rr.id.with("h"), rr.hovered(), 0.12);
                    let fill = match k {
                        2 => mix(alpha(Color32::BLACK, 0.62), alpha(p.warn, 0.9), h),
                        _ => mix(alpha(Color32::BLACK, 0.62), alpha(p.text, 0.95), h),
                    };
                    pt.rect_filled(r, CornerRadius::same(8), alpha_mul(fill, hv));
                    let fg = if h > 0.5 && k != 2 { p.bg } else { Color32::WHITE };
                    draw_icon(&pt, icon, r.center(), alpha(fg, hv), 0.66);
                    if rr.hovered() || rr.clicked() {
                        clicked_button |= rr.clicked();
                    }
                    if rr.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tip).clicked() {
                        match k {
                            0 => self.open_editor(&item.path),
                            9 => {}
                            _ => {
                                if sys::recycle(&item.path) {
                                    self.library.remove(&item.path);
                                    self.core.toast(ToastKind::Shot, "Moved to Recycle Bin", item.name.clone(), None);
                                }
                            }
                        }
                    }
                }
            }
            if !clicked_button && resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                self.view_req = Some(item.path.clone());
            }
        }

        /// The ⋯ / right-click menu of a library item: rename, categories, show, delete.
        fn item_menu(&mut self, popup: egui::Popup<'_>, item: &library::Item) {
            let s = self.core.settings();
            let base = if item.kind == Kind::Clip { s.clips_dir.clone() } else { s.shots_dir.clone() };
            let cats = collections_of(&self.library.categories);
            let mut moved: Option<Result<std::path::PathBuf, String>> = None;
            let mut post_req: Option<std::path::PathBuf> = None;
            popup.show(|ui| {
                ui.set_min_width(190.0);
                if ui.button("Rename…").clicked() {
                    let text = if item.name.starts_with("Ferrocap_") { String::new() } else { item.name.clone() };
                    self.lib_dialog = Some(LibDialog::Rename { path: item.path.clone(), text, err: None, opened: Instant::now() });
                    ui.close();
                }
                ui.menu_button("Add to collection", |ui| {
                    ui.set_min_width(170.0);
                    for c in &cats {
                        let here = item.category.as_deref() == Some(c.as_str());
                        if ui.add_enabled(!here, egui::Button::new(c.as_str())).clicked() {
                            moved = Some(library::move_to_category(&item.path, &base, Some(c)));
                            ui.close();
                        }
                    }
                    if !cats.is_empty() {
                        ui.separator();
                    }
                    if ui.button("New collection…").clicked() {
                        self.lib_dialog = Some(LibDialog::NewCategory { move_item: Some(item.path.clone()), text: String::new(), err: None, opened: Instant::now() });
                        ui.close();
                    }
                });
                if item.category.is_some() && ui.button("Remove from collection").clicked() {
                    moved = Some(library::move_to_category(&item.path, &base, None));
                    ui.close();
                }
                ui.separator();
                if item.kind == library::Kind::Clip && ui.button("Post to Social").clicked() {
                    post_req = Some(item.path.clone());
                    ui.close();
                }
                if ui.button("Send to Discord").clicked() {
                    crate::share::send_to_discord(item.path.clone(), None);
                    ui.close();
                }
                if ui.button("Show in folder").clicked() {
                    sys::reveal(&item.path);
                    ui.close();
                }
                if ui.button("Delete").clicked() {
                    if sys::recycle(&item.path) {
                        self.library.remove(&item.path);
                        self.core.toast(ToastKind::Shot, "Moved to Recycle Bin", item.name.clone(), None);
                    }
                    ui.close();
                }
            });
            match moved {
                Some(Ok(_)) => self.library.rescan(&s.clips_dir, &s.shots_dir),
                Some(Err(e)) => self.core.toast(ToastKind::Error, "Couldn't move", e, None),
                None => {}
            }
            if let Some(path) = post_req {
                let game = self.library.meta(item).and_then(|m| m.game);
                self.social.post = Some(crate::social::PostDialog::new(path, game));
            }
        }

        /// Rename / new category / rename category dialog, drawn over the Library.
        fn lib_dialog_ui(&mut self, ui: &mut Ui, area: Rect, s: &Settings) {
            if self.lib_dialog.is_none() {
                return;
            }
            let ctx = ui.ctx().clone();
            let full = ctx.content_rect();
            egui::Area::new(ui.scope_id().with("lib-dialog-layer"))
                .order(egui::Order::Foreground)
                .fixed_pos(full.min)
                .show(&ctx, |ui| {
                    ui.set_min_size(full.size());
                    self.lib_dialog_inner(ui, area, s);
                });
        }

        fn lib_dialog_inner(&mut self, ui: &mut Ui, area: Rect, s: &Settings) {
            let Some(dlg) = self.lib_dialog.as_mut() else { return };
            let p = pal();
            let (title, hint_txt, text, err, opened) = match dlg {
                LibDialog::Rename { text, err, opened, .. } => ("Rename", "New name (the file is renamed too)", text, err, *opened),
                LibDialog::NewCategory { text, err, opened, .. } => ("New collection", "Name, e.g. Funny, Wins, Fails", text, err, *opened),
                LibDialog::RenameCategory { text, err, opened, .. } => ("Rename collection", "New collection name", text, err, *opened),
            };
            let pt = ui.painter().clone();
            let full = ui.ctx().content_rect();
            let bg = ui.interact(full, ui.scope_id().with("libdlg-bg"), Sense::click());
            pt.rect_filled(full, CornerRadius::ZERO, alpha(Color32::BLACK, 0.55));
            let r = Rect::from_center_size(area.center() - vec2(0.0, 60.0), vec2(420.0, if err.is_some() { 196.0 } else { 172.0 }));
            pt.rect_filled(r, CornerRadius::same(14), p.panel2);
            pt.rect_stroke(r, CornerRadius::same(14), Stroke::new(1.0, p.line2), StrokeKind::Inside);
            pt.text(r.min + vec2(22.0, 30.0), Align2::LEFT_CENTER, title, semibold(17.0), p.text);
            let mut submit = false;
            let mut cancel = bg.clicked();
            let te_r = Rect::from_min_size(r.min + vec2(22.0, 56.0), vec2(r.width() - 44.0, 40.0));
            pt.rect_filled(te_r, CornerRadius::same(9), p.panel);
            pt.rect_stroke(te_r, CornerRadius::same(9), Stroke::new(1.0, p.accent), StrokeKind::Inside);
            ui.scope_builder(UiBuilder::new().max_rect(te_r.shrink2(vec2(12.0, 9.0))), |ui| {
                let te = ui.add(egui::TextEdit::singleline(text).hint_text(hint_txt).frame(egui::Frame::NONE).desired_width(f32::INFINITY).font(body(14.0)));
                if opened.elapsed() < Duration::from_millis(150) {
                    te.request_focus();
                }
                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    submit = true;
                }
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    cancel = true;
                }
            });
            if let Some(e) = err.as_ref() {
                pt.text(pos2(r.left() + 22.0, te_r.bottom() + 16.0), Align2::LEFT_CENTER, e, body(12.5), p.warn);
            }
            let btn_y = r.bottom() - 42.0;
            ui.scope_builder(UiBuilder::new().max_rect(Rect::from_min_max(pos2(r.left() + 22.0, btn_y), pos2(r.right() - 22.0, btn_y + 30.0))).layout(Layout::right_to_left(Align::Center)), |ui| {
                if cta(ui, "Save").clicked() {
                    submit = true;
                }
                ui.add_space(8.0);
                if button(ui, "Cancel").clicked() {
                    cancel = true;
                }
            });
            if cancel {
                self.lib_dialog = None;
                return;
            }
            if !submit {
                return;
            }
            let bases = [s.clips_dir.as_path(), s.shots_dir.as_path()];
            let res: Result<String, String> = match self.lib_dialog.as_ref().unwrap() {
                LibDialog::Rename { path, text, .. } => library::rename_file(path, text).map(|np| {
                    if self.viewer.as_ref().is_some_and(|v| &v.path == path) {
                        self.viewer = None;
                    }
                    np.file_stem().map(|x| x.to_string_lossy().to_string()).unwrap_or_default()
                }),
                LibDialog::NewCategory { move_item, text, .. } => {
                    let base = if self.lib_tab == Some(Kind::Shot) { &s.shots_dir } else { &s.clips_dir };
                    library::create_category(base, text).and_then(|c| match move_item {
                        Some(pth) => library::move_to_category(pth, base, Some(&c)).map(|_| c),
                        None => Ok(c),
                    })
                }
                LibDialog::RenameCategory { old, text, .. } => library::rename_category(&bases, old, text).inspect(|n| {
                    if self.lib_cat.as_deref() == Some(old.as_str()) {
                        self.lib_cat = Some(n.clone());
                    }
                }),
            };
            match res {
                Ok(name) => {
                    if matches!(self.lib_dialog, Some(LibDialog::NewCategory { move_item: None, .. })) {
                        self.lib_cat = Some(name);
                    }
                    self.lib_dialog = None;
                    self.library.rescan(&s.clips_dir, &s.shots_dir);
                }
                Err(e) => match self.lib_dialog.as_mut().unwrap() {
                    LibDialog::Rename { err, .. } | LibDialog::NewCategory { err, .. } | LibDialog::RenameCategory { err, .. } => *err = Some(e),
                },
            }
        }

        // ------------------------------------------------------------------ editor

        fn page_editor(&mut self, ui: &mut Ui, main: Rect) {
            let p = pal();
            let body_r = main; // the clip's name is in the top bar
            match self.editor.as_mut() {
                Some(e) => {
                    let mut close = false;
                    ui.scope_builder(UiBuilder::new().max_rect(body_r), |ui| close = e.ui(ui));
                    if close {
                        e.stop();
                        self.go(Page::Library);
                    }
                }
                None => {
                    let r = Rect::from_min_size(body_r.min, vec2(body_r.width(), 260.0));
                    let pt = ui.painter();
                    card(pt, r);
                    let msg = self.editor_err.clone().unwrap_or_else(|| "No clip open".into());
                    draw_icon(pt, Icon::Editor, r.center() - vec2(0.0, 44.0), p.dim, 1.4);
                    pt.text(r.center() - vec2(0.0, 2.0), Align2::CENTER_CENTER, msg, semibold(18.0), p.text);
                    pt.text(r.center() + vec2(0.0, 24.0), Align2::CENTER_CENTER, "Hover a clip in the Library and press Edit.", body(13.5), p.muted);
                }
            }
        }

        // ------------------------------------------------------------------ settings

        fn page_settings(&mut self, ui: &mut Ui, main: Rect, stats: &Stats) {
            let mut s = self.core.settings();
            let before = s.clone();

            let mut rebind_ended = false;
            if let Some((which, cap)) = self.rebinding.as_mut() {
                if let Some(res) = cap.poll() {
                    rebind_ended = true;
                    if let Some(k) = res {
                        match which {
                            Which::Clip => s.clip_key = k,
                            Which::Shot => s.shot_key = k,
                            Which::Rec => s.record_key = k,
                        }
                    }
                    self.rebinding = None;
                }
            }
            // left: sections (like the reference's sidebar lists)
            let p = pal();
            let side = Rect::from_min_max(main.min, pos2(main.left() + 208.0, main.bottom()));
            let sections: [(&'static str, Icon, &str); 9] = [
                ("Appearance", Icon::Palette, "Theme"),
                ("Hotkeys", Icon::Key, "Keys and snip"),
                ("Capture", Icon::Stream, "Quality and frame rate"),
                ("Games", Icon::Gamepad, "Detection"),
                ("Audio", Icon::Audio, "Tracks"),
                ("Encoder", Icon::Chip, "GPU encoder"),
                ("Saving & editing", Icon::Folder, "Folders, blending"),
                ("Social", Icon::User, "Account and storage"),
                ("General", Icon::Settings, "Updates, startup"),
            ];
            // search box
            let sr = Rect::from_min_size(side.min, vec2(side.width(), 36.0));
            let sid = ui.scope_id().with("settings-search");
            let focused = ui.ctx().memory(|m| m.has_focus(sid));
            ui.painter().rect_filled(sr, CornerRadius::same(10), p.panel2);
            if focused {
                ui.painter().rect_stroke(sr, CornerRadius::same(10), Stroke::new(1.0, p.hot), StrokeKind::Inside);
            }
            draw_icon(ui.painter(), Icon::Search, pos2(sr.left() + 18.0, sr.center().y), p.muted, 0.7);
            let te = Rect::from_min_max(pos2(sr.left() + 34.0, sr.center().y - 10.0), pos2(sr.right() - 12.0, sr.center().y + 10.0));
            ui.scope_builder(UiBuilder::new().max_rect(te), |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.settings_query)
                        .id(sid)
                        .frame(egui::Frame::NONE)
                        .hint_text(egui::RichText::new("Search settings").color(p.dim))
                        .font(body(13.5))
                        .desired_width(te.width()),
                );
            });
            let query = self.settings_query.trim().to_lowercase();
            let mut y = sr.bottom() + 14.0;
            for (name, icon, _) in sections {
                let r = Rect::from_min_size(pos2(side.left(), y), vec2(side.width(), 40.0));
                let resp = ui.interact(r, ui.scope_id().with(("set-sec", name)), Sense::click());
                let on = self.settings_section == name && query.is_empty();
                if on {
                    ui.painter().rect_filled(r, CornerRadius::same(9), p.panel3);
                } else if resp.hovered() {
                    ui.painter().rect_filled(r, CornerRadius::same(9), alpha(p.panel3, 0.55));
                }
                let col = if on || resp.hovered() { p.text } else { p.muted };
                draw_icon(ui.painter(), icon, pos2(r.left() + 20.0, r.center().y), if on { p.hot } else { col }, 0.66);
                ui.painter().text(pos2(r.left() + 40.0, r.center().y), Align2::LEFT_CENTER, name, if on { semibold(14.5) } else { body(14.5) }, col);
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    self.settings_section = name;
                    self.settings_query.clear();
                }
                y += 42.0;
            }
            // right: that section, or every matching setting while searching
            // (a settings row is hard to follow across a very wide window)
            let left = side.right() + 28.0;
            let body_r = Rect::from_min_max(pos2(left, main.top()), pos2((main.right() + 14.0).min(left + 960.0), main.bottom()));
            if query.is_empty() {
                SETTINGS_SECTION.with(|c| c.set(self.settings_section));
            } else {
                // counting pass (invisible, disabled): which sections have matching rows
                SETTINGS_QUERY.with(|q| *q.borrow_mut() = query.clone());
                SETTINGS_COUNTS.with(|c| c.borrow_mut().clear());
                SETTINGS_COUNTING.with(|c| c.set(true));
                let mut scratch = s.clone();
                let mut hidden = ui.new_child(UiBuilder::new().max_rect(body_r).invisible());
                self.settings_body(&mut hidden, body_r.width() - 14.0, &mut scratch, stats);
                SETTINGS_COUNTING.with(|c| c.set(false));
            }
            let any = query.is_empty() || SETTINGS_COUNTS.with(|c| c.borrow().values().any(|n| *n > 0));
            ui.scope_builder(UiBuilder::new().max_rect(body_r), |ui| {
                egui::ScrollArea::vertical().id_salt((self.settings_section, query.is_empty())).auto_shrink([false, false]).show(ui, |ui| {
                    let w = ui.available_width() - 14.0;
                    if any {
                        self.settings_body(ui, w, &mut s, stats);
                    } else {
                        ui.add_space(60.0);
                        ui.vertical_centered(|ui| {
                            ui.label(egui::RichText::new(format!("No settings match \"{}\"", self.settings_query.trim())).font(semibold(16.0)).color(p.text));
                            ui.label(egui::RichText::new("Try another word, like fps, sound, discord or folder.").font(body(13.5)).color(p.muted));
                        });
                    }
                    ui.add_space(30.0);
                });
            });
            SETTINGS_SECTION.with(|c| c.set(""));
            SETTINGS_QUERY.with(|q| q.borrow_mut().clear());
            if s != before {
                self.core.apply(s);
            }
            if rebind_ended {
                crate::hotkeys::suspend(false);
            }
        }

        fn settings_body(&mut self, ui: &mut Ui, w: f32, s: &mut Settings, stats: &Stats) {
            let p = pal();
            // ---------------- appearance first: it's the fun one
            panel(ui, w, Icon::Palette, "Appearance", "Theme", |ui, w| {
                // three rows of five
                let per_row = 5usize;
                let n = per_row as f32;
                let gap = 14.0;
                let cw = (w - 44.0 - gap * (n - 1.0)) / n;
                for (ri, chunk) in ThemeId::ALL.chunks(per_row).enumerate() {
                    if ri > 0 {
                        ui.add_space(gap);
                    }
                    ui.horizontal(|ui| {
                        ui.add_space(22.0);
                        ui.spacing_mut().item_spacing.x = gap;
                        for &t in chunk {
                            if theme_card(ui, t, s.theme == t, cw).clicked() {
                                s.theme = t;
                            }
                        }
                    });
                }
                ui.add_space(20.0);

                // ---------------- Custom Theme Studio with interactive HSV Color Circle
                if !SETTINGS_COUNTING.with(|c| c.get()) {
                    let wheel_tex = self.color_wheel.get_or_insert_with(|| build_color_wheel_texture(ui.ctx())).clone();
                    let box_w = w - 44.0;
                    let studio_h = 264.0;
                    ui.horizontal(|ui| {
                        ui.add_space(22.0);
                        let (sr, _) = ui.allocate_exact_size(vec2(box_w, studio_h), Sense::hover());
                        let pt = ui.painter().clone();
                        pt.rect_filled(sr, CornerRadius::same(14), p.bg2);
                        pt.rect_stroke(sr, CornerRadius::same(14), Stroke::new(1.0, if s.theme == ThemeId::Custom { alpha(p.accent, 0.42) } else { p.line }), StrokeKind::Inside);

                        // Left: HSV Color Circle inside a subtle soft well
                        let wheel_d = 184.0;
                        let wheel_c = pos2(sr.left() + 26.0 + wheel_d * 0.5, sr.center().y);
                        let wheel_r = Rect::from_center_size(wheel_c, vec2(wheel_d, wheel_d));
                        let target_rgb = if self.custom_target == 0 { &mut s.custom_theme.accent } else { &mut s.custom_theme.surface };
                        let (mut h, mut sat, mut val) = rgb_to_hsv(*target_rgb);
                        if self.custom_target == 1 && val < 0.55 {
                            val = 0.85;
                        }
                        let cur_c = Color32::from_rgb(target_rgb[0], target_rgb[1], target_rgb[2]);
                        // Soft ambient halo behind the wheel matching the active color
                        pt.circle_filled(wheel_c, wheel_d * 0.5 + 8.0, alpha(cur_c, 0.06));
                        let v_tint = (val.clamp(0.22, 1.0) * 255.0).round() as u8;
                        pt.image(
                            wheel_tex.id(),
                            wheel_r,
                            Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
                            Color32::from_rgb(v_tint, v_tint, v_tint),
                        );
                        pt.circle_stroke(wheel_c, wheel_d * 0.5, Stroke::new(1.5, alpha(Color32::WHITE, 0.14)));

                        let wresp = ui.interact(wheel_r.expand(6.0), ui.scope_id().with("custom-color-wheel"), Sense::click_and_drag());
                        let mut edited = false;
                        if wresp.is_pointer_button_down_on() || wresp.dragged() {
                            if let Some(pos) = ui.ctx().pointer_interact_pos() {
                                let d = pos - wheel_c;
                                let rad = wheel_d * 0.5 - 2.0;
                                let dist = (d.length() / rad).clamp(0.0, 1.0);
                                let ang = d.y.atan2(d.x).rem_euclid(std::f32::consts::TAU) / std::f32::consts::TAU;
                                h = ang;
                                sat = dist;
                                let new_rgb = hsv_to_rgb(h, sat, val.max(0.28));
                                if new_rgb != *target_rgb {
                                    *target_rgb = new_rgb;
                                    self.custom_hex = format!("#{:02X}{:02X}{:02X}", new_rgb[0], new_rgb[1], new_rgb[2]);
                                    edited = true;
                                }
                            }
                        }
                        wresp.on_hover_cursor(egui::CursorIcon::Crosshair);

                        // Handle dot on the wheel
                        let ang = h * std::f32::consts::TAU;
                        let rad = (wheel_d * 0.5 - 2.0) * sat;
                        let knob = wheel_c + vec2(ang.cos() * rad, ang.sin() * rad);
                        let cur_c = Color32::from_rgb(target_rgb[0], target_rgb[1], target_rgb[2]);
                        pt.circle_filled(knob, 10.0, alpha(Color32::BLACK, 0.72));
                        pt.circle_filled(knob, 7.8, Color32::WHITE);
                        pt.circle_filled(knob, 5.2, cur_c);

                        // Subtle vertical divider between wheel and controls
                        let div_x = wheel_r.right() + 26.0;
                        pt.line_segment([pos2(div_x, sr.top() + 18.0), pos2(div_x, sr.bottom() - 18.0)], Stroke::new(1.0, p.line));

                        // Right: controls laid out explicitly TOP-DOWN (never inherits horizontal!)
                        let rx = div_x + 24.0;
                        let rw = (sr.right() - 22.0 - rx).max(240.0);
                        let ctrl_r = Rect::from_min_max(pos2(rx, sr.top() + 18.0), pos2(sr.right() - 22.0, sr.bottom() - 16.0));
                        ui.scope_builder(UiBuilder::new().max_rect(ctrl_r).layout(Layout::top_down(Align::LEFT)), |ui| {
                            ui.spacing_mut().item_spacing = vec2(8.0, 0.0);

                            // Row 1: Title + Active pill on left, Accent/Background segmented switcher on right
                            ui.horizontal(|ui| {
                                ui.set_height(36.0);
                                ui.label(egui::RichText::new("Custom theme").font(semibold(15.5)).color(p.text));
                                if s.theme == ThemeId::Custom {
                                    let (ar, _) = ui.allocate_exact_size(vec2(52.0, 20.0), Sense::hover());
                                    ui.painter().rect_filled(ar, CornerRadius::same(10), alpha(p.accent, 0.16));
                                    ui.painter().rect_stroke(ar, CornerRadius::same(10), Stroke::new(1.0, alpha(p.accent, 0.35)), StrokeKind::Inside);
                                    ui.painter().text(ar.center(), Align2::CENTER_CENTER, "Active", semibold(10.5), p.hot);
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let prev_target = self.custom_target;
                                    segmented(ui, &mut self.custom_target, &[(0u8, "Accent"), (1u8, "Background")], 92.0);
                                    if self.custom_target != prev_target {
                                        let c = if self.custom_target == 0 { s.custom_theme.accent } else { s.custom_theme.surface };
                                        self.custom_hex = format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2]);
                                    }
                                });
                            });
                            ui.add_space(10.0);

                            // Row 2: Color swatch + full unclipped #RRGGBB hex input + RGB caption on left, Random/Reset on right
                            ui.horizontal(|ui| {
                                ui.set_height(32.0);
                                let active_rgb = if self.custom_target == 0 { s.custom_theme.accent } else { s.custom_theme.surface };
                                let (sw_r, _) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::hover());
                                ui.painter().rect_filled(sw_r, CornerRadius::same(7), Color32::from_rgb(active_rgb[0], active_rgb[1], active_rgb[2]));
                                ui.painter().rect_stroke(sw_r, CornerRadius::same(7), Stroke::new(1.0, alpha(Color32::WHITE, 0.18)), StrokeKind::Inside);

                                let hex_id = ui.scope_id().with("custom-hex-in");
                                let hex_focused = ui.ctx().memory(|m| m.has_focus(hex_id));
                                if !hex_focused {
                                    self.custom_hex = format!("#{:02X}{:02X}{:02X}", active_rgb[0], active_rgb[1], active_rgb[2]);
                                }
                                let hex_resp = ui.add(
                                    egui::TextEdit::singleline(&mut self.custom_hex)
                                        .id(hex_id)
                                        .desired_width(92.0)
                                        .font(mono(13.0)),
                                );
                                if hex_resp.changed() {
                                    if let Some(parsed) = parse_hex_rgb(&self.custom_hex) {
                                        if self.custom_target == 0 {
                                            s.custom_theme.accent = parsed;
                                        } else {
                                            s.custom_theme.surface = parsed;
                                        }
                                        edited = true;
                                    }
                                }
                                if rw > 420.0 {
                                    ui.label(
                                        egui::RichText::new(format!("RGB {}, {}, {}", active_rgb[0], active_rgb[1], active_rgb[2]))
                                            .font(mono(11.5))
                                            .color(p.dim),
                                    );
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if button(ui, "Reset").clicked() {
                                        s.custom_theme = crate::settings::CustomTheme::default();
                                        let c = if self.custom_target == 0 { s.custom_theme.accent } else { s.custom_theme.surface };
                                        self.custom_hex = format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2]);
                                        edited = true;
                                    }
                                    if button(ui, "Random").clicked() {
                                        let seed = (ui.input(|i| i.time) * 10000.0) as u64 ^ 0x9e37_79b9_7f4a_7c15;
                                        let rh = ((seed.wrapping_mul(6364136223846793005) >> 32) % 360) as f32 / 360.0;
                                        let rs = 0.62 + (((seed >> 16) % 32) as f32 / 100.0);
                                        let rv = 0.88 + (((seed >> 8) % 12) as f32 / 100.0);
                                        let acc = hsv_to_rgb(rh, rs, rv);
                                        s.custom_theme.accent = acc;
                                        s.custom_theme.surface = acc;
                                        let c = if self.custom_target == 0 { s.custom_theme.accent } else { s.custom_theme.surface };
                                        self.custom_hex = format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2]);
                                        edited = true;
                                    }
                                });
                            });
                            ui.add_space(12.0);

                            // Crisp full-width sliders
                            let label_w = 96.0;
                            let pct_w = 42.0;
                            let slider_w = (rw - label_w - pct_w - 20.0).max(120.0);
                            let draw_slider = |ui: &mut Ui, label: &str, val_txt: String, v: &mut f32, lo: f32, hi: f32, col_start: Color32, col_end: Color32| -> bool {
                                let mut ch = false;
                                ui.horizontal(|ui| {
                                    ui.set_height(28.0);
                                    let (lr, _) = ui.allocate_exact_size(vec2(label_w, 28.0), Sense::hover());
                                    ui.painter().text(lr.left_center(), Align2::LEFT_CENTER, label, body(12.5), p.muted);
                                    let (r, resp) = ui.allocate_exact_size(vec2(slider_w, 28.0), Sense::click_and_drag());
                                    let track = Rect::from_center_size(r.center(), vec2(slider_w - 14.0, 6.0));
                                    if resp.is_pointer_button_down_on() || resp.dragged() {
                                        if let Some(pos) = ui.ctx().pointer_interact_pos() {
                                            let t = ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0);
                                            let nv = lo + t * (hi - lo);
                                            if (nv - *v).abs() > 0.002 {
                                                *v = nv;
                                                ch = true;
                                            }
                                        }
                                    }
                                    let t = ((*v - lo) / (hi - lo)).clamp(0.0, 1.0);
                                    let spt = ui.painter();
                                    spt.rect_filled(track, CornerRadius::same(3), col_start);
                                    let fill_r = Rect::from_min_max(track.min, pos2(track.left() + track.width() * t, track.bottom()));
                                    spt.rect_filled(fill_r, CornerRadius::same(3), col_end);
                                    spt.rect_stroke(track, CornerRadius::same(3), Stroke::new(1.0, alpha(Color32::WHITE, 0.07)), StrokeKind::Inside);
                                    let kx = track.left() + track.width() * t;
                                    if resp.hovered() || resp.dragged() {
                                        spt.circle_filled(pos2(kx, track.center().y), 11.5, alpha(col_end, 0.24));
                                    }
                                    spt.circle_filled(pos2(kx, track.center().y), 7.0, Color32::WHITE);
                                    spt.circle_stroke(pos2(kx, track.center().y), 7.0, Stroke::new(1.2, p.bg));
                                    resp.on_hover_cursor(egui::CursorIcon::Grab);
                                    let (pr, _) = ui.allocate_exact_size(vec2(pct_w, 28.0), Sense::hover());
                                    ui.painter().text(pr.right_center(), Align2::RIGHT_CENTER, val_txt, mono(12.0), p.muted);
                                });
                                ch
                            };

                            // 1) Brightness
                            let mut bright = val.clamp(0.25, 1.0);
                            let full_hue = hsv_to_rgb(h, sat, 1.0);
                            if draw_slider(
                                ui,
                                "Brightness",
                                format!("{}%", (bright * 100.0).round() as u32),
                                &mut bright,
                                0.25,
                                1.0,
                                p.panel3,
                                Color32::from_rgb(full_hue[0], full_hue[1], full_hue[2]),
                            ) {
                                let nr = hsv_to_rgb(h, sat, bright);
                                if self.custom_target == 0 {
                                    s.custom_theme.accent = nr;
                                } else {
                                    s.custom_theme.surface = nr;
                                }
                                self.custom_hex = format!("#{:02X}{:02X}{:02X}", nr[0], nr[1], nr[2]);
                                edited = true;
                            }
                            ui.add_space(4.0);

                            // 2) Surface tint
                            let mut tint = s.custom_theme.tint.clamp(0.0, 1.0);
                            let s_col = Color32::from_rgb(s.custom_theme.surface[0], s.custom_theme.surface[1], s.custom_theme.surface[2]);
                            if draw_slider(
                                ui,
                                "Surface tint",
                                format!("{}%", (tint * 100.0).round() as u32),
                                &mut tint,
                                0.0,
                                1.0,
                                p.panel3,
                                mix(p.panel3, s_col, 0.78),
                            ) {
                                s.custom_theme.tint = tint;
                                edited = true;
                            }
                            ui.add_space(4.0);

                            // 3) Surface shade (OLED -> graphite)
                            let mut lift = s.custom_theme.lift.clamp(0.0, 1.0);
                            if draw_slider(
                                ui,
                                "Surface shade",
                                format!("{}%", (lift * 100.0).round() as u32),
                                &mut lift,
                                0.0,
                                1.0,
                                Color32::from_rgb(10, 10, 12),
                                Color32::from_rgb(104, 104, 114),
                            ) {
                                s.custom_theme.lift = lift;
                                edited = true;
                            }
                            ui.add_space(12.0);

                            // Row 6: Live palette preview swatches + Match accent action
                            ui.horizontal(|ui| {
                                ui.set_height(26.0);
                                set_custom(s.custom_theme);
                                let cp = palette(ThemeId::Custom);
                                ui.label(egui::RichText::new("Palette").font(body(12.0)).color(p.dim));
                                ui.add_space(4.0);
                                for (lbl, col) in [("Background", cp.bg), ("Panel", cp.panel), ("Card", cp.panel2), ("Accent", cp.accent), ("Secondary", cp.accent2)] {
                                    let (pr, presp) = ui.allocate_exact_size(vec2(24.0, 20.0), Sense::hover());
                                    ui.painter().rect_filled(pr, CornerRadius::same(5), col);
                                    ui.painter().rect_stroke(pr, CornerRadius::same(5), Stroke::new(1.0, alpha(Color32::WHITE, 0.14)), StrokeKind::Inside);
                                    presp.on_hover_text(lbl);
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if s.custom_theme.surface != s.custom_theme.accent && link(ui, "Match background to accent", p.muted).clicked() {
                                        s.custom_theme.surface = s.custom_theme.accent;
                                        if self.custom_target == 1 {
                                            let c = s.custom_theme.surface;
                                            self.custom_hex = format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2]);
                                        }
                                        edited = true;
                                    }
                                });
                            });
                        });

                        if edited {
                            s.theme = ThemeId::Custom;
                            set_custom(s.custom_theme);
                            set_theme(ThemeId::Custom);
                        }
                    });
                }
                ui.add_space(18.0);
            });

            panel(ui, w, Icon::Key, "Hotkeys", "Works in fullscreen games", |ui, w| {
                let listening = self.rebinding.as_ref().map(|r| r.0);
                let mut start = None;
                row(ui, w, "Save clip", "Click to rebind. Esc cancels. Any key works, even PrtSc or F13.", false, |ui| {
                    if keycaps(ui, &s.clip_key.parts(), listening == Some(Which::Clip)).clicked() {
                        start = Some(Which::Clip);
                    }
                });
                row(ui, w, "Win+Shift+S opens Ferrocap Snip", "Replaces Windows' Snipping Tool: region, window or screen, with drawing tools.", false, |ui| {
                    toggle(ui, &mut s.snip_override);
                });
                row(ui, w, "Win+Shift+S: copy only", "Skip the editor: the snip goes straight to your clipboard.", false, |ui| {
                    toggle(ui, &mut s.snip_copy_only);
                });
                row(ui, w, "Edit after F9 screenshots", "Opens each F9 screenshot in the editor. Off is better mid-game.", false, |ui| {
                    toggle(ui, &mut s.shot_editor);
                });
                row(ui, w, "Screenshot", "Lossless PNG, saved and copied to the clipboard.", false, |ui| {
                    if keycaps(ui, &s.shot_key.parts(), listening == Some(Which::Shot)).clicked() {
                        start = Some(Which::Shot);
                    }
                });
                row(ui, w, "Start / stop recording", "Records the screen until you press it again. Saved to the Recordings collection.", true, |ui| {
                    if keycaps(ui, &s.record_key.parts(), listening == Some(Which::Rec)).clicked() {
                        start = Some(Which::Rec);
                    }
                });
                if let Some(wh) = start {
                    crate::hotkeys::suspend(true);
                    self.rebinding = Some((wh, sys::KeyCapture::new()));
                }
                if let Some(e) = self.core.hotkey_error.lock().unwrap().clone() {
                    ui.horizontal(|ui| {
                        ui.add_space(22.0);
                        ui.label(egui::RichText::new(format!("{e}. Pick a different key.")).font(body(13.0)).color(p.warn));
                    });
                    ui.add_space(10.0);
                }
            });

            panel(ui, w, Icon::Stream, "Capture", "The graphics card does the recording", |ui, w| {
                let mons = sys::monitors();
                let mon = mons.get(s.monitor as usize).copied().unwrap_or(mons[0]);
                let est = s.buffer_bytes(mon.w as u32, mon.h as u32);
                row(ui, w, "Buffer length", &format!("About {} of RAM. Nothing is written to disk until you save.", sys::human_bytes(est)), false, |ui| {
                    // fixed-width value cell, so the slider never shifts while you drag it
                    let (vr, _) = ui.allocate_exact_size(vec2(84.0, 28.0), Sense::hover());
                    ui.painter().text(
                        vr.right_center(),
                        Align2::RIGHT_CENTER,
                        secs_short(s.buffer_secs),
                        display(22.0),
                        if est > 2_000_000_000 { p.warn } else { p.text },
                    );
                    let mut idx = BUFFER_STEPS.iter().position(|&v| v == s.buffer_secs).unwrap_or(4);
                    if step_slider(ui, &mut idx, BUFFER_STEPS.len(), 280.0) {
                        s.buffer_secs = BUFFER_STEPS[idx];
                    }
                });
                let auto_kb = s.auto_video_kbps(mon.w as u32, mon.h as u32);
                let kb = s.video_kbps(mon.w as u32, mon.h as u32);
                let q_desc = if s.bitrate_mbps == 0 {
                    format!("H.264 at {:.0} Mb/s for {}×{}.", kb as f32 / 1000.0, mon.w, mon.h)
                } else {
                    format!("Encoder preset (using custom {} Mb/s bitrate below).", s.bitrate_mbps)
                };
                row(ui, w, "Quality", &q_desc, false, |ui| {
                    let opts: Vec<(Quality, &str)> = Quality::ALL.iter().map(|q| (*q, q.name())).collect();
                    segmented(ui, &mut s.quality, &opts, 82.0);
                });
                let br_desc = if s.bitrate_mbps == 0 {
                    format!("Auto ({:.0} Mb/s for {}×{} at {} fps). Drag right for sharper clips, left for smaller files.", auto_kb as f32 / 1000.0, mon.w, mon.h, s.fps)
                } else {
                    format!("Custom target ({} Mb/s, peak {} Mb/s). Higher is sharper; lower uses less RAM and disk.", s.bitrate_mbps, s.bitrate_mbps * 3 / 2)
                };
                row(ui, w, "Bitrate", &br_desc, false, |ui| {
                    let (vr, _) = ui.allocate_exact_size(vec2(96.0, 28.0), Sense::hover());
                    let (lbl, col) = if s.bitrate_mbps == 0 {
                        ("Auto".to_string(), p.hot)
                    } else {
                        (format!("{} Mb/s", s.bitrate_mbps), if est > 2_000_000_000 { p.warn } else { p.text })
                    };
                    ui.painter().text(vr.right_center(), Align2::RIGHT_CENTER, lbl, display(18.0), col);
                    let mut idx = BITRATE_STEPS.iter().position(|&v| v == s.bitrate_mbps).unwrap_or(0);
                    if step_slider(ui, &mut idx, BITRATE_STEPS.len(), 280.0) {
                        s.bitrate_mbps = BITRATE_STEPS[idx];
                    }
                });
                row(ui, w, "Frame rate", "Higher is smoother. 240 gives the best motion blur (needs a strong GPU).", false, |ui| {
                    let labels: Vec<String> = FPS_STEPS.iter().map(|f| f.to_string()).collect();
                    let opts: Vec<(u32, &str)> = FPS_STEPS.iter().zip(&labels).map(|(f, l)| (*f, l.as_str())).collect();
                    segmented(ui, &mut s.fps, &opts, 54.0);
                });
                if mons.len() > 1 {
                    row(ui, w, "Display", "Which monitor to record in display mode.", false, |ui| {
                        let labels: Vec<String> = (0..mons.len()).map(|i| format!("{}", i + 1)).collect();
                        let opts: Vec<(u32, &str)> = labels.iter().enumerate().map(|(i, l)| (i as u32, l.as_str())).collect();
                        segmented(ui, &mut s.monitor, &opts, 48.0);
                    });
                }
                row(ui, w, "Stretch to 16:9", "For stretched resolutions like 1440×1080: clips play back stretched, just like in game. Lossless.", false, |ui| {
                    toggle(ui, &mut s.stretch_169);
                });
                row(ui, w, "Record mouse cursor", "Hide it if your game draws its own crosshair.", true, |ui| {
                    toggle(ui, &mut s.show_cursor);
                });
            });

            let det = procs::state().lock().unwrap().clone();
            panel(ui, w, Icon::Gamepad, "Games", &det.game.as_ref().map(|g| format!("Detected: {}", g.name)).unwrap_or_else(|| "No game running".into()), |ui, w| {
                row(ui, w, "Capture", "Auto clips the game's own window (works in fullscreen), and the whole screen when no game runs.", false, |ui| {
                    segmented(ui, &mut s.source, &[(Source::Game, "Auto"), (Source::Display, "Whole screen")], 120.0);
                });
                row(ui, w, "Only buffer while a game is running", "Zero work while you're on the desktop. Starts when Roblox, Minecraft & co. open.", false, |ui| {
                    toggle(ui, &mut s.game_only);
                });
                row(ui, w, "Add a game", "Not detected? Pick its window here. Fullscreen apps are detected automatically too.", s.extra_games.is_empty(), |ui| {
                    let mut pick: Option<String> = None;
                    egui::ComboBox::from_id_salt("addgame")
                        .selected_text(egui::RichText::new("Choose a running app").font(body(13.0)))
                        .width(250.0)
                        .show_ui(ui, |ui| {
                            for a in &det.apps {
                                let label = format!("{}  ·  {}", procs::pretty_exe(&a.exe), truncate(ui, &a.title, &body(12.0), 160.0));
                                if ui.selectable_label(false, label).clicked() {
                                    pick = Some(a.exe.clone());
                                }
                            }
                        });
                    if let Some(e) = pick {
                        if !s.extra_games.contains(&e) {
                            s.extra_games.push(e);
                        }
                    }
                });
                let mut remove = None;
                let n = s.extra_games.len();
                for (i, g) in s.extra_games.iter().enumerate() {
                    row(ui, w, &procs::pretty_exe(g), g, i + 1 == n, |ui| {
                        if button(ui, "Remove").clicked() {
                            remove = Some(i);
                        }
                    });
                }
                if let Some(i) = remove {
                    s.extra_games.remove(i);
                }
            });

            panel(ui, w, Icon::Audio, "Audio", "Every source on its own track", |ui, w| {
                row(ui, w, "System audio", "Everything you hear. Saved as the main track.", false, |ui| {
                    toggle(ui, &mut s.desktop_audio);
                });
                row(ui, w, "Microphone", "Your voice, on its own track. With system audio on, track 1 becomes a Mix of both.", false, |ui| {
                    toggle(ui, &mut s.mic);
                });
                if s.mic {
                    let mics = self.mics.get_or_insert_with(crate::audio::mic_devices).clone();
                    row(ui, w, "Mic device", "Which input to record.", false, |ui| {
                        let sel = s.mic_device.clone().unwrap_or_else(|| "Default microphone".into());
                        egui::ComboBox::from_id_salt("mic")
                            .selected_text(egui::RichText::new(truncate(ui, &sel, &body(13.0), 230.0)).font(body(13.0)))
                            .width(260.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut s.mic_device, None, "Default microphone");
                                for m in &mics {
                                    ui.selectable_value(&mut s.mic_device, Some(m.clone()), m);
                                }
                            });
                    });
                }
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    ui.label(
                        egui::RichText::new("App tracks. You can mute any of these later in the editor.")
                            .font(body(13.0))
                            .color(p.muted),
                    );
                });
                ui.add_space(4.0);
                let mut remove = None;
                let live: Vec<(String, bool)> = stats.info.levels.iter().map(|l| (l.name.clone(), l.live.load(Ordering::Relaxed))).collect();
                for (i, a) in s.app_tracks.iter_mut().enumerate() {
                    let running = live.iter().any(|(n, l)| n == &a.label && *l);
                    let desc = if a.exe == GAME {
                        "Whatever game Ferrocap detects (Roblox, Minecraft, VALORANT…)".to_string()
                    } else {
                        format!("{}{}", a.exe, if running { " · running" } else { "" })
                    };
                    let is_game = a.exe == GAME;
                    row(ui, w, &a.label, &desc, false, |ui| {
                        toggle(ui, &mut a.enabled);
                        if !is_game {
                            ui.add_space(8.0);
                            if link(ui, "Remove", p.dim).clicked() {
                                remove = Some(i);
                            }
                        }
                    });
                }
                if let Some(i) = remove {
                    s.app_tracks.remove(i);
                }
                row(ui, w, "Add an app track", "Spotify, a browser, a voice app… picks up its sound only.", true, |ui| {
                    let mut pick: Option<String> = None;
                    egui::ComboBox::from_id_salt("addapp")
                        .selected_text(egui::RichText::new("Choose a running app").font(body(13.0)))
                        .width(250.0)
                        .show_ui(ui, |ui| {
                            for a in &det.apps {
                                if ui.selectable_label(false, procs::pretty_exe(&a.exe)).clicked() {
                                    pick = Some(a.exe.clone());
                                }
                            }
                        });
                    if let Some(e) = pick {
                        if !s.app_tracks.iter().any(|t| t.exe == e) {
                            s.app_tracks.push(AppTrack { label: procs::pretty_exe(&e), exe: e, enabled: true });
                        }
                    }
                });
            });

            panel(ui, w, Icon::Chip, "Encoder", "Works on NVIDIA, AMD and Intel", |ui, w| {
                let det_enc = if !stats.info.encoder.is_empty() {
                    stats.info.encoder.clone()
                } else {
                    s.encoder.clone().unwrap_or_default()
                };
                row(ui, w, "Video encoder", &format!("Auto picked {}. Force one if your GPU misbehaves.", encoder_label(&det_enc)), false, |ui| {
                    segmented(
                        ui,
                        &mut s.encoder_pref,
                        &[
                            (EncoderPref::Auto, "Auto"),
                            (EncoderPref::Nvenc, "NVENC"),
                            (EncoderPref::Amf, "AMF"),
                            (EncoderPref::Qsv, "QSV"),
                            (EncoderPref::Cpu, "CPU"),
                        ],
                        62.0,
                    );
                });
                row(ui, w, "Re-detect", "Run the GPU check again, e.g. after a driver update or new GPU.", true, |ui| {
                    if button(ui, "Re-detect now").clicked() {
                        s.encoder = None;
                        crate::engine::reset_encoder_fallbacks();
                        self.core.engine.restart();
                    }
                });
            });

            panel(ui, w, Icon::Folder, "Saving & editing", "Where things go", |ui, w| {
                for (title, is_clips) in [("Clips folder", true), ("Screenshots folder", false)] {
                    let dir = if is_clips { s.clips_dir.clone() } else { s.shots_dir.clone() };
                    row(ui, w, title, &dir.display().to_string(), false, |ui| {
                        if button(ui, "Browse").clicked() {
                            if let Some(d) = rfd::FileDialog::new().set_directory(&dir).pick_folder() {
                                if is_clips { s.clips_dir = d } else { s.shots_dir = d }
                            }
                        }
                        if button(ui, "Open").clicked() {
                            let _ = std::fs::create_dir_all(&dir);
                            sys::open_path(&dir);
                        }
                    });
                }
                row(ui, w, "Screenshot area", "Whole monitor, or just the window you're in.", false, |ui| {
                    segmented(ui, &mut s.shot_mode, &[(ShotMode::Screen, "Screen"), (ShotMode::Window, "Window")], 84.0);
                });
                row(ui, w, "Copy screenshots to clipboard", "Paste straight into Discord.", false, |ui| {
                    toggle(ui, &mut s.copy_shot);
                });
                row(ui, w, "Frame blending", "Motion blur from the frames in between. Light stays sharp, Strong is cinematic.", false, |ui| {
                    segmented(ui, &mut s.blend, &[(Blend::Off, "Off"), (Blend::Light, "Light"), (Blend::Strong, "Strong")], 70.0);
                });
                row(ui, w, "Blend output", "Original keeps your recording's smoothness. 60 / 30 trade smoothness for a film look.", false, |ui| {
                    segmented(ui, &mut s.blend_fps, &[(0, "Original"), (60, "60 fps"), (30, "30 fps")], 70.0);
                });
                row(ui, w, "Blend every saved clip", "Re-encodes each clip right after saving, in the background at low priority.", true, |ui| {
                    toggle(ui, &mut s.blend_on_save);
                });
            });

            panel(ui, w, Icon::Stream, "Social", &if s.social_user.is_empty() { "Not signed in".to_string() } else { format!("Signed in as @{}", s.social_user) }, |ui, w| {
                let mut go_social = false;
                row(ui, w, "Account", "Post clips to ferrocap.xyz/clips, with 10 free clips hosted by Ferrocap. Sign in, edit your profile and manage it on the Social page.", false, |ui| {
                    if button(ui, if s.social_user.is_empty() { "Sign in" } else { "Manage" }).clicked() {
                        go_social = true;
                    }
                });
                row(ui, w, "Show what I'm playing", "Your profile shows \"Playing Roblox\" (or whatever game Ferrocap sees) and counts your playtime per game.", false, |ui| {
                    toggle(ui, &mut s.share_playing);
                });
                row(ui, w, "Your own storage", "For more than the free clips: a free Cloudflare R2 or Backblaze B2 bucket with public access. Ferrocap uploads there itself; your keys stay on this PC (encrypted).", false, |_| {});
                let field = |ui: &mut Ui, label: &str, hint: &str, v: &mut String, secret: bool| {
                    ui.horizontal(|ui| {
                        ui.add_space(22.0);
                        let (lr, _) = ui.allocate_exact_size(vec2(130.0, 30.0), Sense::hover());
                        ui.painter().text(lr.left_center(), Align2::LEFT_CENTER, label, body(13.0), pal().muted);
                        ui.add(egui::TextEdit::singleline(v).hint_text(hint).password(secret).desired_width((w - 230.0).min(460.0)).font(body(13.0)));
                    });
                    ui.add_space(8.0);
                };
                field(ui, "Endpoint", "https://<account id>.r2.cloudflarestorage.com", &mut s.own_endpoint, false);
                field(ui, "Region", "auto (R2) or e.g. us-west-004 (B2)", &mut s.own_region, false);
                field(ui, "Bucket", "my-ferrocap-clips", &mut s.own_bucket, false);
                field(ui, "Access key ID", "", &mut s.own_access_key, false);
                let secret = self.social.secret_edit.get_or_insert_with(|| crate::social::unprotect(&s.own_secret));
                let before = secret.clone();
                field(ui, "Secret access key", "", secret, true);
                if *secret != before {
                    s.own_secret = crate::social::protect(secret);
                }
                field(ui, "Public link", "https://pub-xxxx.r2.dev", &mut s.own_public_url, false);
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    if self.social.storage_test.is_some() {
                        ui.label(egui::RichText::new("Testing…").font(body(13.0)).color(pal().muted));
                    } else if button(ui, "Test storage").clicked() {
                        self.social.storage_msg = None;
                        self.social.start_storage_test();
                    }
                    if let Some((ok, m)) = &self.social.storage_msg {
                        ui.label(egui::RichText::new(m).font(body(13.0)).color(if *ok { pal().good } else { pal().warn }));
                    }
                });
                self.social.tick(ui.ctx());
                ui.add_space(14.0);
                if go_social {
                    self.go(Page::Social);
                    self.social.view = if s.social_user.is_empty() { crate::social::View::Account } else { crate::social::View::Account };
                }
            });

            panel(ui, w, Icon::Settings, "General", &format!("Ferrocap {}", crate::release::VERSION), |ui, w| {
                let st = crate::update::status();
                let desc = match &st {
                    crate::update::Status::Idle => format!("You're on version {}.", crate::release::VERSION),
                    crate::update::Status::Checking => "Checking…".to_string(),
                    crate::update::Status::UpToDate => format!("You're up to date (version {}).", crate::release::VERSION),
                    crate::update::Status::Available { version, .. } => format!("Version {version} is available. You have {}.", crate::release::VERSION),
                    crate::update::Status::Downloading(b) => format!("Downloading the update… {:.1} MB", *b as f64 / 1e6),
                    crate::update::Status::Error(e) => e.clone(),
                };
                row(ui, w, "Updates", &desc, false, |ui| match &st {
                    crate::update::Status::Available { .. } => {
                        if primary(ui, "Update now", 130.0).clicked() {
                            crate::update::install();
                        }
                    }
                    crate::update::Status::Checking | crate::update::Status::Downloading(_) => {
                        ui.add(egui::Spinner::new().size(18.0).color(p.accent));
                    }
                    _ => {
                        if button(ui, "Check for updates").clicked() {
                            crate::update::check(true);
                        }
                    }
                });
                row(ui, w, "Update automatically", "When Ferrocap starts it installs new versions by itself (never mid-game). Off: it just tells you.", false, |ui| {
                    toggle(ui, &mut s.auto_update);
                });
                row(ui, w, "Start with Windows", "Launches quietly into the tray.", false, |ui| {
                    toggle(ui, &mut s.start_with_windows);
                });
                row(ui, w, "Start minimized", "When started with Windows, don't open this window.", false, |ui| {
                    toggle(ui, &mut s.start_minimized);
                });
                let status = crate::discord::status();
                row(ui, w, "Discord status", &format!("Shows \"Clipping Roblox\" (or whatever you play) on your profile. {status}."), false, |ui| {
                    toggle(ui, &mut s.discord_rpc);
                });
                if crate::discord::BUILTIN_APP_ID.is_empty() {
                row(ui, w, "Discord Application ID", "Make an app called Ferrocap at discord.com/developers, add the logo as \"logo\", paste its ID.", false, |ui| {
                    if button(ui, "Open portal").clicked() {
                        sys::open_path(std::path::Path::new("https://discord.com/developers/applications"));
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut s.discord_app_id)
                            .hint_text("Application ID")
                            .desired_width(190.0)
                            .font(body(13.0)),
                    );
                });
                }
                row(ui, w, "Send to Discord", "Paste a webhook link: in your Discord server, Server Settings → Integrations → Webhooks → New Webhook → Copy Webhook URL. Then use \"Send to Discord\" on any clip.", false, |ui| {
                    let ok = crate::share::webhook_ok(&s.discord_webhook);
                    if !s.discord_webhook.is_empty() && button(ui, "Clear").clicked() {
                        s.discord_webhook.clear();
                    }
                    if button(ui, "Paste").clicked() {
                        if let Ok(mut cb) = arboard::Clipboard::new() {
                            if let Ok(txt) = cb.get_text() {
                                let clean = txt.trim().trim_matches('"').trim_matches('\'').trim();
                                if !clean.is_empty() {
                                    s.discord_webhook = clean.to_string();
                                }
                            }
                        }
                    }
                    let id = ui.scope_id().with("discord-webhook-edit");
                    let focused = ui.ctx().memory(|m| m.has_focus(id));
                    ui.add(
                        egui::TextEdit::singleline(&mut s.discord_webhook)
                            .id(id)
                            .hint_text("https://discord.com/api/webhooks/…")
                            .desired_width(240.0)
                            .password(ok && !focused)
                            .font(body(13.0)),
                    );
                    if ok {
                        ui.label(egui::RichText::new("Ready").font(semibold(12.0)).color(p.good));
                    }
                });
                row(ui, w, "Discord upload limit", "Clips bigger than this are shrunk to fit before sending. 10 MB normally; 50 or 100 MB on boosted servers.", false, |ui| {
                    segmented(ui, &mut s.discord_max_mb, &[(10, "10 MB"), (50, "50 MB"), (100, "100 MB")], 70.0);
                });
                row(ui, w, "Sound on F8", "A short chirp the moment you press it, so you know it caught the moment.", false, |ui| {
                    toggle(ui, &mut s.sound);
                });
                row(ui, w, "Interface sounds", "Quiet ticks when you switch pages or click buttons in Ferrocap.", false, |ui| {
                    toggle(ui, &mut s.ui_sounds);
                });
                row(ui, w, "Saving badge", "A small badge in the corner while the clip saves. Never takes focus from your game.", true, |ui| {
                    toggle(ui, &mut s.save_hud);
                });
            });
        }

        // ------------------------------------------------------------------ tray menu

        fn tray_menu(&mut self, ctx: &egui::Context) {
            let Some(m) = self.menu.as_ref() else { return };
            let s = self.core.settings();
            let stats = self.core.engine.stats();
            let items: Vec<(&str, String, u8)> = vec![
                ("Open Ferrocap", String::new(), 0),
                ("Save clip", s.clip_key.label(), 1),
                ("Screenshot", s.shot_key.label(), 2),
                (if self.core.engine.recording_secs().is_some() { "Stop recording" } else { "Start recording" }, s.record_key.label(), 9),
                ("Snip", if s.snip_override { "Win+Shift+S".to_string() } else { String::new() }, 8),
                (if s.paused { "Resume buffering" } else { "Pause buffering" }, String::new(), 3),
                ("-", String::new(), 255),
                ("Library", String::new(), 4),
                ("Open clips folder", String::new(), 5),
                ("Settings", String::new(), 6),
                ("-", String::new(), 255),
                ("Quit Ferrocap", String::new(), 7),
            ];
            let w = 280.0;
            let h = 8.0 + items.iter().map(|i| if i.2 == 255 { 11.0 } else { 36.0 }).sum::<f32>() + 10.0;
            let pos = pos2((m.pos.x - w + 12.0).max(4.0), (m.pos.y - h - 12.0).max(4.0));
            let first = m.opened.elapsed() < Duration::from_millis(60);
            let mut action: Option<u8> = None;
            let mut close = false;
            let builder = egui::ViewportBuilder::default()
                .with_title("Ferrocap menu")
                .with_transparent(true)
                .with_decorations(false)
                .with_resizable(false)
                .with_always_on_top()
                .with_taskbar(false)
                .with_active(true)
                .with_inner_size([w, h])
                .with_position(pos);
            let _status = match &stats.state {
                State::Recording => {
                    let t = stats.held_secs as u32;
                    (format!("REC {:02}:{:02}:{:02} · {}", t / 3600, t / 60 % 60, t % 60, encoder_label(&stats.info.encoder)), pal().warn)
                }
                State::Paused => ("PAUSED".to_string(), pal().dim),
                State::WaitingForGame => ("WAITING FOR A GAME".to_string(), pal().accent2),
                _ => ("STARTING".to_string(), pal().accent2),
            };
            let mut focused_now = None;
            crate::safe_viewport(&ctx, egui::ViewportId::from_hash_of("ferrocap-tray-menu"), builder, |ui, _| {
                let p = pal();
                if first {
                    ui.ctx().send_viewport_cmd(ViewportCommand::Focus);
                }
                focused_now = ui.input(|i| i.viewport().focused);
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    close = true;
                }
                let r = ui.max_rect();
                let pt = ui.painter().clone();
                pt.rect_filled(r, CornerRadius::ZERO, Color32::from_rgb(6, 5, 5));
                pt.rect_stroke(r, CornerRadius::ZERO, Stroke::new(1.0, p.line2), StrokeKind::Inside);
                // items
                let mut y = r.top() + 8.0;
                for (label, key, id) in &items {
                    if *id == 255 {
                        pt.line_segment([pos2(r.left() + 14.0, y + 5.0), pos2(r.right() - 14.0, y + 5.0)], Stroke::new(1.0, p.line));
                        y += 11.0;
                        continue;
                    }
                    let ir = Rect::from_min_size(pos2(r.left() + 6.0, y), vec2(r.width() - 12.0, 34.0));
                    let resp = ui.interact(ir, ui.scope_id().with(("tm", *id)), Sense::click());
                    let quit = *id == 7;
                    if resp.hovered() {
                        pt.rect_filled(ir, CornerRadius::same(3), p.panel2);
                        pt.rect_filled(Rect::from_min_size(ir.min, vec2(2.0, ir.height())), CornerRadius::ZERO, if quit { p.warn } else { p.accent });
                    }
                    let col = if resp.hovered() { if quit { p.warn } else { p.text } } else { p.muted };
                    pt.text(pos2(ir.left() + 16.0, ir.center().y), Align2::LEFT_CENTER, *label, body(14.0), col);
                    if !key.is_empty() {
                        let g = pt.layout_no_wrap(key.clone(), mono_bold(11.0), p.text);
                        let kr = Rect::from_min_size(pos2(ir.right() - 12.0 - g.size().x - 14.0, ir.center().y - 10.0), vec2(g.size().x + 14.0, 20.0));
                        pt.rect_filled(kr.translate(vec2(0.0, 2.0)), CornerRadius::same(3), Color32::BLACK);
                        pt.rect_filled(kr, CornerRadius::same(3), p.panel2);
                        pt.rect_stroke(kr, CornerRadius::same(3), Stroke::new(1.0, p.line2), StrokeKind::Inside);
                        pt.galley(kr.min + vec2(7.0, 10.0 - g.size().y / 2.0), g, p.text);
                    }
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        action = Some(*id);
                    }
                    y += 36.0;
                }
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            });
            let m = self.menu.as_mut().unwrap();
            if focused_now == Some(true) {
                m.seen_focus = true;
            }
            let lost_focus = m.seen_focus && focused_now == Some(false);
            let stale = !m.seen_focus && m.opened.elapsed() > Duration::from_secs(8);
            if let Some(a) = action {
                close = true;
                let c = self.core;
                match a {
                    0 => c.request_show(),
                    1 => c.save_clip(),
                    2 => c.screenshot(),
                    3 => c.toggle_pause(),
                    4 => {
                        *c.goto.lock().unwrap() = Some(1);
                        c.request_show();
                    }
                    5 => {
                        let d = s.clips_dir.clone();
                        let _ = std::fs::create_dir_all(&d);
                        sys::open_path(&d);
                    }
                    6 => {
                        *c.goto.lock().unwrap() = Some(3);
                        c.request_show();
                    }
                    8 => crate::snip::trigger(200, false),
                    9 => c.toggle_recording(),
                    _ => c.request_quit(),
                }
            }
            if close || lost_focus || stale {
                self.menu = None;
                crate::viewport_closed(egui::ViewportId::from_hash_of("ferrocap-tray-menu"), "Ferrocap menu");
            }
        }

        // ------------------------------------------------------------------ toasts

        fn toasts(&mut self, ctx: &egui::Context) {
            const LIFE: f32 = 6.0;
            let p = pal();
            let mut toasts = self.core.toasts.lock().unwrap();
            toasts.retain(|t| t.born.elapsed().as_secs_f32() < LIFE);
            if toasts.is_empty() {
                return;
            }
            let list = toasts.clone();
            drop(toasts);
            egui::Area::new(egui::Id::unique("ferrocap-toasts"))
                .anchor(Align2::RIGHT_BOTTOM, vec2(-22.0, -22.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    for t in list.iter() {
                        let age = t.born.elapsed().as_secs_f32();
                        let appear = 1.0 - (1.0 - (age / 0.28).clamp(0.0, 1.0)).powi(3);
                        let leave = ((LIFE - age) / 0.35).clamp(0.0, 1.0);
                        ui.set_opacity(appear.min(leave));
                        let accent = match t.kind {
                            ToastKind::Clip => p.good,
                            ToastKind::Shot => p.good,
                            ToastKind::Error => p.warn,
                        };
                        ui.horizontal(|ui| {
                            // slides in from the right
                            ui.add_space((1.0 - appear) * 28.0);
                            egui::Frame::new()
                                .fill(mix(p.panel, p.panel2, 0.6))
                                .stroke(Stroke::new(1.0, mix(p.panel2, p.text, 0.12)))
                                .corner_radius(CornerRadius::same(12))
                                .shadow(egui::epaint::Shadow { offset: [0, 8], blur: 28, spread: 0, color: alpha(Color32::BLACK, 0.45) })
                                .inner_margin(egui::Margin { left: 14, right: 16, top: 14, bottom: 14 })
                                .show(ui, |ui| {
                                    ui.set_width(356.0);
                                    ui.horizontal_top(|ui| {
                                        // status icon
                                        let (ir, _) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::hover());
                                        let c = ir.center();
                                        let pop = 1.0 + 0.18 * (1.0 - ((age - 0.05) / 0.25).clamp(0.0, 1.0)) * ((age / 0.05).clamp(0.0, 1.0));
                                        ui.painter().circle_filled(c, 15.0 * pop.min(1.18), alpha(accent, 0.16));
                                        ui.painter().circle_filled(c, 11.0, accent);
                                        let ink = Stroke::new(2.2, p.bg);
                                        if t.kind == ToastKind::Error {
                                            ui.painter().line_segment([c + vec2(0.0, -5.0), c + vec2(0.0, 1.0)], ink);
                                            ui.painter().circle_filled(c + vec2(0.0, 4.5), 1.3, p.bg);
                                        } else {
                                            ui.painter().line_segment([c + vec2(-4.6, 0.4), c + vec2(-1.3, 3.8)], ink);
                                            ui.painter().line_segment([c + vec2(-1.3, 3.8), c + vec2(4.9, -3.6)], ink);
                                        }
                                        ui.add_space(10.0);
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 3.0;
                                            ui.label(egui::RichText::new(&t.title).font(semibold(15.0)).color(p.text));
                                            let detail = truncate(ui, &t.detail, &body(12.5), 300.0);
                                            ui.label(egui::RichText::new(detail).font(body(12.5)).color(p.muted));
                                            if let Some(path) = &t.path {
                                                ui.add_space(4.0);
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 14.0;
                                                    if link(ui, if t.kind == ToastKind::Clip { "Play" } else { "Open" }, p.text).clicked() {
                                                        self.view_req = Some(path.clone());
                                                        self.core.request_show();
                                                    }
                                                    if t.kind == ToastKind::Clip && path.extension().map(|e| e == "mp4").unwrap_or(false) {
                                                        if link(ui, "Edit", p.text).clicked() {
                                                            *self.core.open_in_editor.lock().unwrap() = Some(path.clone());
                                                            self.core.request_show();
                                                        }
                                                    }
                                                    if link(ui, "Show in folder", p.muted).clicked() {
                                                        sys::reveal(path);
                                                    }
                                                });
                                            }
                                        });
                                    });
                                    // time left
                                    ui.add_space(10.0);
                                    let (br, _) = ui.allocate_exact_size(vec2(ui.available_width(), 3.0), Sense::hover());
                                    ui.painter().rect_filled(br, CornerRadius::same(2), mix(p.panel2, p.text, 0.10));
                                    let left = (1.0 - age / LIFE).clamp(0.0, 1.0);
                                    ui.painter().rect_filled(Rect::from_min_size(br.min, vec2(br.width() * left, 3.0)), CornerRadius::same(2), accent);
                                });
                        });
                        ui.add_space(10.0);
                    }
                });
            // full speed while one slides in or out; in between only the time bar creeps
            let moving = list.iter().map(|t| t.born.elapsed().as_secs_f32()).any(|a| a < 0.35 || a > LIFE - 0.45);
            ctx.request_repaint_after(Duration::from_millis(if moving { 0 } else { 50 }));
        }
    }

    // ---------------------------------------------------------------------- helpers

    fn fmt_clock(t: f64) -> String {
        let t = t.max(0.0) as u32;
        format!("{}:{:02}", t / 60, t % 60)
    }

    fn secs_short(s: u32) -> String {
        if s >= 60 && s % 60 == 0 {
            format!("{} min", s / 60)
        } else if s > 60 {
            format!("{}m {}s", s / 60, s % 60)
        } else {
            format!("{s} s")
        }
    }

    /// "Roblox 2026-11-19 21-04-33" -> ("Roblox", "2026-11-19 21-04-33")
    /// "Ferrocap_Clip_2026-11-19_21-04-33" -> ("Clip", "Nov 19 · 21:04")
    /// The hero artwork: a living pixel-art sunset over a lake, in the theme's accent. Dithered sky with
    /// twinkling stars, a striped retro sun, two mountain ridges drifting at different depths, a lake that
    /// reflects the sun with shimmering ripples, a few birds, and pixels that light up around the cursor.
    /// Built as one mesh of pixel runs, so it's cheap to redraw every frame.
    fn draw_pixel_scene(pt: &egui::Painter, r: Rect, t: f32, mouse: Option<Pos2>) {
        use egui::epaint::{Mesh, Vertex, WHITE_UV};
        let p = pal();
        let px = 6.0f32;
        let cols = (r.width() / px).ceil() as i32;
        let rows = (r.height() / px).ceil() as i32;
        // 8-step palette from the background up through the accent to near-white
        let ramp = [
            mix(p.bg, p.accent, 0.04),
            mix(p.bg, p.accent, 0.12),
            mix(p.bg, p.accent, 0.24),
            mix(p.bg, p.accent, 0.42),
            mix(p.bg, p.accent, 0.66),
            p.accent,
            mix(p.accent, Color32::WHITE, 0.35),
            mix(p.accent, Color32::WHITE, 0.72),
        ];
        const BAYER: [[f32; 4]; 4] = [[0.0, 8.0, 2.0, 10.0], [12.0, 4.0, 14.0, 6.0], [3.0, 11.0, 1.0, 9.0], [15.0, 7.0, 13.0, 5.0]];
        let hash = |x: i32, y: i32| -> f32 {
            let h = (x as u32).wrapping_mul(374_761_393) ^ (y as u32).wrapping_mul(668_265_263);
            let h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
            ((h ^ (h >> 16)) & 0xffff) as f32 / 65_535.0
        };
        // smooth 1D value noise for the ridges
        let noise = |x: f32, seed: i32| -> f32 {
            let i = x.floor() as i32;
            let f = x - i as f32;
            let f = f * f * (3.0 - 2.0 * f);
            let a = hash(i, seed);
            let b = hash(i + 1, seed);
            a + (b - a) * f
        };
        let horizon = (rows as f32 * 0.64).round() as i32;
        let sun_x = cols as f32 * 0.66;
        let sun_y = horizon as f32 - rows as f32 * 0.30 + (t * 0.35).sin() * 0.6;
        let sun_r = rows as f32 * 0.22;
        let mouse_cell = mouse.map(|m| ((m.x - r.left()) / px, (m.y - r.top()) / px));
        // ridge heights (rows above the horizon) for the far and near mountains, scrolling slowly
        let ridge = |x: i32, speed: f32, scale: f32, height: f32, seed: i32| -> f32 {
            let u = (x as f32 + t * speed) / scale;
            let n = 0.55 * noise(u, seed) + 0.3 * noise(u * 2.3, seed + 9) + 0.15 * noise(u * 5.1, seed + 21);
            height * ((n - 0.22) / 0.6).clamp(0.08, 1.0) // stretched so peaks and valleys read clearly
        };
        let mut m = Mesh::default();
        let mut push_run = |x0: i32, x1: i32, y: i32, c: Color32| {
            let a = pos2(r.left() + x0 as f32 * px, r.top() + y as f32 * px);
            let b = pos2(r.left() + x1 as f32 * px, r.top() + (y + 1) as f32 * px);
            let i = m.vertices.len() as u32;
            for q in [a, pos2(b.x, a.y), b, pos2(a.x, b.y)] {
                m.vertices.push(Vertex { pos: q, uv: WHITE_UV, color: c });
            }
            m.add_triangle(i, i + 1, i + 2);
            m.add_triangle(i, i + 2, i + 3);
        };
        let far: Vec<f32> = (0..cols).map(|x| ridge(x, 1.2, 14.0, rows as f32 * 0.42, 3)).collect();
        let near: Vec<f32> = (0..cols).map(|x| ridge(x, 3.0, 9.0, rows as f32 * 0.2, 41)).collect();
        for y in 0..rows {
            let mut run_start = 0;
            let mut run_lvl = usize::MAX;
            for x in 0..=cols {
                let lvl = if x == cols {
                    usize::MAX - 1
                } else {
                    let fy = y as f32;
                    let fx = x as f32;
                    let mut v: f32; // 0..7 on the ramp
                    if y < horizon {
                        // sky: dark at the top, warm toward the horizon
                        let k = fy / horizon as f32;
                        v = 0.5 + k.powf(1.5) * 4.3;
                        // sun with retro stripes in its lower half
                        let d = ((fx - sun_x).powi(2) + ((fy - sun_y) * 1.0).powi(2)).sqrt();
                        if d < sun_r {
                            let below = fy - sun_y;
                            let stripe = below > 0.0 && ((below + t * 1.5) as i32).rem_euclid(4) == 0 && below < sun_r * 0.95;
                            if !stripe {
                                v = 5.2 + (1.0 - d / sun_r) * 2.2 - (below.max(0.0) / sun_r) * 1.0;
                            }
                        } else if d < sun_r * 2.2 {
                            v += (1.0 - (d - sun_r) / (sun_r * 1.2)).max(0.0) * 1.6; // halo
                        }
                        // stars in the upper sky
                        if k < 0.4 && hash(x, y) > 0.992 {
                            let tw = 0.5 + 0.5 * (t * (1.0 + hash(y, x) * 2.5) + hash(x + 7, y) * 30.0).sin();
                            v = v.max(2.0 + tw * 3.0);
                        }
                        // mountains (far, then near, in front)
                        let hf = far[x as usize];
                        let hn = near[x as usize];
                        // dark silhouettes against the glowing sky, with a lit rim on the far ridge
                        if fy >= horizon as f32 - hf {
                            let top = fy < horizon as f32 - hf + 1.0;
                            v = if top { 2.6 } else { 1.1 + (fy - (horizon as f32 - hf)) / hf.max(1.0) * 0.3 };
                        }
                        if fy >= horizon as f32 - hn {
                            v = 0.15;
                        }
                    } else {
                        // lake: mirrored sky, darker, with the sun's reflection broken into ripples
                        let depth = (fy - horizon as f32) / (rows - horizon).max(1) as f32;
                        v = 1.0 + (1.0 - depth) * 1.6;
                        let wob = (fy * 1.7 + t * 2.4).sin() * 1.8 + (fy * 0.6 - t * 1.3).sin() * 1.2;
                        let width = sun_r * (1.1 - depth * 0.55) * (0.65 + 0.35 * (fy * 2.1 + t * 3.0).sin().abs());
                        if (fx - sun_x - wob).abs() < width && ((y + (t * 2.0) as i32) % 2 == 0 || depth < 0.15) {
                            v = 5.0 + (1.0 - depth) * 1.6;
                        }
                        // little horizontal sparkles on the water
                        if hash(x / 3, y) > 0.94 && (t * 1.6 + hash(y, x / 3) * 6.0).sin() > 0.75 {
                            v = v.max(4.2);
                        }
                    }
                    // birds: three tiny "v" shapes gliding left
                    for b in 0..3 {
                        let bx = (cols as f32 + 20.0) - ((t * (3.5 + b as f32) + b as f32 * 37.0) % (cols as f32 + 40.0));
                        let by = rows as f32 * (0.22 + 0.09 * b as f32) + (t * 2.0 + b as f32).sin() * 1.2;
                        let flap = ((t * 6.0 + b as f32) as i32 % 2) as f32;
                        let dx = fx - bx.round();
                        let dy = fy - by.round();
                        if (dx.abs() == 1.0 && dy == -flap) || (dx == 0.0 && dy == 0.0) {
                            v = 0.3;
                        }
                    }
                    // cursor: pixels light up around it
                    if let Some((mx, my)) = mouse_cell {
                        let d = ((fx + 0.5 - mx).powi(2) + (fy + 0.5 - my).powi(2)).sqrt();
                        if d < 7.0 {
                            v += (1.0 - d / 7.0) * 2.2;
                        }
                    }
                    // ordered dithering between ramp steps
                    let th = BAYER[(y & 3) as usize][(x & 3) as usize] / 16.0;
                    ((v + th - 0.5).floor().clamp(0.0, 7.0)) as usize
                };
                if lvl != run_lvl {
                    if run_lvl < ramp.len() && x > run_start {
                        push_run(run_start, x, y, ramp[run_lvl]);
                    }
                    run_start = x;
                    run_lvl = lvl;
                }
            }
        }
        pt.add(egui::Shape::mesh(m));
    }

    /// The hero picture as live halftone dots: the picture drifts slowly under the grid, a soft light
    /// wave sweeps across (dots swell and brighten), single dots twinkle, pixel sparks pop up and fade,
    /// and dots bloom around the mouse.
    fn draw_live_halftone(pt: &egui::Painter, r: Rect, grid: &(usize, usize, Vec<f32>), t: f32, mouse: Option<Pos2>) {
        let p = pal();
        let (gc, gr, lum) = (grid.0, grid.1, &grid.2);
        let cell = 8.0f32;
        let cols = (r.width() / cell).ceil() as i32;
        let rows = (r.height() / cell).ceil() as i32;
        let paper = mix(p.bg, p.accent, 0.10);
        pt.rect_filled(r, CornerRadius::same(16), paper);
        // slow drift + breathing zoom of the picture under the grid
        let z = 1.08 + 0.04 * (t * std::f32::consts::TAU / 26.0).sin();
        let (du, dv) = (0.04 * (t * 0.11).sin(), 0.04 * (t * 0.083).cos());
        let sample = |u: f32, v: f32| -> f32 {
            let u = ((u - 0.5) / z + 0.5 + du).clamp(0.0, 0.9999);
            let v = ((v - 0.5) / z + 0.5 + dv).clamp(0.0, 0.9999);
            let (x, y) = (u * (gc - 1) as f32, v * (gr - 1) as f32);
            let (x0, y0) = (x.floor() as usize, y.floor() as usize);
            let (fx, fy) = (x - x0 as f32, y - y0 as f32);
            let at = |xx: usize, yy: usize| lum[yy.min(gr - 1) * gc + xx.min(gc - 1)];
            let a = at(x0, y0) + (at(x0 + 1, y0) - at(x0, y0)) * fx;
            let b = at(x0, y0 + 1) + (at(x0 + 1, y0 + 1) - at(x0, y0 + 1)) * fx;
            a + (b - a) * fy
        };
        let hash = |x: i32, y: i32| -> f32 {
            let h = (x as u32).wrapping_mul(374_761_393) ^ (y as u32).wrapping_mul(668_265_263);
            let h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
            ((h ^ (h >> 16)) & 0xffff) as f32 / 65_535.0
        };
        let ink = p.accent;
        let light = mix(p.accent, Color32::WHITE, 0.55);
        // the sweeping light: a diagonal band crossing every ~7 s
        let sweep = ((t / 7.0).fract() * 1.6 - 0.3) * (cols + rows) as f32;
        for y in 0..rows {
            for x in 0..cols {
                let c = pos2(r.left() + (x as f32 + 0.5) * cell, r.top() + (y as f32 + 0.5) * cell);
                let l = sample((x as f32 + 0.5) / cols as f32, (y as f32 + 0.5) / rows as f32);
                let h = hash(x, y);
                let d = (x + y) as f32 - sweep;
                let wave = (-d * d / 60.0).exp(); // 0..1 inside the band
                let twinkle = 0.5 + 0.5 * (t * (1.3 + h * 2.2) + h * 40.0).sin();
                let mut boost = wave * 0.55 + twinkle * 0.08 * l;
                if let Some(m) = mouse {
                    let dm = c.distance(m);
                    boost += (1.0 - dm / 90.0).clamp(0.0, 1.0).powi(2) * 0.6;
                }
                let lv = (l + boost * (0.35 + l)).clamp(0.0, 1.2);
                let rad = cell * 0.5 * (0.16 + 0.9 * lv.sqrt()).min(1.05);
                if rad < 0.6 {
                    continue;
                }
                let col = if lv < 0.65 { mix(mix(paper, ink, 0.35), ink, lv / 0.65) } else { mix(ink, light, ((lv - 0.65) / 0.4).min(1.0)) };
                pt.circle_filled(c, rad, col);
            }
        }
        // pixel sparks: a few random cells flash as little squares and fade
        for i in 0..14u32 {
            let slot = (t * 0.9 + i as f32 * 0.37).floor();
            let life = (t * 0.9 + i as f32 * 0.37).fract();
            let sx = (hash(i as i32 * 31 + slot as i32, 7) * cols as f32) as i32;
            let sy = (hash(i as i32 * 17, slot as i32 + 3) * rows as f32) as i32;
            let a = (1.0 - (life * 2.0 - 1.0).abs()).powi(2);
            if a > 0.02 {
                let c = pos2(r.left() + (sx as f32 + 0.5) * cell, r.top() + (sy as f32 + 0.5) * cell);
                let sz = cell * (0.5 + 0.5 * a);
                pt.rect_filled(Rect::from_center_size(c, vec2(sz, sz)), CornerRadius::same(1), alpha(light, 0.85 * a));
            }
        }
    }

    /// Soft round glow (radial gradient) for the hero's moving light.
    fn soft_glow(p: &egui::Painter, center: Pos2, radius: f32, color: Color32, a: f32) {
        use egui::epaint::{Mesh, Vertex, WHITE_UV};
        let mut m = Mesh::default();
        let rings = [(0.0f32, 1.0f32), (0.35, 0.55), (0.7, 0.18), (1.0, 0.0)];
        let seg = 40u32;
        m.vertices.push(Vertex { pos: center, uv: WHITE_UV, color: alpha(color, a) });
        for (k, &(rr, f)) in rings.iter().enumerate().skip(1) {
            for j in 0..seg {
                let ang = j as f32 / seg as f32 * std::f32::consts::TAU;
                m.vertices.push(Vertex { pos: center + vec2(ang.cos(), ang.sin()) * radius * rr, uv: WHITE_UV, color: alpha(color, a * f) });
            }
            let ring = 1 + (k as u32 - 1) * seg;
            for j in 0..seg {
                let n = (j + 1) % seg;
                if k == 1 {
                    m.add_triangle(0, ring + j, ring + n);
                } else {
                    let inner = ring - seg;
                    m.add_triangle(inner + j, ring + j, ring + n);
                    m.add_triangle(inner + j, ring + n, inner + n);
                }
            }
        }
        p.add(egui::Shape::mesh(m));
    }

    /// Redraw an image as a halftone: a grid of dots whose size and color follow the image's brightness,
    /// on a dark tinted paper (the dot-matrix look). `cell` is the grid pitch in output pixels.
    fn halftone_image(src: &image::RgbaImage, w: u32, h: u32, cell: f32, ink: Color32, paper: Color32, light: Color32) -> egui::ColorImage {
        let (sw, sh) = (src.width().max(1) as f32, src.height().max(1) as f32);
        // cover (w, h), centered
        let k = (w as f32 / sw).max(h as f32 / sh);
        let (rw, rh) = ((sw * k).ceil() as u32, (sh * k).ceil() as u32);
        let cols = ((w as f32 / cell).ceil() as u32).max(1);
        let rows = ((h as f32 / cell).ceil() as u32).max(1);
        // brightness per cell: sample the source at the cell's center (and around it)
        let small = image::imageops::resize(src, cols.max(1) * rw / w.max(1), rows.max(1) * rh / h.max(1), image::imageops::FilterType::Triangle);
        let (ox, oy) = ((small.width().saturating_sub(cols)) / 2, (small.height().saturating_sub(rows)) / 2);
        let mut lum = vec![0.0f32; (cols * rows) as usize];
        for cy in 0..rows {
            for cx in 0..cols {
                let px = small.get_pixel((cx + ox).min(small.width() - 1), (cy + oy).min(small.height() - 1));
                let l = (0.2126 * px[0] as f32 + 0.7152 * px[1] as f32 + 0.0722 * px[2] as f32) / 255.0;
                // a bit of contrast so dark areas read as dark
                lum[(cy * cols + cx) as usize] = ((l - 0.06) / 0.88).clamp(0.0, 1.0).powf(0.85);
            }
        }
        let mut out = vec![0u8; (w * h * 4) as usize];
        let lerp = |a: Color32, b: Color32, t: f32| {
            let t = t.clamp(0.0, 1.0);
            [
                (a.r() as f32 + (b.r() as f32 - a.r() as f32) * t),
                (a.g() as f32 + (b.g() as f32 - a.g() as f32) * t),
                (a.b() as f32 + (b.b() as f32 - a.b() as f32) * t),
            ]
        };
        for y in 0..h {
            let cy = ((y as f32 / cell) as u32).min(rows - 1);
            let ccy = (cy as f32 + 0.5) * cell;
            for x in 0..w {
                let cx = ((x as f32 / cell) as u32).min(cols - 1);
                let ccx = (cx as f32 + 0.5) * cell;
                let l = lum[(cy * cols + cx) as usize];
                let r = cell * 0.5 * (0.22 + 0.95 * l.sqrt()).min(1.08);
                let d = ((x as f32 + 0.5 - ccx).powi(2) + (y as f32 + 0.5 - ccy).powi(2)).sqrt();
                let cov = (r - d + 0.5).clamp(0.0, 1.0);
                let dot = if l < 0.65 { lerp(mix(paper, ink, 0.35), ink, l / 0.65) } else { lerp(ink, light, (l - 0.65) / 0.35) };
                let base = lerp(paper, paper, 0.0);
                let i = ((y * w + x) * 4) as usize;
                out[i] = (base[0] + (dot[0] - base[0]) * cov) as u8;
                out[i + 1] = (base[1] + (dot[1] - base[1]) * cov) as u8;
                out[i + 2] = (base[2] + (dot[2] - base[2]) * cov) as u8;
                out[i + 3] = 255;
            }
        }
        egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &out)
    }

    /// Redraw an image as big square pixels mapped onto a dark -> accent -> light ramp (the reference's
    /// thumbnails). `cell` is the pixel size in output pixels.
    fn pixel_tint_image(src: &image::RgbaImage, w: u32, h: u32, cell: f32, ink: Color32, paper: Color32, light: Color32) -> egui::ColorImage {
        let (sw, sh) = (src.width().max(1) as f32, src.height().max(1) as f32);
        let cols = ((w as f32 / cell).ceil() as u32).max(1);
        let rows = ((h as f32 / cell).ceil() as u32).max(1);
        let k = (cols as f32 / sw).max(rows as f32 / sh);
        let small = image::imageops::resize(src, ((sw * k).ceil() as u32).max(cols), ((sh * k).ceil() as u32).max(rows), image::imageops::FilterType::Triangle);
        let (ox, oy) = ((small.width() - cols) / 2, (small.height() - rows) / 2);
        let ramp = |l: f32| -> [u8; 3] {
            let (a, b, t) = if l < 0.6 { (paper, ink, l / 0.6) } else { (ink, light, (l - 0.6) / 0.4) };
            let t = t.clamp(0.0, 1.0);
            [
                (a.r() as f32 + (b.r() as f32 - a.r() as f32) * t) as u8,
                (a.g() as f32 + (b.g() as f32 - a.g() as f32) * t) as u8,
                (a.b() as f32 + (b.b() as f32 - a.b() as f32) * t) as u8,
            ]
        };
        let mut out = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            let cy = ((y as f32 / cell) as u32).min(rows - 1);
            for x in 0..w {
                let cx = ((x as f32 / cell) as u32).min(cols - 1);
                let px = small.get_pixel(cx + ox, cy + oy);
                let l = (0.2126 * px[0] as f32 + 0.7152 * px[1] as f32 + 0.0722 * px[2] as f32) / 255.0;
                let l = ((l - 0.04) / 0.8).clamp(0.0, 1.0).powf(0.8);
                let c = ramp(l);
                let i = ((y * w + x) * 4) as usize;
                out[i..i + 3].copy_from_slice(&c);
                out[i + 3] = 255;
            }
        }
        egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &out)
    }

    /// Rename / category dialogs in the Library.
    enum LibDialog {
        Rename { path: std::path::PathBuf, text: String, err: Option<String>, opened: Instant },
        NewCategory { move_item: Option<std::path::PathBuf>, text: String, err: Option<String>, opened: Instant },
        RenameCategory { old: String, text: String, err: Option<String>, opened: Instant },
    }

    /// A pill-shaped button / filter (Library toolbar), styled like the top bar pills.
    /// height of the text under a clip's picture
    const CARD_TEXT: f32 = 52.0;

    fn fmt_mmss(v: f32) -> String {
        format!("{}:{:02}", v as u32 / 60, v as u32 % 60)
    }

    fn secs_long(s: u32) -> String {
        match s {
            60 => "minute".into(),
            s if s > 60 && s % 60 == 0 => format!("{} minutes", s / 60),
            s => format!("{s} seconds"),
        }
    }

    fn state_label(st: &State, p: &Pal) -> (String, Color32) {
        let (t, c) = match st {
            State::Recording => ("Capturing", p.good),
            State::Paused => ("Paused", p.dim),
            State::WaitingForGame => ("Waiting for a game", p.accent2),
            State::Error(_) => ("Restarting", p.warn),
            State::Setup { trouble: Some(_), .. } => ("Couldn't download FFmpeg", p.warn),
            State::Setup { total: 0, .. } => ("Downloading FFmpeg", p.accent2),
            State::Setup { done, total, .. } if done >= total => ("Unpacking FFmpeg", p.accent2),
            State::Setup { done, total, .. } => return (format!("Downloading FFmpeg, {}%", done * 100 / total), p.accent2),
            State::Starting => ("Starting", p.accent2),
        };
        (t.to_string(), c)
    }

    /// First start: what is being downloaded and how far it is, where the buffer and its buttons go.
    fn setup_block(pt: &egui::Painter, x: f32, mut y: f32, w: f32, (done, total): (u64, u64), trouble: Option<&str>) {
        let p = pal();
        let (head, col) = if trouble.is_some() { ("Couldn't download FFmpeg", p.warn) } else { ("Getting ready", p.accent2) };
        pt.circle_filled(pos2(x + 4.0, y + 8.0), 4.0, col);
        pt.text(pos2(x + 17.0, y + 8.0), Align2::LEFT_CENTER, head, body(14.0), p.muted);
        y += 26.0;
        let f = if total > 0 { (done as f32 / total as f32).min(1.0) } else { 0.0 };
        // (a size that isn't known: just what has arrived)
        let big = if total == 0 && done > 0 { sys::human_bytes(done) } else { format!("{}%", (f * 100.0) as u32) };
        let num = pt.layout_no_wrap(big, display(68.0), p.text);
        let nw = num.size().x;
        pt.galley(pos2(x - 3.0, y), num, p.text);
        if total > 0 {
            pt.text(pos2(x + nw + 10.0, y + 60.0), Align2::LEFT_BOTTOM, format!("of {}", sys::human_bytes(total)), body(14.0), p.muted);
        }
        y += 86.0;
        let bar = Rect::from_min_size(pos2(x, y), vec2(w, 6.0));
        pt.rect_filled(bar, CornerRadius::same(3), p.panel3);
        if f > 0.0 {
            pt.rect_filled(Rect::from_min_size(bar.min, vec2((w * f).max(6.0), 6.0)), CornerRadius::same(3), p.accent);
        }
        y += 28.0;
        let (what, then) = match trouble {
            Some(why) => (why, "Ferrocap tries again every 10 seconds."),
            None if total > 0 && done >= total => ("Unpacking FFmpeg, the part that edits clips.", "Recording starts by itself in a moment."),
            None => ("Downloading FFmpeg, the part that edits clips.", "This happens once. Recording starts by itself right after."),
        };
        let g = pt.layout(what.to_string(), body(14.5), p.text, w);
        let h = g.size().y;
        pt.galley(pos2(x, y), g, p.text);
        pt.galley(pos2(x, y + h + 6.0), pt.layout(then.to_string(), body(13.5), p.muted, w), p.muted);
    }

    /// Days since 1970 in local time, for grouping clips by day.
    fn local_day(t: SystemTime, offset: i64) -> i64 {
        (t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) + offset).div_euclid(86_400)
    }

    /// Local time minus UTC, in seconds.
    fn local_offset() -> i64 {
        let ts = sys::timestamp();
        let num = |r: std::ops::Range<usize>| ts.get(r).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        let utc = SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0).rem_euclid(86_400);
        let off = num(11..13) * 3600 + num(14..16) * 60 - utc;
        // to the nearest quarter of an hour (the timestamp has been cut to minutes)
        let off = (off as f64 / 900.0).round() as i64 * 900;
        if off > 50_400 { off - 86_400 } else if off < -43_200 { off + 86_400 } else { off }
    }

    /// "Today", "Yesterday", "Friday", "December 5", "December 5, 2025".
    fn day_name(day: i64, today: i64) -> String {
        const W: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
        const M: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
        // days to year / month / day (Howard Hinnant's civil_from_days)
        let ymd = |d: i64| {
            let z = d + 719_468;
            let era = z.div_euclid(146_097);
            let doe = z.rem_euclid(146_097);
            let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            (yoe + era * 400 + (m <= 2) as i64, m, doy - (153 * mp + 2) / 5 + 1)
        };
        match today - day {
            i64::MIN..=0 => "Today".into(),
            1 => "Yesterday".into(),
            2..=6 => W[(day + 4).rem_euclid(7) as usize].into(),
            _ => {
                let (y, m, d) = ymd(day);
                let year = if y == ymd(today).0 { String::new() } else { format!(", {y}") };
                format!("{} {d}{year}", M[(m - 1) as usize])
            }
        }
    }


    const FAVORITES: &str = "Favorites";

    /// Collections shown in the Library: Favorites first (always there; its folder is made on first
    /// use), then the user's own, A–Z.
    fn collections_of(cats: &[String]) -> Vec<String> {
        let mut v = vec![FAVORITES.to_string()];
        v.extend(cats.iter().filter(|c| !c.eq_ignore_ascii_case(FAVORITES)).cloned());
        v
    }

    #[derive(Clone, Copy)]
    enum RowIcon {
        Star,
        Folder,
        Plus,
    }

    /// A collection in the Library's toolbar: icon and name, filled when open.
    fn collection_chip(ui: &mut Ui, icon: RowIcon, label: &str, on: bool) -> egui::Response {
        let p = pal();
        let font = if on { semibold(13.0) } else { body(13.0) };
        let w = ui.painter().layout_no_wrap(label.to_string(), font.clone(), p.text).size().x + 44.0;
        let (r, resp) = ui.allocate_exact_size(vec2(w, 34.0), Sense::click());
        let hv = resp.hovered();
        let pt = ui.painter();
        if on || hv {
            pt.rect_filled(r, CornerRadius::same(8), if on { p.panel3 } else { p.panel2 });
        }
        let fg = if on || hv { p.text } else { p.muted };
        let ic = if on { p.hot } else { fg };
        let c = pos2(r.left() + 17.0, r.center().y);
        match icon {
            RowIcon::Folder => draw_icon(pt, Icon::Folder, c, ic, 0.62),
            RowIcon::Plus => draw_icon(pt, Icon::Plus, c, ic, 0.55),
            RowIcon::Star => {
                let pts: Vec<Pos2> = (0..10)
                    .map(|i| {
                        let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
                        let rr = if i % 2 == 0 { 7.0 } else { 3.2 };
                        c + vec2(a.cos(), a.sin()) * rr
                    })
                    .collect();
                // concave star: fill as a fan from the center
                for i in 0..10 {
                    pt.add(egui::Shape::convex_polygon(vec![c, pts[i], pts[(i + 1) % 10]], ic, Stroke::NONE));
                }
            }
        }
        pt.text(pos2(r.left() + 32.0, r.center().y), Align2::LEFT_CENTER, label, font, fg);
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    /// Display title for a library item: the user's own name when they renamed it, otherwise the game
    /// (or "Desktop" / "Screenshot").
    fn item_title(item: &library::Item, game: Option<String>) -> String {
        if !item.name.starts_with("Ferrocap_") {
            return item.name.clone();
        }
        let (kind, _) = split_name(&item.name);
        game.unwrap_or_else(|| if item.kind == Kind::Shot { "Screenshot".into() } else if kind == "Edit" { "Edit".into() } else { "Desktop".into() })
    }

    fn split_name(name: &str) -> (String, String) {
        let parts: Vec<&str> = name.split('_').collect();
        if parts.len() >= 4 && parts[0] == "Ferrocap" {
            let d: Vec<&str> = parts[2].split('-').collect();
            let t: Vec<&str> = parts[3].split('-').collect();
            if d.len() == 3 && t.len() >= 2 {
                const M: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
                let mi: usize = d[1].parse().unwrap_or(1);
                let day: u32 = d[2].parse().unwrap_or(1);
                return (parts[1].to_string(), format!("{} {} · {}:{}", M[(mi.max(1) - 1) % 12], day, t[0], t[1]));
            }
        }
        (name.to_string(), String::new())
    }

    thread_local! {
        /// Settings page: only the panel with this title is drawn ("" = all of them)
        static SETTINGS_SECTION: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
        /// Settings search (lowercase; "" = not searching)
        static SETTINGS_QUERY: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
        /// counting pass of the search: rows only count matches for their panel
        static SETTINGS_COUNTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static SETTINGS_COUNTS: std::cell::RefCell<std::collections::HashMap<String, usize>> = std::cell::RefCell::new(std::collections::HashMap::new());
        static CUR_PANEL: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
        /// the panel's own title matches the search: show all its rows
        static PANEL_ALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// What a search should match: the words typed, plus the setting names people usually mean by
    /// them ("fps" is the Frame rate setting, "sound" is Audio…).
    fn search_hit(text: &str, query: &str) -> bool {
        let t = text.to_lowercase();
        if t.contains(query) {
            return true;
        }
        const ALIASES: &[(&str, &[&str])] = &[
            ("fps", &["frame rate", "frames", "blend output"]),
            ("hz", &["frame rate"]),
            ("framerate", &["frame rate"]),
            ("frame", &["frame rate", "blend"]),
            ("smooth", &["frame rate", "blend"]),
            ("motion blur", &["blend"]),
            ("sound", &["audio", "sound", "chirp"]),
            ("volume", &["audio"]),
            ("mic", &["microphone", "mic"]),
            ("key", &["hotkey", "key"]),
            ("bind", &["hotkey", "rebind"]),
            ("keybind", &["hotkey", "rebind"]),
            ("shortcut", &["hotkey", "win+shift+s"]),
            ("snip", &["win+shift+s", "snip"]),
            ("screenshot", &["screenshot", "f9"]),
            ("color", &["theme"]),
            ("colour", &["theme"]),
            ("custom", &["theme"]),
            ("wheel", &["theme"]),
            ("accent", &["theme"]),
            ("hex", &["theme"]),
            ("dark", &["theme"]),
            ("look", &["theme", "appearance"]),
            ("bitrate", &["quality"]),
            ("resolution", &["quality", "stretch"]),
            ("gpu", &["encoder", "nvenc", "amf"]),
            ("nvidia", &["encoder"]),
            ("amd", &["encoder"]),
            ("intel", &["encoder"]),
            ("startup", &["start with windows", "start minimized"]),
            ("boot", &["start with windows"]),
            ("update", &["update"]),
            ("folder", &["folder"]),
            ("path", &["folder"]),
            ("notification", &["badge", "sound"]),
            ("discord", &["discord"]),
            ("ram", &["buffer", "memory"]),
            ("memory", &["buffer"]),
            ("length", &["buffer"]),
            ("seconds", &["buffer"]),
        ];
        ALIASES.iter().any(|(k, terms)| (k.starts_with(query) || query.starts_with(k)) && query.len() >= 2 && terms.iter().any(|w| t.contains(w)))
    }

    fn panel(ui: &mut Ui, w: f32, icon: Icon, title: &str, right: &str, body_fn: impl FnOnce(&mut Ui, f32)) {
        let only = SETTINGS_SECTION.with(|c| c.get());
        if !only.is_empty() && only != title {
            return;
        }
        let query = SETTINGS_QUERY.with(|q| q.borrow().clone());
        CUR_PANEL.with(|c| *c.borrow_mut() = title.to_string());
        let title_hit = !query.is_empty() && search_hit(title, &query);
        PANEL_ALL.with(|c| c.set(title_hit));
        if SETTINGS_COUNTING.with(|c| c.get()) {
            if title_hit {
                SETTINGS_COUNTS.with(|c| *c.borrow_mut().entry(title.to_string()).or_insert(0) += 1);
            }
            body_fn(ui, w);
            return;
        }
        if !query.is_empty() && !title_hit && SETTINGS_COUNTS.with(|c| c.borrow().get(title).copied().unwrap_or(0)) == 0 {
            return;
        }
        let p = pal();
        let top = ui.cursor().top();
        let left = ui.cursor().left();
        // reserve the background now, fill it in once we know the height
        let bg = ui.painter().add(egui::Shape::Noop);
        let (hr, _) = ui.allocate_exact_size(vec2(w, 62.0), Sense::hover());
        let pt = ui.painter().clone();
        let _ = icon;
        pt.text(pos2(hr.left() + 22.0, hr.top() + 32.0), Align2::LEFT_CENTER, title, display(20.0), p.text);
        pt.text(pos2(hr.right() - 22.0, hr.top() + 32.0), Align2::RIGHT_CENTER, right, body(13.0), p.muted);
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            body_fn(ui, w);
        });
        ui.add_space(6.0);
        let bottom = ui.cursor().top();
        let r = Rect::from_min_max(pos2(left, top), pos2(left + w, bottom));
        pt.set(bg, egui::Shape::rect_filled(r, CornerRadius::same(12), p.panel));
        ui.add_space(16.0);
    }

    fn row(ui: &mut Ui, w: f32, title: &str, desc: &str, last: bool, control: impl FnOnce(&mut Ui)) {
        let query = SETTINGS_QUERY.with(|q| q.borrow().clone());
        if !query.is_empty() && !PANEL_ALL.with(|c| c.get()) {
            let hit = search_hit(title, &query) || search_hit(desc, &query);
            if !hit {
                return;
            }
            if SETTINGS_COUNTING.with(|c| c.get()) {
                let panel = CUR_PANEL.with(|c| c.borrow().clone());
                SETTINGS_COUNTS.with(|c| *c.borrow_mut().entry(panel).or_insert(0) += 1);
                return;
            }
        }
        let p = pal();
        // the description wraps: nothing is cut off with "…"
        let g = ui.painter().layout(desc.to_string(), body(13.0), p.muted, (w * 0.46).max(220.0));
        let h = (g.size().y + 50.0).max(70.0);
        let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
        let pt = ui.painter();
        pt.line_segment([pos2(rect.left() + 22.0, rect.top()), pos2(rect.right() - 22.0, rect.top())], Stroke::new(1.0, p.line));
        pt.text(pos2(rect.left() + 22.0, rect.top() + 25.0), Align2::LEFT_CENTER, title, semibold(14.5), p.text);
        pt.galley(pos2(rect.left() + 22.0, rect.top() + 37.0), g, p.muted);
        let _ = last;
        let ctrl = Rect::from_min_max(pos2(rect.left() + rect.width() * 0.50, rect.top()), pos2(rect.right() - 22.0, rect.bottom()));
        // a child, not a scope: a scope would pull the next line up to the control's bottom edge
        let mut child = ui.new_child(UiBuilder::new().max_rect(ctrl).layout(Layout::right_to_left(Align::Center)));
        child.spacing_mut().item_spacing.x = 8.0;
        control(&mut child);
    }

    /// Smooth antialiased 240×240 HSV color circle (full value = 1.0; tinted live for brightness).
    fn build_color_wheel_texture(ctx: &egui::Context) -> egui::TextureHandle {
        let size = 240usize;
        let half = size as f32 * 0.5;
        let rad = half - 1.5;
        let mut rgba = vec![0u8; size * size * 4];
        for y in 0..size {
            let dy = y as f32 + 0.5 - half;
            for x in 0..size {
                let dx = x as f32 + 0.5 - half;
                let dist = (dx * dx + dy * dy).sqrt();
                let cov = (rad - dist + 0.75).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let sat = (dist / rad).clamp(0.0, 1.0);
                let hue = dy.atan2(dx).rem_euclid(std::f32::consts::TAU) / std::f32::consts::TAU;
                let rgb = hsv_to_rgb(hue, sat, 1.0);
                let idx = (y * size + x) * 4;
                rgba[idx] = rgb[0];
                rgba[idx + 1] = rgb[1];
                rgba[idx + 2] = rgb[2];
                rgba[idx + 3] = (cov * 255.0).round() as u8;
            }
        }
        ctx.load_texture(
            "custom-color-wheel",
            egui::ColorImage::from_rgba_unmultiplied([size, size], &rgba),
            egui::TextureOptions::LINEAR,
        )
    }

    fn theme_card(ui: &mut Ui, t: ThemeId, on: bool, w: f32) -> egui::Response {
        let cur = pal();
        let tp = palette(t);
        let (r, resp) = ui.allocate_exact_size(vec2(w, 110.0), Sense::click());
        let pt = ui.painter();
        pt.rect_filled(r, CornerRadius::same(12), tp.bg2);
        // mini dashboard: a card, a line, a chip
        let inner = r.shrink(10.0);
        let mini = Rect::from_min_size(inner.min, vec2(inner.width(), 58.0));
        pt.rect_filled(mini, CornerRadius::same(8), tp.panel);
        pt.rect_stroke(mini, CornerRadius::same(8), Stroke::new(1.0, tp.line), StrokeKind::Inside);
        let mut prev = None;
        for i in 0..=24 {
            let u = i as f32 / 24.0;
            let x = mini.left() + 8.0 + (mini.width() - 16.0) * u;
            let y = mini.bottom() - 12.0 - u.powf(1.4) * 26.0 + ((u * 40.0).sin() * 3.0);
            let q = pos2(x, y);
            if let Some(pr) = prev {
                pt.line_segment([pr, q], Stroke::new(1.3, if u > 0.72 { tp.accent2 } else { alpha(tp.text, 0.7) }));
            }
            prev = Some(q);
        }
        pt.rect_filled(Rect::from_min_size(mini.min + vec2(8.0, 8.0), vec2(26.0, 6.0)), CornerRadius::same(2), tp.line2);
        pt.text(pos2(inner.left() + 2.0, inner.bottom() - 10.0), Align2::LEFT_CENTER, t.name(), semibold(14.0), tp.text);
        if t == ThemeId::Custom {
            let sc = pos2(inner.right() - 8.0, inner.bottom() - 10.0);
            let segs = 12usize;
            for i in 0..segs {
                let a0 = (i as f32 / segs as f32) * std::f32::consts::TAU;
                let a1 = ((i + 1) as f32 / segs as f32) * std::f32::consts::TAU;
                let rgb = hsv_to_rgb(i as f32 / segs as f32, 0.85, 1.0);
                let col = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                pt.add(egui::Shape::convex_polygon(
                    vec![sc, sc + vec2(a0.cos() * 7.5, a0.sin() * 7.5), sc + vec2(a1.cos() * 7.5, a1.sin() * 7.5)],
                    col,
                    Stroke::NONE,
                ));
            }
            pt.circle_filled(sc, 3.2, tp.accent);
        } else if t == ThemeId::Aurora {
            let sr = Rect::from_center_size(pos2(inner.right() - 8.0, inner.bottom() - 10.0), vec2(14.0, 14.0));
            pt.rect_filled(Rect::from_min_size(sr.min, vec2(7.0, 14.0)), CornerRadius { nw: 4, sw: 4, ne: 0, se: 0 }, tp.accent);
            pt.rect_filled(Rect::from_min_size(pos2(sr.center().x, sr.top()), vec2(7.0, 14.0)), CornerRadius { nw: 0, sw: 0, ne: 4, se: 4 }, tp.accent2);
        } else {
            pt.rect_filled(Rect::from_center_size(pos2(inner.right() - 8.0, inner.bottom() - 10.0), vec2(14.0, 14.0)), CornerRadius::same(4), tp.accent);
        }
        let stroke = if on { Stroke::new(2.0, cur.accent) } else if resp.hovered() { Stroke::new(1.0, cur.muted) } else { Stroke::new(1.0, cur.line2) };
        pt.rect_stroke(r, CornerRadius::same(12), stroke, StrokeKind::Inside);
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }
}

// ================================================================================================
// discord
// ================================================================================================

mod discord {
    //! Discord Rich Presence over Discord's local IPC pipe (no SDK, no extra dependency).
    //! Shows "Clipping <game>" while a game is detected, "Clipping my screen" otherwise.

    use std::fs::File;
    use std::io::{Read, Write};
    use std::sync::Mutex;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use crate::{app, procs};

    /// Ferrocap's own Discord application. Built in, so users never have to set anything up.
    pub const BUILTIN_APP_ID: &str = "1572913468401647698";

    static STATUS: Mutex<&'static str> = Mutex::new("Off");

    pub fn status() -> &'static str {
        *STATUS.lock().unwrap()
    }

    fn set_status(s: &'static str) {
        *STATUS.lock().unwrap() = s;
    }

    fn connect() -> Option<File> {
        for i in 0..10 {
            if let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(format!(r"\\.\pipe\discord-ipc-{i}")) {
                return Some(f);
            }
        }
        None
    }

    fn send(f: &mut File, op: u32, payload: &serde_json::Value) -> std::io::Result<()> {
        let body = payload.to_string();
        let mut buf = Vec::with_capacity(8 + body.len());
        buf.extend_from_slice(&op.to_le_bytes());
        buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
        buf.extend_from_slice(body.as_bytes());
        f.write_all(&buf)
    }

    fn recv(f: &mut File) -> std::io::Result<(u32, serde_json::Value)> {
        let mut h = [0u8; 8];
        f.read_exact(&mut h)?;
        let op = u32::from_le_bytes([h[0], h[1], h[2], h[3]]);
        let len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
        let mut b = vec![0u8; len.min(1 << 20)];
        f.read_exact(&mut b)?;
        Ok((op, serde_json::from_slice(&b).unwrap_or(serde_json::Value::Null)))
    }

    // ---------------------------------------------------------------- game icons
    //
    // Discord publishes the games it can detect, with each game's exe names and official icon. Ferrocap
    // fetches that list at most once a week (only while Rich Presence is on), keeps just the exe/name ->
    // icon pairs in %LOCALAPPDATA%\Ferrocap\discord-icons.json, and shows the game's icon as the small
    // image in the corner of Ferrocap's status.

    const DETECTABLE_URL: &str = "https://discord.com/api/v9/applications/detectable";
    /// The current app icon, straight from the repo, so the status always matches the exe's icon.
    // (?v= changes whenever the logo does: Discord caches outside images by their address)
    const LOGO_URL: &str = "https://raw.githubusercontent.com/maykha3v/ferrocap-releases/main/assets/icon-rounded.png?v=3";

    #[derive(Default, serde::Serialize, serde::Deserialize)]
    struct IconIndex {
        /// exe file name (lowercase) -> icon URL
        exes: std::collections::HashMap<String, String>,
        /// game name (lowercase) -> icon URL
        names: std::collections::HashMap<String, String>,
    }

    static ICONS: Mutex<Option<IconIndex>> = Mutex::new(None);
    static ICONS_LOADING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    fn icons_path() -> std::path::PathBuf {
        crate::settings::cache_dir().join("discord-icons.json")
    }

    fn build_index(raw: &[u8]) -> Option<IconIndex> {
        let list: Vec<serde_json::Value> = serde_json::from_slice(raw).ok()?;
        let mut idx = IconIndex::default();
        let mut ambiguous = std::collections::HashSet::new();
        for app in &list {
            let (Some(id), Some(hash)) = (app["id"].as_str(), app["icon_hash"].as_str()) else { continue };
            let url = format!("https://cdn.discordapp.com/app-icons/{id}/{hash}.png?size=128");
            if let Some(name) = app["name"].as_str() {
                idx.names.entry(name.to_lowercase()).or_insert_with(|| url.clone());
            }
            for e in app["executables"].as_array().into_iter().flatten() {
                if e["os"].as_str() != Some("win32") {
                    continue;
                }
                let Some(n) = e["name"].as_str() else { continue };
                if n.starts_with('>') {
                    continue; // generic hosts like javaw.exe
                }
                let file = n.rsplit(['/', '\\']).next().unwrap_or(n).to_lowercase();
                match idx.exes.get(&file) {
                    Some(u) if *u != url => {
                        ambiguous.insert(file);
                    }
                    _ => {
                        idx.exes.insert(file, url.clone());
                    }
                }
            }
        }
        for f in ambiguous {
            idx.exes.remove(&f); // several games ship an exe with this name: match by game name instead
        }
        Some(idx)
    }

    /// Loads the cached index, and refreshes it in the background when it's missing or a week old.
    fn ensure_icons() {
        let path = icons_path();
        if ICONS.lock().unwrap().is_none() {
            if let Some(idx) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<IconIndex>(&b).ok()) {
                *ICONS.lock().unwrap() = Some(idx);
            }
        }
        let fresh = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .map(|t| t.elapsed().unwrap_or_default() < Duration::from_secs(7 * 24 * 3600))
            .unwrap_or(false);
        static LAST_TRY: Mutex<Option<Instant>> = Mutex::new(None);
        if fresh || LAST_TRY.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_secs(3600)) {
            return;
        }
        if ICONS_LOADING.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        *LAST_TRY.lock().unwrap() = Some(Instant::now());
        std::thread::spawn(move || {
            let tmp = path.with_extension("download");
            let ok = crate::sys::quiet("curl.exe")
                .args(["-L", "--fail", "--silent", "--compressed", "--max-time", "60", "-o"])
                .arg(&tmp)
                .arg(DETECTABLE_URL)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if let Some(idx) = ok.then(|| std::fs::read(&tmp).ok()).flatten().and_then(|b| build_index(&b)) {
                if let Ok(json) = serde_json::to_vec(&idx) {
                    let _ = std::fs::write(&path, json);
                }
                *ICONS.lock().unwrap() = Some(idx);
            } else if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&path) {
                let _ = f.set_modified(SystemTime::now()); // keep the old list, try again in a week
            }
            let _ = std::fs::remove_file(&tmp);
            ICONS_LOADING.store(false, std::sync::atomic::Ordering::SeqCst);
        });
    }

    fn game_icon(exe: Option<&str>, name: &str) -> Option<String> {
        ensure_icons();
        let url = {
            let icons = ICONS.lock().unwrap();
            let idx = icons.as_ref()?;
            exe.and_then(|e| idx.exes.get(e)).or_else(|| idx.names.get(&name.to_lowercase())).cloned()?
        };
        // icons drawn on a transparent background lose their corners to Discord's round crop: for the
        // known games, use the copy from assets/badges (made by tools/make_badges.py) that fits the circle
        Some(match exe.filter(|e| BADGES.contains(e)) {
            Some(e) => format!("{BADGES_URL}{}.png", e.strip_suffix(".exe").unwrap_or(e).replace(' ', "_")),
            None => url,
        })
    }

    const BADGES_URL: &str = "https://raw.githubusercontent.com/maykha3v/ferrocap-releases/main/assets/badges/";
    /// Output of tools/make_badges.py: known games whose icon has a fitted badge in assets/badges.
    const BADGES: &[&str] = &[
        "brawlhalla.exe", "deadlock.exe", "destiny2.exe", "discovery.exe", "dota2.exe", "gta5.exe", "gta5_enhanced.exe",
        "gtx.exe", "javaw.exe", "league of legends.exe", "left4dead2.exe", "minecraft.windows.exe", "osu!.exe",
        "overwatch.exe", "project8.exe", "robloxplayerbeta.exe", "rocketleague.exe", "terraria.exe", "thefinals.exe",
        "tslgame.exe", "windows10universal.exe",
    ];

    fn set_activity(f: &mut File, activity: serde_json::Value, nonce: u64) -> std::io::Result<bool> {
        let msg = serde_json::json!({
            "cmd": "SET_ACTIVITY",
            "args": { "pid": std::process::id(), "activity": activity },
            "nonce": format!("ferrocap-{nonce}"),
        });
        send(f, 1, &msg)?;
        let (_, resp) = recv(f)?;
        let ok = resp.get("evt").and_then(|e| e.as_str()) != Some("ERROR");
        if !ok {
            log::warn!("Discord refused the status: {}", resp.get("data").unwrap_or(&serde_json::Value::Null));
        }
        Ok(ok)
    }

    pub fn spawn() {
        std::thread::Builder::new()
            .name("discord".into())
            .spawn(|| {
                let mut conn: Option<(File, String)> = None;
                let mut last_sent: Option<String> = None;
                let mut since = (String::new(), SystemTime::now());
                let mut nonce = 0u64;
                let mut retry_at = Instant::now();
                loop {
                    std::thread::sleep(Duration::from_secs(3));
                    let s = app::core().settings();
                    let custom = s.discord_app_id.trim();
                    let id = if custom.is_empty() { BUILTIN_APP_ID.to_string() } else { custom.to_string() };
                    if !s.discord_rpc || id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
                        if let Some((mut f, _)) = conn.take() {
                            nonce += 1;
                            let _ = set_activity(&mut f, serde_json::Value::Null, nonce);
                        }
                        last_sent = None;
                        set_status(if !s.discord_rpc { "Off" } else { "Needs an Application ID" });
                        continue;
                    }
                    // (re)connect, also when the ID changed
                    if conn.as_ref().map(|c| c.1 != id).unwrap_or(true) {
                        conn = None;
                        last_sent = None;
                        if Instant::now() < retry_at {
                            continue;
                        }
                        match connect() {
                            Some(mut f) => {
                                let ok = send(&mut f, 0, &serde_json::json!({ "v": 1, "client_id": id }))
                                    .and_then(|_| recv(&mut f))
                                    .map(|(op, v)| op == 1 && v.get("evt").and_then(|e| e.as_str()) == Some("READY"))
                                    .unwrap_or(false);
                                if ok {
                                    conn = Some((f, id.clone()));
                                    set_status("Connected");
                                } else {
                                    set_status("Discord rejected the Application ID");
                                    retry_at = Instant::now() + Duration::from_secs(30);
                                    continue;
                                }
                            }
                            None => {
                                set_status("Discord isn't running");
                                retry_at = Instant::now() + Duration::from_secs(15);
                                continue;
                            }
                        }
                    }
                    let game = procs::game_name();
                    let details = match &game {
                        Some(g) => format!("Clipping {g}"),
                        None => "Clipping my screen".to_string(),
                    };
                    if since.0 != details {
                        since = (details.clone(), SystemTime::now());
                    }
                    let state = if s.paused {
                        "Buffering paused".to_string()
                    } else {
                        format!("Last {} s ready · {} to clip", s.buffer_secs, s.clip_key.label())
                    };
                    let icon = game.as_ref().and_then(|g| game_icon(procs::game_exe().as_deref(), g));
                    let key = format!("{details}|{state}|{}", icon.as_deref().unwrap_or(""));
                    if last_sent.as_deref() == Some(key.as_str()) {
                        continue;
                    }
                    let start = since.1.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                    // Ferrocap's logo big, the game's icon as the round badge in its corner
                    let mut assets = serde_json::json!({ "large_image": LOGO_URL, "large_text": "Ferrocap · clip it after it happens" });
                    if let (Some(url), Some(g)) = (&icon, &game) {
                        assets["small_image"] = url.clone().into();
                        assets["small_text"] = g.clone().into();
                    }
                    let activity = serde_json::json!({
                        "details": details,
                        "state": state,
                        "timestamps": { "start": start },
                        "assets": assets,
                        "buttons": [{ "label": "Download Ferrocap", "url": crate::release::SITE_URL }],
                        "instance": false,
                    });
                    nonce += 1;
                    let (f, _) = conn.as_mut().unwrap();
                    match set_activity(f, activity, nonce) {
                        Ok(true) => {
                            last_sent = Some(key);
                            set_status("Connected");
                        }
                        Ok(false) => {
                            set_status("Discord refused the status update");
                            last_sent = Some(key);
                        }
                        Err(_) => {
                            conn = None;
                            set_status("Discord isn't running");
                            retry_at = Instant::now() + Duration::from_secs(10);
                        }
                    }
                }
            })
            .ok();
    }
}

// ================================================================================================
// release
// ================================================================================================

mod release {
    //! Where Ferrocap is published. The website's Download button, the Discord status button and the
    //! first-launch engine download all point at the latest GitHub release.
    pub const REPO: &str = "maykha3v/ferrocap-releases";
    pub const SITE_URL: &str = "https://www.ferrocap.xyz";
    pub const LATEST_API: &str = "https://api.github.com/repos/maykha3v/ferrocap-releases/releases/latest";
    /// Version of this build (FERROCAP_VERSION can override it, for testing the updater).
    pub const VERSION: &str = match option_env!("FERROCAP_VERSION") {
        Some(v) => v,
        None => env!("CARGO_PKG_VERSION"),
    };
    pub const DOWNLOAD_URL: &str = "https://github.com/maykha3v/ferrocap-releases/releases/latest/download/Ferrocap.exe";
    pub const ENGINE_URL: &str = "https://github.com/maykha3v/ferrocap-releases/releases/latest/download/ffmpeg-win64.zip";
    #[allow(dead_code)]
    pub fn repo() -> &'static str {
        REPO
    }
}

// ================================================================================================
// update
// ================================================================================================

mod update {
    //! Checks GitHub for a newer release (at start-up, then every 6 hours, or on demand) and installs
    //! it in one click: download the new exe, swap it in (Windows lets a running exe be renamed),
    //! restart. Uses curl.exe, which ships with Windows 10/11.

    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crate::app::{ToastKind, core};
    use crate::{release, sys};

    #[derive(Clone, Debug, PartialEq)]
    pub enum Status {
        Idle,
        Checking,
        UpToDate,
        Available { version: String, url: String },
        Downloading(u64),
        Error(String),
    }

    static STATUS: Mutex<Status> = Mutex::new(Status::Idle);
    static LATEST: Mutex<Option<(String, String)>> = Mutex::new(None);
    static NOTIFIED: Mutex<Option<String>> = Mutex::new(None);
    static BUSY: AtomicBool = AtomicBool::new(false);

    pub fn status() -> Status {
        STATUS.lock().unwrap().clone()
    }

    /// For the sidebar card: stays visible (with the version) while downloading or after a failed install.
    pub fn status_for_card() -> Status {
        match status() {
            Status::Available { version, url } => Status::Available { version, url },
            Status::Downloading(b) => Status::Downloading(b),
            Status::Error(_) => match LATEST.lock().unwrap().clone() {
                Some((v, _)) => Status::Error(v),
                None => Status::Idle,
            },
            _ => Status::Idle,
        }
    }

    fn set(s: Status) {
        *STATUS.lock().unwrap() = s;
        core().repaint();
    }

    fn parse(v: &str) -> Vec<u64> {
        v.trim().trim_start_matches(['v', 'V']).split(['.', '-']).map(|p| p.parse().unwrap_or(0)).take(3).collect()
    }

    fn newer(remote: &str, local: &str) -> bool {
        let (mut a, mut b) = (parse(remote), parse(local));
        a.resize(3, 0);
        b.resize(3, 0);
        a > b
    }

    fn fetch_latest() -> Result<(String, String), String> {
        let out = sys::quiet("curl.exe")
            .args(["-sL", "--fail", "--max-time", "15", "-H", "Accept: application/vnd.github+json", "-H"])
            .arg(format!("User-Agent: Ferrocap/{}", release::VERSION))
            .arg(release::LATEST_API)
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err("Couldn't reach GitHub to check for updates.".into());
        }
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
        let tag = v.get("tag_name").and_then(|t| t.as_str()).ok_or("No release found.")?.to_string();
        let url = v
            .get("assets")
            .and_then(|a| a.as_array())
            .and_then(|a| a.iter().find(|x| x.get("name").and_then(|n| n.as_str()) == Some("Ferrocap.exe")))
            .and_then(|x| x.get("browser_download_url"))
            .and_then(|u| u.as_str())
            .unwrap_or(release::DOWNLOAD_URL)
            .to_string();
        Ok((tag.trim_start_matches(['v', 'V']).to_string(), url))
    }

    /// Check now. `manual` = the user pressed the button (always shows a result).
    pub fn check(manual: bool) {
        if BUSY.swap(true, Ordering::SeqCst) {
            return;
        }
        set(Status::Checking);
        std::thread::spawn(move || {
            let r = fetch_latest();
            BUSY.store(false, Ordering::SeqCst);
            match r {
                Ok((version, url)) if newer(&version, release::VERSION) => {
                    *LATEST.lock().unwrap() = Some((version.clone(), url.clone()));
                    set(Status::Available { version: version.clone(), url });
                    let mut n = NOTIFIED.lock().unwrap();
                    if manual || n.as_deref() != Some(version.as_str()) {
                        *n = Some(version.clone());
                        drop(n);
                        core().toast(ToastKind::Clip, "Update available", format!("Ferrocap {version} is out. Install it from the sidebar."), None);
                    }
                }
                Ok(_) => set(Status::UpToDate),
                Err(e) => set(if manual { Status::Error(e) } else { Status::Idle }),
            }
        });
    }

    pub fn spawn_auto() {
        std::thread::Builder::new()
            .name("updates".into())
            .spawn(|| {
                if std::env::args().any(|a| a == "--install-update") {
                    // dev/test: check and install without clicking
                    check(true);
                    for _ in 0..60 {
                        std::thread::sleep(Duration::from_millis(500));
                        if matches!(status(), Status::Available { .. }) {
                            install();
                            return;
                        }
                    }
                }
                // At launch: install a new version right away (unless turned off). Only now, never later
                // in the session, so a running replay buffer is never thrown away by a restart.
                if core().settings().auto_update && !std::env::args().any(|a| a == "--updated") {
                    std::thread::sleep(Duration::from_secs(3));
                    if let Ok((version, url)) = fetch_latest() {
                        if newer(&version, release::VERSION) {
                            *LATEST.lock().unwrap() = Some((version.clone(), url.clone()));
                            set(Status::Available { version: version.clone(), url });
                            crate::app::hud_set(crate::app::HudPhase::Working {
                                title: "Updating Ferrocap".into(),
                                detail: format!("Installing version {version}"),
                                progress: None,
                            });
                            install();
                            return;
                        }
                        set(Status::UpToDate);
                    }
                }
                std::thread::sleep(Duration::from_secs(20));
                loop {
                    if !matches!(status(), Status::Downloading(_)) {
                        check(false);
                    }
                    std::thread::sleep(Duration::from_secs(6 * 3600));
                }
            })
            .ok();
    }

    fn old_path(exe: &PathBuf) -> PathBuf {
        exe.with_extension("old.exe")
    }

    /// Remove the previous version left behind by an update.
    pub fn cleanup_old() {
        if let Ok(exe) = std::env::current_exe() {
            let old = old_path(&exe);
            std::thread::spawn(move || {
                for _ in 0..10 {
                    if !old.exists() || std::fs::remove_file(&old).is_ok() {
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            });
        }
    }

    /// Download the new version, swap it in and restart.
    pub fn install() {
        let Some((version, url)) = LATEST.lock().unwrap().clone() else { return };
        if BUSY.swap(true, Ordering::SeqCst) {
            return;
        }
        set(Status::Downloading(0));
        std::thread::spawn(move || {
            let r = (|| -> Result<(), String> {
                let exe = std::env::current_exe().map_err(|e| e.to_string())?;
                let new = exe.with_extension("new.exe");
                let _ = std::fs::remove_file(&new);
                let mut c = sys::quiet("curl.exe").args(["-L", "--fail", "--silent", "--retry", "3", "-o"]).arg(&new).arg(&url).spawn().map_err(|e| e.to_string())?;
                loop {
                    match c.try_wait() {
                        Ok(Some(st)) if st.success() => break,
                        Ok(Some(_)) => return Err("Download failed. Try again in a bit.".into()),
                        Ok(None) => {
                            set(Status::Downloading(std::fs::metadata(&new).map(|m| m.len()).unwrap_or(0)));
                            std::thread::sleep(Duration::from_millis(200));
                        }
                        Err(e) => return Err(e.to_string()),
                    }
                }
                // sanity check: a real Windows exe of plausible size
                let head = std::fs::read(&new).map_err(|e| e.to_string())?;
                if head.len() < 1_000_000 || &head[..2] != b"MZ" {
                    let _ = std::fs::remove_file(&new);
                    return Err("The download was damaged. Try again.".into());
                }
                let old = old_path(&exe);
                let _ = std::fs::remove_file(&old);
                std::fs::rename(&exe, &old).map_err(|e| format!("Couldn't replace Ferrocap: {e}"))?;
                if let Err(e) = std::fs::rename(&new, &exe) {
                    let _ = std::fs::rename(&old, &exe); // put the old one back
                    return Err(format!("Couldn't replace Ferrocap: {e}"));
                }
                // start the new version once this one has exited (it holds the single-instance lock)
                // started hidden in the tray (with Windows): come back hidden too
                let tray = if crate::START_HIDDEN.load(Ordering::SeqCst) { " --tray" } else { "" };
                let cmd = format!("ping -n 3 127.0.0.1 >nul & start \"\" \"{}\" --updated{tray}", exe.display());
                {
                    use std::os::windows::process::CommandExt;
                    std::process::Command::new("cmd.exe").raw_arg("/c").raw_arg(&cmd).creation_flags(sys::CREATE_NO_WINDOW).spawn().map_err(|e| e.to_string())?;
                }
                Ok(())
            })();
            BUSY.store(false, Ordering::SeqCst);
            match r {
                Ok(()) => core().request_quit(),
                Err(e) => {
                    set(Status::Error(e.clone()));
                    core().toast(ToastKind::Error, "Update failed", format!("{e} (version {version})"), None);
                }
            }
        });
    }
}

// ================================================================================================
// snip
// ================================================================================================

mod share {
    //! "Send to Discord": posts a clip or screenshot to a Discord channel through a webhook link the
    //! user made in their server. Clips bigger than the server's upload limit are shrunk to fit first
    //! (bitrate from the limit and the clip's length; lower resolution only when that bitrate is low).

    use std::io::{BufRead, BufReader, Read};
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicU32, Ordering};

    use crate::app::{HudPhase, ToastKind, core, hud_set};
    use crate::sys;

    pub fn webhook_ok(u: &str) -> bool {
        let u = u.trim().trim_matches('"').trim_matches('\'').trim();
        let rest = ["https://discord.com/api/", "https://discordapp.com/api/", "https://canary.discord.com/api/", "https://ptb.discord.com/api/"]
            .iter()
            .find_map(|p| u.strip_prefix(p));
        let Some(rest) = rest else { return false };
        let after = if let Some(r) = rest.strip_prefix("webhooks/") {
            Some(r)
        } else if let Some(v) = rest.strip_prefix('v') {
            v.find("/webhooks/").filter(|&i| i > 0 && v[..i].bytes().all(|b| b.is_ascii_digit())).map(|i| &v[i + 10..])
        } else {
            None
        };
        after.is_some_and(|r| r.contains('/') && r.len() > 12)
    }

    /// Send `path` to the Discord webhook from Settings (in the background).
    pub fn send_to_discord(path: PathBuf, title: Option<String>) {
        let s = core().settings();
        let hook = s.discord_webhook.trim().trim_matches('"').trim_matches('\'').trim().to_string();
        if !webhook_ok(&hook) {
            core().toast(ToastKind::Error, "Discord isn't set up yet", "Paste your Discord webhook link in Settings → General → Send to Discord.", None);
            *core().goto.lock().unwrap() = Some(3);
            core().repaint();
            return;
        }
        let limit = (s.discord_max_mb.clamp(1, 500) as u64) * 1_000_000 * 99 / 100;
        std::thread::spawn(move || {
            hud_set(HudPhase::Working { title: "Sending to Discord".into(), detail: name_of(&path), progress: None });
            match run(&path, &hook, limit, title) {
                Ok(()) => {
                    hud_set(HudPhase::Done { title: "Sent to Discord".into(), detail: name_of(&path) });
                    core().toast(ToastKind::Clip, "Sent to Discord", name_of(&path), None);
                }
                Err(e) => {
                    hud_set(HudPhase::Failed { detail: e.clone() });
                    core().toast(ToastKind::Error, "Couldn't send to Discord", e, None);
                }
            }
        });
    }

    fn name_of(p: &Path) -> String {
        p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
    }

    fn run(path: &Path, hook: &str, limit: u64, title: Option<String>) -> Result<(), String> {
        let size = std::fs::metadata(path).map_err(|_| "The file isn't there any more.".to_string())?.len();
        let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let video = matches!(ext.as_str(), "mp4" | "mkv" | "mov" | "webm");
        let mut temp: Option<PathBuf> = None;
        let send: PathBuf = if size <= limit {
            path.to_path_buf()
        } else if video {
            let step = |p: f32| hud_set(HudPhase::Working { title: "Sending to Discord".into(), detail: "Shrinking it to fit Discord's limit".into(), progress: Some(p) });
            step(0.0);
            let t = temp_mp4("discord");
            shrink(path, limit, 1440, &t, &AtomicU32::new(0), &step)?;
            temp = Some(t.clone());
            t
        } else {
            // a huge screenshot: as a high-quality JPEG instead
            let img = image::open(path).map_err(|e| e.to_string())?.to_rgb8();
            let t = std::env::temp_dir().join(format!("ferrocap-discord-{}.jpg", std::process::id()));
            let f = std::fs::File::create(&t).map_err(|e| e.to_string())?;
            image::codecs::jpeg::JpegEncoder::new_with_quality(std::io::BufWriter::new(f), 88).encode_image(&img).map_err(|e| e.to_string())?;
            temp = Some(t.clone());
            t
        };
        hud_set(HudPhase::Working { title: "Sending to Discord".into(), detail: "Uploading".into(), progress: None });
        let r = upload(&send, hook, title);
        if let Some(t) = temp {
            let _ = std::fs::remove_file(t);
        }
        r
    }

    /// Shrink a clip to fit `limit` bytes (for posting); a temporary file. `progress` gets 0..1.
    pub fn shrink_to(path: &Path, limit: u64, progress: &dyn Fn(f32)) -> Result<PathBuf, String> {
        let out = temp_mp4("post");
        shrink(path, limit, 1080, &out, &AtomicU32::new(0), progress).map(|_| out)
    }

    /// A name for a temporary clip nothing else is using.
    pub fn temp_mp4(what: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        std::env::temp_dir().join(format!("ferrocap-{what}-{}-{}.mp4", std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
    }

    /// Ending of an export that isn't finished yet.
    pub const PART: &str = "ferrocap-part";

    /// Remove what an export or upload left behind when Ferrocap or the PC was shut down in the middle of it.
    pub fn sweep_leftovers(clips: PathBuf) {
        let old = |e: &std::fs::DirEntry| {
            e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() > 3600)
        };
        for e in std::fs::read_dir(std::env::temp_dir()).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if ["edit", "discord", "post", "probe", "pass", "test"].iter().any(|k| n.starts_with(&format!("ferrocap-{k}-"))) && old(&e) {
                let _ = std::fs::remove_file(e.path());
            }
        }
        for e in std::fs::read_dir(clips).into_iter().flatten().flatten() {
            if e.path().extension().is_some_and(|x| x == PART) && old(&e) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    pub fn shrink_for_test(path: &Path, limit: u64) -> Result<(PathBuf, u64, f32), String> {
        let (out, t0) = (temp_mp4("test"), std::time::Instant::now());
        shrink(path, limit, 1440, &out, &AtomicU32::new(0), &|_| {})?;
        let n = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        Ok((out, n, t0.elapsed().as_secs_f32()))
    }

    /// Run ffmpeg quietly, behind the game, reporting how many seconds of the clip are done.
    fn encode(args: &[String], pid: &AtomicU32, done: &dyn Fn(f64)) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        let ff = sys::ffmpeg_path().ok_or("ffmpeg.exe not found")?;
        let mut c = sys::quiet(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-progress", "pipe:1", "-nostats"])
            .args(args)
            .creation_flags(sys::CREATE_NO_WINDOW | sys::BELOW_NORMAL)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        sys::adopt_child(&c);
        pid.store(c.id(), Ordering::SeqCst);
        let mut err = c.stderr.take().unwrap();
        let et = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = err.read_to_string(&mut s);
            s
        });
        for line in BufReader::new(c.stdout.take().unwrap()).lines().map_while(Result::ok) {
            if let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) {
                done(us / 1e6);
            }
        }
        let st = c.wait();
        let e = et.join().unwrap_or_default();
        if st.is_ok_and(|s| s.success()) {
            return Ok(());
        }
        Err(crate::engine::tidy_error(e.lines().last().unwrap_or("shrinking failed")))
    }

    /// Bits a second this clip needs at 720p to look good (x264 quality 23), from three short samples:
    /// a menu or a slow game needs a tenth of what Rocket League does.
    fn appetite(path: &Path, dur: f64, fps: f64) -> Option<f64> {
        let len = (dur / 3.0).min(1.0);
        let sample = |at: f64| -> Option<u64> {
            let out = temp_mp4("probe").with_extension("h264");
            let args: Vec<String> = [
                "-ss", &format!("{:.2}", dur * at), "-t", &format!("{len:.2}"), "-i", &path.to_string_lossy(), "-map", "0:v:0",
                "-vf", &format!("fps={fps},scale=-2:720:flags=bicubic,format=yuv420p"), "-c:v", "libx264", "-preset", "veryfast",
                "-crf", "23", "-f", "h264", &out.to_string_lossy(),
            ]
            .map(String::from)
            .to_vec();
            let n = encode(&args, &AtomicU32::new(0), &|_| {}).ok().and_then(|_| std::fs::metadata(&out).ok()).map(|m| m.len());
            let _ = std::fs::remove_file(&out);
            n
        };
        let got: Vec<u64> = std::thread::scope(|s| {
            let t = [0.15, 0.5, 0.82].map(|at| s.spawn(move || sample(at)));
            t.into_iter().filter_map(|t| t.join().ok().flatten()).collect()
        });
        let bytes: u64 = got.iter().sum();
        (bytes > 0).then(|| bytes as f64 * 8.0 / (len * got.len() as f64))
    }

    /// Re-encode a clip into `out` so it fits in `limit` bytes, looking as good as that allows.
    ///
    /// Two passes: the first learns where the action is, the second spends the bits there (a clip with little
    /// going on is usually done after one). Together with picking the resolution from the clip itself, 30 s
    /// of Rocket League in 10 MB score about 15 VMAF points more, and 20 in their worst moments, than the
    /// single fast pass at 480p this used to be.
    pub fn shrink(path: &Path, limit: u64, max_h: u32, out: &Path, pid: &AtomicU32, progress: &dyn Fn(f32)) -> Result<(), String> {
        let pr = crate::editor::probe(path).ok_or("Couldn't read the clip.")?;
        let dur = pr.duration.max(0.5);
        let audio = !pr.tracks.is_empty();
        // (two passes land within about 1% of what's asked; going over costs a whole extra pass)
        let total = limit as f64 * 8.0 * 0.98 / dur;
        let a_kbps = match total as u64 {
            _ if !audio => 0,
            0..=700_000 => 64,
            700_001..=1_600_000 => 96,
            1_600_001..=8_000_000 => 128,
            _ => 192,
        };
        // (the file's own index takes about 12 kbit/s)
        let mut v_bps = total - a_kbps as f64 * 1000.0 - 12_000.0;
        if v_bps < 200_000.0 {
            return Err(format!("At {:.0} s it's too long to fit in {:.0} MB. Trim it in the editor first.", dur, limit as f64 / 1e6));
        }
        let mut fps = pr.fps.min(60.0);
        let need = appetite(path, dur, fps).unwrap_or(4_000_000.0);
        progress(0.05);
        // the quality 720p would get (lower is better, 6 steps = twice the bits), and the picture size that
        // looks best with it (compared by VMAF on fast and slow clips)
        let q720 = 23.0 + 6.0 * (need / v_bps).log2();
        let h = [(17.0, 1440), (24.0, 1080), (26.0, 900), (29.5, 810), (35.5, 720), (40.0, 576)].iter().find(|x| q720 <= x.0).map_or(480, |x| x.1);
        let h = h.min(max_h).min(pr.height.max(2)) & !1;
        if q720 > 42.0 {
            fps = fps.min(30.0);
        }
        let w = pr.width as f64 * h as f64 / pr.height.max(1) as f64;
        // while someone plays, half of the processor is left alone
        let playing = crate::procs::game_exe().is_some() && !sys::own_window_foreground();
        let cores = std::thread::available_parallelism().map_or(8, |n| n.get()) as f64 * if playing { 0.5 } else { 1.0 };
        let work = dur * fps * w * h as f64 / 1e6 * 16.0 / cores.max(2.0);
        // slower settings look a little better (about 1 VMAF point a step): spend that on short clips, and
        // keep a long one from taking minutes
        let preset = match work {
            w if w < 700.0 => "slow",
            w if w < 2_600.0 => "medium",
            w if w < 8_000.0 => "fast",
            _ => "faster",
        };
        let log = temp_mp4("pass").with_extension("stats");
        let common = |v_bps: f64| -> Vec<String> {
            let mut a = Vec::new();
            // the processor reads clips up to 1440p quicker than frames come back from the graphics card; big
            // ones, or with a game running, the card does it
            if playing || pr.width as u64 * pr.height as u64 > 3_700_000 {
                a.extend(["-hwaccel".into(), "auto".into()]);
            }
            a.extend(["-i", &path.to_string_lossy(), "-map", "0:v:0"].map(String::from));
            a.extend(["-vf".into(), format!("fps={fps},scale=-2:{h}:flags=lanczos,setsar=1,format=yuv420p")]);
            a.extend(["-c:v", "libx264", "-preset", preset, "-profile:v", "high", "-g", "240"].map(String::from));
            if playing {
                a.extend(["-threads".into(), format!("{:.0}", cores.max(2.0))]);
            }
            a.extend(["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709"].map(String::from));
            a.extend(["-maxrate".into(), format!("{:.0}", v_bps * 2.5), "-bufsize".into(), format!("{:.0}", v_bps * 4.0)]);
            a
        };
        let finish = |a: &mut Vec<String>| {
            if audio {
                a.extend(["-map".into(), "0:a:0".into(), "-c:a".into(), "aac".into(), "-b:a".into(), format!("{a_kbps}k"), "-ac".into(), "2".into()]);
            }
            a.extend(["-map_metadata".into(), "0".into(), "-movflags".into(), "+faststart".into(), "-f".into(), "mp4".into(), out.to_string_lossy().to_string()]);
        };
        let size = || std::fs::metadata(out).map(|m| m.len()).unwrap_or(u64::MAX);
        let pass = |a: &mut Vec<String>, n: &str| {
            a.extend(["-pass".into(), n.into(), "-passlogfile".into(), log.to_string_lossy().to_string()]);
        };
        let clean = || {
            for ext in ["-0.log", "-0.log.mbtree"] {
                let _ = std::fs::remove_file(format!("{}{ext}", log.to_string_lossy()));
            }
        };
        let mut a = common(v_bps);
        pass(&mut a, "1");
        // Room for (nearly) all the clip can use: make it at a fixed, high quality right away. That's usually
        // it, in one pass; when it comes out too big it still counts as the first of the two.
        let q = q720 + 9.0 * (h as f64 / 720.0).log2();
        let easy = q < 22.0;
        if easy {
            a.extend(["-crf".into(), format!("{:.1}", (q + 1.0).max(17.0)), "-fastfirstpass".into(), "0".into()]);
            finish(&mut a);
        } else {
            a.extend(["-b:v".into(), format!("{v_bps:.0}")]);
            a.extend(["-an", "-f", "null", "-"].map(String::from));
        }
        let first = if easy { 0.6 } else { 0.3 };
        let mut r = encode(&a, pid, &|s| progress(0.05 + first * (s / dur) as f32));
        for _ in 0..3 {
            if r.is_err() || (easy && size() <= limit) {
                break;
            }
            let mut a = common(v_bps);
            pass(&mut a, "2");
            a.extend(["-b:v".into(), format!("{v_bps:.0}")]);
            finish(&mut a);
            r = encode(&a, pid, &|s| progress(0.05 + first + (0.95 - first) * (s / dur) as f32));
            if r.is_err() || size() <= limit {
                break;
            }
            // a hair over: aim that much lower
            v_bps *= limit as f64 / size() as f64 * 0.985;
        }
        clean();
        r?;
        if size() <= limit {
            return Ok(());
        }
        let _ = std::fs::remove_file(out);
        Err("Couldn't shrink it enough. Trim it in the editor first.".into())
    }

    fn upload(file: &Path, hook: &str, title: Option<String>) -> Result<(), String> {
        let name = name_of(file);
        let content = match title {
            Some(t) if !t.is_empty() => format!("{t} · clipped with Ferrocap"),
            _ => "Clipped with Ferrocap".to_string(),
        };
        let payload = serde_json::json!({ "content": content, "username": "Ferrocap" }).to_string();
        let url = if hook.contains('?') { format!("{hook}&wait=true") } else { format!("{hook}?wait=true") };
        let o = sys::quiet("curl.exe")
            .args(["-sS", "--max-time", "600", "-w", "\n%{http_code}", "-F"])
            .arg(format!("payload_json={payload}"))
            .arg("-F")
            .arg(format!("files[0]=@{};filename={}", file.display(), name))
            .arg(&url)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("curl: {e}"))?;
        let out = String::from_utf8_lossy(&o.stdout).to_string();
        let code: u32 = out.lines().last().and_then(|l| l.trim().parse().ok()).unwrap_or(0);
        match code {
            200..=299 => Ok(()),
            413 => Err("Too big for this Discord server. Lower the size limit in Settings, or trim the clip.".into()),
            401 | 403 | 404 => Err("Discord didn't accept the webhook link. Make a new one and paste it in Settings.".into()),
            0 => Err(crate::engine::tidy_error(String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("No connection to Discord."))),
            c => Err(format!("Discord answered {c}.")),
        }
    }
}

mod snip {
    //! Snipping: Win+Shift+S (or tray / top bar) freezes the screen under the cursor, then you pick a
    //! region, a window or the whole screen. The snip opens in an editor with drawing tools.

    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use eframe::egui::{
        self, Align2, Color32, CornerRadius, Key, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2, ViewportCommand, pos2, vec2,
    };

    use crate::app::{ToastKind, core};
    use crate::sys;
    use crate::theme::*;

    #[derive(Clone)]
    pub struct Img {
        pub rgba: Vec<u8>,
        pub w: u32,
        pub h: u32,
    }

    impl Img {
        pub(crate) fn crop(&self, x: u32, y: u32, w: u32, h: u32) -> Img {
            let (x, y) = (x.min(self.w - 1), y.min(self.h - 1));
            let (w, h) = (w.min(self.w - x).max(1), h.min(self.h - y).max(1));
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for row in y..y + h {
                let s = ((row * self.w + x) * 4) as usize;
                out.extend_from_slice(&self.rgba[s..s + (w * 4) as usize]);
            }
            Img { rgba: out, w, h }
        }
    }

    struct Pending {
        shot: Img,
        /// monitor origin + size in physical pixels
        mon: (i32, i32, i32, i32),
        /// visible top-level windows, z-order, physical absolute rects
        wins: Vec<(i32, i32, i32, i32)>,
        restore_main: bool,
    }

    static PENDING: Mutex<Option<Pending>> = Mutex::new(None);
    static SNIP_T0: Mutex<Option<Instant>> = Mutex::new(None);

    /// Timing of the current snip, written as one line to %LOCALAPPDATA%\Ferrocap\snip.log when it closes:
    /// how long the grab and the first frame took, and every frame's time over the first 3 seconds.
    struct SnipTimes {
        start: Instant,
        grab_ms: f32,
        /// (ms since the key press, ms this frame's overlay took to draw)
        frames: Vec<(f32, f32)>,
        /// named steps along the way (ms since the key press)
        events: Vec<(&'static str, f32)>,
    }

    /// Note a step of the current snip in snip.log.
    pub fn snip_event(name: &'static str) {
        let mut st = SNIP_TIMES.lock().unwrap();
        if let Some(t) = st.as_mut() {
            let at = t.start.elapsed().as_secs_f32() * 1000.0;
            t.events.push((name, at));
        } else {
            // between snips (e.g. the main window being put back): a line of its own
            drop(st);
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(crate::settings::cache_dir().join("snip.log")) {
                let _ = writeln!(f, "[{}] {name}", sys::timestamp());
            }
        }
    }
    static SNIP_TIMES: Mutex<Option<SnipTimes>> = Mutex::new(None);

    fn snip_times_frame(draw_ms: f32) {
        if let Some(t) = SNIP_TIMES.lock().unwrap().as_mut() {
            let at = t.start.elapsed().as_secs_f32() * 1000.0;
            if at < 3000.0 {
                t.frames.push((at, draw_ms));
            }
        }
    }

    fn snip_times_write() {
        let Some(t) = SNIP_TIMES.lock().unwrap().take() else {
            log::warn!("snip log: no timing recorded");
            return;
        };
        let first = t.frames.first().map(|f| f.0).unwrap_or(0.0);
        // the window is shown (uncloaked) after its 3rd frame
        let shown = t.frames.get(2).map(|f| f.0).unwrap_or(0.0);
        let gaps: Vec<String> = t.frames.windows(2).skip(2).map(|w| format!("{:.0}", w[1].0 - w[0].0)).collect();
        let slow_draws: Vec<String> = t.frames.iter().skip(1).filter(|f| f.1 > 8.0).map(|f| format!("{:.0}@{:.0}", f.1, f.0)).collect();
        let ev: Vec<String> = t.events.iter().map(|e| format!("{} {:.0}", e.0, e.1)).collect();
        let line = format!(
            "[{}] steps: {} | grab {:.0} ms, first frame at {:.0} ms (took {:.0} ms), on screen at {:.0} ms | frame gaps after showing (ms): {} | slow draws (ms@time): {}
",
            sys::timestamp(),
            ev.join(", "),
            t.grab_ms,
            first,
            t.frames.first().map(|f| f.1).unwrap_or(0.0),
            shown,
            gaps.join(" "),
            if slow_draws.is_empty() { "none".to_string() } else { slow_draws.join(" ") }
        );
        use std::io::Write as _;
        let path = crate::settings::cache_dir().join("snip.log");
        // keep it small: start over past 200 KB (the previous one is kept as snip.old.log)
        if std::fs::metadata(&path).map(|m| m.len() > 200_000).unwrap_or(false) {
            let _ = std::fs::rename(&path, path.with_file_name("snip.old.log"));
        }
        match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(line.as_bytes()) {
                    log::warn!("snip log: write failed: {e}");
                }
            }
            Err(e) => log::warn!("snip log: open failed: {e}"),
        }
    }
    static PENDING_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

    pub fn has_pending() -> bool {
        PENDING.lock().unwrap().is_some() || PENDING_FILE.lock().unwrap().is_some() || RESULT.lock().unwrap().is_some()
    }

    /// A finished snip from the overlay window (see `snipwin`) for the app: (image or cancelled, monitor,
    /// bring the main window back)
    static RESULT: Mutex<Option<(Option<Img>, (i32, i32, i32, i32), bool)>> = Mutex::new(None);

    /// The overlay window is done. Copy-only snips and plain cancels are finished right here; the rest
    /// (the editor, bringing Ferrocap back) is the app's.
    pub fn deliver(r: Option<Img>, mon: (i32, i32, i32, i32), restore_main: bool) {
        match r {
            Some(img) => {
                // Win+Shift+S with "copy only": straight to the clipboard, no editor (the Snip button in
                // Ferrocap, which sets restore_main, still opens the editor)
                if core().settings().snip_copy_only && !restore_main {
                    copy_img(&img);
                    core().toast(crate::app::ToastKind::Shot, "Copied to clipboard", format!("Snip {} × {}", img.w, img.h), None);
                    return;
                }
                *RESULT.lock().unwrap() = Some((Some(img), mon, restore_main));
                core().repaint();
            }
            None if restore_main => {
                *RESULT.lock().unwrap() = Some((None, mon, true));
                core().repaint();
            }
            None => {}
        }
    }

    /// The overlay window is up (or about to be).
    pub fn overlay_busy() -> bool {
        crate::snipwin::is_open()
    }

    /// snip.log line for a snip made with the overlay window.
    pub fn native_log(t0: Instant, shown_at: Option<f32>, frames: u32) {
        let Some(t) = SNIP_TIMES.lock().unwrap().take() else { return };
        let ev: Vec<String> = t.events.iter().map(|e| format!("{} {:.0}", e.0, e.1)).collect();
        let open_s = t0.elapsed().as_secs_f32();
        let line = format!(
            "[{}] overlay window | steps: {} | grab {:.0} ms, on screen at {} ms | {} frames in {:.1} s
",
            sys::timestamp(),
            ev.join(", "),
            t.grab_ms,
            shown_at.map(|v| format!("{v:.0}")).unwrap_or_else(|| "-".into()),
            frames,
            open_s
        );
        use std::io::Write as _;
        let path = crate::settings::cache_dir().join("snip.log");
        if std::fs::metadata(&path).map(|m| m.len() > 200_000).unwrap_or(false) {
            let _ = std::fs::rename(&path, path.with_file_name("snip.old.log"));
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = f.write_all(line.as_bytes());
        }
    }

    /// Freeze the monitor under the cursor and open the overlay. `delay_ms` lets our own window hide first.
    pub fn trigger(delay_ms: u64, restore_main: bool) {
        std::thread::spawn(move || {
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            let (cx, cy) = sys::cursor_pos();
            let mons = sys::monitors();
            let m = mons.iter().copied().find(|m| cx >= m.x && cx < m.x + m.w && cy >= m.y && cy < m.y + m.h).unwrap_or(mons[0]);
            let t0 = Instant::now();
            if let Some((rgba, w, h)) = crate::prof::time("snip_grab", || sys::grab_screen(m.x, m.y, m.w, m.h)) {
                let wins = crate::prof::time("snip_wins", sys::window_rects);
                *SNIP_T0.lock().unwrap() = Some(t0);
                *SNIP_TIMES.lock().unwrap() = Some(SnipTimes { start: t0, grab_ms: t0.elapsed().as_secs_f32() * 1000.0, frames: Vec::new(), events: Vec::new() });
                if crate::procs::game_name().is_some() {
                    snip_event("game running");
                }
                // Ferrocap's own overlay window; the old one (a window of the UI) if that isn't available
                let job = crate::snipwin::Job { shot: Img { rgba, w, h }, mon: (m.x, m.y, m.w, m.h), wins, restore_main, hz: m.hz, t0 };
                if let Err(job) = crate::snipwin::show(job) {
                    *PENDING.lock().unwrap() = Some(Pending { shot: job.shot, mon: job.mon, wins: job.wins, restore_main: job.restore_main });
                    core().repaint();
                }

            }
        });
    }

    /// Open an existing image (e.g. an F9 screenshot) in the editor.
    pub fn open_file(path: PathBuf) {
        *PENDING_FILE.lock().unwrap() = Some(path);
        core().repaint();
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Region,
        Window,
        Screen,
    }

    struct Overlay {
        shot: Img,
        tex: egui::TextureHandle,
        mon: (i32, i32, i32, i32),
        wins: Vec<(i32, i32, i32, i32)>,
        mode: Mode,
        drag: Option<(Pos2, Pos2)>,
        opened: Instant,
        ppp: f32,
        restore_main: bool,
        /// Esc state last frame (Esc is also read globally, in case the overlay didn't get focus)
        esc_was_down: bool,
        got_focus: bool,
        focus_asked: bool,
    }

    // ------------------------------------------------------------------ editor model

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Tool {
        Pen,
        Highlighter,
        Arrow,
        Line,
        Rect,
        Ellipse,
        Text,
        Pixelate,
        Crop,
        Eraser,
    }

    impl Tool {
        const ALL: [Tool; 10] = [
            Tool::Pen,
            Tool::Highlighter,
            Tool::Arrow,
            Tool::Line,
            Tool::Rect,
            Tool::Ellipse,
            Tool::Text,
            Tool::Pixelate,
            Tool::Crop,
            Tool::Eraser,
        ];
        fn icon(self) -> Icon {
            match self {
                Tool::Pen => Icon::Pen,
                Tool::Highlighter => Icon::Highlighter,
                Tool::Arrow => Icon::Arrow,
                Tool::Line => Icon::LineTool,
                Tool::Rect => Icon::RectTool,
                Tool::Ellipse => Icon::EllipseTool,
                Tool::Text => Icon::TextTool,
                Tool::Pixelate => Icon::Pixelate,
                Tool::Crop => Icon::Crop,
                Tool::Eraser => Icon::Eraser,
            }
        }
        fn name(self) -> &'static str {
            match self {
                Tool::Pen => "Pen  P",
                Tool::Highlighter => "Highlighter  H",
                Tool::Arrow => "Arrow  A",
                Tool::Line => "Line  L",
                Tool::Rect => "Rectangle  R",
                Tool::Ellipse => "Ellipse  O",
                Tool::Text => "Text  T",
                Tool::Pixelate => "Pixelate (hide names, chat…)  X",
                Tool::Crop => "Crop  C",
                Tool::Eraser => "Eraser: click a drawing to remove it  E",
            }
        }
        fn key(self) -> Key {
            match self {
                Tool::Pen => Key::P,
                Tool::Highlighter => Key::H,
                Tool::Arrow => Key::A,
                Tool::Line => Key::L,
                Tool::Rect => Key::R,
                Tool::Ellipse => Key::O,
                Tool::Text => Key::T,
                Tool::Pixelate => Key::X,
                Tool::Crop => Key::C,
                Tool::Eraser => Key::E,
            }
        }
    }

    #[derive(Clone, Debug)]
    enum Mark {
        Pen { pts: Vec<Pos2>, color: Color32, w: f32, hl: bool },
        Line { a: Pos2, b: Pos2, color: Color32, w: f32, arrow: bool },
        Rect { r: Rect, color: Color32, w: f32 },
        Ellipse { r: Rect, color: Color32, w: f32 },
        Text { pos: Pos2, text: String, color: Color32, size: f32 },
    }

    impl Mark {
        fn bounds(&self) -> Rect {
            match self {
                Mark::Pen { pts, w, .. } => Rect::from_points(pts).expand(*w),
                Mark::Line { a, b, w, .. } => Rect::from_two_pos(*a, *b).expand(*w * 3.0),
                Mark::Rect { r, w, .. } | Mark::Ellipse { r, w, .. } => r.expand(*w),
                Mark::Text { pos, text, size, .. } => {
                    let lines = text.lines().count().max(1) as f32;
                    let longest = text.lines().map(|l| l.chars().count()).max().unwrap_or(1) as f32;
                    Rect::from_min_size(*pos, vec2(longest * size * 0.55, lines * size * 1.25))
                }
            }
        }
        fn translate(&mut self, d: Vec2) {
            match self {
                Mark::Pen { pts, .. } => pts.iter_mut().for_each(|p| *p += d),
                Mark::Line { a, b, .. } => {
                    *a += d;
                    *b += d;
                }
                Mark::Rect { r, .. } | Mark::Ellipse { r, .. } => *r = r.translate(d),
                Mark::Text { pos, .. } => *pos += d,
            }
        }
    }

    #[derive(Clone)]
    struct State {
        base: Option<Img>, // only stored when the base image changed (pixelate / crop)
        marks: Vec<Mark>,
    }

    const PALETTE: [Color32; 8] = [
        Color32::from_rgb(0xff, 0x3b, 0x30),
        Color32::from_rgb(0xff, 0x5b, 0x14),
        Color32::from_rgb(0xff, 0xd6, 0x0a),
        Color32::from_rgb(0x34, 0xc7, 0x59),
        Color32::from_rgb(0x0a, 0x84, 0xff),
        Color32::from_rgb(0xbf, 0x5a, 0xf2),
        Color32::WHITE,
        Color32::from_rgb(0x12, 0x12, 0x12),
    ];

    struct Editor {
        base: Img,
        tex: Option<egui::TextureHandle>,
        dirty: bool,
        marks: Vec<Mark>,
        undo: Vec<State>,
        redo: Vec<State>,
        tool: Tool,
        color: Color32,
        size: f32,
        drawing: Option<Mark>,
        drag_rect: Option<(Pos2, Pos2)>,
        text: Option<(Pos2, String, bool)>,
        saved: Option<PathBuf>,
        flash: Option<(String, Instant)>,
        opened: Instant,
        title: String,
        ppp: f32,
        mon: (i32, i32, i32, i32),
    }

    pub struct SnipUi {
        overlay: Option<Overlay>,
        editor: Option<Editor>,
    }

    impl SnipUi {
        pub fn new() -> Self {
            Self { overlay: None, editor: None }
        }

        pub fn active(&self) -> bool {
            self.overlay.is_some() || self.editor.is_some()
        }

        pub fn overlay_open(&self) -> bool {
            self.overlay.is_some()
        }

        fn ppp(ctx: &egui::Context) -> f32 {
            ctx.input(|i| i.viewport().native_pixels_per_point).unwrap_or(ctx.pixels_per_point()).max(0.5)
        }

        pub fn poll(&mut self, ctx: &egui::Context) {
            if let Some(p) = PENDING.lock().unwrap().take() {
                snip_event("poll");
                let tex = crate::prof::time("snip_tex", || ctx.load_texture(
                    "snip-frozen",
                    egui::ColorImage::from_rgba_unmultiplied([p.shot.w as usize, p.shot.h as usize], &p.shot.rgba),
                    egui::TextureOptions::NEAREST,
                ));
                self.overlay = Some(Overlay {
                    shot: p.shot,
                    tex,
                    mon: p.mon,
                    wins: p.wins,
                    mode: Mode::Region,
                    drag: None,
                    opened: Instant::now(),
                    ppp: Self::ppp(ctx),
                    restore_main: p.restore_main,
                    // already down (pressed before the overlay opened) shouldn't count as a new press
                    esc_was_down: sys::key_down(0x1B),
                    got_focus: false,
                    focus_asked: false,
                });
            }
            if let Some((r, mon, restore_main)) = RESULT.lock().unwrap().take() {
                if restore_main {
                    // Go through start_reveal (draws off-screen with dark brush before moving on-screen)
                    // instead of raw Visible(true), which flashed white.
                    core().request_show();
                }
                if let Some(img) = r {
                    if core().settings().copy_shot {
                        copy_img(&img);
                    }
                    let title = format!("Snip {}", sys::timestamp().replace('_', " "));
                    self.open_editor(ctx, img, title, mon, None);
                    if let Some(e) = self.editor.as_mut() {
                        e.flash = Some((if core().settings().copy_shot { "Copied to clipboard".into() } else { "Snip ready".into() }, Instant::now()));
                    }
                }
            }
            if let Some(path) = PENDING_FILE.lock().unwrap().take() {
                if let Ok(img) = image::open(&path) {
                    let img = img.to_rgba8();
                    let (w, h) = img.dimensions();
                    let title = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    let mons = sys::monitors();
                    let m = mons[0];
                    self.open_editor(ctx, Img { rgba: img.into_raw(), w, h }, title, (m.x, m.y, m.w, m.h), Some(path));
                }
            }
        }

        fn open_editor(&mut self, ctx: &egui::Context, img: Img, title: String, mon: (i32, i32, i32, i32), saved: Option<PathBuf>) {
            self.editor = Some(Editor {
                base: img,
                tex: None,
                dirty: true,
                marks: vec![],
                undo: vec![],
                redo: vec![],
                tool: Tool::Arrow,
                color: PALETTE[0],
                size: 5.0,
                drawing: None,
                drag_rect: None,
                text: None,
                saved,
                flash: None,
                opened: Instant::now(),
                title,
                ppp: Self::ppp(ctx),
                mon,
            });
        }

        pub fn ui(&mut self, ctx: &egui::Context) {
            if self.overlay.is_some() {
                let t = Instant::now();
                crate::prof::time("snip_overlay_ui", || self.overlay_ui(ctx));
                snip_times_frame(t.elapsed().as_secs_f32() * 1000.0);
                if self.overlay.is_none() {
                    snip_times_write();
                }
            }
            if self.editor.is_some() {
                self.editor_ui(ctx);
            }
        }

        // ------------------------------------------------------------------ overlay

        fn overlay_ui(&mut self, ctx: &egui::Context) {
            let o = self.overlay.as_mut().unwrap();
            let (mx, my, mw, mh) = o.mon;
            let builder = egui::ViewportBuilder::default()
                .with_title("Ferrocap snip")
                .with_transparent(true)
                .with_decorations(false)
                .with_resizable(false)
                .with_always_on_top()
                .with_taskbar(false)
                .with_active(true)
                .with_position(pos2(mx as f32 / o.ppp, my as f32 / o.ppp))
                // 2 px taller than the monitor: a borderless window that exactly covers the screen makes
                // Windows switch the display into fullscreen mode, which blinked black when the snip opened
                // and closed. The extra pixels hang off the bottom edge.
                .with_inner_size([mw as f32 / o.ppp, (mh as f32 + 2.0) / o.ppp]);
            let mut result: Option<Option<Img>> = None; // Some(None) = cancelled
            crate::safe_viewport(ctx, egui::ViewportId::from_hash_of("ferrocap-snip-overlay"), builder, |ui, _| {
                if let Some(t0) = SNIP_T0.lock().unwrap().take() {
                    crate::prof::add("snip_open_total", t0.elapsed().as_secs_f64() * 1000.0);
                }
                crate::prof::add("snip_dt", ui.input(|i| i.unstable_dt) as f64 * 1000.0);
                let p = pal();
                let full = ui.max_rect();
                let pt = ui.painter().clone();
                let sx = o.shot.w as f32 / full.width(); // image px per point
                let to_img = |q: Pos2| pos2((q.x - full.left()) * sx, (q.y - full.top()) * sx);
                let to_scr = |q: Pos2| pos2(full.left() + q.x / sx, full.top() + q.y / sx);
                // the screenshot at its exact size (the window is a touch taller than the monitor)
                let shot_r = Rect::from_min_size(full.min, vec2(full.width(), o.shot.h as f32 / sx));
                pt.image(o.tex.id(), shot_r, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);

                let resp = ui.interact(full, ui.id().with("snip-area"), Sense::click_and_drag());
                let hover = ui.input(|i| i.pointer.hover_pos());
                // Keep asking for keyboard focus until we have it (Windows can refuse while the window is
                // still being uncloaked), and let Esc cancel even without focus: it used to leave the
                // frozen screen stuck on top.
                let focused = ui.input(|i| i.viewport().focused).unwrap_or(false);
                // (from a helper thread, once: done here every frame, each try waited on the game and the
                // snip ran at 2 fps whenever Windows refused)
                if !focused && !o.focus_asked && sys::own_window_shown("Ferrocap snip") {
                    o.focus_asked = true;
                    std::thread::spawn(|| {
                        for _ in 0..3 {
                            sys::force_foreground("Ferrocap snip");
                            std::thread::sleep(Duration::from_millis(120));
                        }
                    });
                }
                if focused && !o.got_focus {
                    o.got_focus = true;
                    snip_event("focused");
                }
                let esc_down = sys::key_down(0x1B);
                if esc_down && !o.esc_was_down && !focused {
                    result = Some(None);
                }
                o.esc_was_down = esc_down;
                ui.input(|i| {
                    if i.key_pressed(Key::Escape) {
                        result = Some(None);
                    }
                    if i.key_pressed(Key::R) {
                        o.mode = Mode::Region;
                    }
                    if i.key_pressed(Key::W) {
                        o.mode = Mode::Window;
                    }
                    if i.key_pressed(Key::F) {
                        o.mode = Mode::Screen;
                    }
                });

                // the selection (in image px)
                let mut sel: Option<Rect> = None;
                match o.mode {
                    Mode::Region => {
                        if resp.drag_started() {
                            if let Some(q) = ui.input(|i| i.pointer.press_origin()) {
                                o.drag = Some((to_img(q), to_img(q)));
                            }
                        }
                        if let (Some((a, _)), Some(q)) = (o.drag, hover.or(resp.interact_pointer_pos())) {
                            if resp.dragged() || resp.drag_stopped() {
                                o.drag = Some((a, to_img(q)));
                            }
                        }
                        if let Some((a, b)) = o.drag {
                            sel = Some(Rect::from_two_pos(a, b));
                        }
                        if resp.drag_stopped() {
                            if let Some(r) = sel.filter(|r| r.width() >= 3.0 && r.height() >= 3.0) {
                                result = Some(Some(o.shot.crop(r.left() as u32, r.top() as u32, r.width() as u32, r.height() as u32)));
                            }
                            o.drag = None;
                        }
                    }
                    Mode::Window => {
                        if let Some(h) = hover {
                            let hi = to_img(h);
                            let (ax, ay) = (hi.x as i32 + mx, hi.y as i32 + my);
                            if let Some(&(x, y, w, hh)) = o.wins.iter().find(|(x, y, w, hh)| ax >= *x && ax < x + w && ay >= *y && ay < y + hh) {
                                let r = Rect::from_min_size(pos2((x - mx) as f32, (y - my) as f32), vec2(w as f32, hh as f32))
                                    .intersect(Rect::from_min_size(Pos2::ZERO, vec2(o.shot.w as f32, o.shot.h as f32)));
                                sel = Some(r);
                            }
                        }
                        if resp.clicked() {
                            if let Some(r) = sel {
                                result = Some(Some(o.shot.crop(r.left() as u32, r.top() as u32, r.width() as u32, r.height() as u32)));
                            }
                        }
                    }
                    Mode::Screen => {
                        sel = Some(Rect::from_min_size(Pos2::ZERO, vec2(o.shot.w as f32, o.shot.h as f32)));
                        if resp.clicked() {
                            result = Some(Some(o.shot.clone()));
                        }
                    }
                }

                // dim everything but the selection
                let dim = alpha(Color32::BLACK, 0.5);
                match sel.map(|r| Rect::from_min_max(to_scr(r.min), to_scr(r.max))) {
                    Some(s) => {
                        pt.rect_filled(Rect::from_min_max(full.min, pos2(full.right(), s.top())), CornerRadius::ZERO, dim);
                        pt.rect_filled(Rect::from_min_max(pos2(full.left(), s.bottom()), full.max), CornerRadius::ZERO, dim);
                        pt.rect_filled(Rect::from_min_max(pos2(full.left(), s.top()), pos2(s.left(), s.bottom())), CornerRadius::ZERO, dim);
                        pt.rect_filled(Rect::from_min_max(pos2(s.right(), s.top()), pos2(full.right(), s.bottom())), CornerRadius::ZERO, dim);
                        pt.rect_stroke(s, CornerRadius::ZERO, Stroke::new(2.0, p.accent), StrokeKind::Outside);
                        for c in [s.left_top(), s.right_top(), s.left_bottom(), s.right_bottom()] {
                            pt.rect_filled(Rect::from_center_size(c, vec2(8.0, 8.0)), CornerRadius::same(2), Color32::WHITE);
                        }
                        let r = sel.unwrap();
                        let label = format!("{} × {}", r.width().round() as i32, r.height().round() as i32);
                        let g = pt.layout_no_wrap(label, semibold(12.0), Color32::WHITE);
                        let lr = Rect::from_min_size(pos2(s.left(), (s.top() - g.size().y - 12.0).max(full.top() + 4.0)), g.size() + vec2(14.0, 8.0));
                        pt.rect_filled(lr, CornerRadius::same(6), alpha(Color32::BLACK, 0.8));
                        pt.galley(lr.min + vec2(7.0, 4.0), g, Color32::WHITE);
                    }
                    None => {
                        pt.rect_filled(full, CornerRadius::ZERO, dim);
                    }
                }

                // crosshair + magnifier (region mode, before dragging)
                if let Some(h) = hover {
                    // One crosshair in the accent color with a dark outline (shows on light and dark screens).
                    // Full-screen guide lines in region mode, joined to a bolder cross at the cursor.
                    // Reticle: four orange arcs that slowly spin around the cursor, short ticks pointing at it,
                    // and a white center dot on the exact pixel. Everything has a dark edge so it reads on any
                    // background. In region mode thin guide lines run from the ticks to the screen edges.
                    let t = ui.input(|i| i.time) as f32;
                    let dark = Stroke::new(4.5, alpha(Color32::BLACK, 0.6));
                    let ring_r = 13.0;
                    let (tick_in, tick_out) = (17.0, 23.0);
                    pt.circle_filled(h, ring_r + 7.0, alpha(p.accent, 0.10)); // soft glow
                    let arc = |a0: f32| -> Vec<Pos2> {
                        (0..=12).map(|i| a0 + i as f32 / 12.0 * 1.15).map(|a| h + vec2(a.cos(), a.sin()) * ring_r).collect()
                    };
                    let spin = t * 0.9;
                    let arcs: Vec<Vec<Pos2>> = (0..4).map(|k| arc(spin + k as f32 * std::f32::consts::FRAC_PI_2 + 0.2)).collect();
                    let dirs = [vec2(1.0, 0.0), vec2(-1.0, 0.0), vec2(0.0, 1.0), vec2(0.0, -1.0)];
                    let guides = o.mode == Mode::Region && o.drag.is_none();
                    let far = |d: Vec2| if d.x > 0.0 { pos2(full.right(), h.y) } else if d.x < 0.0 { pos2(full.left(), h.y) } else if d.y > 0.0 { pos2(h.x, full.bottom()) } else { pos2(h.x, full.top()) };
                    // outlines first, then color on top
                    for d in dirs {
                        if guides {
                            pt.line_segment([h + d * tick_out, far(d)], Stroke::new(3.5, alpha(Color32::BLACK, 0.5)));
                        }
                        pt.line_segment([h + d * (tick_in - 1.0), h + d * (tick_out + 1.0)], dark);
                    }
                    for a in &arcs {
                        pt.add(egui::Shape::line(a.clone(), dark));
                    }
                    for d in dirs {
                        if guides {
                            pt.line_segment([h + d * tick_out, far(d)], Stroke::new(1.5, p.accent));
                        }
                        pt.line_segment([h + d * tick_in, h + d * tick_out], Stroke::new(2.5, p.accent));
                    }
                    for a in arcs {
                        pt.add(egui::Shape::line(a, Stroke::new(2.5, p.accent)));
                    }
                    pt.circle_filled(h, 3.0, Color32::BLACK);
                    pt.circle_filled(h, 1.8, Color32::WHITE);
                    if o.mode == Mode::Region {
                        loupe(&pt, &o.tex, &o.shot, to_img(h), h, full);
                    }
                }

                // mode toolbar
                let tb = Rect::from_center_size(pos2(full.center().x, full.top() + 40.0), vec2(388.0, 46.0));
                pt.rect_filled(tb, CornerRadius::same(14), alpha(p.panel, 0.96));
                pt.rect_stroke(tb, CornerRadius::same(14), Stroke::new(1.0, p.line2), StrokeKind::Inside);
                let modes = [(Mode::Region, "Region  R", Icon::RectTool), (Mode::Window, "Window  W", Icon::Library), (Mode::Screen, "Screen  F", Icon::Live)];
                for (i, (m, label, icon)) in modes.iter().enumerate() {
                    let r = Rect::from_min_size(pos2(tb.left() + 6.0 + i as f32 * 112.0, tb.top() + 6.0), vec2(108.0, 34.0));
                    let rr = ui.interact(r, ui.id().with(("snipmode", i)), Sense::click());
                    let on = o.mode == *m;
                    if on || rr.hovered() {
                        pt.rect_filled(r, CornerRadius::same(10), if on { p.text } else { p.panel3 });
                    }
                    let col = if on { p.bg } else { p.text };
                    draw_icon(&pt, *icon, pos2(r.left() + 18.0, r.center().y), col, 0.55);
                    pt.text(pos2(r.left() + 32.0, r.center().y), Align2::LEFT_CENTER, *label, semibold(12.5), col);
                    if rr.clicked() {
                        o.mode = *m;
                        o.drag = None;
                    }
                }
                let xr = Rect::from_min_size(pos2(tb.right() - 46.0, tb.top() + 6.0), vec2(40.0, 34.0));
                let xresp = ui.interact(xr, ui.id().with("snipx"), Sense::click());
                if xresp.hovered() {
                    pt.rect_filled(xr, CornerRadius::same(10), Color32::from_rgb(0xd9, 0x34, 0x2b));
                }
                let c = xr.center();
                pt.line_segment([c + vec2(-5.0, -5.0), c + vec2(5.0, 5.0)], Stroke::new(1.5, p.text));
                pt.line_segment([c + vec2(-5.0, 5.0), c + vec2(5.0, -5.0)], Stroke::new(1.5, p.text));
                if xresp.clicked() {
                    result = Some(None);
                }
                // our own outlined cross replaces the system cursor over the screenshot
                let over_toolbar = hover.is_some_and(|h| tb.contains(h));
                ui.ctx().set_cursor_icon(if over_toolbar || hover.is_none() { egui::CursorIcon::Default } else { egui::CursorIcon::None });
                ui.ctx().request_repaint();
            });

            if let Some(r) = result {
                crate::viewport_closed(egui::ViewportId::from_hash_of("ferrocap-snip-overlay"), "Ferrocap snip");
                let o = self.overlay.take().unwrap();
                if o.restore_main {
                    core().request_show();
                }
                if let Some(img) = r {
                    // Win+Shift+S with "copy only": straight to the clipboard, no editor (the Snip button
                    // in Ferrocap, which sets restore_main, still opens the editor)
                    if core().settings().snip_copy_only && !o.restore_main {
                        copy_img(&img);
                        core().toast(crate::app::ToastKind::Shot, "Copied to clipboard", format!("Snip {} × {}", img.w, img.h), None);
                        return;
                    }
                    if core().settings().copy_shot {
                        copy_img(&img);
                    }
                    let title = format!("Snip {}", sys::timestamp().replace('_', " "));
                    self.open_editor(ctx, img, title, o.mon, None);
                    if let Some(e) = self.editor.as_mut() {
                        e.flash = Some((if core().settings().copy_shot { "Copied to clipboard".into() } else { "Snip ready".into() }, Instant::now()));
                    }
                }
            }
        }

        // ------------------------------------------------------------------ editor

        fn editor_ui(&mut self, ctx: &egui::Context) {
            let e = self.editor.as_mut().unwrap();
            if e.dirty || e.tex.is_none() {
                e.tex = Some(ctx.load_texture(
                    "snip-base",
                    egui::ColorImage::from_rgba_unmultiplied([e.base.w as usize, e.base.h as usize], &e.base.rgba),
                    egui::TextureOptions::LINEAR,
                ));
                e.dirty = false;
            }
            let (mx, my, mw, mh) = e.mon;
            let ppp = e.ppp;
            let img_pts = vec2(e.base.w as f32 / ppp, e.base.h as f32 / ppp);
            let max = vec2(mw as f32 / ppp * 0.86, mh as f32 / ppp * 0.86);
            let size = vec2((img_pts.x + 48.0).clamp(1020.0, max.x.max(1020.0)), (img_pts.y + 140.0).clamp(560.0, max.y.max(560.0)));
            let pos = pos2(mx as f32 / ppp + (mw as f32 / ppp - size.x) / 2.0, my as f32 / ppp + (mh as f32 / ppp - size.y) / 2.0);
            let builder = egui::ViewportBuilder::default()
                .with_title("Ferrocap Snip")
                .with_transparent(false)
                .with_decorations(false)
                .with_resizable(true)
                .with_min_inner_size([980.0, 520.0])
                .with_inner_size(size)
                .with_position(pos)
                .with_icon(std::sync::Arc::new({
                    let (rgba, width, height) = crate::tray::rounded_rgba(64);
                    egui::IconData { rgba, width, height }
                }));
            let mut close = false;
            crate::safe_viewport(ctx, egui::ViewportId::from_hash_of("ferrocap-snip-editor"), builder, |ui, _| {
                if ui.input(|i| i.viewport().close_requested()) {
                    close = true;
                }
                close |= e.ui(ui);
            });
            if close {
                self.editor = None;
                crate::viewport_closed(egui::ViewportId::from_hash_of("ferrocap-snip-editor"), "Ferrocap Snip");
            }
        }
    }

    /// Pixel-zoom loupe next to the cursor.
    fn loupe(pt: &egui::Painter, tex: &egui::TextureHandle, img: &Img, at: Pos2, cursor: Pos2, full: Rect) {
        let p = pal();
        let n = 15.0; // pixels across
        let box_sz = 135.0;
        let mut r = Rect::from_min_size(cursor + vec2(24.0, 24.0), vec2(box_sz, box_sz + 34.0));
        if r.right() > full.right() - 8.0 {
            r = r.translate(vec2(-box_sz - 48.0, 0.0));
        }
        if r.bottom() > full.bottom() - 8.0 {
            r = r.translate(vec2(0.0, -box_sz - 82.0));
        }
        let zoom = Rect::from_min_size(r.min, vec2(box_sz, box_sz));
        let (cx, cy) = (at.x.floor(), at.y.floor());
        let uv = Rect::from_min_max(
            pos2((cx - n / 2.0 + 0.5) / img.w as f32, (cy - n / 2.0 + 0.5) / img.h as f32),
            pos2((cx + n / 2.0 + 0.5) / img.w as f32, (cy + n / 2.0 + 0.5) / img.h as f32),
        );
        pt.rect_filled(r.expand(3.0), CornerRadius::same(10), alpha(Color32::BLACK, 0.85));
        pt.with_clip_rect(zoom).image(tex.id(), zoom, uv, Color32::WHITE);
        let cell = box_sz / n;
        for i in 1..n as i32 {
            let o = i as f32 * cell;
            pt.line_segment([pos2(zoom.left() + o, zoom.top()), pos2(zoom.left() + o, zoom.bottom())], Stroke::new(0.5, alpha(Color32::BLACK, 0.25)));
            pt.line_segment([pos2(zoom.left(), zoom.top() + o), pos2(zoom.right(), zoom.top() + o)], Stroke::new(0.5, alpha(Color32::BLACK, 0.25)));
        }
        let mid = Rect::from_min_size(zoom.min + vec2((n / 2.0).floor() * cell, (n / 2.0).floor() * cell), vec2(cell, cell));
        pt.rect_stroke(mid, CornerRadius::ZERO, Stroke::new(1.5, p.accent), StrokeKind::Outside);
        pt.rect_stroke(zoom, CornerRadius::same(4), Stroke::new(1.0, p.line2), StrokeKind::Inside);
        let (ix, iy) = (cx.clamp(0.0, img.w as f32 - 1.0) as u32, cy.clamp(0.0, img.h as f32 - 1.0) as u32);
        let k = ((iy * img.w + ix) * 4) as usize;
        let (rr, gg, bb) = (img.rgba[k], img.rgba[k + 1], img.rgba[k + 2]);
        pt.rect_filled(Rect::from_min_size(pos2(zoom.left() + 4.0, zoom.bottom() + 10.0), vec2(14.0, 14.0)), CornerRadius::same(3), Color32::from_rgb(rr, gg, bb));
        pt.text(
            pos2(zoom.left() + 24.0, zoom.bottom() + 17.0),
            Align2::LEFT_CENTER,
            format!("#{rr:02X}{gg:02X}{bb:02X}  {ix},{iy}"),
            mono(11.0),
            Color32::WHITE,
        );
    }

    pub(crate) fn copy_img(img: &Img) {
        if let Ok(mut cb) = arboard::Clipboard::new() {
            let _ = cb.set_image(arboard::ImageData { width: img.w as usize, height: img.h as usize, bytes: img.rgba.clone().into() });
        }
    }

    impl Editor {
        fn push_undo(&mut self, with_base: bool) {
            self.undo.push(State { base: with_base.then(|| self.base.clone()), marks: self.marks.clone() });
            if self.undo.len() > 60 {
                self.undo.remove(0);
            }
            self.redo.clear();
        }

        fn restore(&mut self, from_undo: bool) {
            let (src, dst) = if from_undo { (&mut self.undo, &mut self.redo) } else { (&mut self.redo, &mut self.undo) };
            let Some(st) = src.pop() else { return };
            let cur = State { base: st.base.as_ref().map(|_| self.base.clone()), marks: self.marks.clone() };
            dst.push(cur);
            self.marks = st.marks;
            if let Some(b) = st.base {
                self.base = b;
                self.dirty = true;
            }
        }

        fn commit_text(&mut self) {
            if let Some((pos, text, _)) = self.text.take() {
                if !text.trim().is_empty() {
                    self.push_undo(false);
                    self.marks.push(Mark::Text { pos, text, color: self.color, size: (self.size * 5.0).max(16.0) });
                }
            }
        }

        fn pixelate(&mut self, r: Rect) {
            let r = r.intersect(Rect::from_min_size(Pos2::ZERO, vec2(self.base.w as f32, self.base.h as f32)));
            if r.width() < 2.0 || r.height() < 2.0 {
                return;
            }
            self.push_undo(true);
            let block = ((r.width().min(r.height()) / 8.0).clamp(6.0, 18.0)) as u32;
            let (x0, y0, x1, y1) = (r.left() as u32, r.top() as u32, r.right() as u32, r.bottom() as u32);
            let w = self.base.w;
            let mut by = y0;
            while by < y1 {
                let mut bx = x0;
                while bx < x1 {
                    let (ex, ey) = ((bx + block).min(x1), (by + block).min(y1));
                    let mut acc = [0u64; 3];
                    let mut n = 0u64;
                    for y in by..ey {
                        for x in bx..ex {
                            let k = ((y * w + x) * 4) as usize;
                            acc[0] += self.base.rgba[k] as u64;
                            acc[1] += self.base.rgba[k + 1] as u64;
                            acc[2] += self.base.rgba[k + 2] as u64;
                            n += 1;
                        }
                    }
                    let n = n.max(1);
                    for y in by..ey {
                        for x in bx..ex {
                            let k = ((y * w + x) * 4) as usize;
                            self.base.rgba[k] = (acc[0] / n) as u8;
                            self.base.rgba[k + 1] = (acc[1] / n) as u8;
                            self.base.rgba[k + 2] = (acc[2] / n) as u8;
                        }
                    }
                    bx += block;
                }
                by += block;
            }
            self.dirty = true;
        }

        fn crop(&mut self, r: Rect) {
            let r = r.intersect(Rect::from_min_size(Pos2::ZERO, vec2(self.base.w as f32, self.base.h as f32)));
            if r.width() < 4.0 || r.height() < 4.0 {
                return;
            }
            self.push_undo(true);
            self.base = self.base.crop(r.left() as u32, r.top() as u32, r.width() as u32, r.height() as u32);
            let d = -r.min.to_vec2();
            self.marks.iter_mut().for_each(|m| m.translate(d));
            self.dirty = true;
        }

        /// Flatten the drawings onto the image.
        fn render(&self) -> Img {
            render(&self.base, &self.marks)
        }

        fn copy(&mut self) {
            copy_img(&self.render());
            self.flash = Some(("Copied to clipboard".into(), Instant::now()));
        }

        fn save(&mut self, choose: bool) {
            let s = core().settings();
            let path = if choose {
                match rfd::FileDialog::new().set_directory(&s.shots_dir).set_file_name(format!("Ferrocap_Snip_{}.png", sys::timestamp())).add_filter("PNG", &["png"]).save_file() {
                    Some(p) => p,
                    None => return,
                }
            } else {
                match &self.saved {
                    Some(p) => p.clone(),
                    None => {
                        let _ = std::fs::create_dir_all(&s.shots_dir);
                        sys::unique_path(&s.shots_dir, &format!("Ferrocap_Snip_{}", sys::timestamp()), "png")
                    }
                }
            };
            let img = self.render();
            match image::save_buffer(&path, &img.rgba, img.w, img.h, image::ColorType::Rgba8) {
                Ok(()) => {
                    self.flash = Some((format!("Saved {}", path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()), Instant::now()));
                    self.saved = Some(path);
                    core().library_dirty.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                Err(err) => self.flash = Some((format!("Couldn't save: {err}"), Instant::now())),
            }
        }

        /// Draws the editor; returns true to close.
        fn ui(&mut self, ui: &mut Ui) -> bool {
            let p = pal();
            let full = ui.max_rect();
            let pt = ui.painter().clone();
            pt.rect_filled(full, CornerRadius::ZERO, p.bg);
            let mut close = false;

            // ---------------- keyboard
            let typing = self.text.is_some();
            let mut do_copy = false;
            let mut do_save = false;
            ui.input(|i| {
                let cmd = i.modifiers.command;
                if cmd && i.key_pressed(Key::Z) && !i.modifiers.shift {
                    self.restore(true);
                }
                if cmd && (i.key_pressed(Key::Y) || (i.modifiers.shift && i.key_pressed(Key::Z))) {
                    self.restore(false);
                }
                if cmd && i.key_pressed(Key::C) && !typing {
                    do_copy = true;
                }
                if cmd && i.key_pressed(Key::S) {
                    do_save = true;
                }
                if !cmd && !typing {
                    for t in Tool::ALL {
                        if i.key_pressed(t.key()) {
                            self.tool = t;
                        }
                    }
                    if i.key_pressed(Key::Escape) {
                        close = true;
                    }
                }
            });
            // Ctrl+C on the event list (egui turns it into Event::Copy)
            if !typing && ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy))) {
                do_copy = true;
            }
            if do_copy {
                self.copy();
            }
            if do_save {
                self.save(false);
            }

            // ---------------- toolbar
            let bar = Rect::from_min_size(full.min, vec2(full.width(), 58.0));
            pt.rect_filled(bar, CornerRadius::ZERO, p.bg2);
            pt.line_segment([bar.left_bottom(), bar.right_bottom()], Stroke::new(1.0, p.line));
            let drag = ui.interact(bar, ui.id().with("snipbar"), Sense::click_and_drag());
            if drag.drag_started() {
                ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
            }
            if drag.double_clicked() {
                let m = ui.input(|i| i.viewport().maximized).unwrap_or(false);
                ui.ctx().send_viewport_cmd(ViewportCommand::Maximized(!m));
            }
            let mut x = bar.left() + 14.0;
            let cy = bar.center().y;
            let ir = Rect::from_center_size(pos2(x + 13.0, cy), vec2(26.0, 26.0));
            let (rgba, w, h) = crate::tray::rounded_rgba(26);
            let _ = (rgba, w, h);
            draw_icon(&pt, Icon::Editor, ir.center(), p.accent, 0.8);
            x += 34.0;
            pt.text(pos2(x, cy - 8.0), Align2::LEFT_CENTER, "Snip", semibold(14.0), p.text);
            pt.text(pos2(x, cy + 9.0), Align2::LEFT_CENTER, format!("{} × {}", self.base.w, self.base.h), body(11.0), p.dim);
            x += 74.0;
            // tools
            for t in Tool::ALL {
                let r = Rect::from_center_size(pos2(x + 18.0, cy), vec2(36.0, 36.0));
                let resp = ui.interact(r, ui.id().with(("tool", t as u8)), Sense::click());
                let on = self.tool == t;
                let hv = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.1);
                if on {
                    pt.rect_filled(r, CornerRadius::same(9), p.text);
                } else if hv > 0.0 {
                    pt.rect_filled(r, CornerRadius::same(9), alpha(p.panel3, hv));
                }
                draw_icon(&pt, t.icon(), r.center(), if on { p.bg } else { p.text }, 0.75);
                if resp.on_hover_text(t.name()).clicked() {
                    if self.tool == Tool::Text {
                        self.commit_text();
                    }
                    self.tool = t;
                }
                x += 40.0;
            }
            x += 8.0;
            pt.line_segment([pos2(x, cy - 14.0), pos2(x, cy + 14.0)], Stroke::new(1.0, p.line2));
            x += 14.0;
            // colours
            for (i, c) in PALETTE.iter().enumerate() {
                let r = Rect::from_center_size(pos2(x + 11.0, cy), vec2(22.0, 22.0));
                let resp = ui.interact(r, ui.id().with(("col", i)), Sense::click());
                let on = self.color == *c;
                if on {
                    pt.circle_stroke(r.center(), 13.5, Stroke::new(2.0, p.text));
                }
                pt.circle_filled(r.center(), if resp.hovered() { 11.0 } else { 10.0 }, *c);
                if *c == PALETTE[7] {
                    pt.circle_stroke(r.center(), 10.0, Stroke::new(1.0, p.line2));
                }
                if resp.clicked() {
                    self.color = *c;
                }
                x += 28.0;
            }
            x += 10.0;
            // size slider
            let sr = Rect::from_min_size(pos2(x, cy - 10.0), vec2(96.0, 20.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(sr), |ui| {
                value_slider(ui, &mut self.size, 1.0, 16.0, 96.0);
            });
            pt.circle_filled(pos2(sr.right() + 16.0, cy), (self.size * 0.7).clamp(1.5, 10.0), self.color);
            // actions (right side, right to left)
            let mut rx = bar.right() - 10.0;
            let acts: [(&str, Icon, u8); 6] =
                [("Close  Esc", Icon::Plus, 0), ("Save as…", Icon::Folder, 1), ("Save  Ctrl+S", Icon::Save, 2), ("Copy  Ctrl+C", Icon::Copy, 3), ("Redo  Ctrl+Y", Icon::Redo, 4), ("Undo  Ctrl+Z", Icon::Undo, 5)];
            for (tip, icon, k) in acts {
                let r = Rect::from_center_size(pos2(rx - 18.0, cy), vec2(36.0, 36.0));
                rx -= 40.0;
                let resp = ui.interact(r, ui.id().with(("act", k)), Sense::click());
                let enabled = match k {
                    4 => !self.redo.is_empty(),
                    5 => !self.undo.is_empty(),
                    _ => true,
                };
                let hv = ui.ctx().animate_bool_with_time(resp.id, resp.hovered() && enabled, 0.1);
                let fill = if k == 0 { mix(p.bg2, Color32::from_rgb(0xd9, 0x34, 0x2b), hv) } else if k == 3 { mix(p.accent, mix(p.accent, Color32::WHITE, 0.2), hv) } else { mix(p.bg2, p.panel3, hv) };
                pt.rect_filled(r, CornerRadius::same(9), fill);
                let col = if !enabled { p.dim } else if k == 3 { on(p.accent) } else { p.text };
                if k == 0 {
                    let c = r.center();
                    pt.line_segment([c + vec2(-5.0, -5.0), c + vec2(5.0, 5.0)], Stroke::new(1.5, col));
                    pt.line_segment([c + vec2(-5.0, 5.0), c + vec2(5.0, -5.0)], Stroke::new(1.5, col));
                } else {
                    draw_icon(&pt, icon, r.center(), col, 0.75);
                }
                if resp.on_hover_text(tip).clicked() && enabled {
                    match k {
                        0 => close = true,
                        1 => self.save(true),
                        2 => self.save(false),
                        3 => self.copy(),
                        4 => self.restore(false),
                        _ => self.restore(true),
                    }
                }
            }

            // ---------------- canvas
            let area = Rect::from_min_max(pos2(full.left(), bar.bottom()), pos2(full.right(), full.bottom() - 32.0));
            // subtle checker so transparent / dark edges read
            pt.rect_filled(area, CornerRadius::ZERO, p.bg);
            let ppp = ui.ctx().pixels_per_point();
            let avail = area.shrink(22.0);
            let scale = (avail.width() / self.base.w as f32).min(avail.height() / self.base.h as f32).min(1.0 / ppp * 2.0).min(1.0 / ppp * if self.base.w as f32 / ppp < avail.width() { 1.0 } else { 2.0 });
            let scale = scale.max(0.02);
            let disp = vec2(self.base.w as f32 * scale, self.base.h as f32 * scale);
            let canvas = Rect::from_center_size(avail.center(), disp);
            pt.rect_filled(canvas.expand(1.0).translate(vec2(0.0, 6.0)), CornerRadius::same(4), alpha(Color32::BLACK, 0.35));
            if let Some(t) = &self.tex {
                pt.image(t.id(), canvas, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
            }
            let to_img = |q: Pos2| pos2((q.x - canvas.left()) / scale, (q.y - canvas.top()) / scale);
            let to_scr = |q: Pos2| pos2(canvas.left() + q.x * scale, canvas.top() + q.y * scale);
            let cpt = pt.with_clip_rect(canvas);
            for m in self.marks.iter().chain(self.drawing.iter()) {
                paint_mark(&cpt, m, &to_scr, scale);
            }

            let resp = ui.interact(area, ui.id().with("canvas"), Sense::click_and_drag());
            let hover = resp.hover_pos();
            let press = ui.input(|i| i.pointer.press_origin());
            if resp.drag_started() || (resp.clicked() && self.tool == Tool::Text) || (resp.clicked() && self.tool == Tool::Eraser) {
                if let Some(o) = press {
                    let a = to_img(o);
                    let w = self.size;
                    match self.tool {
                        Tool::Pen => self.drawing = Some(Mark::Pen { pts: vec![a], color: self.color, w, hl: false }),
                        Tool::Highlighter => self.drawing = Some(Mark::Pen { pts: vec![a], color: self.color, w: w * 4.0, hl: true }),
                        Tool::Arrow => self.drawing = Some(Mark::Line { a, b: a, color: self.color, w, arrow: true }),
                        Tool::Line => self.drawing = Some(Mark::Line { a, b: a, color: self.color, w, arrow: false }),
                        Tool::Rect => self.drawing = Some(Mark::Rect { r: Rect::from_two_pos(a, a), color: self.color, w }),
                        Tool::Ellipse => self.drawing = Some(Mark::Ellipse { r: Rect::from_two_pos(a, a), color: self.color, w }),
                        Tool::Pixelate | Tool::Crop => self.drag_rect = Some((a, a)),
                        Tool::Text => {
                            self.commit_text();
                            if canvas.contains(o) {
                                self.text = Some((a, String::new(), true));
                            }
                        }
                        Tool::Eraser => {
                            if let Some(i) = self.marks.iter().rposition(|m| m.bounds().contains(a)) {
                                self.push_undo(false);
                                self.marks.remove(i);
                            }
                        }
                    }
                }
            }
            if let Some(q) = ui.ctx().pointer_interact_pos().filter(|_| resp.dragged()) {
                let b = to_img(q);
                match &mut self.drawing {
                    Some(Mark::Pen { pts, .. }) => {
                        if pts.last().map(|l| l.distance(b) > 0.8).unwrap_or(true) {
                            pts.push(b);
                        }
                    }
                    Some(Mark::Line { b: lb, .. }) => *lb = b,
                    Some(Mark::Rect { r, .. }) | Some(Mark::Ellipse { r, .. }) => {
                        let a = to_img(press.unwrap_or(q));
                        *r = Rect::from_two_pos(a, b);
                    }
                    _ => {}
                }
                if let Some((a, _)) = self.drag_rect {
                    self.drag_rect = Some((a, b));
                }
            }
            if resp.drag_stopped() {
                if let Some(m) = self.drawing.take() {
                    let tiny = m.bounds().width() < 2.0 && m.bounds().height() < 2.0 && !matches!(m, Mark::Pen { .. });
                    if !tiny {
                        self.push_undo(false);
                        self.marks.push(m);
                    }
                }
                if let Some((a, b)) = self.drag_rect.take() {
                    let r = Rect::from_two_pos(a, b);
                    if self.tool == Tool::Pixelate {
                        self.pixelate(r);
                    } else if self.tool == Tool::Crop {
                        self.crop(r);
                    }
                }
            }
            if let Some((a, b)) = self.drag_rect {
                let r = Rect::from_min_max(to_scr(Rect::from_two_pos(a, b).min), to_scr(Rect::from_two_pos(a, b).max));
                let col = if self.tool == Tool::Crop { p.text } else { p.accent };
                if self.tool == Tool::Crop {
                    let dim = alpha(Color32::BLACK, 0.55);
                    cpt.rect_filled(Rect::from_min_max(canvas.min, pos2(canvas.right(), r.top())), CornerRadius::ZERO, dim);
                    cpt.rect_filled(Rect::from_min_max(pos2(canvas.left(), r.bottom()), canvas.max), CornerRadius::ZERO, dim);
                    cpt.rect_filled(Rect::from_min_max(pos2(canvas.left(), r.top()), pos2(r.left(), r.bottom())), CornerRadius::ZERO, dim);
                    cpt.rect_filled(Rect::from_min_max(pos2(r.right(), r.top()), pos2(canvas.right(), r.bottom())), CornerRadius::ZERO, dim);
                } else {
                    cpt.rect_filled(r, CornerRadius::ZERO, alpha(col, 0.15));
                }
                dashed(&cpt, r.left_top(), r.right_top(), 5.0, 4.0, Stroke::new(1.5, col));
                dashed(&cpt, r.right_top(), r.right_bottom(), 5.0, 4.0, Stroke::new(1.5, col));
                dashed(&cpt, r.right_bottom(), r.left_bottom(), 5.0, 4.0, Stroke::new(1.5, col));
                dashed(&cpt, r.left_bottom(), r.left_top(), 5.0, 4.0, Stroke::new(1.5, col));
            }
            // eraser hover highlight
            if self.tool == Tool::Eraser {
                if let Some(h) = hover {
                    let a = to_img(h);
                    if let Some(m) = self.marks.iter().rev().find(|m| m.bounds().contains(a)) {
                        let b = m.bounds();
                        let r = Rect::from_min_max(to_scr(b.min), to_scr(b.max));
                        dashed(&cpt, r.left_top(), r.right_top(), 4.0, 3.0, Stroke::new(1.5, p.warn));
                        dashed(&cpt, r.right_top(), r.right_bottom(), 4.0, 3.0, Stroke::new(1.5, p.warn));
                        dashed(&cpt, r.right_bottom(), r.left_bottom(), 4.0, 3.0, Stroke::new(1.5, p.warn));
                        dashed(&cpt, r.left_bottom(), r.left_top(), 4.0, 3.0, Stroke::new(1.5, p.warn));
                    }
                }
            }
            // cursor
            if resp.hovered() {
                ui.ctx().set_cursor_icon(match self.tool {
                    Tool::Text => egui::CursorIcon::Text,
                    Tool::Eraser => egui::CursorIcon::PointingHand,
                    _ => egui::CursorIcon::Crosshair,
                });
                if matches!(self.tool, Tool::Pen | Tool::Highlighter) {
                    if let Some(h) = hover {
                        let r = if self.tool == Tool::Highlighter { self.size * 2.0 } else { self.size / 2.0 } * scale;
                        pt.circle_stroke(h, r.max(2.0), Stroke::new(1.0, alpha(Color32::WHITE, 0.8)));
                    }
                }
            }

            // text being typed
            let mut commit = false;
            if let Some((pos, text, focus)) = self.text.as_mut() {
                let size = (self.size * 5.0).max(16.0) * scale;
                let at = to_scr(*pos);
                let w = (text.chars().count().max(6) as f32 * size * 0.62 + 30.0).min(canvas.right() - at.x).max(80.0);
                let r = Rect::from_min_size(at, vec2(w, size * 1.4 * text.lines().count().max(1) as f32));
                pt.rect_stroke(r.expand(4.0), CornerRadius::same(4), Stroke::new(1.0, alpha(Color32::WHITE, 0.6)), StrokeKind::Outside);
                let te = egui::TextEdit::multiline(text)
                    .font(semibold(size))
                    .text_color(self.color)
                    .frame(egui::Frame::NONE)
                    .desired_width(w)
                    .hint_text("Type, Enter to place");
                let out = ui.put(r, te);
                if *focus {
                    out.request_focus();
                    *focus = false;
                }
                if ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift) {
                    if text.ends_with('\n') {
                        text.pop();
                    }
                    commit = true;
                }
                if ui.input(|i| i.key_pressed(Key::Escape)) {
                    text.clear();
                    commit = true;
                }
            }
            if commit {
                self.commit_text();
            }

            // ---------------- status bar
            let sb = Rect::from_min_max(pos2(full.left(), full.bottom() - 32.0), full.max);
            pt.rect_filled(sb, CornerRadius::ZERO, p.bg2);
            pt.line_segment([sb.left_top(), sb.right_top()], Stroke::new(1.0, p.line));
            let hint = match self.tool {
                Tool::Text => "Click to type, Enter to place",
                Tool::Pixelate => "Drag over names, chat or anything private",
                Tool::Crop => "Drag the area to keep",
                Tool::Eraser => "Click a drawing to remove it",
                _ => "Drag to draw · Ctrl+Z undo · Ctrl+C copy · Ctrl+S save",
            };
            pt.text(pos2(sb.left() + 14.0, sb.center().y), Align2::LEFT_CENTER, hint, body(12.0), p.muted);
            if let Some((msg, at)) = &self.flash {
                let age = at.elapsed().as_secs_f32();
                if age < 3.0 {
                    let a = (3.0 - age).min(1.0);
                    pt.text(pos2(sb.right() - 14.0, sb.center().y), Align2::RIGHT_CENTER, msg, semibold(12.0), alpha(p.good, a));
                    ui.ctx().request_repaint();
                }
            } else if let Some(sv) = &self.saved {
                pt.text(pos2(sb.right() - 14.0, sb.center().y), Align2::RIGHT_CENTER, sv.display().to_string(), body(11.5), p.dim);
            }
            let _ = &self.title;
            close
        }
    }

    fn paint_mark(pt: &egui::Painter, m: &Mark, to_scr: &dyn Fn(Pos2) -> Pos2, scale: f32) {
        match m {
            Mark::Pen { pts, color, w, hl } => {
                let col = if *hl { alpha(*color, 0.38) } else { *color };
                let pts: Vec<Pos2> = pts.iter().map(|q| to_scr(*q)).collect();
                if pts.len() == 1 {
                    pt.circle_filled(pts[0], w * scale / 2.0, col);
                } else {
                    pt.add(egui::Shape::line(pts, Stroke::new(w * scale, col)));
                }
            }
            Mark::Line { a, b, color, w, arrow } => {
                let (a, b) = (to_scr(*a), to_scr(*b));
                let ww = w * scale;
                if *arrow {
                    let d = b - a;
                    let len = d.length();
                    if len > 1.0 {
                        let dir = d / len;
                        let head = (ww * 4.5).max(10.0).min(len * 0.6);
                        let n = vec2(-dir.y, dir.x);
                        let base = b - dir * head;
                        pt.line_segment([a, base + dir * (head * 0.3)], Stroke::new(ww, *color));
                        pt.add(egui::Shape::convex_polygon(vec![b, base + n * head * 0.55, base - n * head * 0.55], *color, Stroke::NONE));
                    }
                } else {
                    pt.line_segment([a, b], Stroke::new(ww, *color));
                }
            }
            Mark::Rect { r, color, w } => {
                pt.rect_stroke(Rect::from_min_max(to_scr(r.min), to_scr(r.max)), CornerRadius::same(2), Stroke::new(w * scale, *color), StrokeKind::Middle);
            }
            Mark::Ellipse { r, color, w } => {
                let r = Rect::from_min_max(to_scr(r.min), to_scr(r.max));
                let pts: Vec<Pos2> = (0..=72)
                    .map(|i| {
                        let t = i as f32 / 72.0 * std::f32::consts::TAU;
                        r.center() + vec2(t.cos() * r.width() / 2.0, t.sin() * r.height() / 2.0)
                    })
                    .collect();
                pt.add(egui::Shape::line(pts, Stroke::new(w * scale, *color)));
            }
            Mark::Text { pos, text, color, size } => {
                let at = to_scr(*pos);
                for (i, line) in text.lines().enumerate() {
                    pt.text(at + vec2(0.0, i as f32 * size * 1.25 * scale), Align2::LEFT_TOP, line, semibold(size * scale), *color);
                }
            }
        }
    }

    // ------------------------------------------------------------------ export

    fn font() -> Option<&'static ab_glyph::FontVec> {
        use std::sync::OnceLock;
        static F: OnceLock<Option<ab_glyph::FontVec>> = OnceLock::new();
        F.get_or_init(|| {
            for f in ["seguisb.ttf", "segoeuib.ttf", "segoeui.ttf", "arial.ttf"] {
                if let Ok(b) = std::fs::read(format!("C:\\Windows\\Fonts\\{f}")) {
                    if let Ok(font) = ab_glyph::FontVec::try_from_vec(b) {
                        return Some(font);
                    }
                }
            }
            None
        })
        .as_ref()
    }

    fn render(base: &Img, marks: &[Mark]) -> Img {
        use tiny_skia::*;
        let Some(size) = IntSize::from_wh(base.w, base.h) else { return base.clone() };
        let Some(mut pix) = Pixmap::from_vec(base.rgba.clone(), size) else { return base.clone() };
        let paint_for = |c: Color32, a: f32, mult: bool| {
            let mut p = Paint::default();
            p.set_color_rgba8(c.r(), c.g(), c.b(), (a * 255.0) as u8);
            p.anti_alias = true;
            if mult {
                p.blend_mode = BlendMode::Multiply;
            }
            p
        };
        let stroke = |w: f32| Stroke { width: w, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Default::default() };
        for m in marks {
            match m {
                Mark::Pen { pts, color, w, hl } => {
                    let mut pb = PathBuilder::new();
                    pb.move_to(pts[0].x, pts[0].y);
                    if pts.len() == 1 {
                        pb.line_to(pts[0].x + 0.01, pts[0].y);
                    }
                    for q in &pts[1..] {
                        pb.line_to(q.x, q.y);
                    }
                    if let Some(path) = pb.finish() {
                        let paint = if *hl { paint_for(*color, 0.55, true) } else { paint_for(*color, 1.0, false) };
                        pix.stroke_path(&path, &paint, &stroke(*w), Transform::identity(), None);
                    }
                }
                Mark::Line { a, b, color, w, arrow } => {
                    let d = *b - *a;
                    let len = d.length();
                    if len < 0.5 {
                        continue;
                    }
                    let dir = d / len;
                    let head = (w * 4.5).max(10.0).min(len * 0.6);
                    let end = if *arrow { *b - dir * (head * 0.7) } else { *b };
                    let mut pb = PathBuilder::new();
                    pb.move_to(a.x, a.y);
                    pb.line_to(end.x, end.y);
                    let paint = paint_for(*color, 1.0, false);
                    if let Some(path) = pb.finish() {
                        pix.stroke_path(&path, &paint, &stroke(*w), Transform::identity(), None);
                    }
                    if *arrow {
                        let n = vec2(-dir.y, dir.x);
                        let base = *b - dir * head;
                        let (l, r) = (base + n * head * 0.55, base - n * head * 0.55);
                        let mut pb = PathBuilder::new();
                        pb.move_to(b.x, b.y);
                        pb.line_to(l.x, l.y);
                        pb.line_to(r.x, r.y);
                        pb.close();
                        if let Some(path) = pb.finish() {
                            pix.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
                        }
                    }
                }
                Mark::Rect { r, color, w } => {
                    if let Some(rr) = tiny_skia::Rect::from_xywh(r.left(), r.top(), r.width().max(1.0), r.height().max(1.0)) {
                        let path = PathBuilder::from_rect(rr);
                        pix.stroke_path(&path, &paint_for(*color, 1.0, false), &stroke(*w), Transform::identity(), None);
                    }
                }
                Mark::Ellipse { r, color, w } => {
                    if let Some(rr) = tiny_skia::Rect::from_xywh(r.left(), r.top(), r.width().max(1.0), r.height().max(1.0)) {
                        if let Some(path) = PathBuilder::from_oval(rr) {
                            pix.stroke_path(&path, &paint_for(*color, 1.0, false), &stroke(*w), Transform::identity(), None);
                        }
                    }
                }
                Mark::Text { pos, text, color, size } => {
                    if let Some(f) = font() {
                        draw_text(&mut pix, f, *pos, text, *color, *size);
                    }
                }
            }
        }
        Img { rgba: pix.take(), w: base.w, h: base.h }
    }

    /// Dev self-test: "in.png|out.png" -> draws every annotation type and saves the result.
    pub fn render_test(spec: &str) {
        let Some((inp, out)) = spec.split_once('|') else { return };
        let Ok(img) = image::open(inp) else { return };
        let img = img.to_rgba8();
        let (w, h) = img.dimensions();
        let base = Img { rgba: img.into_raw(), w, h };
        let (fw, fh) = (w as f32, h as f32);
        let marks = vec![
            Mark::Pen { pts: (0..40).map(|i| pos2(fw * 0.08 + i as f32 * 6.0, fh * 0.2 + (i as f32 * 0.4).sin() * 20.0)).collect(), color: PALETTE[0], w: 6.0, hl: false },
            Mark::Pen { pts: vec![pos2(fw * 0.1, fh * 0.42), pos2(fw * 0.45, fh * 0.42)], color: PALETTE[2], w: 22.0, hl: true },
            Mark::Line { a: pos2(fw * 0.55, fh * 0.75), b: pos2(fw * 0.8, fh * 0.35), color: PALETTE[1], w: 6.0, arrow: true },
            Mark::Line { a: pos2(fw * 0.1, fh * 0.9), b: pos2(fw * 0.4, fh * 0.9), color: PALETTE[4], w: 4.0, arrow: false },
            Mark::Rect { r: Rect::from_min_size(pos2(fw * 0.55, fh * 0.1), vec2(fw * 0.3, fh * 0.15)), color: PALETTE[3], w: 5.0 },
            Mark::Ellipse { r: Rect::from_min_size(pos2(fw * 0.1, fh * 0.55), vec2(fw * 0.3, fh * 0.25)), color: PALETTE[5], w: 5.0 },
            Mark::Text { pos: pos2(fw * 0.5, fh * 0.82), text: "Ferrocap Snip ✓".into(), color: Color32::WHITE, size: 40.0 },
        ];
        let mut ed_base = base.clone();
        // pixelate a corner like the tool does
        let block = 14u32;
        for by in (0..(h / 4)).step_by(block as usize) {
            for bx in ((w * 3 / 4)..w).step_by(block as usize) {
                let k = ((by * w + bx) * 4) as usize;
                let c = [ed_base.rgba[k], ed_base.rgba[k + 1], ed_base.rgba[k + 2]];
                for y in by..(by + block).min(h / 4) {
                    for x in bx..(bx + block).min(w) {
                        let k = ((y * w + x) * 4) as usize;
                        ed_base.rgba[k..k + 3].copy_from_slice(&c);
                    }
                }
            }
        }
        let r = render(&ed_base, &marks);
        let _ = image::save_buffer(out, &r.rgba, r.w, r.h, image::ColorType::Rgba8);
    }

    fn draw_text(pix: &mut tiny_skia::Pixmap, font: &ab_glyph::FontVec, pos: Pos2, text: &str, color: Color32, size: f32) {
        use ab_glyph::{Font, ScaleFont, point};
        let scaled = font.as_scaled(size);
        let (w, h) = (pix.width() as i32, pix.height() as i32);
        let data = pix.data_mut();
        for (li, line) in text.lines().enumerate() {
            let mut x = pos.x;
            let y = pos.y + li as f32 * size * 1.25 + scaled.ascent();
            let mut prev = None;
            for ch in line.chars() {
                let id = font.glyph_id(ch);
                if let Some(pv) = prev {
                    x += scaled.kern(pv, id);
                }
                let g = id.with_scale_and_position(size, point(x, y));
                if let Some(og) = font.outline_glyph(g) {
                    let b = og.px_bounds();
                    og.draw(|gx, gy, cov| {
                        let px = b.min.x as i32 + gx as i32;
                        let py = b.min.y as i32 + gy as i32;
                        if px < 0 || py < 0 || px >= w || py >= h {
                            return;
                        }
                        let k = ((py * w + px) * 4) as usize;
                        let a = cov.clamp(0.0, 1.0);
                        for (i, c) in [color.r(), color.g(), color.b()].iter().enumerate() {
                            data[k + i] = (data[k + i] as f32 * (1.0 - a) + *c as f32 * a) as u8;
                        }
                        data[k + 3] = 255;
                    });
                }
                x += scaled.h_advance(id);
                prev = Some(id);
            }
        }
    }

    #[allow(dead_code)]
    fn _unused(_: ToastKind) {}
}
