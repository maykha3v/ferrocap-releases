//! Ferrocap's own capture pipeline (no ffmpeg in the live path).
//!
//!   game window / screen --(Windows.Graphics.Capture)--> BGRA texture
//!     --(D3D11 video processor: scale + BGRA->NV12, on the GPU)--> NV12 texture
//!     --(Media Foundation hardware H.264 encoder: NVENC / AMF / Quick Sync)--> H.264
//!   WASAPI audio tracks --(Media Foundation AAC encoder)--> AAC
//!   both --(our MPEG-TS muxer)--> the replay buffer (same stream format the old ffmpeg path produced,
//!   so the ring buffer, clip saving, stitching and the recorder are unchanged)
//!
//! Every video frame keeps the time Windows composed it at. Only frames the game actually drew are
//! encoded: nothing is padded to a fixed rate, so motion in the clip is spaced exactly like on screen.
//! (The old path forced a constant frame rate, which repeated some frames and dropped others: the
//! stutter in clips.) The frame rate setting is a cap: a game drawing faster is thinned out evenly.

use std::collections::VecDeque;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface};

use crate::audio;

// ------------------------------------------------------------------------------------------ clock

/// Now, in 100 ns units of the performance counter (the same clock capture frames are stamped with).
pub fn now_100ns() -> i64 {
    let (mut c, mut f) = (0i64, 0i64);
    unsafe {
        let _ = windows::Win32::System::Performance::QueryPerformanceCounter(&mut c);
        let _ = windows::Win32::System::Performance::QueryPerformanceFrequency(&mut f);
    }
    if f == 0 {
        return 0;
    }
    ((c as i128 * 10_000_000) / f as i128) as i64
}

fn log_line(s: &str) {
    use std::io::Write;
    let p = crate::settings::cache_dir().join("capture.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "[native] {s}");
    }
}

pub fn com_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

pub fn mf_start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        com_init();
        if !mf::loaded() {
            log_line("Media Foundation (mfplat.dll) isn't installed (Windows N edition?): using the ffmpeg capture path");
            return;
        }
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    });
}

// Media Foundation is loaded at run time instead of being linked: Windows "N" / "KN" editions ship
// without it (until the Media Feature Pack is installed), and a linked mfplat.dll made Windows refuse
// to start Ferrocap.exe at all ("MFPlat.DLL was not found"). Without it the native pipeline reports
// itself unavailable and the engine uses the ffmpeg path. These shadow the glob-imported functions
// of the same name, so the code below is unchanged.
use mf::{MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFStartup, MFTEnum2, MFTEnumEx};

#[allow(non_snake_case)]
pub mod mf {
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use windows::Win32::Media::MediaFoundation::{IMFActivate, IMFAttributes, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample, IMFSourceReader, MFT_ENUM_FLAG, MFT_REGISTER_TYPE_INFO};
    use windows::core::{GUID, HRESULT, Interface, Result};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }

    fn module() -> usize {
        static M: OnceLock<usize> = OnceLock::new();
        *M.get_or_init(|| {
            let name: Vec<u16> = "mfplat.dll\0".encode_utf16().collect();
            // LOAD_LIBRARY_SEARCH_SYSTEM32: never pick up a stray mfplat.dll from the exe's folder
            unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), 0x800) as usize }
        })
    }

    pub fn loaded() -> bool {
        module() != 0
    }

    fn missing() -> windows::core::Error {
        // ERROR_MOD_NOT_FOUND
        windows::core::Error::new(HRESULT(0x8007_007E_u32 as i32), "Media Foundation isn't installed (Windows N edition: add the Media Feature Pack)")
    }

    /// `name` must end in a NUL. `F` is the matching `unsafe extern "system" fn` type.
    unsafe fn sym<F: Copy>(name: &[u8]) -> Result<F> {
        let m = module();
        if m == 0 {
            return Err(missing());
        }
        let p = unsafe { GetProcAddress(m as *mut c_void, name.as_ptr()) };
        if p.is_null() {
            return Err(missing());
        }
        debug_assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<*mut c_void>());
        Ok(unsafe { std::mem::transmute_copy(&p) })
    }

    type Pp = *mut *mut c_void;

    pub unsafe fn MFStartup(version: u32, flags: u32) -> Result<()> {
        let f: unsafe extern "system" fn(u32, u32) -> HRESULT = unsafe { sym(b"MFStartup\0")? };
        unsafe { f(version, flags).ok() }
    }

    pub unsafe fn MFCreateAttributes(out: *mut Option<IMFAttributes>, size: u32) -> Result<()> {
        let f: unsafe extern "system" fn(Pp, u32) -> HRESULT = unsafe { sym(b"MFCreateAttributes\0")? };
        unsafe { f(out as Pp, size).ok() }
    }

    pub unsafe fn MFCreateDXGIDeviceManager(token: *mut u32, out: *mut Option<IMFDXGIDeviceManager>) -> Result<()> {
        let f: unsafe extern "system" fn(*mut u32, Pp) -> HRESULT = unsafe { sym(b"MFCreateDXGIDeviceManager\0")? };
        unsafe { f(token, out as Pp).ok() }
    }

    pub unsafe fn MFCreateDXGISurfaceBuffer<T: Interface>(riid: *const GUID, surface: &T, sub: u32, bottom_up: bool) -> Result<IMFMediaBuffer> {
        let f: unsafe extern "system" fn(*const GUID, *mut c_void, u32, i32, Pp) -> HRESULT = unsafe { sym(b"MFCreateDXGISurfaceBuffer\0")? };
        let mut r = std::ptr::null_mut();
        unsafe {
            f(riid, surface.as_raw(), sub, bottom_up as i32, &mut r).ok()?;
            Ok(IMFMediaBuffer::from_raw(r))
        }
    }

    pub unsafe fn MFCreateMediaType() -> Result<IMFMediaType> {
        let f: unsafe extern "system" fn(Pp) -> HRESULT = unsafe { sym(b"MFCreateMediaType\0")? };
        let mut r = std::ptr::null_mut();
        unsafe {
            f(&mut r).ok()?;
            Ok(IMFMediaType::from_raw(r))
        }
    }

    pub unsafe fn MFCreateMemoryBuffer(len: u32) -> Result<IMFMediaBuffer> {
        let f: unsafe extern "system" fn(u32, Pp) -> HRESULT = unsafe { sym(b"MFCreateMemoryBuffer\0")? };
        let mut r = std::ptr::null_mut();
        unsafe {
            f(len, &mut r).ok()?;
            Ok(IMFMediaBuffer::from_raw(r))
        }
    }

    pub unsafe fn MFCreateSample() -> Result<IMFSample> {
        let f: unsafe extern "system" fn(Pp) -> HRESULT = unsafe { sym(b"MFCreateSample\0")? };
        let mut r = std::ptr::null_mut();
        unsafe {
            f(&mut r).ok()?;
            Ok(IMFSample::from_raw(r))
        }
    }

    /// Opens a video file for reading (mfreadwrite.dll, loaded the same way and for the same reason).
    pub unsafe fn MFCreateSourceReaderFromURL(path: &std::path::Path, attrs: &IMFAttributes) -> Result<IMFSourceReader> {
        use std::os::windows::ffi::OsStrExt;
        static M: OnceLock<usize> = OnceLock::new();
        let m = *M.get_or_init(|| {
            let name: Vec<u16> = "mfreadwrite.dll\0".encode_utf16().collect();
            unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), 0x800) as usize }
        });
        if m == 0 {
            return Err(missing());
        }
        let p = unsafe { GetProcAddress(m as *mut c_void, c"MFCreateSourceReaderFromURL".as_ptr() as _) };
        if p.is_null() {
            return Err(missing());
        }
        let f: unsafe extern "system" fn(*const u16, *mut c_void, Pp) -> HRESULT = unsafe { std::mem::transmute(p) };
        let url: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut r = std::ptr::null_mut();
        unsafe {
            f(url.as_ptr(), attrs.as_raw(), &mut r).ok()?;
            Ok(IMFSourceReader::from_raw(r))
        }
    }

    type EnumFn2 = unsafe extern "system" fn(GUID, u32, *const MFT_REGISTER_TYPE_INFO, *const MFT_REGISTER_TYPE_INFO, *mut c_void, *mut Pp, *mut u32) -> HRESULT;
    type EnumFnEx = unsafe extern "system" fn(GUID, u32, *const MFT_REGISTER_TYPE_INFO, *const MFT_REGISTER_TYPE_INFO, *mut Pp, *mut u32) -> HRESULT;

    pub unsafe fn MFTEnum2(
        cat: GUID,
        flags: MFT_ENUM_FLAG,
        input: Option<*const MFT_REGISTER_TYPE_INFO>,
        output: Option<*const MFT_REGISTER_TYPE_INFO>,
        attrs: &IMFAttributes,
        out: *mut *mut Option<IMFActivate>,
        n: *mut u32,
    ) -> Result<()> {
        // MFTEnum2 needs Windows 10 1703+: a missing export is an error here, not a failed launch
        let f: EnumFn2 = unsafe { sym(b"MFTEnum2\0")? };
        unsafe { f(cat, flags.0 as u32, input.unwrap_or(std::ptr::null()), output.unwrap_or(std::ptr::null()), attrs.as_raw(), out as *mut Pp, n).ok() }
    }

    pub unsafe fn MFTEnumEx(cat: GUID, flags: MFT_ENUM_FLAG, input: Option<*const MFT_REGISTER_TYPE_INFO>, output: Option<*const MFT_REGISTER_TYPE_INFO>, out: *mut *mut Option<IMFActivate>, n: *mut u32) -> Result<()> {
        let f: EnumFnEx = unsafe { sym(b"MFTEnumEx\0")? };
        unsafe { f(cat, flags.0 as u32, input.unwrap_or(std::ptr::null()), output.unwrap_or(std::ptr::null()), out as *mut Pp, n).ok() }
    }
}

// ------------------------------------------------------------------------------------------ public

pub struct Params {
    /// game window to capture, or None for the monitor
    pub hwnd: Option<isize>,
    pub monitor: (i32, i32, i32, i32),
    /// output size (even)
    pub w: u32,
    pub h: u32,
    pub fps: u32,
    pub kbps: u32,
    pub quality: crate::settings::Quality,
    pub custom_bitrate: bool,
    pub encoder_pref: crate::settings::EncoderPref,
    pub cursor: bool,
    pub audio: Vec<(audio::Source, String)>,
    /// keep exactly this frame size (a recording is running: a new size would start a new file); the
    /// picture is fitted in with black bars instead
    pub fixed: Option<(u32, u32)>,
}

#[derive(Clone)]
pub struct TrackLevel {
    pub name: String,
    pub level: Arc<AtomicU32>,
    pub live: Arc<AtomicBool>,
}

/// A running capture. Read the transport stream from `reader`; it ends (EOF) when the capture stops.
pub struct Session {
    pub reader: Option<TsReader>,
    /// why it stopped, when it failed
    pub err: Arc<Mutex<Option<String>>>,
    pub stop: Arc<AtomicBool>,
    pub encoder: String,
    pub tracks: Vec<String>,
    pub levels: Vec<TrackLevel>,
    pub frames: Arc<AtomicU64>,
    /// the clip's frame size (for a window: the size the game draws at)
    pub w: u32,
    pub h: u32,
    _keep: Keep,
}

struct Keep {
    session: Option<GraphicsCaptureSession>,
    pool: Option<Direct3D11CaptureFramePool>,
    threads: Vec<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
}

impl Drop for Keep {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(s) = self.session.take() {
            let _ = s.Close();
        }
        if let Some(p) = self.pool.take() {
            let _ = p.Close();
        }
        for t in self.threads.drain(..) {
            // never hang the caller on a stuck driver call
            let t0 = Instant::now();
            while !t.is_finished() && t0.elapsed() < Duration::from_secs(3) {
                std::thread::sleep(Duration::from_millis(10));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

pub struct TsReader {
    rx: Receiver<Vec<u8>>,
    cur: Vec<u8>,
    pos: usize,
}

impl Read for TsReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.pos >= self.cur.len() {
            match self.rx.recv() {
                Ok(v) => {
                    self.cur = v;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = buf.len().min(self.cur.len() - self.pos);
        buf[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Is the native pipeline usable on this PC for `pref` (a matching hardware H.264 encoder exists)? Cached.
pub fn available_for(pref: crate::settings::EncoderPref) -> Option<String> {
    if pref == crate::settings::EncoderPref::Cpu {
        return None;
    }
    static R: Mutex<Option<Vec<(u32, String)>>> = Mutex::new(None);
    let mut g = R.lock().unwrap();
    let list = g.get_or_insert_with(|| {
        if !probe_ok() {
            return Vec::new();
        }
        mf_start();
        adapters()
            .into_iter()
            .filter_map(|a| {
                if hw_encoders(&a).is_empty() {
                    return None;
                }
                let vid = unsafe { a.GetDesc1() }.map(|d| d.VendorId).unwrap_or(0);
                Some((vid, vendor_label(&a)))
            })
            .collect()
    });
    list.iter()
        .find(|(vid, _)| vendor_matches_pref(*vid, pref))
        .map(|(_, lbl)| lbl.clone())
}

// ------------------------------------------------------------------------- crash-safe probe
//
// Some GPU drivers (seen with AMD) crash the whole process inside their Media Foundation encoder while
// it's being set up. That can't be caught, it happens at startup, and so Ferrocap closed every time it
// was opened. So the encoder is first tried in a child process (`Ferrocap.exe --native-probe`): if that
// crashes, hangs or fails, the native pipeline is off and the ffmpeg capture path is used. The verdict
// is kept per Ferrocap version and graphics driver, so the probe runs once, not on every launch.
//
// A second guard covers everything after the probe: a marker file is written before the capture starts
// and removed once it has run for a few seconds (or failed cleanly). Still there at the next launch means
// Ferrocap died starting the capture: the native pipeline stays off for this driver.

const PROBE_FILE: &str = "native-probe.txt";
const PENDING_FILE: &str = "native-start.pending";

/// The child process: can a hardware H.264 encoder be opened? Exit code 0 yes, 3 no (a driver crash
/// ends the process with its own code).
/// For probe child processes: a crash or panic ends the process quietly, without a Windows error
/// dialog or Ferrocap's own error box (the parent reads the exit code).
pub fn quiet_crashes() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetErrorMode(mode: u32) -> u32;
    }
    // SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX
    unsafe {
        SetErrorMode(0x0001 | 0x0002);
    }
    std::panic::set_hook(Box::new(|_| {}));
}

pub fn probe_main() -> i32 {
    quiet_crashes();
    if std::env::var_os("FC_PROBE_CRASH").is_some() {
        // troubleshooting: behave like a driver that crashes the process
        std::process::abort();
    }
    let ok = std::panic::catch_unwind(|| {
        mf_start();
        if !mf::loaded() {
            return false;
        }
        for a in adapters() {
            let encs = hw_encoders(&a);
            if encs.is_empty() {
                continue;
            }
            let Ok(gpu) = make_gpu(&a) else { continue };
            for act in encs {
                if VideoEnc::new(&act, &gpu, 1280, 720, 60, 8_000, crate::settings::Quality::High, false).is_ok() {
                    return true;
                }
            }
        }
        false
    })
    .unwrap_or(false);
    if ok { 0 } else { 3 }
}

/// What the verdict is kept against: Ferrocap's version and every adapter with its driver version.
pub fn probe_key() -> String {
    let mut k = format!("v{}", env!("CARGO_PKG_VERSION"));
    for a in adapters() {
        let d = unsafe { a.GetDesc1() }.unwrap_or_default();
        let drv = unsafe { a.CheckInterfaceSupport(&IDXGIDevice::IID) }.unwrap_or(0);
        k += &format!("|{:04x}:{:04x}:{:08x}:{:x}", d.VendorId, d.DeviceId, d.SubSysId, drv);
    }
    k
}

/// Is the native pipeline safe on this PC? Runs the child-process probe the first time (per version and
/// driver). Called from the capture thread, never the UI thread.
fn probe_ok() -> bool {
    if std::env::var_os("FC_NO_PROBE").is_some() {
        return true;
    }
    let dir = crate::settings::cache_dir();
    let file = dir.join(PROBE_FILE);
    let key = probe_key();
    // the last launch died while starting the native capture
    let pending = dir.join(PENDING_FILE);
    let prev = std::fs::read_to_string(&file).unwrap_or_default();
    let prev_verdict = {
        let mut l = prev.lines();
        if l.next() == Some(key.as_str()) { l.next().unwrap_or("").to_string() } else { String::new() }
    };
    if pending.exists() {
        let _ = std::fs::remove_file(&pending);
        // Two strikes: one unexplained close (Task Manager, a shutdown, a power blip) used to switch
        // the native capture off for good, leaving every clip on the ffmpeg fallback with its
        // repeated frames. Only a second close in a row (no clean run in between) means the driver.
        if prev_verdict.starts_with("strike") {
            log_line("Ferrocap closed while starting the native capture twice in a row: using the ffmpeg capture path");
            let _ = std::fs::write(&file, format!("{key}\nfail (closed during capture start)\n"));
            return false;
        }
        log_line("Ferrocap closed while starting the native capture last time: trying it once more");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&file, format!("{key}\nstrike (closed during capture start once)\n"));
        return true;
    }
    if !prev_verdict.is_empty() {
        return prev_verdict.starts_with("ok") || prev_verdict.starts_with("strike");
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    let verdict = {
        use std::os::windows::process::CommandExt;
        match std::process::Command::new(exe).arg("--native-probe").creation_flags(crate::sys::CREATE_NO_WINDOW).spawn() {
            Ok(mut c) => {
                let t0 = Instant::now();
                loop {
                    match c.try_wait() {
                        Ok(Some(st)) if st.code() == Some(0) => break "ok".to_string(),
                        Ok(Some(st)) => break format!("fail (probe exit {})", st.code().map(|c| format!("{:#x}", c as u32)).unwrap_or_else(|| "unknown".into())),
                        Ok(None) if t0.elapsed() > Duration::from_secs(20) => {
                            let _ = c.kill();
                            break "fail (probe hung)".to_string();
                        }
                        Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                        Err(e) => break format!("fail (probe: {e})"),
                    }
                }
            }
            // couldn't even start it: don't remember anything, just play safe this launch
            Err(e) => {
                log_line(&format!("encoder probe couldn't start: {e}"));
                return false;
            }
        }
    };
    log_line(&format!("encoder probe: {verdict}"));
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(&file, format!("{key}\n{verdict}\n"));
    verdict == "ok"
}

/// Mark that the native capture is starting (see the probe notes above).
pub fn start_pending() {
    let dir = crate::settings::cache_dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join(PENDING_FILE), env!("CARGO_PKG_VERSION"));
}

/// The native capture started and ran, or failed without taking Ferrocap down: clear the mark.
pub fn start_settled() {
    let _ = std::fs::remove_file(crate::settings::cache_dir().join(PENDING_FILE));
}

/// The native capture ran for a few seconds: settled, and any earlier strike is forgiven.
pub fn start_ok() {
    start_settled();
    let file = crate::settings::cache_dir().join(PROBE_FILE);
    if let Ok(txt) = std::fs::read_to_string(&file) {
        let mut l = txt.lines();
        if let (Some(key), Some(v)) = (l.next(), l.next()) {
            if v.starts_with("strike") {
                let _ = std::fs::write(&file, format!("{key}\nok\n"));
            }
        }
    }
}

/// Is the native pipeline usable on this PC (any hardware H.264 encoder exists)? Cached.
#[allow(dead_code)]
pub fn available() -> Option<String> {
    available_for(crate::settings::EncoderPref::Auto)
}

fn vendor_matches_pref(vendor_id: u32, pref: crate::settings::EncoderPref) -> bool {
    use crate::settings::EncoderPref;
    match pref {
        EncoderPref::Auto => true,
        EncoderPref::Nvenc => vendor_id == 0x10DE,
        EncoderPref::Amf => vendor_id == 0x1002 || vendor_id == 0x1022,
        EncoderPref::Qsv => vendor_id == 0x8086,
        EncoderPref::Cpu => false,
    }
}

fn vendor_label(a: &IDXGIAdapter1) -> String {
    let id = unsafe { a.GetDesc1() }.map(|d| d.VendorId).unwrap_or(0);
    match id {
        0x10DE => "native_nvenc",
        0x1002 | 0x1022 => "native_amf",
        0x8086 => "native_qsv",
        _ => "native_gpu",
    }
    .to_string()
}

fn adapter_name(a: &IDXGIAdapter1) -> String {
    unsafe { a.GetDesc1() }
        .map(|d| {
            let n = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
            String::from_utf16_lossy(&d.Description[..n])
        })
        .unwrap_or_default()
}

fn activate_name(act: &IMFActivate) -> String {
    unsafe {
        let mut pw = windows::core::PWSTR::null();
        let mut n = 0u32;
        if act.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pw, &mut n).is_ok() && !pw.is_null() {
            let s = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as _));
            return s;
        }
    }
    String::new()
}

fn mft_matches_vendor(name: &str, vendor_id: u32) -> bool {
    let low = name.to_lowercase();
    match vendor_id {
        0x10DE => low.contains("nvidia") || low.contains("nvenc"),
        0x1002 | 0x1022 => low.contains("amd") || low.contains("amf") || low.contains("radeon"),
        0x8086 => low.contains("intel") || low.contains("qsv") || low.contains("quick sync"),
        _ => true,
    }
}

// ------------------------------------------------------------------------------------------ GPU

fn adapters() -> Vec<IDXGIAdapter1> {
    let mut v = Vec::new();
    unsafe {
        let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() else { return v };
        let mut i = 0;
        while let Ok(a) = f.EnumAdapters1(i) {
            i += 1;
            if let Ok(d) = a.GetDesc1() {
                if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                    continue;
                }
            }
            v.push(a);
        }
    }
    // Prefer discrete GPUs (larger dedicated VRAM, e.g. RX 6600 over an iGPU) when order isn't constrained
    v.sort_by_key(|a| std::cmp::Reverse(unsafe { a.GetDesc1() }.map(|d| d.DedicatedVideoMemory).unwrap_or(0)));
    v
}

/// The adapter that drives the monitor containing (x, y), first; then the others (discrete GPUs first).
pub fn adapters_for_point(x: i32, y: i32) -> Vec<IDXGIAdapter1> {
    let mut all = adapters();
    let pos = all.iter().position(|a| unsafe {
        let mut j = 0;
        while let Ok(o) = a.EnumOutputs(j) {
            j += 1;
            if let Ok(d) = o.GetDesc() {
                let r = d.DesktopCoordinates;
                if x >= r.left && x < r.right && y >= r.top && y < r.bottom {
                    return true;
                }
            }
        }
        false
    });
    if let Some(p) = pos {
        let a = all.remove(p);
        all.insert(0, a);
    }
    all
}

fn luid_of(a: &IDXGIAdapter1) -> u64 {
    let d = unsafe { a.GetDesc1() }.unwrap_or_default();
    ((d.AdapterLuid.HighPart as u32 as u64) << 32) | d.AdapterLuid.LowPart as u64
}

/// Hardware H.264 encoders on this adapter (NV12 in). Falls back to un-filtered hardware MFT
/// enumeration matched by vendor name when an AMD/Intel driver doesn't bind `MFT_ENUM_ADAPTER_LUID`.
fn hw_encoders(a: &IDXGIAdapter1) -> Vec<IMFActivate> {
    let mut out = Vec::new();
    unsafe {
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
        let d = a.GetDesc1().unwrap_or_default();
        let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
        let mut attrs: Option<IMFAttributes> = None;
        if MFCreateAttributes(&mut attrs, 1).is_ok() {
            if let Some(attrs) = attrs {
                let mut luid_bytes = [0u8; 8];
                luid_bytes[..4].copy_from_slice(&d.AdapterLuid.LowPart.to_le_bytes());
                luid_bytes[4..].copy_from_slice(&d.AdapterLuid.HighPart.to_le_bytes());
                let _ = attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid_bytes);
                let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut n = 0u32;
                if MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &attrs, &mut arr, &mut n).is_ok() && !arr.is_null() {
                    for i in 0..n as usize {
                        if let Some(x) = (*arr.add(i)).take() {
                            out.push(x);
                        }
                    }
                    CoTaskMemFree(Some(arr as _));
                }
            }
        }
        // Fallback: some AMD Adrenalin driver installs register the AMF H.264 MFT without an adapter
        // LUID filter match; enumerate all hardware H.264 MFTs and match this adapter's vendor.
        if out.is_empty() {
            let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut n = 0u32;
            if MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &mut arr, &mut n).is_ok() && !arr.is_null() {
                for i in 0..n as usize {
                    if let Some(x) = (*arr.add(i)).take() {
                        let nm = activate_name(&x);
                        if mft_matches_vendor(&nm, d.VendorId) {
                            out.push(x);
                        }
                    }
                }
                CoTaskMemFree(Some(arr as _));
            }
        }
    }
    out
}

pub struct Gpu {
    pub device: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    winrt: IDirect3DDevice,
}

// all D3D11 use is serialized by `Conv`'s mutex and the multithread-protected device
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

pub fn make_gpu(a: &IDXGIAdapter1) -> windows::core::Result<Gpu> {
    unsafe {
        let mut device = None;
        let mut ctx = None;
        D3D11CreateDevice(
            a,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )?;
        let device: ID3D11Device = device.unwrap();
        let ctx: ID3D11DeviceContext = ctx.unwrap();
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        let vdev: ID3D11VideoDevice = device.cast()?;
        let vctx: ID3D11VideoContext = ctx.cast()?;
        let dxgi: IDXGIDevice = device.cast()?;
        // keep capture & NV12 conversion behind the game's 3D render queue on the GPU scheduler
        let _ = dxgi.SetGPUThreadPriority(-2);
        let insp: IInspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?;
        let winrt: IDirect3DDevice = insp.cast()?;
        Ok(Gpu { device, ctx, vdev, vctx, winrt })
    }
}

// ------------------------------------------------------------------------------------------ convert

const POOL: usize = 8;

/// BGRA capture frames -> NV12 pool textures (scaled to fit, centered, black bars), on the GPU.
struct Conv {
    gpu: Arc<Gpu>,
    w: u32,
    h: u32,
    pool: Vec<ID3D11Texture2D>,
    /// per input size: (in_w, in_h, enumerator, processor, output views)
    vp: Option<(u32, u32, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor, Vec<ID3D11VideoProcessorOutputView>)>,
    /// copy target + cached input view when the capture texture can't be read by the video processor directly
    staging: Option<(u32, u32, ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    /// tiny 20x4 CPU-readable staging texture used to detect solid-black OpenGL/fullscreen window captures
    black_probe: Option<ID3D11Texture2D>,
    fps: u32,
    /// input views of the capture's own textures (it cycles through a few), made once each. A view keeps
    /// its texture alive, so a cached address can't be reused by a different texture.
    views_in: Vec<(usize, ID3D11VideoProcessorInputView)>,
}

unsafe impl Send for Conv {}

impl Conv {
    fn new(gpu: Arc<Gpu>, w: u32, h: u32, fps: u32) -> windows::core::Result<Self> {
        let mut pool = Vec::new();
        for _ in 0..POOL {
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut t = None;
            unsafe {
                if gpu.device.CreateTexture2D(&desc, None, Some(&mut t)).is_err() {
                    desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
                    gpu.device.CreateTexture2D(&desc, None, Some(&mut t))?;
                }
            }
            pool.push(t.unwrap());
        }
        Ok(Self { gpu, w, h, pool, vp: None, staging: None, black_probe: None, fps, views_in: Vec::new() })
    }

    fn setup(&mut self, iw: u32, ih: u32) -> windows::core::Result<()> {
        if matches!(&self.vp, Some((w, h, ..)) if *w == iw && *h == ih) {
            return Ok(());
        }
        unsafe {
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: self.fps, Denominator: 1 },
                InputWidth: iw,
                InputHeight: ih,
                OutputFrameRate: DXGI_RATIONAL { Numerator: self.fps, Denominator: 1 },
                OutputWidth: self.w,
                OutputHeight: self.h,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let en = self.gpu.vdev.CreateVideoProcessorEnumerator(&desc)?;
            let vp = self.gpu.vdev.CreateVideoProcessor(&en, 0)?;
            let mut views = Vec::new();
            for t in &self.pool {
                let od = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
                };
                let mut v = None;
                self.gpu.vdev.CreateVideoProcessorOutputView(t, &en, &od, Some(&mut v))?;
                views.push(v.unwrap());
            }
            let vctx = &self.gpu.vctx;
            // fit, keep aspect, center
            let (ow, oh) = (self.w as f64, self.h as f64);
            let k = (ow / iw as f64).min(oh / ih as f64);
            let (dw, dh) = (((iw as f64 * k).round() as i32) & !1, ((ih as f64 * k).round() as i32) & !1);
            let (dx, dy) = (((self.w as i32 - dw) / 2) & !1, ((self.h as i32 - dh) / 2) & !1);
            let src = RECT { left: 0, top: 0, right: iw as i32, bottom: ih as i32 };
            let dst = RECT { left: dx, top: dy, right: dx + dw, bottom: dy + dh };
            let full = RECT { left: 0, top: 0, right: self.w as i32, bottom: self.h as i32 };
            vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src));
            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst));
            vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&full));
            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            // black as RGB: given as YCbCr, NVIDIA's driver read it as RGB (16, 128, 128) and the bars
            // around a picture that didn't fill the frame came out teal
            let black = D3D11_VIDEO_COLOR { Anonymous: D3D11_VIDEO_COLOR_0 { RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 } } };
            vctx.VideoProcessorSetOutputBackgroundColor(&vp, false, &black);
            if let Ok(v1) = vctx.cast::<ID3D11VideoContext1>() {
                v1.VideoProcessorSetStreamColorSpace1(&vp, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                v1.VideoProcessorSetOutputColorSpace1(&vp, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            } else {
                // RGB full range in, BT.709 studio range out
                let cs_in = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
                let cs_out = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0b10 }; // YCbCr_Matrix = BT.709
                vctx.VideoProcessorSetStreamColorSpace(&vp, 0, &cs_in);
                vctx.VideoProcessorSetOutputColorSpace(&vp, &cs_out);
            }
            // Paint every frame black first. The area outside the picture (bars, when the game's picture
            // doesn't fill the frame) is only the video processor's "background", and some drivers (seen on
            // AMD) never paint it: the bars came out teal (an empty frame). Never written again after this.
            {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: 16,
                    Height: 16,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let px = vec![0u8, 0, 0, 255].repeat(16 * 16);
                let init = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr() as _, SysMemPitch: 16 * 4, SysMemSlicePitch: 0 };
                let mut t = None;
                if self.gpu.device.CreateTexture2D(&desc, Some(&init), Some(&mut t)).is_ok() {
                    let t = t.unwrap();
                    let ivd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        FourCC: 0,
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
                    };
                    let mut iv = None;
                    if self.gpu.vdev.CreateVideoProcessorInputView(&t, &en, &ivd, Some(&mut iv)).is_ok() {
                        let small = RECT { left: 0, top: 0, right: 16, bottom: 16 };
                        vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&small));
                        vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&full));
                        for v in &views {
                            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                                Enable: true.into(),
                                pInputSurface: std::mem::ManuallyDrop::new(iv.clone()),
                                ..Default::default()
                            };
                            let streams = [stream];
                            let _ = vctx.VideoProcessorBlt(&vp, v, 0, &streams);
                            let [mut st] = streams;
                            std::mem::ManuallyDrop::drop(&mut st.pInputSurface);
                        }
                        vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src));
                        vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst));
                    }
                }
            }
            self.vp = Some((iw, ih, en, vp, views));
            self.views_in.clear();
            self.staging = None;
        }
        Ok(())
    }

    /// Convert `tex` (the region iw x ih of it) into pool slot `slot`.
    fn convert(&mut self, tex: &ID3D11Texture2D, iw: u32, ih: u32, slot: usize) -> windows::core::Result<()> {
        self.setup(iw, ih)?;
        unsafe {
            let (_, _, en, vp, views) = self.vp.as_ref().unwrap();
            let ivd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
            };
            let mut iv = None;
            let key = tex.as_raw() as usize;
            if let Some((_, v)) = self.views_in.iter().find(|(k, _)| *k == key) {
                iv = Some(v.clone());
            }
            let src: ID3D11Texture2D = if iv.is_some() {
                tex.clone()
            } else if self.gpu.vdev.CreateVideoProcessorInputView(tex, en, &ivd, Some(&mut iv)).is_ok() {
                if self.views_in.len() >= 8 {
                    self.views_in.clear();
                }
                if let Some(v) = &iv {
                    self.views_in.push((key, v.clone()));
                }
                tex.clone()
            } else {
                // capture texture not usable as video input: copy into one that is (with cached view)
                let mut d = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut d);
                if !matches!(&self.staging, Some((w, h, _, _)) if *w == d.Width && *h == d.Height) {
                    let nd = D3D11_TEXTURE2D_DESC {
                        Width: d.Width,
                        Height: d.Height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                        CPUAccessFlags: 0,
                        MiscFlags: 0,
                    };
                    let mut t = None;
                    self.gpu.device.CreateTexture2D(&nd, None, Some(&mut t))?;
                    let t = t.unwrap();
                    let mut sv = None;
                    self.gpu.vdev.CreateVideoProcessorInputView(&t, en, &ivd, Some(&mut sv))?;
                    self.staging = Some((d.Width, d.Height, t, sv.unwrap()));
                }
                let (_, _, st, sv) = self.staging.as_ref().unwrap();
                self.gpu.ctx.CopyResource(st, tex);
                iv = Some(sv.clone());
                st.clone()
            };
            let _ = src;
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(iv),
                ..Default::default()
            };
            let streams = [stream];
            let r = self.gpu.vctx.VideoProcessorBlt(vp, &views[slot], 0, &streams);
            let [mut s] = streams;
            std::mem::ManuallyDrop::drop(&mut s.pInputSurface);
            if r.is_ok() {
                // Flush immediately so the hardware encoder ASIC (especially AMD VCN) sees the
                // completed NV12 frame on its separate queue without driver-batching stalls.
                self.gpu.ctx.Flush();
            }
            r
        }
    }

    /// Sample five 4x4 regions across a BGRA capture frame (320 bytes total) to detect
    /// solid-black window captures (e.g. OpenGL exclusive fullscreen like Minecraft F11).
    fn is_frame_black(&mut self, tex: &ID3D11Texture2D, iw: u32, ih: u32) -> bool {
        if iw < 16 || ih < 16 {
            return false;
        }
        unsafe {
            if self.black_probe.is_none() {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: 20,
                    Height: 4,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut t = None;
                if self.gpu.device.CreateTexture2D(&desc, None, Some(&mut t)).is_ok() {
                    self.black_probe = t;
                }
            }
            let Some(probe) = &self.black_probe else { return false };
            let pts = [
                (iw / 2, ih / 2),
                (iw / 4, ih / 4),
                (iw * 3 / 4, ih / 4),
                (iw / 4, ih * 3 / 4),
                (iw * 3 / 4, ih * 3 / 4),
            ];
            for (i, (px, py)) in pts.into_iter().enumerate() {
                let left = px.saturating_sub(2).min(iw - 4);
                let top = py.saturating_sub(2).min(ih - 4);
                let b = D3D11_BOX { left, top, front: 0, right: left + 4, bottom: top + 4, back: 1 };
                self.gpu.ctx.CopySubresourceRegion(probe, 0, (i as u32) * 4, 0, 0, tex, 0, Some(&b));
            }
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            if self.gpu.ctx.Map(probe, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).is_err() {
                return false;
            }
            let mut all_black = true;
            let base = mapped.pData as *const u8;
            let pitch = mapped.RowPitch as usize;
            'rows: for y in 0..4usize {
                let row = std::slice::from_raw_parts(base.add(y * pitch), 20 * 4);
                for px in row.chunks_exact(4) {
                    // BGRA: ignore alpha (some drivers leave A=0 or A=255 on blank surfaces)
                    if px[0] != 0 || px[1] != 0 || px[2] != 0 {
                        all_black = false;
                        break 'rows;
                    }
                }
            }
            self.gpu.ctx.Unmap(probe, 0);
            all_black
        }
    }
}

// ------------------------------------------------------------------------------------------ TS mux

const PMT_PID: u16 = 0x1000;
const VIDEO_PID: u16 = 0x100;
const AUDIO_PID: u16 = 0x101;
/// added to every timestamp so audio that starts a little before the first frame never goes below 0
const PTS_BASE: i64 = 90_000 * 2;

fn crc32(d: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in d {
        c ^= (b as u32) << 24;
        for _ in 0..8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
        }
    }
    c
}

pub struct Mux {
    tx: Sender<Vec<u8>>,
    cc: std::collections::HashMap<u16, u8>,
    audio_tracks: usize,
    epoch: i64,
    out: Vec<u8>,
}

impl Mux {
    fn new(tx: Sender<Vec<u8>>, audio_tracks: usize, epoch: i64) -> Self {
        Self { tx, cc: Default::default(), audio_tracks, epoch, out: Vec::with_capacity(256 * 1024) }
    }

    /// 100 ns clock -> 90 kHz stream time
    fn pts(&self, t: i64) -> u64 {
        ((t - self.epoch) * 9 / 1000 + PTS_BASE).max(0) as u64
    }

    fn next_cc(&mut self, pid: u16) -> u8 {
        let c = self.cc.entry(pid).or_insert(15);
        *c = (*c + 1) & 15;
        *c
    }

    fn psi(&mut self, pid: u16, section: &[u8]) {
        let mut p = [0xFFu8; 188];
        p[0] = 0x47;
        p[1] = 0x40 | (pid >> 8) as u8;
        p[2] = pid as u8;
        p[3] = 0x10 | self.next_cc(pid);
        p[4] = 0; // pointer field
        p[5..5 + section.len()].copy_from_slice(section);
        self.out.extend_from_slice(&p);
    }

    fn tables(&mut self) {
        // PAT (stack buffer — zero heap allocations per keyframe)
        let mut pat = [0x00, 0xB0, 0, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xE0 | (PMT_PID >> 8) as u8, PMT_PID as u8, 0, 0, 0, 0];
        let pat_len = 12 - 3 + 4;
        pat[1] = 0xB0 | (pat_len >> 8) as u8;
        pat[2] = pat_len as u8;
        let c = crc32(&pat[..12]);
        pat[12..16].copy_from_slice(&c.to_be_bytes());
        self.psi(0, &pat);
        // PMT (stack buffer; supports up to 30 audio tracks within one 188-byte TS packet)
        let mut pmt = [0u8; 180];
        let hdr = [0x02, 0xB0, 0, 0x00, 0x01, 0xC1, 0x00, 0x00, 0xE0 | (VIDEO_PID >> 8) as u8, VIDEO_PID as u8, 0xF0, 0x00,
                   0x1B, 0xE0 | (VIDEO_PID >> 8) as u8, VIDEO_PID as u8, 0xF0, 0x00];
        let mut n = hdr.len();
        pmt[..n].copy_from_slice(&hdr);
        for i in 0..self.audio_tracks.min(30) {
            let pid = AUDIO_PID + i as u16;
            pmt[n..n + 5].copy_from_slice(&[0x0F, 0xE0 | (pid >> 8) as u8, pid as u8, 0xF0, 0x00]);
            n += 5;
        }
        let len = n - 3 + 4;
        pmt[1] = 0xB0 | (len >> 8) as u8;
        pmt[2] = len as u8;
        let c = crc32(&pmt[..n]);
        pmt[n..n + 4].copy_from_slice(&c.to_be_bytes());
        n += 4;
        self.psi(PMT_PID, &pmt[..n]);
    }

    fn pes(&mut self, pid: u16, sid: u8, pts: u64, data: &[u8], key: bool, pcr: Option<u64>) {
        let plen = 3 + 5 + data.len();
        let len_bytes = if sid >= 0xE0 || plen > 0xFFFF { [0, 0] } else { (plen as u16).to_be_bytes() };
        let v = pts & ((1 << 33) - 1);
        let h: [u8; 14] = [
            0,
            0,
            1,
            sid,
            len_bytes[0],
            len_bytes[1],
            0x84,
            0x80,
            5,
            0x21 | (((v >> 30) & 7) as u8) << 1,
            (v >> 22) as u8,
            ((((v >> 15) & 0x7F) as u8) << 1) | 1,
            (v >> 7) as u8,
            (((v & 0x7F) as u8) << 1) | 1,
        ];

        let total = h.len() + data.len();
        self.out.reserve((total / 184 + 2) * 188);
        let mut pos = 0usize; // into (h ++ data)
        let mut first = true;
        // stack buffer for adaptation field — zero heap allocations inside the 188-byte packet loop
        let mut af = [0xFFu8; 184];
        while pos < total {
            let mut p = [0u8; 188];
            p[0] = 0x47;
            p[1] = if first { 0x40 } else { 0 } | (pid >> 8) as u8;
            p[2] = pid as u8;
            let cc = self.next_cc(pid);
            let mut af_len = 0usize;
            if first && (key || pcr.is_some()) {
                let mut flags = 0u8;
                if key {
                    flags |= 0x40;
                }
                if pcr.is_some() {
                    flags |= 0x10;
                }
                af[0] = flags;
                af_len = 1;
                if let Some(b) = pcr {
                    let b = b & ((1 << 33) - 1);
                    af[1] = (b >> 25) as u8;
                    af[2] = (b >> 17) as u8;
                    af[3] = (b >> 9) as u8;
                    af[4] = (b >> 1) as u8;
                    af[5] = (((b & 1) as u8) << 7) | 0x7E;
                    af[6] = 0;
                    af_len = 7;
                }
            }
            let left = total - pos;
            let mut af_total = if af_len == 0 { 0 } else { 1 + af_len };
            if 184 - af_total > left {
                let need = 184 - left;
                if af_len == 0 && need >= 2 {
                    af[0] = 0;
                    af_len = 1;
                }
                let fill_to = need.saturating_sub(1);
                if fill_to > af_len {
                    af[af_len..fill_to].fill(0xFF);
                }
                af_total = need;
            }
            let i = if af_total > 0 {
                p[3] = 0x30 | cc;
                p[4] = (af_total - 1) as u8;
                p[5..5 + (af_total - 1)].copy_from_slice(&af[..af_total - 1]);
                4 + af_total
            } else {
                p[3] = 0x10 | cc;
                4
            };
            let n = (188 - i).min(left);
            if pos < h.len() {
                let h_take = (h.len() - pos).min(n);
                p[i..i + h_take].copy_from_slice(&h[pos..pos + h_take]);
                if n > h_take {
                    let d_take = n - h_take;
                    p[i + h_take..i + n].copy_from_slice(&data[..d_take]);
                }
            } else {
                let d_off = pos - h.len();
                p[i..i + n].copy_from_slice(&data[d_off..d_off + n]);
            }
            pos += n;
            self.out.extend_from_slice(&p);
            first = false;
        }
    }

    fn video(&mut self, t: i64, data: &[u8], key: bool) {
        if key {
            self.tables();
        }
        let pts = self.pts(t);
        // the program clock runs 0.7 s behind the video, so audio stamped slightly earlier still fits
        let pcr = pts.saturating_sub(63_000);
        self.pes(VIDEO_PID, 0xE0, pts, data, key, Some(pcr));
        self.flush();
    }

    fn audio(&mut self, track: usize, t: i64, adts: &[u8]) {
        let pts = self.pts(t);
        self.pes(AUDIO_PID + track as u16, 0xC0, pts, adts, false, None);
        if self.out.len() > 32 * 1024 {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if !self.out.is_empty() {
            let _ = self.tx.send(std::mem::replace(&mut self.out, Vec::with_capacity(64 * 1024)));
        }
    }
}

// ------------------------------------------------------------------------------------------ H.264

/// Keyframe distance in frames: half a second at the full frame rate. Frames only come when the game
/// draws, so at a lower real rate the distance in time grows; forced keyframes (below) keep it at most
/// about a second where the encoder supports that.
fn gop_frames(fps: u32) -> u32 {
    (fps / 2).clamp(15, 90)
}

fn set_codec<T: Into<VARIANT>>(api: &ICodecAPI, g: &windows::core::GUID, v: T) -> bool {
    let v: VARIANT = v.into();
    unsafe { api.SetValue(g, &v).is_ok() }
}

/// An encoder setting, or what `--encode-test` replaces it with (FC_ENC="qs=50,lowlat=0").
fn tune(name: &str, default: u32) -> u32 {
    static T: std::sync::OnceLock<Vec<(String, u32)>> = std::sync::OnceLock::new();
    let t = T.get_or_init(|| {
        if !std::env::args().any(|a| a.starts_with("--encode-test=")) {
            return Vec::new();
        }
        let v = std::env::var("FC_ENC").unwrap_or_default();
        v.split(',').filter_map(|p| p.split_once('=')).filter_map(|(k, v)| Some((k.to_string(), v.parse().ok()?))).collect()
    });
    t.iter().find(|(k, _)| k == name).map_or(default, |x| x.1)
}

struct VideoEnc {
    mft: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Option<ICodecAPI>,
    _mgr: IMFDXGIDeviceManager,
    seq_header: Vec<u8>,
    provides_samples: bool,
    out_buf_size: u32,
}

unsafe impl Send for VideoEnc {}

fn video_type(out: bool, w: u32, h: u32, fps: u32, bps: u32, color_tags: bool, profile: i32) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, if out { &MFVideoFormat_H264 } else { &MFVideoFormat_NV12 })?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        if color_tags {
            let _ = t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
            let _ = t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            let _ = t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        }
        if out {
            t.SetUINT32(&MF_MT_AVG_BITRATE, bps)?;
            if profile != 0 {
                let _ = t.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32);
            }
        }
        Ok(t)
    }
}

fn read_seq_header(mft: &IMFTransform) -> Vec<u8> {
    unsafe {
        mft.GetOutputCurrentType(0)
            .ok()
            .and_then(|t| {
                let n = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
                let mut b = vec![0u8; n as usize];
                t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut b, None).ok()?;
                Some(b)
            })
            .unwrap_or_default()
    }
}

fn query_output_stream_info(mft: &IMFTransform) -> (bool, u32) {
    unsafe {
        match mft.GetOutputStreamInfo(0) {
            Ok(info) => {
                let provides = (info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32) != 0;
                (provides, info.cbSize.max(1024 * 1024))
            }
            Err(_) => (true, 1024 * 1024),
        }
    }
}

fn negotiate_output_type(mft: &IMFTransform, w: u32, h: u32, fps: u32, bps: u32) -> windows::core::Result<()> {
    unsafe {
        // 1) Full BT.709 + High profile
        let t1 = video_type(true, w, h, fps, bps, true, eAVEncH264VProfile_High.0)?;
        if mft.SetOutputType(0, &t1, 0).is_ok() {
            return Ok(());
        }
        // 2) Minimal H.264 output type without color tags (some AMD AMF MFT versions reject color tags on output)
        let t2 = video_type(true, w, h, fps, bps, false, eAVEncH264VProfile_High.0)?;
        if mft.SetOutputType(0, &t2, 0).is_ok() {
            return Ok(());
        }
        // 3) Main profile with capped bitrate (VCN level limits on RX 6600 at high fps)
        let t3 = video_type(true, w, h, fps, bps.min(80_000_000), false, eAVEncH264VProfile_Main.0)?;
        if mft.SetOutputType(0, &t3, 0).is_ok() {
            return Ok(());
        }
        // 3b) If high fps exceeds the hardware encoder's nominal H.264 level (e.g. RX 6600 VCN 3.0 at 240 fps),
        // negotiate with a nominal 120/60 fps header; frames still keep their exact real timestamps.
        if fps > 60 {
            for nom_fps in [fps.min(120), 60] {
                if nom_fps < fps {
                    let t_nom = video_type(true, w, h, nom_fps, bps.min(80_000_000), false, eAVEncH264VProfile_Main.0)?;
                    if mft.SetOutputType(0, &t_nom, 0).is_ok() {
                        log_line(&format!("negotiated output type with nominal {nom_fps} fps (requested {fps} fps)"));
                        return Ok(());
                    }
                }
            }
        }
        // 4) Patch the encoder's own offered H.264 output type
        let mut i = 0;
        let mut last_err = None;
        while let Ok(t) = mft.GetOutputAvailableType(0, i) {
            i += 1;
            if t.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_H264) {
                let _ = t.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64);
                let _ = t.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1);
                let _ = t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1);
                let _ = t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
                let _ = t.SetUINT32(&MF_MT_AVG_BITRATE, bps.min(80_000_000));
                match mft.SetOutputType(0, &t, 0) {
                    Ok(()) => return Ok(()),
                    Err(e) => last_err = Some(e),
                }
            }
        }
        // Return the primary error if available
        match last_err {
            Some(e) => Err(e),
            None => mft.SetOutputType(0, &t1, 0),
        }
    }
}

impl VideoEnc {
    fn new(act: &IMFActivate, gpu: &Gpu, w: u32, h: u32, fps: u32, kbps: u32, q: crate::settings::Quality, custom_bitrate: bool) -> windows::core::Result<Self> {
        use crate::settings::Quality;
        unsafe {
            let mft: IMFTransform = act.ActivateObject()?;
            let attrs = mft.GetAttributes()?;
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            }
            let low_lat = tune("lowlat", 1);
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, low_lat);
            let mut token = 0u32;
            let mut mgr = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
            let mgr = mgr.unwrap();
            mgr.ResetDevice(&gpu.device, token)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)?;

            let bps = kbps.saturating_mul(1000);
            let codec = mft.cast::<ICodecAPI>().ok();
            let px_rate = w as f64 * h as f64 * fps as f64 / 1e6;
            // Keep QualityVsSpeed in single-pass dedicated encoder silicon territory so NVENC/AMF/QSV
            // never launch heavy 3D shader/CUDA multipass work that steals game FPS.
            let mut qs: u32 = match q {
                Quality::Low => 15,
                Quality::Balanced => 33,
                Quality::High => 50,
                // (measured on NVENC, 1080p120: 65 gives the same PSNR as 50 but costs about 45% more encoder time)
                Quality::Ultra => 50,
            };
            if px_rate > 560.0 {
                qs = qs.min(15);
            } else if px_rate > 260.0 {
                qs = qs.min(33);
            }
            qs = tune("qs", qs);
            // the quality floor (like the old path's constant-quality target): easy scenes stop here
            // instead of spending the whole bitrate. When the user picked an explicit custom bitrate,
            // keep the floor low so a higher bitrate target isn't starved by the quality preset.
            let min_qp: u32 = if custom_bitrate {
                10
            } else {
                match q {
                    Quality::Low => 26,
                    Quality::Balanced => 22,
                    Quality::High => 18,
                    Quality::Ultra => 15,
                }
            };
            let min_qp = tune("minqp", min_qp);
            let vbv = tune("vbv", 0);
            let apply = |c: &ICodecAPI| -> String {
                let mut failed = Vec::new();
                let mut chk = |name: &str, ok: bool| {
                    if !ok {
                        failed.push(name.to_string());
                    }
                };
                // peak-constrained VBR (fall back to unconstrained VBR / CBR on drivers that reject PC-VBR)
                let rc_ok = set_codec(c, &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32)
                    || set_codec(c, &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32)
                    || set_codec(c, &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32);
                chk("rc", rc_ok);
                chk("mean", set_codec(c, &CODECAPI_AVEncCommonMeanBitRate, bps));
                chk("max", set_codec(c, &CODECAPI_AVEncCommonMaxBitRate, bps.saturating_add(bps / 2)));
                if vbv > 0 {
                    chk("vbv", set_codec(c, &CODECAPI_AVEncCommonBufferSize, vbv));
                }
                chk("lowlat", set_codec(c, &CODECAPI_AVLowLatencyMode, low_lat != 0));
                chk("bframes", set_codec(c, &CODECAPI_AVEncMPVDefaultBPictureCount, 0u32));
                chk("gop", set_codec(c, &CODECAPI_AVEncMPVGOPSize, gop_frames(fps)));
                chk("speed", set_codec(c, &CODECAPI_AVEncCommonQualityVsSpeed, qs));
                chk("minqp", set_codec(c, &CODECAPI_AVEncVideoMinQP, min_qp));
                failed.join(",")
            };
            let before = codec.as_ref().map(apply).unwrap_or_default();
            negotiate_output_type(&mft, w, h, fps, bps)?;
            let after = codec.as_ref().map(apply).unwrap_or_default();
            let force_ok = codec.as_ref().map(|c| c.IsSupported(&CODECAPI_AVEncVideoForceKeyFrame).is_ok()).unwrap_or(false);
            log_line(&format!("encoder settings not taken: before types [{before}] after [{after}]; force keyframe supported: {force_ok}"));
            // the input type: the encoder's own NV12 offer when it has one, else ours (with minimal fallback)
            let mut set_in = false;
            let mut i = 0;
            while let Ok(t) = mft.GetInputAvailableType(0, i) {
                i += 1;
                if t.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    let _ = t.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64);
                    let _ = t.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1);
                    let _ = t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1);
                    let _ = t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
                    if mft.SetInputType(0, &t, 0).is_ok() {
                        set_in = true;
                        break;
                    }
                }
            }
            if !set_in {
                let t_full = video_type(false, w, h, fps, bps, true, 0)?;
                if mft.SetInputType(0, &t_full, 0).is_err() {
                    let t_min = video_type(false, w, h, fps, bps, false, 0)?;
                    mft.SetInputType(0, &t_min, 0)?;
                }
            }
            let seq_header = read_seq_header(&mft);
            let (provides_samples, out_buf_size) = query_output_stream_info(&mft);
            log_line(&format!("encoder stream info: provides_samples={provides_samples} out_buf_size={out_buf_size} seq_hdr={}B", seq_header.len()));
            mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let events: IMFMediaEventGenerator = mft.cast()?;
            Ok(Self { mft, events, codec, _mgr: mgr, seq_header, provides_samples, out_buf_size })
        }
    }
}

fn has_sps(d: &[u8]) -> bool {
    let mut i = 0;
    while i + 4 < d.len() {
        if d[i] == 0 && d[i + 1] == 0 && (d[i + 2] == 1 || (d[i + 2] == 0 && d[i + 3] == 1)) {
            let at = if d[i + 2] == 1 { i + 3 } else { i + 4 };
            if at < d.len() && d[at] & 0x1F == 7 {
                return true;
            }
            i = at;
        } else {
            i += 1;
        }
    }
    false
}

/// A frame ready for the encoder: pool slot + capture time (100 ns).
struct Frame {
    slot: usize,
    t: i64,
}

#[allow(clippy::too_many_arguments)]
fn encode_loop(mut enc: VideoEnc, pool: Vec<ID3D11Texture2D>, rx: Receiver<Frame>, mux: Arc<Mutex<Mux>>, stop: Arc<AtomicBool>, inflight: Arc<AtomicU32>, fps: u32, frames: Arc<AtomicU64>, err: Arc<Mutex<Option<String>>>) {
    com_init();
    let dur = 10_000_000 / fps.max(1) as i64;
    let mut last: Option<(usize, i64)> = None;
    let mut last_key: i64 = i64::MIN;
    let mut force_logged = false;
    let mut idle_since = Instant::now();
    let mut sps_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let fail = |e: String| {
        log_line(&e);
        *err.lock().unwrap() = Some(e);
    };
    'outer: while !stop.load(Ordering::Relaxed) {
        let ev = match unsafe { enc.events.GetEvent(MF_EVENT_FLAG_NONE) } {
            Ok(e) => e,
            Err(e) => {
                fail(format!("encoder event: {e}"));
                break;
            }
        };
        let ty = unsafe { ev.GetType() }.unwrap_or(0) as i32;
        if ty == MEError.0 {
            let st = unsafe { ev.GetStatus() };
            fail(format!("encoder async error: {st:?}"));
            break;
        } else if ty == METransformNeedInput.0 {
            // wait for the next frame; with a still picture (nothing new drawn) repeat the last one every
            // 250 ms so players and editors never see a hole in the stream
            let f = loop {
                if stop.load(Ordering::Relaxed) {
                    break 'outer;
                }
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(f) => {
                        idle_since = Instant::now();
                        break f;
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        if let Some((slot, t)) = last {
                            if idle_since.elapsed() >= Duration::from_millis(250) {
                                idle_since = Instant::now();
                                let now = now_100ns().max(t + dur);
                                inflight.fetch_add(1, Ordering::SeqCst);
                                break Frame { slot, t: now };
                            }
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break 'outer,
                }
            };
            let r: windows::core::Result<()> = (|| unsafe {
                let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &pool[f.slot], 0, false)?;
                if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                    if let Ok(n) = b2.GetContiguousLength() {
                        let _ = buf.SetCurrentLength(n);
                    }
                }
                let s = MFCreateSample()?;
                s.AddBuffer(&buf)?;
                s.SetSampleTime(f.t)?;
                s.SetSampleDuration(dur)?;
                // a keyframe at least every second of real time (the clip buffer is cut at keyframes)
                if f.t - last_key >= 10_000_000 {
                    if let Some(c) = &enc.codec {
                        let ok = set_codec(c, &CODECAPI_AVEncVideoForceKeyFrame, 1u32);
                        if !ok && !force_logged {
                            force_logged = true;
                            log_line("force keyframe refused");
                        }
                    }
                    last_key = f.t;
                }
                enc.mft.ProcessInput(0, &s, 0)
            })();
            last = Some((f.slot, f.t));
            if let Err(e) = r {
                inflight.fetch_sub(1, Ordering::SeqCst);
                fail(format!("encoder input: {e}"));
                break;
            }
        } else if ty == METransformHaveOutput.0 {
            let alloc_sample = if !enc.provides_samples {
                unsafe {
                    let s = MFCreateSample().ok();
                    let b = MFCreateMemoryBuffer(enc.out_buf_size).ok();
                    match (s, b) {
                        (Some(s), Some(b)) if s.AddBuffer(&b).is_ok() => Some(s),
                        _ => None,
                    }
                }
            } else {
                None
            };
            let mut out = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(alloc_sample),
                ..Default::default()
            };
            let mut status = 0u32;
            let r = unsafe { enc.mft.ProcessOutput(0, std::slice::from_mut(&mut out), &mut status) };
            let sample = unsafe { std::mem::ManuallyDrop::take(&mut out.pSample) };
            unsafe {
                std::mem::ManuallyDrop::drop(&mut out.pEvents);
            }
            match r {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => continue,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    unsafe {
                        if let Ok(t) = enc.mft.GetOutputAvailableType(0, 0) {
                            let _ = enc.mft.SetOutputType(0, &t, 0);
                        }
                    }
                    enc.seq_header = read_seq_header(&enc.mft);
                    let (ps, bs) = query_output_stream_info(&enc.mft);
                    enc.provides_samples = ps;
                    enc.out_buf_size = bs;
                    continue;
                }
                Err(e) => {
                    fail(format!("encoder output: {e}"));
                    break;
                }
            }
            let Some(sample) = sample else { continue };
            let _ = inflight.try_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some(v.saturating_sub(1)));
            let r: windows::core::Result<()> = (|| unsafe {
                let t = sample.GetSampleTime()?;
                let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                let buf = sample.ConvertToContiguousBuffer()?;
                let mut p = std::ptr::null_mut();
                let mut n = 0u32;
                buf.Lock(&mut p, None, Some(&mut n))?;
                let data = std::slice::from_raw_parts(p, n as usize);
                let mut m = mux.lock().unwrap();
                if key && !has_sps(data) && !enc.seq_header.is_empty() {
                    sps_buf.clear();
                    sps_buf.extend_from_slice(&enc.seq_header);
                    sps_buf.extend_from_slice(data);
                    m.video(t, &sps_buf, true);
                } else {
                    m.video(t, data, key);
                }
                drop(m);
                let _ = buf.Unlock();
                Ok(())
            })();
            if let Err(e) = r {
                fail(format!("encoder sample: {e}"));
                break;
            }
            frames.fetch_add(1, Ordering::Relaxed);
        }
    }
    unsafe {
        let _ = enc.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        let _ = enc.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        let _ = enc.mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
    }
    stop.store(true, Ordering::SeqCst);
}

// ------------------------------------------------------------------------------------------ AAC

struct AacEnc {
    mft: IMFTransform,
    out_size: u32,
}

impl AacEnc {
    fn new() -> windows::core::Result<Self> {
        unsafe {
            let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Audio, guidSubtype: MFAudioFormat_PCM };
            let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Audio, guidSubtype: MFAudioFormat_AAC };
            let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut n = 0u32;
            MFTEnumEx(MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER, Some(&input), Some(&output), &mut arr, &mut n)?;
            if arr.is_null() || n == 0 {
                return Err(windows::core::Error::from_hresult(MF_E_TOPO_CODEC_NOT_FOUND));
            }
            let mut acts = Vec::new();
            for i in 0..n as usize {
                if let Some(a) = (*arr.add(i)).take() {
                    acts.push(a);
                }
            }
            CoTaskMemFree(Some(arr as _));
            let mft: IMFTransform = acts[0].ActivateObject()?;
            let o = MFCreateMediaType()?;
            o.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            o.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            o.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            o.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, audio::RATE)?;
            o.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            o.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?; // 192 kbps
            o.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 1)?; // ADTS
            let _ = o.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29);
            mft.SetOutputType(0, &o, 0)?;
            let i = MFCreateMediaType()?;
            i.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            i.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            i.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            i.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, audio::RATE)?;
            i.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            i.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            i.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, audio::RATE * 4)?;
            mft.SetInputType(0, &i, 0)?;
            let info = mft.GetOutputStreamInfo(0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self { mft, out_size: info.cbSize.max(8192) })
        }
    }

    /// Encode stereo f32 frames starting at time `t` (100 ns); calls `out` with each ADTS frame.
    fn push(&mut self, pcm: &[f32], t: i64, out: &mut dyn FnMut(i64, &[u8])) -> windows::core::Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        unsafe {
            let bytes = pcm.len() * 2;
            let buf = MFCreateMemoryBuffer(bytes as u32)?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            let dst = std::slice::from_raw_parts_mut(p as *mut i16, pcm.len());
            for (d, s) in dst.iter_mut().zip(pcm) {
                *d = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            }
            buf.Unlock()?;
            buf.SetCurrentLength(bytes as u32)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&buf)?;
            s.SetSampleTime(t)?;
            s.SetSampleDuration((pcm.len() / 2) as i64 * 10_000_000 / audio::RATE as i64)?;
            self.mft.ProcessInput(0, &s, 0)?;
            loop {
                let ob = MFCreateMemoryBuffer(self.out_size)?;
                let os = MFCreateSample()?;
                os.AddBuffer(&ob)?;
                let mut db = MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: std::mem::ManuallyDrop::new(Some(os.clone())), ..Default::default() };
                let mut status = 0;
                let r = self.mft.ProcessOutput(0, std::slice::from_mut(&mut db), &mut status);
                std::mem::ManuallyDrop::drop(&mut db.pSample);
                std::mem::ManuallyDrop::drop(&mut db.pEvents);
                match r {
                    Ok(()) => {
                        let ts = os.GetSampleTime().unwrap_or(t);
                        let cb = os.ConvertToContiguousBuffer()?;
                        let mut p = std::ptr::null_mut();
                        let mut n = 0u32;
                        cb.Lock(&mut p, None, Some(&mut n))?;
                        out(ts, std::slice::from_raw_parts(p, n as usize));
                        cb.Unlock()?;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }
}

// ------------------------------------------------------------------------------------------ audio

struct Track {
    q: Arc<Mutex<VecDeque<u8>>>,
    level: Arc<AtomicU32>,
    written: u64,
    last_data: Instant,
    raw: Vec<u8>,
}

impl Track {
    /// What this track adds now, paced against the wall clock exactly like the old ffmpeg feed: all
    /// captured audio (latency capped at 150 ms), silence when the source has nothing.
    fn pull_into(&mut self, target: i64, dst: &mut Vec<f32>) {
        let r = audio::RATE as f64;
        self.raw.clear();
        {
            let mut g = self.q.lock().unwrap();
            let avail = (g.len() / 8) as i64;
            if avail > 0 {
                self.last_data = Instant::now();
                let ahead = self.written as i64 + avail - target;
                let max_ahead = (0.15 * r) as i64;
                if ahead > max_ahead {
                    let n = ((ahead - max_ahead) as usize).min(avail as usize);
                    g.drain(..n * 8);
                }
                let take = (g.len() / 8) * 8;
                self.raw.reserve(take);
                self.raw.extend(g.drain(..take));
            }
        }
        let mut frames = (self.raw.len() / 8) as i64;
        let need = target - self.written as i64 - frames;
        if need > 0 && self.last_data.elapsed() > Duration::from_millis(40) {
            self.raw.resize(self.raw.len() + need as usize * 8, 0);
            frames += need;
        }
        self.written += frames.max(0) as u64;
        dst.clear();
        dst.reserve(self.raw.len() / 4);
        let mut peak = 0f32;
        for c in self.raw.chunks_exact(4) {
            let x = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            let ax = x.abs();
            if ax > peak {
                peak = ax;
            }
            dst.push(x);
        }
        let prev = f32::from_bits(self.level.load(Ordering::Relaxed));
        self.level.store(peak.max(prev * 0.85).to_bits(), Ordering::Relaxed);
    }
}

/// The mic and the game together can go over full volume. Cut off there, it crackles; this bends the
/// loudest part (above about -2.5 dB) smoothly towards full volume and leaves everything else alone.
fn soft_limit(x: f32) -> f32 {
    const K: f32 = 0.75;
    let a = x.abs();
    if a <= K { x } else { (K + (1.0 - K) * ((a - K) / (1.0 - K)).tanh()).copysign(x) }
}

#[allow(clippy::type_complexity)]
fn audio_loop(mut tracks: Vec<Track>, mix: Option<(usize, usize)>, mux: Arc<Mutex<Mux>>, stop: Arc<AtomicBool>, err: Arc<Mutex<Option<String>>>) {
    com_init();
    let n_out = tracks.len() + mix.is_some() as usize;
    let mut encs = Vec::new();
    for _ in 0..n_out {
        match AacEnc::new() {
            Ok(e) => encs.push(e),
            Err(e) => {
                log_line(&format!("AAC encoder: {e}"));
                *err.lock().unwrap() = Some(format!("audio encoder: {e}"));
                stop.store(true, Ordering::SeqCst);
                return;
            }
        }
    }
    let start = now_100ns();
    let t0 = Instant::now();
    for t in &tracks {
        t.q.lock().unwrap().clear();
    }
    // per output track: samples (frames) encoded so far, for its timestamps
    let mut sent = vec![0u64; n_out];
    let mut mixq: (VecDeque<f32>, VecDeque<f32>) = Default::default();
    let mut blocks: Vec<Vec<f32>> = (0..tracks.len()).map(|_| Vec::with_capacity(2048)).collect();
    let mut mix_buf: Vec<f32> = Vec::with_capacity(2048);
    // encoded ADTS frames collected without holding `mux` so AAC encoding never blocks video muxing
    let mut pending: Vec<(usize, i64, Vec<u8>)> = Vec::with_capacity(16);
    let r = audio::RATE as f64;
    while !stop.load(Ordering::Relaxed) {
        // 20 ms matches AAC's 1024-sample frame cadence (21.3 ms at 48 kHz) and halves thread wakeups & COM churn
        std::thread::sleep(Duration::from_millis(20));
        let target = ((t0.elapsed().as_secs_f64() - 0.05).max(0.0) * r) as i64;
        for (t, blk) in tracks.iter_mut().zip(blocks.iter_mut()) {
            t.pull_into(target, blk);
        }
        mix_buf.clear();
        if let Some((a, b)) = mix {
            mixq.0.extend(&blocks[a]);
            mixq.1.extend(&blocks[b]);
            // a source that fell far behind gets silence, so the mix never stalls
            let lim = (0.3 * r) as usize * 2;
            while mixq.0.len() > mixq.1.len() + lim {
                mixq.1.push_back(0.0);
            }
            while mixq.1.len() > mixq.0.len() + lim {
                mixq.0.push_back(0.0);
            }
            let n = mixq.0.len().min(mixq.1.len()) & !1;
            mix_buf.reserve(n);
            for (x, y) in mixq.0.drain(..n).zip(mixq.1.drain(..n)) {
                mix_buf.push(soft_limit(x + y));
            }
        }
        pending.clear();
        let offset = mix.is_some() as usize;
        if mix.is_some() && !mix_buf.is_empty() {
            let t = start + (sent[0] as i64 * 10_000_000 / audio::RATE as i64);
            sent[0] += (mix_buf.len() / 2) as u64;
            if let Err(e) = encs[0].push(&mix_buf, t, &mut |ts, adts| pending.push((0, ts, adts.to_vec()))) {
                log_line(&format!("AAC: {e}"));
            }
        }
        for (idx, pcm) in blocks.iter().enumerate() {
            if pcm.is_empty() {
                continue;
            }
            let i = idx + offset;
            let t = start + (sent[i] as i64 * 10_000_000 / audio::RATE as i64);
            sent[i] += (pcm.len() / 2) as u64;
            if let Err(e) = encs[i].push(pcm, t, &mut |ts, adts| pending.push((i, ts, adts.to_vec()))) {
                log_line(&format!("AAC: {e}"));
            }
        }
        if !pending.is_empty() {
            let mut m = mux.lock().unwrap();
            for (i, ts, adts) in pending.drain(..) {
                m.audio(i, ts, &adts);
            }
        }
    }
}

// ------------------------------------------------------------------------------------------ start

fn capture_item(hwnd: Option<isize>, monitor: (i32, i32, i32, i32)) -> windows::core::Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    unsafe {
        match hwnd {
            Some(h) => interop.CreateForWindow(HWND(h as _)),
            None => {
                let (x, y, w, hh) = monitor;
                let pt = windows::Win32::Foundation::POINT { x: x + w / 2, y: y + hh / 2 };
                let m: HMONITOR = windows::Win32::Graphics::Gdi::MonitorFromPoint(pt, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTOPRIMARY);
                interop.CreateForMonitor(m)
            }
        }
    }
}

/// The shortest time (seconds) between two frames Windows hands over. `Picker` can only choose among those:
/// with every second or third refresh of the screen on offer it often had to wait a whole extra step (a 60
/// fps clip from a 144 Hz screen: one gap in five twice as long, from a 240 Hz one: 12.5 and 25 ms in turn
/// instead of 16.7), which looks like a small stutter. So: every refresh, or every few when the clip's rate
/// fits the screen's exactly and nothing is lost by it.
fn delivery_gap(hz: u32, fps: u32) -> f64 {
    if hz == 0 {
        return 0.5 / fps as f64;
    }
    let r = hz as f64 / fps as f64;
    let n = r.round();
    let step = if n >= 2.0 && (r - n).abs() < 0.02 * n {
        match n as u32 {
            n if n % 2 == 0 => n / 2,
            n if n % 3 == 0 => n / 3,
            _ => 1,
        }
    } else {
        ((r / 4.0) as u32).max(1)
    };
    // (half a refresh early, so one that comes a little early still counts)
    (step as f64 - 0.5) / hz as f64
}

struct Picker {
    fps: u32,
    t0: Option<i64>,
    last: i64,
    taken: u64,
}

impl Picker {
    /// Keep this frame? At most `fps` frames a second, spaced at least 0.55 frame apart; a game drawing
    /// faster than the setting is thinned evenly, a slower one keeps every frame.
    fn take(&mut self, t: i64) -> bool {
        let p = 10_000_000 / self.fps.max(1) as i64;
        let Some(t0) = self.t0 else {
            self.t0 = Some(t);
            self.last = t;
            self.taken = 1;
            return true;
        };
        if t - self.last < p * 55 / 100 {
            return false;
        }
        let allowed = ((t - t0) / p) as u64 + 2;
        if self.taken >= allowed {
            return false;
        }
        // after a pause, don't let a backlog of allowance burst frames out
        if t - self.last > p * 4 {
            self.t0 = Some(t - (self.taken as i64) * p);
        }
        self.last = t;
        self.taken += 1;
        true
    }
}

/// the picture size last measured from a frame, per capture target (hwnd, 0 = screen): Windows' own size
/// for a window can lag behind a game's resolution change
static MEASURED: Mutex<Option<(isize, i32, i32)>> = Mutex::new(None);

/// when the last picture-shape restart happened (seconds of the performance clock)
static RESHAPE_AT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

pub fn start(p: Params) -> Result<Session, String> {
    mf_start();
    com_init();
    let stop = Arc::new(AtomicBool::new(false));
    let err: Arc<Mutex<Option<String>>> = Arc::default();
    let (mut w, mut h, fps) = (p.w.max(2) & !1, p.h.max(2) & !1, p.fps.max(1));
    let item = capture_item(p.hwnd, p.monitor).map_err(|e| format!("capture target: {e}"))?;
    {
        // the clip takes the size of the real picture (a game at 4:3, or one that switched the screen to a
        // 4:3 mode, would otherwise get black bars at the sides)
        let key = p.hwnd.unwrap_or(0);
        if let Some((fw, fh)) = std::env::var("FC_FORCE_OUT").ok().and_then(|v| v.split_once('x').and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)))) {
            w = fw & !1;
            h = fh & !1;
        }
        let measured = MEASURED.lock().unwrap().filter(|m| m.0 == key).map(|m| SizeInt32 { Width: m.1, Height: m.2 });
        if let Some((fw, fh)) = p.fixed {
            w = fw.max(2) & !1;
            h = fh.max(2) & !1;
        } else if let Some(sz) = measured.or_else(|| item.Size().ok()).filter(|_| std::env::var_os("FC_FORCE_OUT").is_none()) {
            if sz.Width >= 320 && sz.Height >= 200 {
                let k = (4096.0 / sz.Width.max(sz.Height) as f64).min(1.0);
                w = (((sz.Width as f64 * k) as u32).max(2)) & !1;
                h = (((sz.Height as f64 * k) as u32).max(2)) & !1;
            }
        }
    }

    // encoder + GPU: the adapter that shows the target first
    let (cx, cy) = match p.hwnd {
        Some(hw) => unsafe {
            let mut r = windows::Win32::Foundation::RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(HWND(hw as _), &mut r);
            ((r.left + r.right) / 2, (r.top + r.bottom) / 2)
        },
        None => (p.monitor.0 + p.monitor.2 / 2, p.monitor.1 + p.monitor.3 / 2),
    };
    let mut chosen = None;
    let mut why = String::from("no hardware video encoder");
    'find: for a in adapters_for_point(cx, cy) {
        let vid = unsafe { a.GetDesc1() }.map(|d| d.VendorId).unwrap_or(0);
        if !vendor_matches_pref(vid, p.encoder_pref) {
            continue;
        }
        let aname = adapter_name(&a);
        let encs = hw_encoders(&a);
        if encs.is_empty() {
            log_line(&format!("adapter '{aname}' (vid {:04x}, luid {:x}): no hardware H.264 MFT found", vid, luid_of(&a)));
            continue;
        }
        let gpu = match make_gpu(&a) {
            Ok(g) => Arc::new(g),
            Err(e) => {
                why = format!("graphics device ({aname}): {e}");
                log_line(&why);
                continue;
            }
        };
        for act in encs {
            let name = activate_name(&act);
            match VideoEnc::new(&act, &gpu, w, h, fps, p.kbps, p.quality, p.custom_bitrate) {
                Ok(e) => {
                    log_line(&format!("encoder: {name} on '{aname}' luid {:x}, {w}x{h} up to {fps} fps, {} kbps", luid_of(&a), p.kbps));
                    chosen = Some((gpu, e, vendor_label(&a)));
                    break 'find;
                }
                Err(e) => {
                    why = format!("encoder start ({name} on {aname}): {e}");
                    log_line(&why);
                }
            }
        }
    }
    let Some((gpu, enc, label)) = chosen else {
        log_line(&why);
        return Err(why);
    };

    let conv = Conv::new(gpu.clone(), w, h, fps).map_err(|e| format!("video convert: {e}"))?;
    let pool = conv.pool.clone();

    // audio tracks: Mix (System + Mic) first when both exist, then each input, like before
    let mut tracks = Vec::new();
    let mut names = Vec::new();
    let mut levels = Vec::new();
    let mut threads = Vec::new();
    for (src, name) in &p.audio {
        let q: Arc<Mutex<VecDeque<u8>>> = Arc::default();
        let live = Arc::new(AtomicBool::new(false));
        let level = Arc::new(AtomicU32::new(0));
        {
            let (q, stop, live, src) = (q.clone(), stop.clone(), live.clone(), src.clone());
            if let Ok(t) = std::thread::Builder::new().name("audio-capture".into()).spawn(move || audio::capture_loop(src, q, stop, live)) {
                threads.push(t);
            }
        }
        levels.push(TrackLevel { name: name.clone(), level: level.clone(), live });
        tracks.push(Track { q, level, written: 0, last_data: Instant::now(), raw: Vec::with_capacity(8192) });
        names.push(name.clone());
    }
    let sys_i = p.audio.iter().position(|a| a.1 == "System");
    let mic_i = p.audio.iter().position(|a| a.1 == "Mic");
    let mix = match (sys_i, mic_i) {
        (Some(a), Some(b)) => Some((a, b)),
        _ => None,
    };
    let mut out_names = Vec::new();
    if mix.is_some() {
        out_names.push("Mix".to_string());
    }
    out_names.extend(names);

    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let epoch = now_100ns();
    let mux = Arc::new(Mutex::new(Mux::new(tx, out_names.len(), epoch)));
    mux.lock().unwrap().tables();
    mux.lock().unwrap().flush();

    // video: capture -> convert -> encoder thread
    let (ftx, frx): (SyncSender<Frame>, Receiver<Frame>) = std::sync::mpsc::sync_channel(POOL);
    let inflight = Arc::new(AtomicU32::new(0));
    let frames = Arc::new(AtomicU64::new(0));
    {
        let (mux, stop, inflight, frames, err) = (mux.clone(), stop.clone(), inflight.clone(), frames.clone(), err.clone());
        threads.push(std::thread::Builder::new().name("video-encode".into()).spawn(move || encode_loop(enc, pool, frx, mux, stop, inflight, fps, frames, err)).map_err(|e| e.to_string())?);
    }
    if !tracks.is_empty() {
        let (mux, stop, err) = (mux.clone(), stop.clone(), err.clone());
        threads.push(std::thread::Builder::new().name("audio-encode".into()).spawn(move || audio_loop(tracks, mix, mux, stop, err)).map_err(|e| e.to_string())?);
    }
    drop(mux);

    let size = item.Size().map_err(|e| e.to_string())?;
    let fpool = Direct3D11CaptureFramePool::CreateFreeThreaded(&gpu.winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, 3, size).map_err(|e| format!("frame pool: {e}"))?;
    let session = fpool.CreateCaptureSession(&item).map_err(|e| format!("capture session: {e}"))?;
    let _ = session.SetIsCursorCaptureEnabled(p.cursor);
    let _ = session.SetIsBorderRequired(false);
    let hz = crate::sys::monitors().iter().find(|m| (m.x, m.y) == (p.monitor.0, p.monitor.1)).map_or(0, |m| m.hz);
    let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: (delivery_gap(hz, fps) * 1e7) as i64 });

    // If the captured window closes or loses its surface during a fullscreen mode switch, stop right away
    // instead of waiting for the 2.6 s watchdog.
    {
        let stop_c = stop.clone();
        let closed = TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            stop_c.store(true, Ordering::SeqCst);
            Ok(())
        });
        let _ = item.Closed(&closed);
    }

    struct Shared {
        conv: Conv,
        size: SizeInt32,
        picker: Picker,
        next: usize,
        last_black_chk: Instant,
        black_streak: u8,
    }
    let shared = Arc::new(Mutex::new(Shared {
        conv,
        size,
        picker: Picker { fps, t0: None, last: 0, taken: 0 },
        next: 0,
        last_black_chk: Instant::now(),
        black_streak: 0,
    }));
    let ftx = Mutex::new(Some(ftx));
    struct SendDev(IDirect3DDevice);
    unsafe impl Send for SendDev {}
    unsafe impl Sync for SendDev {}
    let winrt = SendDev(gpu.winrt.clone());
    let (stop2, err2, inflight2) = (stop.clone(), err.clone(), inflight.clone());
    let target_hwnd = p.hwnd;
    let target_key = p.hwnd.unwrap_or(0);
    let fixed_size = p.fixed.is_some();
    // troubleshooting: FC_FORCE_OUT=WxH keeps a frame size the picture doesn't fill (tests the bars)
    let forced = std::env::var("FC_FORCE_OUT").ok().and_then(|v| v.split_once('x').and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?))));
    let handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
        let winrt = &winrt; // (whole struct: the device inside isn't Send on its own)
        let Some(pool) = pool.as_ref() else { return Ok(()) };
        let frame = match pool.TryGetNextFrame() {
            Ok(f) => f,
            Err(_) => return Ok(()),
        };
        if stop2.load(Ordering::Relaxed) {
            ftx.lock().unwrap().take();
            let _ = frame.Close();
            return Ok(());
        }
        // fast-path drop before locking `shared` when the encoder already has a full queue
        if inflight2.load(Ordering::Relaxed) as usize >= POOL - 1 {
            let _ = frame.Close();
            return Ok(());
        }
        let t = frame.SystemRelativeTime().map(|t| t.Duration).unwrap_or_else(|_| now_100ns());
        let cs = frame.ContentSize().unwrap_or_default();
        let mut sh = shared.lock().unwrap();
        // the game's picture changed shape (resolution change, 4:3 <-> 16:9): start over at the new size,
        // rather than add black bars
        if cs.Width >= 320 && cs.Height >= 200 {
            let a_in = cs.Width as f64 / cs.Height as f64;
            let a_out = w as f64 / h as f64;
            let now_s = now_100ns() / 10_000_000;
            // at most one restart every 3 s (only stamp RESHAPE_AT when we actually restart)
            let prev_s = RESHAPE_AT.load(Ordering::SeqCst);
            if forced.is_none()
                && !fixed_size
                && (a_in / a_out - 1.0).abs() > 0.02
                && now_s - prev_s >= 3
                && RESHAPE_AT.compare_exchange(prev_s, now_s, Ordering::SeqCst, Ordering::SeqCst).is_ok()
            {
                log_line(&format!("picture changed to {}x{}: restarting at that size", cs.Width, cs.Height));
                *MEASURED.lock().unwrap() = Some((target_key, cs.Width, cs.Height));
                *err2.lock().unwrap() = Some("the game's picture changed size".into());
                stop2.store(true, Ordering::SeqCst);
                ftx.lock().unwrap().take();
                let _ = frame.Close();
                return Ok(());
            }
        }
        // the window changed size: the pool must follow (the picture is scaled into the clip's frame)
        if cs.Width > 0 && cs.Height > 0 && (cs.Width != sh.size.Width || cs.Height != sh.size.Height) {
            sh.size = cs;
            let _ = pool.Recreate(&winrt.0, DirectXPixelFormat::B8G8R8A8UIntNormalized, 3, cs);
        }
        if !sh.picker.take(t) {
            let _ = frame.Close();
            return Ok(());
        }
        // the encoder is behind: skip this frame rather than overwrite one it still reads
        if inflight2.load(Ordering::SeqCst) as usize >= POOL - 1 {
            let _ = frame.Close();
            return Ok(());
        }
        let mut trigger_black_fallback = false;
        let r: windows::core::Result<()> = (|| {
            let surf = frame.Surface()?;
            let access: IDirect3DDxgiInterfaceAccess = surf.cast()?;
            let tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
            let (iw, ih) = (cs.Width.max(2) as u32, cs.Height.max(2) as u32);
            let mut d = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut d) };
            let (cw, ch) = (iw.min(d.Width), ih.min(d.Height));
            // Universal black-screen guard for fullscreen window captures (OpenGL / Minecraft / custom launchers):
            // sample 5 tiny 4x4 patches every 750 ms. Three consecutive solid-black checks while fullscreen
            // trigger an automatic switch to monitor capture of that game's display.
            if let Some(hw) = target_hwnd {
                if sh.last_black_chk.elapsed() >= Duration::from_millis(750) {
                    sh.last_black_chk = Instant::now();
                    if crate::sys::win_is_fullscreen(hw as usize) && sh.conv.is_frame_black(&tex, cw, ch) {
                        sh.black_streak = sh.black_streak.saturating_add(1);
                        if sh.black_streak >= 3 {
                            trigger_black_fallback = true;
                        }
                    } else {
                        sh.black_streak = 0;
                    }
                }
            }
            let slot = sh.next;
            sh.conv.convert(&tex, cw, ch, slot)?;
            sh.next = (slot + 1) % POOL;
            Ok(())
        })();
        let _ = frame.Close();
        if trigger_black_fallback {
            log_line("window capture produced solid black frames in fullscreen: switching to monitor capture");
            *err2.lock().unwrap() = Some("black_window_fullscreen".into());
            stop2.store(true, Ordering::SeqCst);
            ftx.lock().unwrap().take();
            return Ok(());
        }
        match r {
            Ok(()) => {
                inflight2.fetch_add(1, Ordering::SeqCst);
                let slot = (sh.next + POOL - 1) % POOL;
                drop(sh);
                if let Some(tx) = ftx.lock().unwrap().as_ref() {
                    if tx.try_send(Frame { slot, t }).is_err() {
                        inflight2.fetch_sub(1, Ordering::SeqCst);
                    }
                }
            }
            Err(e) => {
                log_line(&format!("convert: {e}"));
                *err2.lock().unwrap() = Some(format!("video convert: {e}"));
                stop2.store(true, Ordering::SeqCst);
            }
        }
        Ok(())
    });
    fpool.FrameArrived(&handler).map_err(|e| e.to_string())?;
    session.StartCapture().map_err(|e| format!("start capture: {e}"))?;
    log_line(&format!("capture started ({})", if p.hwnd.is_some() { "window" } else { "screen" }));

    Ok(Session {
        reader: Some(TsReader { rx, cur: Vec::new(), pos: 0 }),
        err,
        stop: stop.clone(),
        encoder: label,
        tracks: out_names,
        levels,
        frames,
        w,
        h,
        _keep: Keep { session: Some(session), pool: Some(fpool), threads, stop },
    })
}

/// Troubleshooting: `--native-test=SECS,OUT.ts[,HWND]` captures the screen (or a window) for SECS seconds
/// into OUT.ts with the System audio track, and writes a summary to OUT.ts.txt. Shows nothing on screen.
pub fn self_test(spec: &str) {
    let parts: Vec<&str> = spec.split(',').collect();
    let secs: u64 = parts.first().and_then(|v| v.parse().ok()).unwrap_or(5);
    let out = parts.get(1).map(|s| s.to_string()).unwrap_or_else(|| "native-test.ts".into());
    let hwnd: Option<isize> = parts.get(2).and_then(|v| v.parse().ok());
    let fps: u32 = parts.get(3).and_then(|v| v.parse().ok()).unwrap_or(240);
    let mons = crate::sys::monitors();
    let m = mons[0];
    let (w, h) = match hwnd {
        Some(hw) => unsafe {
            let mut r = windows::Win32::Foundation::RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(HWND(hw as _), &mut r);
            ((r.right - r.left) as u32, (r.bottom - r.top) as u32)
        },
        None => (m.w as u32, m.h as u32),
    };
    let p = Params {
        hwnd,
        monitor: (m.x, m.y, m.w, m.h),
        w,
        h,
        fps,
        kbps: 40_000,
        quality: crate::settings::Quality::High,
        custom_bitrate: false,
        encoder_pref: crate::settings::EncoderPref::Auto,
        cursor: true,
        fixed: None,
        audio: (0..std::env::var("FC_TEST_TRACKS").ok().and_then(|v| v.parse().ok()).unwrap_or(1usize)).map(|i| (audio::Source::System, if i == 0 { "System".to_string() } else { format!("T{i}") })).collect(),
    };
    let t0 = Instant::now();
    let mut report = String::new();
    match start(p) {
        Ok(mut s) => {
            report += &format!("encoder {} tracks {:?} started in {:?}
", s.encoder, s.tracks, t0.elapsed());
            let stop = s.stop.clone();
            let snap: Arc<Mutex<Vec<(String, u64)>>> = Arc::default();
            let snap2 = snap.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(secs));
                *snap2.lock().unwrap() = thread_cpu();
                stop.store(true, Ordering::SeqCst);
            });
            let mut data = Vec::new();
            let c0 = crate::sys::process_cpu_time(None).unwrap_or(0);
            let t1 = Instant::now();
            let _ = s.reader.take().unwrap().read_to_end(&mut data);
            let cpu = (crate::sys::process_cpu_time(None).unwrap_or(0) - c0) as f64 / (t1.elapsed().as_secs_f64() * 1e7) * 100.0;
            report += &format!("{} bytes, {} video frames in {:?}, cpu {cpu:.1}% of one core
", data.len(), s.frames.load(Ordering::Relaxed), t0.elapsed());
            for (n, ms) in snap.lock().unwrap().clone().into_iter().take(12) {
                report += &format!("  {n}: {ms} ms
");
            }
            let _ = std::fs::write(&out, &data);
        }
        Err(e) => report += &format!("start failed: {e}
"),
    }
    let _ = std::fs::write(format!("{out}.txt"), report);
}

/// Troubleshooting: CPU time per thread of this process (name or id: ms), busiest first.
pub fn thread_cpu() -> Vec<(String, u64)> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    use windows_sys::Win32::System::Threading::*;
    let mut v = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        let mut te: THREADENTRY32 = std::mem::zeroed();
        te.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let pid = std::process::id();
        let mut ok = Thread32First(snap, &mut te) != 0;
        while ok {
            if te.th32OwnerProcessID == pid {
                let h = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, te.th32ThreadID);
                if !h.is_null() {
                    let (mut a, mut b, mut k, mut u): (FILETIME, FILETIME, FILETIME, FILETIME) = std::mem::zeroed();
                    GetThreadTimes(h, &mut a, &mut b, &mut k, &mut u);
                    let f = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
                    let mut name = format!("tid{}", te.th32ThreadID);
                    let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
                    if GetThreadDescription(h, &mut p) >= 0 && !p.is_null() {
                        let mut n = 0;
                        while *p.add(n) != 0 {
                            n += 1;
                        }
                        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
                        if !s.is_empty() {
                            name = s;
                        }
                        windows_sys::Win32::Foundation::LocalFree(p as _);
                    }
                    v.push((name, (f(k) + f(u)) / 10_000));
                    CloseHandle(h);
                }
            }
            ok = Thread32Next(snap, &mut te) != 0;
        }
        CloseHandle(snap);
    }
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v
}

/// Troubleshooting: `--encode-test=IN.nv12,W,H,FPS,KBPS,OUT.h264` runs raw frames through the very encoder
/// setup the capture uses, as fast as it goes, so quality can be compared with the source (PSNR / VMAF).
pub fn encode_test(spec: &str) -> std::result::Result<String, String> {
    use std::io::Read;
    let v: Vec<&str> = spec.split(',').collect();
    if v.len() < 6 {
        return Err("needs IN,W,H,FPS,KBPS,OUT".into());
    }
    let n = |i: usize| v[i].parse::<u32>().map_err(|e| e.to_string());
    let (w, h, fps, kbps) = (n(1)?, n(2)?, n(3)?, n(4)?);
    com_init();
    mf_start();
    let mut inp = std::io::BufReader::new(std::fs::File::open(v[0]).map_err(|e| e.to_string())?);
    let a = adapters().into_iter().find(|a| !hw_encoders(a).is_empty()).ok_or("no encoder")?;
    let gpu = make_gpu(&a).map_err(|e| e.to_string())?;
    let act = hw_encoders(&a).into_iter().next().ok_or("no encoder")?;
    let enc = VideoEnc::new(&act, &gpu, w, h, fps, kbps, crate::settings::Quality::Ultra, true).map_err(|e| e.to_string())?;
    let mut run = || -> windows::core::Result<(u32, f64, Vec<u8>)> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
                ..Default::default()
            };
            let mut ring = Vec::new();
            for _ in 0..40 {
                let mut t = None;
                gpu.device.CreateTexture2D(&desc, None, Some(&mut t))?;
                ring.push(t.unwrap());
            }
            let mut raw = vec![0u8; (w * h * 3 / 2) as usize];
            let (mut fed, mut got, mut bytes) = (0i64, 0u32, Vec::new());
            let dur = 10_000_000 / fps as i64;
            let t0 = Instant::now();
            let mut busy = 0.0;
            loop {
                let ev = enc.events.GetEvent(MF_EVENT_FLAG_NONE)?;
                let ty = ev.GetType()? as i32;
                if ty == METransformNeedInput.0 {
                    let r0 = Instant::now();
                    let more = inp.read_exact(&mut raw).is_ok();
                    busy += r0.elapsed().as_secs_f64();
                    if !more {
                        enc.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
                        enc.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
                        continue;
                    }
                    let tex = &ring[fed as usize % ring.len()];
                    gpu.ctx.UpdateSubresource(tex, 0, None, raw.as_ptr() as _, w, 0);
                    let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)?;
                    if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                        let _ = buf.SetCurrentLength(b2.GetContiguousLength()?);
                    }
                    let s = MFCreateSample()?;
                    s.AddBuffer(&buf)?;
                    s.SetSampleTime(fed * dur)?;
                    s.SetSampleDuration(dur)?;
                    enc.mft.ProcessInput(0, &s, 0)?;
                    fed += 1;
                } else if ty == METransformHaveOutput.0 {
                    let mut out = MFT_OUTPUT_DATA_BUFFER::default();
                    let mut st = 0;
                    let r = enc.mft.ProcessOutput(0, std::slice::from_mut(&mut out), &mut st);
                    let sample = std::mem::ManuallyDrop::take(&mut out.pSample);
                    if let (Ok(()), Some(s)) = (r, sample) {
                        let b = s.ConvertToContiguousBuffer()?;
                        let (mut p, mut l) = (std::ptr::null_mut(), 0u32);
                        b.Lock(&mut p, None, Some(&mut l))?;
                        let d = std::slice::from_raw_parts(p, l as usize);
                        if got == 0 && !has_sps(d) {
                            bytes.extend_from_slice(&enc.seq_header);
                        }
                        bytes.extend_from_slice(d);
                        let _ = b.Unlock();
                        got += 1;
                    }
                } else if ty == METransformDrainComplete.0 {
                    break;
                } else if ty == MEError.0 {
                    ev.GetStatus()?.ok()?;
                }
            }
            Ok((got, t0.elapsed().as_secs_f64() - busy, bytes))
        }
    };
    let (got, secs, bytes) = run().map_err(|e| e.to_string())?;
    std::fs::write(v[5], &bytes).map_err(|e| e.to_string())?;
    Ok(format!("{got} frames, {:.0} fps, {:.1} Mb/s", got as f64 / secs, bytes.len() as f64 * 8.0 / 1e6 / (got.max(1) as f64 / fps as f64)))
}
