//! Preview pictures decoded on the graphics card and kept open while a clip is being looked at.
//!
//! The editor used to start ffmpeg.exe for every step while dragging through a clip (about 0.2 s each, so
//! five pictures a second) and again on every play. This uses the video decoder every Windows media
//! player uses (Media Foundation, on the GPU) and stays open, so the next picture is a few milliseconds
//! away. Whenever it can't be used, callers fall back to ffmpeg.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::Interface;

use crate::native::{Gpu, adapters_for_point, com_init, make_gpu, mf, mf_start};

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const SECOND: f64 = 10_000_000.0;
/// pictures kept ready while playing
pub const QUEUE: usize = 6;
/// pictures on their way back from the graphics card at once. Waiting for each one before asking for the
/// next took 15-40 ms a picture with a game running; with a few under way the wait disappears
const DEPTH: usize = 4;

/// (time in seconds, RGBA)
pub type Frame = (f64, Vec<u8>);

pub struct Reader {
    rd: IMFSourceReader,
    w: u32,
    h: u32,
    /// the clip's own size, and the shape of its pixels
    size: (u32, u32),
    pixel: (u32, u32),
    pixel_known: bool,
    /// the picture on show, and the one after it (already decoded)
    cur: Option<(i64, IMFSample)>,
    ahead: Option<(i64, IMFSample)>,
    end: bool,
    gpu: Arc<Gpu>,
    /// where pictures land on the processor's side
    landing: Vec<ID3D11Texture2D>,
    next_slot: usize,
}

/// The graphics device pictures are decoded on.
pub struct Dev {
    mgr: IMFDXGIDeviceManager,
    gpu: Arc<Gpu>,
}

// A driver that crashes in here would close Ferrocap: a marker is left while the first picture is being
// decoded, and if that never finished twice in a row, this graphics driver gets the ffmpeg preview.
const PENDING: &str = "viddec.pending";
const OFF: &str = "viddec-off.txt";
static PROVEN: AtomicBool = AtomicBool::new(false);

fn allowed() -> bool {
    static R: OnceLock<bool> = OnceLock::new();
    *R.get_or_init(|| {
        if std::env::var_os("FC_NO_VIDDEC").is_some() {
            return false;
        }
        let dir = crate::settings::cache_dir();
        let key = crate::native::probe_key();
        if std::fs::read_to_string(dir.join(PENDING)).is_ok_and(|s| s.len() >= 2) {
            let _ = std::fs::remove_file(dir.join(PENDING));
            let _ = std::fs::write(dir.join(OFF), &key);
            log::warn!("Ferrocap closed while decoding a preview, twice: using ffmpeg for previews");
            return false;
        }
        std::fs::read_to_string(dir.join(OFF)).map_or(true, |k| k != key)
    })
}

fn ratio(v: u64) -> (u32, u32) {
    (((v >> 32) as u32).max(1), (v as u32).max(1))
}

/// One mark per run of Ferrocap in which no picture has come out yet.
fn mark(start: bool) {
    use std::io::Write;
    static MARKED: AtomicBool = AtomicBool::new(false);
    let f = crate::settings::cache_dir().join(PENDING);
    if start {
        // (the editor opens the preview and the timeline's pictures at the same time)
        if MARKED.swap(true, Ordering::Relaxed) {
            return;
        }
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(f).and_then(|mut f| f.write_all(b"x"));
    } else {
        MARKED.store(false, Ordering::Relaxed);
        let _ = std::fs::remove_file(f);
    }
}

impl Dev {
    pub fn new() -> Result<Self, String> {
        if !allowed() {
            return Err("turned off".into());
        }
        (|| {
            com_init();
            mf_start();
            let a = adapters_for_point(0, 0).into_iter().next().ok_or_else(windows::core::Error::empty)?;
            let gpu = make_gpu(&a)?;
            unsafe {
                // (recording runs behind the game; this is what the user is looking at)
                let _ = gpu.device.cast::<IDXGIDevice>()?.SetGPUThreadPriority(0);
                let (mut token, mut mgr) = (0u32, None);
                mf::MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
                let mgr: IMFDXGIDeviceManager = mgr.unwrap();
                mgr.ResetDevice(&gpu.device, token)?;
                Ok(Self { mgr, gpu: Arc::new(gpu) })
            }
        })()
        .map_err(|e: windows::core::Error| e.to_string())
    }
}

impl Reader {
    /// Open `path`, with pictures scaled to `w` x `h`.
    pub fn open(dev: &Dev, path: &Path, w: u32, h: u32) -> Result<Self, String> {
        let first = !PROVEN.load(Ordering::SeqCst);
        if first {
            mark(true);
        }
        let r = Self::open_inner(dev, path, w, h).map_err(|e| e.to_string());
        if first && r.is_err() {
            mark(false);
        }
        r
    }

    fn open_inner(dev: &Dev, path: &Path, w: u32, h: u32) -> windows::core::Result<Self> {
        unsafe {
            let mut attrs = None;
            mf::MFCreateAttributes(&mut attrs, 4)?;
            let attrs: IMFAttributes = attrs.unwrap();
            attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &dev.mgr)?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            // scaling and colour conversion on the GPU too
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            // hand each picture over as soon as it's decoded (clips with reordered frames still come in order)
            attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
            let rd = mf::MFCreateSourceReaderFromURL(path, &attrs)?;
            rd.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            rd.SetStreamSelection(STREAM, true)?;
            let file = rd.GetNativeMediaType(STREAM, 0)?;
            let size = file.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let pixel = file.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO).map_or((1, 1), ratio);
            let me = Self {
                rd,
                w,
                h,
                size: ((size >> 32) as u32, size as u32),
                pixel,
                pixel_known: false,
                cur: None,
                ahead: None,
                end: false,
                gpu: dev.gpu.clone(),
                landing: Vec::new(),
                next_slot: 0,
            };
            me.set_output()?;
            Ok(me)
        }
    }

    /// Ask for RGB pictures of `w` x `h` that are filled edge to edge. Windows keeps the clip's shape and adds
    /// black bars otherwise (hairlines, when a size only rounds a pixel off), so the output gets pixels of
    /// just the shape that makes the two match.
    fn set_output(&self) -> windows::core::Result<()> {
        let (mut a, mut b) = (self.size.0 as u64 * self.pixel.0 as u64 * self.h as u64, self.size.1 as u64 * self.pixel.1 as u64 * self.w as u64);
        while a.max(b) > u32::MAX as u64 {
            (a, b) = (a / 2, b / 2);
        }
        unsafe {
            let t = mf::MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, ((self.w as u64) << 32) | self.h as u64)?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (a.max(1) << 32) | b.max(1))?;
            self.rd.SetCurrentMediaType(STREAM, None, &t)
        }
    }

    /// The pixel shape noted inside the video itself. It can differ from what the file says, and it's the one
    /// Windows goes by; known once a picture has been decoded.
    fn decoded_pixel(&self) -> windows::core::Result<(u32, u32)> {
        unsafe {
            let mut m = None;
            self.rd.cast::<IMFSourceReaderEx>()?.GetTransformForStream(STREAM, 0, None, &mut m)?;
            let t = m.ok_or_else(windows::core::Error::empty)?.GetOutputCurrentType(0)?;
            Ok(ratio(t.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO)?))
        }
    }

    fn next(&mut self) -> windows::core::Result<Option<(i64, IMFSample)>> {
        if let Some(a) = self.ahead.take() {
            return Ok(Some(a));
        }
        let mut empty = 0;
        while !self.end {
            empty += 1;
            if empty > 2_000 {
                return Err(windows::core::Error::from_hresult(MF_E_INVALIDREQUEST));
            }
            let (mut flags, mut ts, mut s) = (0u32, 0i64, None);
            unsafe { self.rd.ReadSample(STREAM, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut s))? };
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                self.end = true;
            }
            if let Some(s) = s {
                if !std::mem::replace(&mut self.pixel_known, true) {
                    let (was, is) = (self.pixel, self.decoded_pixel().unwrap_or(self.pixel));
                    if was.0 as u64 * is.1 as u64 != is.0 as u64 * was.1 as u64 {
                        self.pixel = is;
                        drop(s);
                        self.set_output()?;
                        self.seek(ts)?;
                        continue;
                    }
                }
                return Ok(Some((ts, s)));
            }
        }
        Ok(None)
    }

    fn seek(&mut self, t: i64) -> windows::core::Result<()> {
        self.cur = None;
        self.ahead = None;
        self.end = false;
        unsafe { self.rd.SetCurrentPosition(&windows::core::GUID::zeroed(), &PROPVARIANT::from(t.max(0))) }
    }

    /// Start copying a picture out of the graphics card; `collect` picks it up.
    fn send_for(&mut self, s: &IMFSample) -> windows::core::Result<usize> {
        unsafe {
            let b: IMFDXGIBuffer = s.GetBufferByIndex(0)?.cast()?;
            let mut p = std::ptr::null_mut();
            b.GetResource(&ID3D11Texture2D::IID, &mut p)?;
            let tex = ID3D11Texture2D::from_raw(p);
            if self.landing.is_empty() {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut d);
                d.Width = self.w;
                d.Height = self.h;
                d.MipLevels = 1;
                d.ArraySize = 1;
                d.Usage = D3D11_USAGE_STAGING;
                d.BindFlags = 0;
                d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                d.MiscFlags = 0;
                for _ in 0..DEPTH {
                    let mut l = None;
                    self.gpu.device.CreateTexture2D(&d, None, Some(&mut l))?;
                    self.landing.push(l.unwrap());
                }
            }
            let slot = self.next_slot;
            self.next_slot = (slot + 1) % DEPTH;
            let area = D3D11_BOX { left: 0, top: 0, front: 0, right: self.w, bottom: self.h, back: 1 };
            self.gpu.ctx.CopySubresourceRegion(&self.landing[slot], 0, 0, 0, 0, &tex, b.GetSubresourceIndex()?, Some(&area));
            self.gpu.ctx.Flush();
            Ok(slot)
        }
    }

    fn collect(&self, slot: usize) -> windows::core::Result<Vec<u8>> {
        let (w, h) = (self.w as usize, self.h as usize);
        let mut out = vec![0u8; w * h * 4];
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.gpu.ctx.Map(&self.landing[slot], 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            for (y, row) in out.chunks_exact_mut(w * 4).enumerate() {
                let src = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), w * 4);
                for (d, s) in row.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                    let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                    let v = 0xFF00_0000 | (v & 0xFF00) | ((v & 0xFF) << 16) | ((v >> 16) & 0xFF);
                    d.copy_from_slice(&v.to_le_bytes());
                }
            }
            self.gpu.ctx.Unmap(&self.landing[slot], 0);
        }
        if !PROVEN.swap(true, Ordering::SeqCst) {
            mark(false);
        }
        Ok(out)
    }

    fn pixels(&mut self, s: &IMFSample) -> windows::core::Result<Vec<u8>> {
        let slot = self.send_for(s)?;
        self.collect(slot)
    }

    /// The picture on screen at `t` seconds.
    pub fn frame_at(&mut self, t: f64) -> Result<Frame, String> {
        (|| {
            let want = (t * SECOND) as i64 + 5_000;
            // a small step forward just decodes on; anything else starts from the keyframe before it
            if !self.cur.as_ref().is_some_and(|c| want >= c.0 && want - c.0 < 4_000_000) {
                self.seek(want)?;
            }
            while let Some(n) = self.next()? {
                if n.0 <= want || self.cur.is_none() {
                    self.cur = Some(n);
                } else {
                    self.ahead = Some(n);
                    break;
                }
            }
            let c = self.cur.clone().ok_or_else(windows::core::Error::empty)?;
            Ok((c.0 as f64 / SECOND, self.pixels(&c.1)?))
        })()
        .map_err(|e: windows::core::Error| e.to_string())
    }

    /// The keyframe at or before `t` seconds (the quickest picture to get).
    pub fn key_at(&mut self, t: f64) -> Result<Frame, String> {
        (|| {
            self.seek((t * SECOND) as i64)?;
            let n = self.next()?.ok_or_else(windows::core::Error::empty)?;
            let px = self.pixels(&n.1)?;
            Ok((n.0 as f64 / SECOND, px))
        })()
        .map_err(|e: windows::core::Error| e.to_string())
    }

    /// Playing: ask for the next picture at or after `due` seconds, None at the end.
    fn play_next(&mut self, due: f64) -> windows::core::Result<Option<(f64, usize)>> {
        self.cur = None;
        while let Some(n) = self.next()? {
            let t = n.0 as f64 / SECOND;
            if t + 0.001 >= due {
                return Ok(Some((t, self.send_for(&n.1)?)));
            }
        }
        Ok(None)
    }
}

/// Plays a clip: pictures at an even rhythm, a few of them on their way at once.
struct Film {
    due: f64,
    step: f64,
    coming: std::collections::VecDeque<(f64, usize)>,
    start: bool,
    end: bool,
}

impl Film {
    fn new(from: f64, step: f64) -> Self {
        Self { due: from, step, coming: Default::default(), start: true, end: false }
    }

    /// The next picture to show (None: the clip is over). `now` is where the player is: pictures whose
    /// moment has passed are skipped, so a busy PC shows fewer instead of falling behind the sound.
    fn next(&mut self, r: &mut Reader, now: f64) -> Result<Option<Frame>, String> {
        if now > self.due + 1.0 {
            // hopelessly late (this PC can't decode it in real time): jump to where the sound is
            self.due = now + 0.25;
            self.start = true;
        }
        if std::mem::take(&mut self.start) {
            self.coming.clear();
            let f = r.frame_at(self.due)?;
            self.due += self.step;
            return Ok(Some(f));
        }
        (|| {
            while !self.end && self.coming.len() < DEPTH - 1 {
                self.due = self.due.max(now);
                match r.play_next(self.due)? {
                    Some(c) => {
                        // an even rhythm, without catching up after a gap
                        self.due = if c.0 > self.due + self.step { c.0 } else { self.due } + self.step;
                        self.coming.push_back(c);
                    }
                    None => self.end = true,
                }
            }
            match self.coming.pop_front() {
                Some((t, slot)) => Ok(Some((t, r.collect(slot)?))),
                None => Ok(None),
            }
        })()
        .map_err(|e: windows::core::Error| e.to_string())
    }
}

enum Cmd {
    Still(f64),
    Play(f64, SyncSender<Frame>, Arc<AtomicU64>),
    Size(u32, u32),
}

/// A decoder thread for one clip. Asking for a new picture replaces the one still being waited for, so
/// dragging always shows the newest position instead of working through every step.
pub struct Preview {
    tx: Sender<Cmd>,
    ok: Arc<AtomicBool>,
}

impl Preview {
    /// `step`: seconds between pictures when playing, 0 for every one the clip has. Stills land in `slot`; `wake` is called
    /// after each, and when the decoder turns out not to work here.
    pub fn new(path: &Path, w: u32, h: u32, step: f64, slot: Arc<Mutex<Option<Frame>>>, wake: impl Fn() + Send + 'static) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let ok = Arc::new(AtomicBool::new(true));
        let (ok2, path) = (ok.clone(), path.to_path_buf());
        let r = std::thread::Builder::new().name("preview".into()).spawn(move || {
            if let Err(e) = run(&path, w, h, step, &rx, &slot, &wake) {
                if e != "turned off" {
                    log::warn!("preview on the graphics card: {e}; using ffmpeg");
                }
                ok2.store(false, Ordering::SeqCst);
                wake();
            }
        });
        if r.is_err() {
            ok.store(false, Ordering::SeqCst);
        }
        Self { tx, ok }
    }

    pub fn ok(&self) -> bool {
        self.ok.load(Ordering::SeqCst)
    }

    pub fn still(&self, t: f64) {
        let _ = self.tx.send(Cmd::Still(t));
    }

    /// Play from `t`. `clock` holds where the player is (seconds, as f64 bits): pictures whose moment has
    /// passed are skipped, so a busy PC shows fewer of them instead of falling behind the sound.
    pub fn play(&self, t: f64, to: SyncSender<Frame>, clock: Arc<AtomicU64>) {
        let _ = self.tx.send(Cmd::Play(t, to, clock));
    }

    pub fn size(&self, w: u32, h: u32) {
        let _ = self.tx.send(Cmd::Size(w, h));
    }
}

struct Playing {
    film: Film,
    to: SyncSender<Frame>,
    clock: Arc<AtomicU64>,
}

fn run(path: &PathBuf, mut w: u32, mut h: u32, step: f64, rx: &Receiver<Cmd>, slot: &Mutex<Option<Frame>>, wake: &dyn Fn()) -> Result<(), String> {
    let dev = Dev::new()?;
    let mut rd: Option<Reader> = None;
    let mut still: Option<f64> = None;
    let mut play: Option<Playing> = None;
    loop {
        let cmd = if still.is_none() && play.is_none() {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => return Ok(()),
            }
        } else {
            match rx.try_recv() {
                Ok(c) => Some(c),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        };
        match cmd {
            Some(Cmd::Still(t)) => {
                still = Some(t);
                play = None;
                continue;
            }
            Some(Cmd::Play(due, to, clock)) => {
                play = Some(Playing { film: Film::new(due, step), to, clock });
                still = None;
                continue;
            }
            Some(Cmd::Size(a, b)) => {
                if (a, b) != (w, h) {
                    (w, h) = (a, b);
                    rd = None;
                }
                continue;
            }
            None => {}
        }
        let r = match &mut rd {
            Some(r) => r,
            None => rd.insert(Reader::open(&dev, path, w, h)?),
        };
        if let Some(t) = still.take() {
            let f = r.frame_at(t)?;
            *slot.lock().unwrap() = Some(f);
            wake();
        } else if let Some(p) = play.as_mut() {
            let now = f64::from_bits(p.clock.load(Ordering::Relaxed));
            let gone = match p.film.next(r, now)? {
                Some(f) => p.to.send(f).is_err(),
                None => true,
            };
            if gone {
                play = None;
            }
        }
    }
}

/// `n` small pictures spread over the clip, side by side in one RGBA image (width, height, pixels).
pub fn strip(path: &Path, dur: f64, n: usize, w: u32, h: u32) -> Result<(usize, usize, Vec<u8>), String> {
    let mut r = Reader::open(&Dev::new()?, path, w, h)?;
    let (w, h) = (w as usize, h as usize);
    let mut out = vec![0u8; w * n * h * 4];
    for i in 0..n {
        let (_, px) = r.key_at((i as f64 + 0.5) * dur / n as f64)?;
        for y in 0..h {
            let at = (y * w * n + i * w) * 4;
            out[at..at + w * 4].copy_from_slice(&px[y * w * 4..(y + 1) * w * 4]);
        }
    }
    Ok((w * n, h, out))
}

/// Troubleshooting: `--viddec-test=CLIP|W|H|OUTDIR`: time random stills, a drag and playing, and save a
/// few pictures (t.png) to compare with ffmpeg's.
pub fn test(spec: &str) -> String {
    use std::time::Instant;
    let v: Vec<&str> = spec.split('|').collect();
    let (Some(p), Some(w), Some(h), Some(dir)) = (v.first(), v.get(1).and_then(|x| x.parse().ok()), v.get(2).and_then(|x| x.parse().ok()), v.get(3)) else {
        return "needs CLIP|W|H|OUTDIR".into();
    };
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
    // (kept up to date as it goes, so a hang shows where)
    let note = |s: &str| {
        let _ = std::fs::write(Path::new(dir).join("progress.txt"), s);
    };
    let t0 = Instant::now();
    let dev = match Dev::new() {
        Ok(d) => d,
        Err(e) => return format!("device: {e}"),
    };
    let mut rep = format!("device {:.0} ms\n", ms(t0));
    let t0 = Instant::now();
    let mut r = match Reader::open(&dev, Path::new(p), w, h) {
        Ok(r) => r,
        Err(e) => return rep + &format!("open: {e}"),
    };
    rep += &format!("open {:.0} ms\n", ms(t0));
    let t0 = Instant::now();
    let _ = r.frame_at(0.0);
    rep += &format!("first picture {:.0} ms\n", ms(t0));
    let mut one = |r: &mut Reader, t: f64| {
        let t1 = Instant::now();
        let f = r.frame_at(t);
        (ms(t1), f)
    };
    let quick = std::env::var_os("FC_QUICK").is_some();
    let mut l = Vec::new();
    for t in [3.17, 21.4, 8.82, 27.03, 12.5, 1.02, 18.66, 25.9, 6.31, 15.77, 29.2, 10.08] {
        match one(&mut r, t) {
            (d, Ok(f)) => {
                l.push(d);
                if l.len() <= 4 {
                    let _ = image::RgbaImage::from_raw(w, h, f.1).map(|i| i.save(Path::new(dir).join(format!("{t}.png"))));
                    rep += &format!("asked {t} got {:.5}\n", f.0);
                }
            }
            (_, Err(e)) => return rep + &format!("still at {t}: {e}\n"),
        }
    }
    l.sort_by(f64::total_cmp);
    rep += &format!("random still: median {:.0} ms, slowest {:.0} ms\n", l[l.len() / 2], l[l.len() - 1]);
    // dragging: 60 steps, 1/15 s apart, forward then backward
    for (name, dir) in [("forward", 1.0), ("backward", -1.0)] {
        if quick {
            continue;
        }
        let mut l: Vec<f64> = (0..60)
            .map(|i| {
                note(&format!("drag {name} {i}"));
                one(&mut r, 14.0 + dir * i as f64 / 15.0).0
            })
            .collect();
        l.sort_by(f64::total_cmp);
        rep += &format!("drag {name}: median {:.0} ms, slowest {:.0} ms\n", l[30], l[59]);
    }
    for (fps, step) in [("60", 1.0 / 60.0), ("all", 0.0)] {
        let t1 = Instant::now();
        let (mut n, mut last, mut back, mut film) = (0, 0.0, 0, Film::new(5.0, step));
        let mut l = Vec::new();
        loop {
            let t2 = Instant::now();
            let Ok(Some(f)) = film.next(&mut r, 0.0) else { break };
            l.push(ms(t2));
            n += 1;
            back += (f.0 <= last) as u32;
            note(&format!("play {fps} at {:.3}", f.0));
            last = f.0;
            if f.0 > 10.0 {
                break;
            }
        }
        l.sort_by(f64::total_cmp);
        rep += &format!("play {fps} fps: 5 s of clip in {:.0} ms ({n} pictures, {back} out of order; a picture: median {:.1}, slowest {:.1} ms)\n", ms(t1), l[l.len() / 2], l[l.len() - 1]);
    }
    note("strip");
    let t1 = Instant::now();
    let s = strip(Path::new(p), 30.0, 16, 160, 90);
    rep += &format!("strip: {:.0} ms, {}\n", ms(t1), s.is_ok());
    rep
}
