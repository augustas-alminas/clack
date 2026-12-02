//! MP4 (H.264) through Media Foundation, part of Windows: a sink writer into a memory stream,
//! using the GPU's encoder when there is one (else Windows' software encoder). Frames go in as
//! NV12 (BT.709, limited range, the usual for video), converted on the CPU and only where the
//! picture changed. The decoder side (`decode`) is for the harness and tests: it reads a file
//! back into BGRA frames to check it.

use windows::core::{w, Interface, Result, GUID, PWSTR};
use windows::Win32::Foundation::{E_FAIL, E_OUTOFMEMORY};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, IStream, COINIT_MULTITHREADED, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET};
use windows::Win32::UI::Shell::SHCreateMemStream;

/// COM (multithreaded) and Media Foundation for the calling thread, while it lives.
pub struct Mf {
    com: bool,
}

impl Mf {
    pub fn start() -> Result<Mf> {
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        if let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) } {
            if com {
                unsafe { CoUninitialize() };
            }
            return Err(e);
        }
        Ok(Mf { com })
    }
}

impl Drop for Mf {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            if self.com {
                CoUninitialize();
            }
        }
    }
}

fn attrs(n: u32) -> Result<IMFAttributes> {
    let mut a = None;
    unsafe { MFCreateAttributes(&mut a, n)? };
    a.ok_or_else(|| E_FAIL.into())
}

/// The parts of a video media type both sides share: size, rate, progressive, square pixels,
/// BT.709 limited range.
fn video_type(subtype: &GUID, w: u32, h: u32, fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(t)
    }
}

/// Average bit rate for the encoder: generous for screen content (sharp text), since mostly
/// still pictures cost little in any case.
pub fn bitrate(w: u32, h: u32, fps: u32) -> u32 {
    let bits = w as f64 * h as f64 * fps.min(30) as f64 * 0.14;
    bits.clamp(2e6, 60e6) as u32
}

pub struct Writer {
    sink: IMFSinkWriter,
    stream: IStream,
    index: u32,
    len: u32,
    /// The encoder Media Foundation picked, and the rate control that took.
    pub encoder: String,
}

impl Writer {
    pub fn new(w: u32, h: u32, fps: u32) -> Result<Writer> {
        unsafe {
            let stream = SHCreateMemStream(None).ok_or(windows::core::Error::from(E_OUTOFMEMORY))?;
            let bytes = MFCreateMFByteStreamOnStream(&stream)?;
            let a = attrs(4)?;
            a.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            a.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
            // The index goes to the front afterwards (`fast_start`): the sink's own option for
            // that (MF_MPEG4SINK_MOOV_BEFORE_MDAT) writes a broken file into a memory stream.
            let sink = MFCreateSinkWriterFromURL(w!(".mp4"), &bytes, &a)?;
            let out = video_type(&MFVideoFormat_H264, w, h, fps)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate(w, h, fps))?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            let index = sink.AddStream(&out)?;
            let input = video_type(&MFVideoFormat_NV12, w, h, fps)?;
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, w)?;
            // Rate control: quality-based where the encoder takes it, else its default (the
            // average bit rate above). A key frame every 2 s keeps seeking quick.
            let mut mode = "default";
            let quality = attrs(3)?;
            quality.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_Quality.0 as u32)?;
            quality.SetUINT32(&CODECAPI_AVEncCommonQuality, 75)?;
            quality.SetUINT32(&CODECAPI_AVEncMPVGOPSize, fps * 2)?;
            let gop = attrs(1)?;
            gop.SetUINT32(&CODECAPI_AVEncMPVGOPSize, fps * 2)?;
            if sink.SetInputMediaType(index, &input, &quality).is_ok() {
                mode = "quality";
            } else if sink.SetInputMediaType(index, &input, &gop).is_ok() {
                mode = "bit rate";
            } else {
                sink.SetInputMediaType(index, &input, None)?;
            }
            sink.BeginWriting()?;
            let encoder = format!("{} ({mode})", encoder_name(&sink, index).unwrap_or_else(|| "H.264 encoder".into()));
            Ok(Writer { sink, stream, index, len: w * h * 3 / 2, encoder })
        }
    }

    /// One frame: NV12 (`w * h` luma, then `w * h / 2` interleaved chroma), at `t` for `dur`
    /// (100-ns units).
    pub fn write(&mut self, nv12: &[u8], t: i64, dur: i64) -> Result<()> {
        unsafe {
            let buf = MFCreateMemoryBuffer(self.len)?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(nv12.as_ptr(), p, (self.len as usize).min(nv12.len()));
            buf.Unlock()?;
            buf.SetCurrentLength(self.len)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&buf)?;
            s.SetSampleTime(t)?;
            s.SetSampleDuration(dur)?;
            self.sink.WriteSample(self.index, &s)
        }
    }

    /// Finishes the file and returns its bytes.
    pub fn finish(self) -> Result<Vec<u8>> {
        unsafe {
            self.sink.Finalize()?;
            drop(self.sink);
            Ok(fast_start(read_all(&self.stream)?))
        }
    }
}

fn encoder_name(sink: &IMFSinkWriter, index: u32) -> Option<String> {
    unsafe {
        let mut p = std::ptr::null_mut();
        sink.GetServiceForStream(index, &GUID::zeroed(), &IMFTransform::IID, &mut p).ok()?;
        let t = IMFTransform::from_raw(p);
        let a = t.GetAttributes().ok()?;
        let string = |key: &GUID| -> Option<String> {
            let mut s = PWSTR::null();
            let mut n = 0u32;
            a.GetAllocatedString(key, &mut s, &mut n).ok()?;
            let v = s.to_string().ok();
            CoTaskMemFree(Some(s.0 as *const _));
            v
        };
        // Hardware encoders carry a name and a device URL; Windows' own software one neither.
        match (string(&MFT_FRIENDLY_NAME_Attribute), string(&MFT_ENUM_HARDWARE_URL_Attribute)) {
            (Some(name), _) => Some(name),
            (None, Some(_)) => Some("hardware H.264 encoder".into()),
            (None, None) => Some("Windows H.264 encoder (software)".into()),
        }
    }
}

unsafe fn read_all(stream: &IStream) -> Result<Vec<u8>> {
    let mut st = STATSTG::default();
    stream.Stat(&mut st, STATFLAG_NONAME)?;
    let len = st.cbSize as usize;
    stream.Seek(0, STREAM_SEEK_SET, None)?;
    let mut out = vec![0u8; len];
    let mut done = 0usize;
    while done < len {
        let mut got = 0u32;
        stream.Read(out[done..].as_mut_ptr() as *mut _, (len - done).min(1 << 30) as u32, Some(&mut got)).ok()?;
        if got == 0 {
            break;
        }
        done += got as usize;
    }
    out.truncate(done);
    Ok(out)
}

// ---------------------------------------------------------------------------- fast start

/// A top-level box: offset, header length, total size, type.
type Mp4Box = (usize, usize, usize, [u8; 4]);

fn boxes(b: &[u8]) -> Option<Vec<Mp4Box>> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 8 <= b.len() {
        let size = u32::from_be_bytes(b[off..off + 4].try_into().ok()?) as usize;
        let typ: [u8; 4] = b[off + 4..off + 8].try_into().ok()?;
        let (hdr, size) = match size {
            0 => (8, b.len() - off),
            1 => (16, u64::from_be_bytes(b.get(off + 8..off + 16)?.try_into().ok()?) as usize),
            n => (8, n),
        };
        if size < hdr || off + size > b.len() {
            return None;
        }
        out.push((off, hdr, size, typ));
        off += size;
    }
    Some(out)
}

/// Adds `shift` to every chunk offset (`stco`, `co64`) inside the container contents `b`.
/// False when an offset would no longer fit.
fn shift_offsets(b: &mut [u8], shift: u64) -> bool {
    let Some(list) = boxes(b) else { return false };
    for (off, hdr, size, typ) in list {
        let body = off + hdr..off + size;
        match &typ {
            b"trak" | b"mdia" | b"minf" | b"stbl" => {
                if !shift_offsets(&mut b[body], shift) {
                    return false;
                }
            }
            b"stco" | b"co64" => {
                let wide = &typ == b"co64";
                let c = &mut b[body];
                let Some(n) = c.get(4..8).map(|v| u32::from_be_bytes(v.try_into().unwrap()) as usize) else { return false };
                let w = if wide { 8 } else { 4 };
                if c.len() < 8 + n * w {
                    return false;
                }
                for i in 0..n {
                    let e = &mut c[8 + i * w..8 + (i + 1) * w];
                    if wide {
                        let v = u64::from_be_bytes(e.try_into().unwrap()) + shift;
                        e.copy_from_slice(&v.to_be_bytes());
                    } else {
                        let v = u32::from_be_bytes(e.try_into().unwrap()) as u64 + shift;
                        let Ok(v) = u32::try_from(v) else { return false };
                        e.copy_from_slice(&v.to_be_bytes());
                    }
                }
            }
            _ => {}
        }
    }
    true
}

/// Moves the index (`moov`) in front of the media data (`mdat`), so players and uploads can
/// start before reading the whole file. A file laid out otherwise is returned as it is.
pub fn fast_start(b: Vec<u8>) -> Vec<u8> {
    let Some(list) = boxes(&b) else { return b };
    let moov = list.iter().find(|x| &x.3 == b"moov").copied();
    let mdat = list.iter().find(|x| &x.3 == b"mdat").copied();
    let (Some((mo, mh, ms, _)), Some((da, ..))) = (moov, mdat) else { return b };
    if mo < da {
        return b;
    }
    let mut m = b[mo..mo + ms].to_vec();
    if !shift_offsets(&mut m[mh..], ms as u64) {
        return b;
    }
    let mut out = Vec::with_capacity(b.len());
    out.extend_from_slice(&b[..da]);
    out.extend_from_slice(&m);
    out.extend_from_slice(&b[da..mo]);
    out.extend_from_slice(&b[mo + ms..]);
    out
}

// ---------------------------------------------------------------------------- BGRA → NV12

// BT.709 limited range, 16-bit fixed point.
const KY: [i32; 3] = [11966, 40254, 4064]; // R, G, B
const KU: [i32; 3] = [-6597, -22187, 28784];
const KV: [i32; 3] = [28784, -26148, -2636];

/// Converts the even-aligned box (`x0..x1`, `y0..y1`) of `src` (`w`-wide BGRA) into `nv12`
/// (`w` × `h`). Bands of rows run in parallel when the box is large.
#[allow(clippy::too_many_arguments)]
pub fn to_nv12(src: &[u8], w: usize, h: usize, x0: usize, y0: usize, x1: usize, y1: usize, nv12: &mut [u8], threads: usize) {
    let (x0, y0) = (x0 & !1, y0 & !1);
    let (x1, y1) = (((x1 + 1) & !1).min(w), ((y1 + 1) & !1).min(h));
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let (luma, chroma) = nv12.split_at_mut(w * h);
    let rows = y1 - y0; // even
    let bands = ((x1 - x0) * rows / 131_072).clamp(1, threads.max(1));
    let band_rows = (rows / 2).div_ceil(bands) * 2;
    let ly = &mut luma[y0 * w..y1 * w];
    let lc = &mut chroma[(y0 / 2) * w..(y1 / 2) * w];
    let work = |by: usize, l: &mut [u8], c: &mut [u8]| {
        let n = l.len() / w; // rows in this band, even
        for pair in 0..n / 2 {
            let ya = by + pair * 2;
            let (ra, rb) = (&src[ya * w * 4..(ya + 1) * w * 4], &src[(ya + 1) * w * 4..(ya + 2) * w * 4]);
            let crow = &mut c[pair * w..(pair + 1) * w];
            for x in (x0..x1).step_by(2) {
                let (mut sr, mut sg, mut sb) = (0i32, 0i32, 0i32);
                for (row, dy) in [(ra, 0usize), (rb, 1usize)] {
                    for dx in 0..2 {
                        let p = &row[(x + dx) * 4..(x + dx) * 4 + 4];
                        let (b, g, r) = (p[0] as i32, p[1] as i32, p[2] as i32);
                        l[(pair * 2 + dy) * w + x + dx] = (((KY[0] * r + KY[1] * g + KY[2] * b + 32_768) >> 16) + 16) as u8;
                        sr += r;
                        sg += g;
                        sb += b;
                    }
                }
                // Average of the 2×2 block (sums are 4×).
                let u = ((KU[0] * sr + KU[1] * sg + KU[2] * sb + 131_072) >> 18) + 128;
                let v = ((KV[0] * sr + KV[1] * sg + KV[2] * sb + 131_072) >> 18) + 128;
                crow[x] = u.clamp(0, 255) as u8;
                crow[x + 1] = v.clamp(0, 255) as u8;
            }
        }
    };
    if bands == 1 {
        work(y0, ly, lc);
        return;
    }
    std::thread::scope(|s| {
        for (i, (l, c)) in ly.chunks_mut(band_rows * w).zip(lc.chunks_mut(band_rows / 2 * w)).enumerate() {
            let work = &work;
            s.spawn(move || work(y0 + i * band_rows, l, c));
        }
    });
}

// ---------------------------------------------------------------------------- decoding

/// Decodes an MP4 into top-down BGRA frames (`w` × `h`) with their times (100-ns units).
#[cfg(any(test, feature = "devtools"))]
pub fn decode(bytes: &[u8], w: usize, h: usize) -> Result<Vec<(i64, Vec<u8>)>> {
    unsafe {
        let stream = SHCreateMemStream(Some(bytes)).ok_or(windows::core::Error::from(E_OUTOFMEMORY))?;
        let bs = MFCreateMFByteStreamOnStream(&stream)?;
        if let Ok(a) = bs.cast::<IMFAttributes>() {
            let _ = a.SetString(&MF_BYTESTREAM_CONTENT_TYPE, w!("video/mp4"));
        }
        let a = attrs(1)?;
        a.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromByteStream(&bs, &a)?;
        let vs = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        reader.SetCurrentMediaType(vs, None, &t)?;
        let cur = reader.GetCurrentMediaType(vs)?;
        let size = cur.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (fw, fh) = ((size >> 32) as usize, (size & 0xFFFF_FFFF) as usize);
        let stride = cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or(fw as i32 * 4);
        let mut out = Vec::new();
        loop {
            let (mut flags, mut ts) = (0u32, 0i64);
            let mut sample = None;
            reader.ReadSample(vs, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            let Some(sample) = sample else { continue };
            let buf = sample.ConvertToContiguousBuffer()?;
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut p, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(p, len as usize);
            let mut img = vec![0u8; w * h * 4];
            let row = fw * 4;
            for y in 0..h.min(fh) {
                let sy = if stride < 0 { fh - 1 - y } else { y };
                let s = &data[sy * row..sy * row + w.min(fw) * 4];
                img[y * w * 4..y * w * 4 + s.len()].copy_from_slice(s);
            }
            buf.Unlock()?;
            out.push((ts, img));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BGRA → NV12 for flat colors matches the BT.709 limited-range values.
    #[test]
    fn nv12_values() {
        let (w, h) = (4usize, 2usize);
        // Left 2×2 white, right 2×2 pure red.
        let mut src = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let c = if x < 2 { [255, 255, 255, 255] } else { [0, 0, 255, 255] };
                src[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&c);
            }
        }
        let mut nv = vec![0u8; w * h * 3 / 2];
        to_nv12(&src, w, h, 0, 0, w, h, &mut nv, 1);
        assert_eq!(nv[0], 235, "white luma");
        assert_eq!(nv[2], 63, "red luma (16 + 0.2126 * 219)");
        assert_eq!((nv[w * h], nv[w * h + 1]), (128, 128), "white is neutral");
        assert_eq!((nv[w * h + 2], nv[w * h + 3]), (102, 240), "red chroma");
    }
}
