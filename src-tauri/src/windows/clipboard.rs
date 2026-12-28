// Extended multi-format Windows clipboard (text, PNG/DIBV5 image, CF_HDROP files).
// Verbatim `\\?\` / `\\?\UNC\` prefixes are stripped on both CF_HDROP write and read
// (fixes upstream trycua/cua clipboard.rs canonicalize() defect).
use super::cua_compat::{encode_dropfiles, strip_verbatim_prefix, validate_file_list};
use image::RgbaImage;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    ptr::null_mut,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::*,
    System::{DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*},
    UI::{Shell::DragQueryFileW, WindowsAndMessaging::*},
};

const CF_UNICODETEXT: u32 = 13;
const CF_DIB: u32 = 8;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;

struct Open(HWND);
impl Open {
    fn new() -> Result<Self, String> {
        unsafe {
            let class: Vec<u16> = "MaxaClipboardOwner\0".encode_utf16().collect();
            let instance = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSW {
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
            let window = CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                instance,
                std::ptr::null(),
            );
            if window.is_null() {
                return Err("Clipboard owner creation failed".into());
            }
            for _ in 0..20 {
                if OpenClipboard(window) != 0 {
                    return Ok(Self(window));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            DestroyWindow(window);
        }
        Err("Clipboard busy; no clipboard change made".into())
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
            DestroyWindow(self.0);
        }
    }
}

fn png_format_id() -> u32 {
    let name: Vec<u16> = "PNG\0".encode_utf16().collect();
    unsafe { RegisterClipboardFormatW(name.as_ptr()) }
}

fn format_name(id: u32) -> String {
    match id {
        1 => "CF_TEXT".into(),
        2 => "CF_BITMAP".into(),
        7 => "CF_OEMTEXT".into(),
        8 => "CF_DIB".into(),
        13 => "CF_UNICODETEXT".into(),
        15 => "CF_HDROP".into(),
        16 => "CF_LOCALE".into(),
        17 => "CF_DIBV5".into(),
        other => unsafe {
            let mut buf = [0u16; 128];
            let n = GetClipboardFormatNameW(other, buf.as_mut_ptr(), buf.len() as i32);
            if n > 0 {
                String::from_utf16_lossy(&buf[..n as usize])
            } else {
                format!("FORMAT_{other}")
            }
        },
    }
}

unsafe fn bytes(format: u32) -> Result<Option<Vec<u8>>, String> {
    let handle = GetClipboardData(format);
    if handle.is_null() {
        return Ok(None);
    }
    let size = GlobalSize(handle);
    if size == 0 {
        return Err(format!(
            "Clipboard format {format} is not an in-memory format; refusing lossy replacement"
        ));
    }
    let p = GlobalLock(handle);
    if p.is_null() {
        return Err("Clipboard memory is unavailable".into());
    }
    let result = std::slice::from_raw_parts(p as *const u8, size).to_vec();
    GlobalUnlock(handle);
    Ok(Some(result))
}

unsafe fn text_open() -> Result<Option<String>, String> {
    Ok(bytes(CF_UNICODETEXT)?.map(|b| {
        let units: Vec<u16> = b
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|v| *v != 0)
            .collect();
        String::from_utf16_lossy(&units)
    }))
}

unsafe fn files_open() -> Vec<String> {
    let h = GetClipboardData(CF_HDROP);
    if h.is_null() {
        return Vec::new();
    }
    let count = DragQueryFileW(h as _, u32::MAX, std::ptr::null_mut(), 0);
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let len = DragQueryFileW(h as _, i, std::ptr::null_mut(), 0);
        if len == 0 {
            continue;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let written = DragQueryFileW(h as _, i, buf.as_mut_ptr(), buf.len() as u32);
        if written > 0 {
            out.push(strip_verbatim_prefix(&String::from_utf16_lossy(
                &buf[..written as usize],
            )));
        }
    }
    out
}

unsafe fn put(format: u32, bytes: &[u8]) -> Result<(), String> {
    let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1));
    if handle.is_null() {
        return Err("Clipboard allocation failed".into());
    }
    let p = GlobalLock(handle);
    if p.is_null() {
        GlobalFree(handle);
        return Err("Clipboard allocation lock failed".into());
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
    GlobalUnlock(handle);
    if SetClipboardData(format, handle).is_null() {
        GlobalFree(handle);
        return Err("Clipboard write failed".into());
    }
    Ok(())
}

fn encoded(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain(Some(0))
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// Encode RGBA image into a 32-bpp top-down/bottom-up `BITMAPV5HEADER` (`CF_DIBV5`).
fn encode_dibv5(img: &RgbaImage) -> Vec<u8> {
    let (w, h) = img.dimensions();
    let header_len = 124u32;
    let pixel_bytes = (w as usize) * (h as usize) * 4;
    let mut out = vec![0u8; header_len as usize + pixel_bytes];
    out[0..4].copy_from_slice(&header_len.to_le_bytes()); // bV5Size
    out[4..8].copy_from_slice(&(w as i32).to_le_bytes()); // bV5Width
    out[8..12].copy_from_slice(&(h as i32).to_le_bytes()); // bV5Height (bottom-up for compat)
    out[12..14].copy_from_slice(&1u16.to_le_bytes()); // bV5Planes
    out[14..16].copy_from_slice(&32u16.to_le_bytes()); // bV5BitCount
    out[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
    out[20..24].copy_from_slice(&(pixel_bytes as u32).to_le_bytes());
    out[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // Red mask
    out[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // Green mask
    out[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // Blue mask
    out[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // Alpha mask
    out[56..60].copy_from_slice(&0x7352_4742u32.to_le_bytes()); // LCS_sRGB ("BGRs")
    let raw = img.as_raw();
    let dst = &mut out[header_len as usize..];
    for y in 0..h as usize {
        let src_row = (h as usize - 1 - y) * w as usize * 4;
        let dst_row = y * w as usize * 4;
        for x in 0..w as usize {
            let s = &raw[src_row + x * 4..src_row + x * 4 + 4];
            let d = &mut dst[dst_row + x * 4..dst_row + x * 4 + 4];
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
    }
    out
}

/// Decode a DIB (`CF_DIB` / `CF_DIBV5`, uncompressed 24/32-bpp BI_RGB or BI_BITFIELDS) to RGBA.
fn decode_dib(data: &[u8]) -> Option<RgbaImage> {
    if data.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes(data[0..4].try_into().ok()?) as usize;
    let width = i32::from_le_bytes(data[4..8].try_into().ok()?);
    let height_raw = i32::from_le_bytes(data[8..12].try_into().ok()?);
    let bit_count = u16::from_le_bytes(data[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(data[16..20].try_into().ok()?);
    if width <= 0 || height_raw == 0 || !matches!(bit_count, 24 | 32) {
        return None;
    }
    let top_down = height_raw < 0;
    let height = height_raw.unsigned_abs();
    let w = width as u32;
    let offset = if compression == 3 && header_size == 40 {
        40 + 12
    } else {
        header_size
    };
    let stride = (((w as usize * bit_count as usize) + 31) / 32) * 4;
    if data.len() < offset + stride * height as usize {
        return None;
    }
    let pixels = &data[offset..];
    let mut rgba = vec![0u8; (w as usize) * (height as usize) * 4];
    for y in 0..height as usize {
        let src_y = if top_down { y } else { height as usize - 1 - y };
        for x in 0..w as usize {
            let di = (y * w as usize + x) * 4;
            if bit_count == 32 {
                let si = src_y * stride + x * 4;
                rgba[di] = pixels[si + 2];
                rgba[di + 1] = pixels[si + 1];
                rgba[di + 2] = pixels[si];
                rgba[di + 3] = if compression == 3 && header_size >= 124 {
                    pixels[si + 3]
                } else {
                    255
                };
            } else {
                let si = src_y * stride + x * 3;
                rgba[di] = pixels[si + 2];
                rgba[di + 1] = pixels[si + 1];
                rgba[di + 2] = pixels[si];
                rgba[di + 3] = 255;
            }
        }
    }
    RgbaImage::from_raw(w, height, rgba)
}

/// Decode an image file (`.png`, `.jpg`/`.jpeg`, `.bmp`, `.webp`) using `image`
/// crate first, then Windows Imaging Component (WIC) for `.webp`/`.bmp`.
fn load_image_file(path: &Path) -> Result<(RgbaImage, Vec<u8>), String> {
    let raw = std::fs::read(path).map_err(|e| format!("failed to read image_path: {e}"))?;
    if let Ok(img) = image::load_from_memory(&raw) {
        let rgba = img.to_rgba8();
        let mut png = std::io::Cursor::new(Vec::new());
        rgba.write_to(&mut png, image::ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        return Ok((rgba, png.into_inner()));
    }
    let rgba = decode_via_wic(path)?;
    let mut png = std::io::Cursor::new(Vec::new());
    rgba.write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok((rgba, png.into_inner()))
}

fn decode_via_wic(path: &Path) -> Result<RgbaImage, String> {
    use windows::{
        core::HSTRING,
        Win32::{
            Graphics::Imaging::*,
            System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
        },
    };
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("WIC factory unavailable: {e}"))?;
        let decoder = factory
            .CreateDecoderFromFilename(
                &HSTRING::from(strip_verbatim_prefix(&path.to_string_lossy())),
                None,
                windows::Win32::Foundation::GENERIC_READ,
                WICDecodeMetadataCacheOnLoad,
            )
            .map_err(|e| format!("unsupported or unreadable image format: {e}"))?;
        let frame = decoder
            .GetFrame(0)
            .map_err(|e| format!("WIC GetFrame failed: {e}"))?;
        let converter = factory
            .CreateFormatConverter()
            .map_err(|e| format!("WIC CreateFormatConverter failed: {e}"))?;
        converter
            .Initialize(
                &frame,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(|e| format!("WIC format conversion failed: {e}"))?;
        let (mut w, mut h) = (0u32, 0u32);
        converter
            .GetSize(&mut w, &mut h)
            .map_err(|e| format!("WIC GetSize failed: {e}"))?;
        super::cua_compat::checked_bgra_byte_len(w as i32, h as i32)
            .ok_or("decoded image exceeds 1 GiB limit")?;
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        converter
            .CopyPixels(std::ptr::null(), w * 4, &mut rgba)
            .map_err(|e| format!("WIC CopyPixels failed: {e}"))?;
        RgbaImage::from_raw(w, h, rgba).ok_or("invalid WIC RGBA buffer".into())
    }
}

pub struct RichClipboard {
    pub formats: Vec<String>,
    pub text: Option<String>,
    pub files: Vec<String>,
    pub image_size: Option<[u32; 2]>,
    pub has_image: bool,
    pub image_png: Option<Vec<u8>>,
}

pub fn get_rich(include_image: bool) -> Result<RichClipboard, String> {
    let _open = Open::new()?;
    unsafe {
        let mut formats = Vec::new();
        let mut id = 0;
        loop {
            id = EnumClipboardFormats(id);
            if id == 0 {
                break;
            }
            formats.push(format_name(id));
        }
        let text = text_open().ok().flatten();
        let files = files_open();
        let png_id = png_format_id();
        let has_png = png_id != 0 && IsClipboardFormatAvailable(png_id) != 0;
        let has_dib = IsClipboardFormatAvailable(CF_DIBV5) != 0
            || IsClipboardFormatAvailable(CF_DIB) != 0;
        let has_image = has_png || has_dib;
        let mut image_size = None;
        let mut image_png = None;
        if has_image {
            let png_bytes = if has_png {
                bytes(png_id).ok().flatten()
            } else {
                None
            };
            if let Some(pb) = png_bytes {
                if let Ok(img) = image::load_from_memory(&pb) {
                    image_size = Some([img.width(), img.height()]);
                }
                if include_image {
                    image_png = Some(pb);
                }
            } else if let Some(dib) = bytes(CF_DIBV5)
                .ok()
                .flatten()
                .or_else(|| bytes(CF_DIB).ok().flatten())
            {
                if let Some(rgba) = decode_dib(&dib) {
                    image_size = Some([rgba.width(), rgba.height()]);
                    if include_image {
                        let mut out = std::io::Cursor::new(Vec::new());
                        if rgba.write_to(&mut out, image::ImageFormat::Png).is_ok() {
                            image_png = Some(out.into_inner());
                        }
                    }
                }
            }
        }
        Ok(RichClipboard {
            formats,
            text,
            files,
            image_size,
            has_image,
            image_png,
        })
    }
}

pub fn set(text: &str) -> Result<(), String> {
    let _open = Open::new()?;
    unsafe {
        if EmptyClipboard() == 0 {
            return Err("Clipboard clear failed".into());
        }
        put(CF_UNICODETEXT, &encoded(text))
    }
}

pub fn set_image(raw_path: &str) -> Result<[u32; 2], String> {
    let path = Path::new(raw_path);
    if !path.is_absolute() {
        return Err("image_path must be an absolute path on the host".into());
    }
    let canonical = std::fs::canonicalize(path)
        .map_err(|e| format!("image_path does not exist or is unreadable: {e}"))?;
    if !canonical.is_file() {
        return Err("image_path must identify an existing file".into());
    }
    let (rgba, png_bytes) = load_image_file(&canonical)?;
    let dibv5 = encode_dibv5(&rgba);
    let png_id = png_format_id();
    let _open = Open::new()?;
    unsafe {
        if EmptyClipboard() == 0 {
            return Err("Clipboard clear failed".into());
        }
        put(CF_DIBV5, &dibv5)?;
        if png_id != 0 {
            put(png_id, &png_bytes)?;
        }
    }
    Ok([rgba.width(), rgba.height()])
}

pub fn set_files(v: &Value) -> Result<Vec<String>, String> {
    let raw_list = validate_file_list(v)?;
    let mut normalized = Vec::with_capacity(raw_list.len());
    for raw in raw_list {
        let p = Path::new(&raw);
        if !p.is_absolute() {
            return Err(format!("files entry must be an absolute path: {raw}"));
        }
        let canonical: PathBuf = std::fs::canonicalize(p)
            .map_err(|e| format!("files entry does not exist ({raw}): {e}"))?;
        if !canonical.exists() {
            return Err(format!("files entry does not exist: {raw}"));
        }
        normalized.push(strip_verbatim_prefix(&canonical.to_string_lossy()));
    }
    let payload = encode_dropfiles(&normalized);
    let _open = Open::new()?;
    unsafe {
        if EmptyClipboard() == 0 {
            return Err("Clipboard clear failed".into());
        }
        put(CF_HDROP, &payload)?;
    }
    Ok(normalized)
}

pub struct Snapshot(Vec<(u32, Vec<u8>)>);
impl Snapshot {
    pub fn save_and_set(text: &str) -> Result<Self, String> {
        let _open = Open::new()?;
        unsafe {
            let mut formats = vec![];
            let mut id = 0;
            loop {
                id = EnumClipboardFormats(id);
                if id == 0 {
                    break;
                }
                let data = bytes(id)?.ok_or("Clipboard format disappeared")?;
                formats.push((id, data));
            }
            if EmptyClipboard() == 0 {
                return Err("Clipboard clear failed".into());
            }
            if let Err(error) = put(CF_UNICODETEXT, &encoded(text)) {
                for (f, b) in &formats {
                    let _ = put(*f, b);
                }
                return Err(error);
            }
            Ok(Self(formats))
        }
    }
    pub fn restore_if_unchanged(self, text: &str) -> Result<(), String> {
        let _open = Open::new()?;
        unsafe {
            if text_open()?.as_deref() != Some(text) {
                return Ok(());
            }
            if EmptyClipboard() == 0 {
                return Err("OUTCOME_UNKNOWN: clipboard restoration failed".into());
            }
            for (f, b) in self.0 {
                put(f, &b)
                    .map_err(|e| format!("OUTCOME_UNKNOWN: clipboard restoration failed: {e}"))?;
            }
            Ok(())
        }
    }
}
