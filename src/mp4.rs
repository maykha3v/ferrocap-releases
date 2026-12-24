//! Saves a clip without ffmpeg: the replay buffer's stream (MPEG-TS, H.264 + AAC) goes straight into an
//! .mp4 with its index at the front.
//!
//! F8 used to start ffmpeg.exe (228 MB) in the middle of the game to do this, and `+faststart` made it
//! write the clip twice. Here it's one pass over memory and one pass to disk, on a low-priority thread.
//! Nothing is re-encoded. Anything this doesn't recognise returns an error and the caller falls back to
//! ffmpeg, so an odd stream still gets saved.

use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

const TS: usize = 188;
const HZ: i64 = 90_000;
const WRAP: i64 = 1 << 33;
/// one AAC frame (1024 samples at 48 kHz) in 90 kHz ticks
const AAC_TICKS: i64 = 1920;

pub struct Source<'a> {
    pub pmt: &'a [u8],
    /// whole 188-byte packets, starting on a video keyframe
    pub chunks: Vec<&'a [u8]>,
    pub w: u32,
    pub h: u32,
    /// names of the audio tracks, in stream order
    pub names: &'a [String],
    pub title: &'a str,
}

#[derive(Default)]
struct Track {
    pid: u16,
    video: bool,
    /// payload of the packet group (PES) being collected
    buf: Vec<u8>,
    open: bool,
    pes_pts: i64,
    /// announced payload length, 0 = open-ended (video)
    pes_len: usize,
    sizes: Vec<u32>,
    /// 90 kHz ticks from the first video frame
    pts: Vec<i64>,
    /// 1-based keyframe numbers
    keys: Vec<u32>,
    /// (file offset, samples in a row)
    runs: Vec<(u64, u32)>,
    bytes: u64,
    sps: Vec<u8>,
    pps: Vec<u8>,
    asc: [u8; 2],
    rate: u32,
    channels: u16,
}

fn read_pts(b: &[u8]) -> i64 {
    (((b[0] >> 1) & 7) as i64) << 30 | (b[1] as i64) << 22 | ((b[2] >> 1) as i64) << 15 | (b[3] as i64) << 7 | (b[4] >> 1) as i64
}

/// `a - b` on the 33-bit clock that wraps every 26 hours.
fn ts_diff(a: i64, b: i64) -> i64 {
    let d = (a - b).rem_euclid(WRAP);
    if d > WRAP / 2 { d - WRAP } else { d }
}

fn streams(pmt: &[u8]) -> Option<Vec<(u16, bool)>> {
    if pmt.len() < TS || pmt[0] != 0x47 {
        return None;
    }
    let off = if pmt[3] & 0x20 != 0 { 5 + pmt[4] as usize } else { 4 };
    let s = off + 1 + *pmt.get(off)? as usize;
    let len = ((*pmt.get(s + 1)? as usize & 0x0F) << 8) | *pmt.get(s + 2)? as usize;
    let info = ((*pmt.get(s + 10)? as usize & 0x0F) << 8) | *pmt.get(s + 11)? as usize;
    let end = (s + 3 + len).checked_sub(4)?.min(TS);
    let mut i = s + 12 + info;
    let mut v = Vec::new();
    while i + 5 <= end {
        let pid = ((pmt[i + 1] as u16 & 0x1F) << 8) | pmt[i + 2] as u16;
        match pmt[i] {
            0x1B => v.push((pid, true)),
            0x0F => v.push((pid, false)),
            _ => return None, // not something this knows how to store
        }
        i += 5 + (((pmt[i + 3] as usize & 0x0F) << 8) | pmt[i + 4] as usize);
    }
    (v.iter().filter(|x| x.1).count() == 1).then_some(v)
}

/// The NAL units of an Annex B frame, without their start codes.
fn nals(d: &[u8], mut f: impl FnMut(&[u8])) {
    let find = memchr::memmem::Finder::new(&[0u8, 0, 1]);
    let Some(p) = find.find(d) else { return };
    let mut start = p + 3;
    loop {
        let next = find.find(&d[start..]).map(|p| start + p);
        let mut end = next.unwrap_or(d.len());
        // the zero of a 4-byte start code, and padding, aren't part of the unit
        while end > start && d[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            f(&d[start..end]);
        }
        match next {
            Some(n) => start = n + 3,
            None => return,
        }
    }
}

struct Out {
    f: BufWriter<std::fs::File>,
    pos: u64,
    /// which track the last bytes belong to (samples in a row share one table entry)
    last: usize,
}

impl Out {
    fn put(&mut self, t: usize, trk: &mut Track, parts: &[&[u8]]) -> std::io::Result<()> {
        let mut n = 0u64;
        for p in parts {
            self.f.write_all(p)?;
            n += p.len() as u64;
        }
        if self.last == t {
            if let Some(r) = trk.runs.last_mut() {
                r.1 += 1;
            }
        } else {
            trk.runs.push((self.pos, 1));
            self.last = t;
        }
        trk.sizes.push(n as u32);
        trk.bytes += n;
        self.pos += n;
        Ok(())
    }
}

/// Finish the frame(s) collected for track `i`.
fn finish(i: usize, t: &mut Track, zero: i64, out: &mut Out, avcc: &mut Vec<u8>) -> Result<(), String> {
    if !t.open {
        return Ok(());
    }
    t.open = false;
    let io = |e: std::io::Error| e.to_string();
    if t.video {
        avcc.clear();
        let mut key = false;
        let (mut sps, mut pps) = (std::mem::take(&mut t.sps), std::mem::take(&mut t.pps));
        nals(&t.buf, |n| {
            match n[0] & 0x1F {
                9 | 12 => return, // access unit delimiter, filler: only meant for a live stream
                7 if sps.is_empty() => sps = n.to_vec(),
                8 if pps.is_empty() => pps = n.to_vec(),
                7 if n == sps.as_slice() => return,
                8 if n == pps.as_slice() => return,
                5 => key = true,
                _ => {}
            }
            if matches!(n[0] & 0x1F, 7 | 8) && (n == sps.as_slice() || n == pps.as_slice()) {
                return; // stored once, in the file's header
            }
            avcc.extend_from_slice(&(n.len() as u32).to_be_bytes());
            avcc.extend_from_slice(n);
        });
        t.sps = sps;
        t.pps = pps;
        if avcc.is_empty() {
            return Ok(());
        }
        if t.sizes.is_empty() && !key {
            return Err("doesn't start on a keyframe".into());
        }
        // a repeated still frame can be stamped slightly after the next real one: keep time moving forward
        let mut p = ts_diff(t.pes_pts, zero);
        if let Some(&l) = t.pts.last() {
            p = p.max(l + 1);
        }
        out.put(i, t, &[avcc]).map_err(io)?;
        t.pts.push(p);
        if key {
            t.keys.push(t.sizes.len() as u32);
        }
        return Ok(());
    }
    // audio: whole ADTS frames
    let mut at = 0;
    let mut k = 0;
    let buf = std::mem::take(&mut t.buf);
    while at + 7 <= buf.len() {
        let b = &buf[at..];
        if b[0] != 0xFF || b[1] & 0xF6 != 0xF0 {
            return Err("unexpected audio data".into());
        }
        let head = if b[1] & 1 == 0 { 9 } else { 7 };
        let len = ((b[3] as usize & 3) << 11) | (b[4] as usize) << 3 | (b[5] as usize) >> 5;
        if len <= head || at + len > buf.len() {
            break; // cut off at the very end of the buffer
        }
        let (obj, sr, ch) = ((b[2] >> 6) + 1, (b[2] >> 2) & 15, ((b[2] & 1) << 2) | (b[3] >> 6));
        let asc = [(obj << 3) | (sr >> 1), ((sr & 1) << 7) | (ch << 3)];
        if t.rate == 0 {
            t.asc = asc;
            t.rate = *[96_000u32, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000].get(sr as usize).ok_or("audio rate")?;
            t.channels = ch as u16;
            if t.rate != 48_000 {
                return Err("audio rate".into());
            }
        } else if asc != t.asc {
            return Err("audio format changed".into());
        }
        let p = ts_diff(t.pes_pts, zero) + k * AAC_TICKS;
        k += 1;
        // audio from before the first picture isn't part of the clip
        if p + AAC_TICKS > 0 {
            out.put(i, t, &[&b[head..len]]).map_err(io)?;
            t.pts.push(p);
        }
        at += len;
    }
    t.buf = buf;
    Ok(())
}

// ------------------------------------------------------------------------------------------ boxes

fn bx(out: &mut Vec<u8>, name: &[u8; 4], f: impl FnOnce(&mut Vec<u8>)) {
    let at = out.len();
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(name);
    f(out);
    let n = (out.len() - at) as u32;
    out[at..at + 4].copy_from_slice(&n.to_be_bytes());
}

fn u16b(o: &mut Vec<u8>, v: u16) {
    o.extend_from_slice(&v.to_be_bytes());
}

fn u32b(o: &mut Vec<u8>, v: u32) {
    o.extend_from_slice(&v.to_be_bytes());
}

fn matrix(o: &mut Vec<u8>) {
    for v in [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000] {
        u32b(o, v);
    }
}

fn text_item(o: &mut Vec<u8>, name: &[u8; 4], text: &str) {
    bx(o, name, |o| {
        bx(o, b"data", |o| {
            u32b(o, 1);
            u32b(o, 0);
            o.extend_from_slice(text.as_bytes());
        })
    });
}

/// How long each sample is shown, in the track's own clock, run-length packed.
fn durations(t: &Track) -> (Vec<(u32, u32)>, u64) {
    let mut v: Vec<(u32, u32)> = Vec::new();
    let mut total = 0u64;
    let mut add = |d: u32| {
        total += d as u64;
        match v.last_mut() {
            Some(l) if l.1 == d => l.0 += 1,
            _ => v.push((1, d)),
        }
    };
    if t.video {
        for w in t.pts.windows(2) {
            add((w[1] - w[0]) as u32);
        }
        let last = t.pts.windows(2).next_back().map_or(1500, |w| (w[1] - w[0]).clamp(1, 9000));
        add(last as u32);
    } else {
        // frames follow each other exactly; a real gap (the capture restarted) makes the frame before it
        // longer, so the sound after the gap still lines up with the picture
        let mut expect = t.pts.first().copied().unwrap_or(0);
        for w in t.pts.windows(2) {
            expect += AAC_TICKS;
            let gap = w[1] - expect;
            if gap > 1800 {
                add(1024 + (gap * 8 / 15) as u32);
                expect = w[1];
            } else {
                add(1024);
            }
        }
        add(1024);
    }
    (v, total)
}

fn trak(o: &mut Vec<u8>, id: u32, t: &Track, src: &Source, name: &str, enabled: bool, now: u32, big: bool) -> u32 {
    let (durs, total) = durations(t);
    let scale = if t.video { HZ as u32 } else { t.rate };
    // when the track starts, compared with the first picture
    let first = t.pts.first().copied().unwrap_or(0);
    let skip = if first < 0 { (-first * scale as i64 / HZ) as u32 } else { 0 };
    let delay = first.max(0) as u32;
    let shown = (total.saturating_sub(skip as u64) * HZ as u64 / scale as u64) as u32;
    bx(o, b"trak", |o| {
        bx(o, b"tkhd", |o| {
            u32b(o, if enabled { 3 } else { 2 });
            for v in [now, now, id, 0, delay + shown, 0, 0] {
                u32b(o, v);
            }
            u16b(o, 0);
            u16b(o, if t.video { 0 } else { 1 });
            u16b(o, if t.video { 0 } else { 0x0100 });
            u16b(o, 0);
            matrix(o);
            u32b(o, if t.video { src.w << 16 } else { 0 });
            u32b(o, if t.video { src.h << 16 } else { 0 });
        });
        if skip > 0 || delay > 0 {
            bx(o, b"edts", |o| {
                bx(o, b"elst", |o| {
                    u32b(o, 0);
                    u32b(o, 1 + (delay > 0) as u32);
                    if delay > 0 {
                        for v in [delay, u32::MAX, 0x10000] {
                            u32b(o, v);
                        }
                    }
                    for v in [shown, skip, 0x10000] {
                        u32b(o, v);
                    }
                })
            });
        }
        bx(o, b"mdia", |o| {
            bx(o, b"mdhd", |o| {
                for v in [0, now, now, scale, total as u32] {
                    u32b(o, v);
                }
                u16b(o, 0x55C4); // "und"
                u16b(o, 0);
            });
            bx(o, b"hdlr", |o| {
                u32b(o, 0);
                u32b(o, 0);
                o.extend_from_slice(if t.video { b"vide" } else { b"soun" });
                o.extend_from_slice(&[0; 12]);
                o.extend_from_slice(name.as_bytes());
                o.push(0);
            });
            bx(o, b"minf", |o| {
                if t.video {
                    bx(o, b"vmhd", |o| {
                        u32b(o, 1);
                        o.extend_from_slice(&[0; 8]);
                    });
                } else {
                    bx(o, b"smhd", |o| o.extend_from_slice(&[0; 8]));
                }
                bx(o, b"dinf", |o| {
                    bx(o, b"dref", |o| {
                        u32b(o, 0);
                        u32b(o, 1);
                        bx(o, b"url ", |o| u32b(o, 1));
                    })
                });
                bx(o, b"stbl", |o| stbl(o, t, src, &durs, total, scale, id, big));
            });
        });
    });
    delay + shown
}

#[allow(clippy::too_many_arguments)]
fn stbl(o: &mut Vec<u8>, t: &Track, src: &Source, durs: &[(u32, u32)], total: u64, scale: u32, id: u32, big: bool) {
    let bps = (t.bytes as f64 * 8.0 * scale as f64 / total.max(1) as f64) as u32;
    let btrt = |o: &mut Vec<u8>| {
        bx(o, b"btrt", |o| {
            for v in [0, bps, bps] {
                u32b(o, v);
            }
        })
    };
    bx(o, b"stsd", |o| {
        u32b(o, 0);
        u32b(o, 1);
        if t.video {
            bx(o, b"avc1", |o| {
                o.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
                o.extend_from_slice(&[0; 16]);
                u16b(o, src.w as u16);
                u16b(o, src.h as u16);
                u32b(o, 0x0048_0000);
                u32b(o, 0x0048_0000);
                u32b(o, 0);
                u16b(o, 1);
                o.extend_from_slice(&[0; 32]);
                u16b(o, 24);
                u16b(o, 0xFFFF);
                bx(o, b"avcC", |o| {
                    o.extend_from_slice(&[1, t.sps[1], t.sps[2], t.sps[3], 0xFF, 0xE1]);
                    u16b(o, t.sps.len() as u16);
                    o.extend_from_slice(&t.sps);
                    o.push(1);
                    u16b(o, t.pps.len() as u16);
                    o.extend_from_slice(&t.pps);
                    if t.sps[1] >= 100 {
                        o.extend_from_slice(&[0xFD, 0xF8, 0xF8, 0]); // 4:2:0, 8 bit
                    }
                });
                bx(o, b"colr", |o| {
                    o.extend_from_slice(b"nclx");
                    for _ in 0..3 {
                        u16b(o, 1); // BT.709
                    }
                    o.push(0);
                });
                btrt(o);
            });
        } else {
            bx(o, b"mp4a", |o| {
                o.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
                o.extend_from_slice(&[0; 8]);
                u16b(o, t.channels);
                u16b(o, 16);
                u32b(o, 0);
                u32b(o, t.rate << 16);
                bx(o, b"esds", |o| {
                    u32b(o, 0);
                    o.extend_from_slice(&[3, 25]);
                    u16b(o, id as u16);
                    o.extend_from_slice(&[0, 4, 17, 0x40, 0x15, 0, 0, 0]);
                    u32b(o, bps);
                    u32b(o, bps);
                    o.extend_from_slice(&[5, 2, t.asc[0], t.asc[1], 6, 1, 2]);
                });
                btrt(o);
            });
        }
    });
    bx(o, b"stts", |o| {
        u32b(o, 0);
        u32b(o, durs.len() as u32);
        for (n, d) in durs {
            u32b(o, *n);
            u32b(o, *d);
        }
    });
    if t.video {
        bx(o, b"stss", |o| {
            u32b(o, 0);
            u32b(o, t.keys.len() as u32);
            for k in &t.keys {
                u32b(o, *k);
            }
        });
    }
    let mut groups: Vec<(u32, u32)> = Vec::new();
    for (i, r) in t.runs.iter().enumerate() {
        if groups.last().is_none_or(|g| g.1 != r.1) {
            groups.push((i as u32 + 1, r.1));
        }
    }
    bx(o, b"stsc", |o| {
        u32b(o, 0);
        u32b(o, groups.len() as u32);
        for (first, n) in groups {
            for v in [first, n, 1] {
                u32b(o, v);
            }
        }
    });
    bx(o, b"stsz", |o| {
        u32b(o, 0);
        u32b(o, 0);
        u32b(o, t.sizes.len() as u32);
        for s in &t.sizes {
            u32b(o, *s);
        }
    });
    bx(o, if big { b"co64" } else { b"stco" }, |o| {
        u32b(o, 0);
        u32b(o, t.runs.len() as u32);
        for r in &t.runs {
            if big {
                o.extend_from_slice(&r.0.to_be_bytes());
            } else {
                u32b(o, r.0 as u32);
            }
        }
    });
}

/// Write the clip. Returns (seconds, bytes).
pub fn write(src: &Source, path: &Path) -> Result<(f64, u64), String> {
    let list = streams(src.pmt).ok_or("unknown stream layout")?;
    let io = |e: std::io::Error| e.to_string();
    let mut slot = vec![u8::MAX; 0x2000];
    let mut tracks: Vec<Track> = Vec::new();
    for (pid, video) in &list {
        slot[*pid as usize] = tracks.len() as u8;
        tracks.push(Track { pid: *pid, video: *video, ..Default::default() });
    }
    // count the frames first: the index goes at the front of the file, so its room is kept free
    let mut groups = 0usize;
    let mut total = 0usize;
    for c in &src.chunks {
        total += c.len();
        for p in c.chunks_exact(TS) {
            groups += (p[1] & 0x40 != 0) as usize;
        }
    }
    let big = total as u64 > 3_900_000_000;
    // ~28 bytes per frame in the tables at most; ffmpeg's own stream can hold several audio frames per group
    let room = groups * 28 * 4 + 8192 * (tracks.len() + 1);

    let f = std::fs::File::create(path).map_err(io)?;
    let mut out = Out { f: BufWriter::with_capacity(4 << 20, f), pos: 0, last: usize::MAX };
    let mut head = Vec::new();
    bx(&mut head, b"ftyp", |o| {
        o.extend_from_slice(b"isom");
        u32b(o, 0x200);
        o.extend_from_slice(b"isomiso2avc1mp41");
    });
    let moov_at = head.len() as u64;
    head.resize(head.len() + room, 0);
    let mdat_at = head.len() as u64;
    head.extend_from_slice(&[0, 0, 0, 1]);
    head.extend_from_slice(b"mdat");
    head.extend_from_slice(&[0; 8]);
    out.f.write_all(&head).map_err(io)?;
    out.pos = head.len() as u64;

    let mut zero: Option<i64> = None;
    let mut avcc = Vec::with_capacity(512 * 1024);
    for c in &src.chunks {
        for p in c.chunks_exact(TS) {
            if p[0] != 0x47 {
                return Err("damaged stream".into());
            }
            let pid = ((p[1] as usize & 0x1F) << 8) | p[2] as usize;
            let i = slot[pid] as usize;
            if i >= tracks.len() || p[3] & 0x10 == 0 {
                continue;
            }
            let off = if p[3] & 0x20 != 0 { 5 + p[4] as usize } else { 4 };
            if off >= TS {
                continue;
            }
            let d = &p[off..];
            if p[1] & 0x40 != 0 {
                if let Some(z) = zero {
                    finish(i, &mut tracks[i], z, &mut out, &mut avcc)?;
                }
                if d.len() < 14 || d[..3] != [0, 0, 1] || d[7] & 0x80 == 0 {
                    return Err("unexpected packet".into());
                }
                let pts = read_pts(&d[9..]);
                if d[7] & 0x40 != 0 && d.len() >= 19 && read_pts(&d[14..]) != pts {
                    return Err("reordered frames".into());
                }
                let t = &mut tracks[i];
                if t.video && zero.is_none() {
                    zero = Some(pts);
                }
                let body = 9 + d[8] as usize;
                let len = ((d[4] as usize) << 8) | d[5] as usize;
                t.buf.clear();
                t.open = zero.is_some();
                t.pes_pts = pts;
                t.pes_len = if len == 0 { 0 } else { (len + 6).saturating_sub(body) };
                if body < d.len() {
                    t.buf.extend_from_slice(&d[body..]);
                }
            } else if tracks[i].open {
                tracks[i].buf.extend_from_slice(d);
            }
        }
    }
    let z = zero.ok_or("no video")?;
    for (i, t) in tracks.iter_mut().enumerate() {
        // the newest frame may still have been arriving when the buffer was copied: video has no length
        // to check it by, so it's left out (one frame), sound is only kept when complete
        if t.video && t.sizes.len() > 1 || (!t.video && t.buf.len() < t.pes_len) {
            t.open = false;
        }
        finish(i, t, z, &mut out, &mut avcc)?;
    }
    let v = tracks.iter().find(|t| t.video).unwrap();
    if v.sizes.is_empty() || v.sps.len() < 4 || v.pps.is_empty() {
        return Err("no video".into());
    }

    let end = out.pos;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let now = (now + 2_082_844_800) as u32; // seconds since 1904
    let mut moov = Vec::with_capacity(room);
    let mut secs = 0f64;
    bx(&mut moov, b"moov", |o| {
        let at = o.len();
        bx(o, b"mvhd", |o| {
            for v in [0, now, now, HZ as u32, 0, 0x10000] {
                u32b(o, v);
            }
            u16b(o, 0x0100);
            o.extend_from_slice(&[0; 10]);
            matrix(o);
            o.extend_from_slice(&[0; 24]);
            u32b(o, tracks.len() as u32 + 1);
        });
        let mut longest = 0;
        let mut audio = 0;
        for (i, t) in tracks.iter().enumerate() {
            if t.sizes.is_empty() {
                continue; // a source that never delivered anything
            }
            let name = if t.video { "VideoHandler" } else { src.names.get(audio).map_or("Audio", |s| s.as_str()) };
            let on = t.video || audio == 0;
            audio += !t.video as usize;
            let d = trak(o, i as u32 + 1, t, src, name, on, now, big);
            if t.video {
                secs = d as f64 / HZ as f64;
            }
            longest = longest.max(d);
        }
        o[at + 8 + 16..at + 8 + 20].copy_from_slice(&longest.to_be_bytes());
        bx(o, b"udta", |o| {
            bx(o, b"meta", |o| {
                u32b(o, 0);
                bx(o, b"hdlr", |o| {
                    u32b(o, 0);
                    u32b(o, 0);
                    o.extend_from_slice(b"mdirappl");
                    o.extend_from_slice(&[0; 9]);
                });
                bx(o, b"ilst", |o| {
                    if !src.title.is_empty() {
                        text_item(o, b"\xA9nam", src.title);
                    }
                    text_item(o, b"\xA9too", concat!("Ferrocap ", env!("CARGO_PKG_VERSION")));
                    text_item(o, b"\xA9cmt", "Ferrocap");
                });
            })
        });
    });
    // whatever room is left becomes an empty box
    let left = room.checked_sub(moov.len()).filter(|l| *l == 0 || *l >= 8).ok_or("index too big")?;
    if left > 0 {
        moov.extend_from_slice(&(left as u32).to_be_bytes());
        moov.extend_from_slice(b"free");
    }
    let mut f = out.f.into_inner().map_err(|e| e.to_string())?;
    f.seek(SeekFrom::Start(moov_at)).map_err(io)?;
    f.write_all(&moov).map_err(io)?;
    f.seek(SeekFrom::Start(mdat_at + 8)).map_err(io)?;
    f.write_all(&(end - mdat_at).to_be_bytes()).map_err(io)?;
    Ok((secs, end))
}

/// Troubleshooting: `--mp4-test=IN.ts|W|H|OUT.mp4|NAME,NAME…` stores a transport stream file with this
/// writer, to compare with ffmpeg's result.
pub fn test(spec: &str) -> Result<String, String> {
    let v: Vec<&str> = spec.split('|').collect();
    if v.len() < 4 {
        return Err("needs IN.ts|W|H|OUT.mp4".into());
    }
    let d = std::fs::read(v[0]).map_err(|e| e.to_string())?;
    let names: Vec<String> = v.get(4).map(|s| s.split(',').map(String::from).collect()).unwrap_or_default();
    // the PMT is the packet right after the program table; the clip starts at the first video packet
    let pmt = d.chunks_exact(TS).find(|p| p[1] & 0x40 != 0 && p.get(5) == Some(&2) && p[4] == 0).ok_or("no PMT")?;
    let vid = streams(pmt).ok_or("layout")?.iter().find(|s| s.1).unwrap().0;
    let start = d.chunks_exact(TS).position(|p| (((p[1] as u16 & 0x1F) << 8) | p[2] as u16) == vid && p[1] & 0x40 != 0).ok_or("no video")?;
    let t = std::time::Instant::now();
    let src = Source {
        pmt,
        chunks: d[start * TS..].chunks(TS * 20_000).collect(),
        w: v[1].parse().map_err(|_| "w")?,
        h: v[2].parse().map_err(|_| "h")?,
        names: &names,
        title: "Test game",
    };
    let (secs, bytes) = write(&src, Path::new(v[3]))?;
    Ok(format!("{secs:.3} s, {bytes} bytes, in {:.0} ms", t.elapsed().as_secs_f64() * 1000.0))
}
