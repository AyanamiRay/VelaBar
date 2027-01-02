//! Cross-process read-only `mmap` Icon Atlas (`$XDG_CACHE_HOME/kora/icons.atlas`),
//! atomic `rename(2)` anti-`SIGBUS` writer, PNG + lightweight SVG rasterizer, and
//! deterministic geometric Identicon avatars.
//!
//! Anti-`SIGBUS` discipline:
//! - Writers ALWAYS create `icons.atlas.tmp.<pid>`, write the complete immutable image,
//!   `fsync`, and atomically swap via `rename(2)` — NEVER truncating or writing in place!
//! - Existing `mmap` readers continue reading their old inode safely until they receive
//!   `BusMessage::AtlasUpdated { generation }` and re-open the new inode.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use kora_sys::ReadOnlyMmap;

pub const MAX_ICON_DIM: u32 = 28;
pub const MAX_LRU_ICONS: usize = 64;
const ATLAS_MAGIC: &[u8; 4] = b"KICO";
const ATLAS_VERSION: u32 = 1;

/// Premultiplied `ARGB8888` (`[B, G, R, A]` Wayland native byte order) icon bitmap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaIcon {
    pub width: u32,
    pub height: u32,
    pub premul_bgra: Vec<u8>,
}

impl RgbaIcon {
    #[must_use]
    pub fn from_premul_bgra_downsampled(
        width: u32,
        height: u32,
        premul_bgra: Vec<u8>,
        max_dim: u32,
    ) -> Option<Self> {
        let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        if width == 0 || height == 0 || premul_bgra.len() != expected {
            return None;
        }
        if width <= max_dim && height <= max_dim {
            return Some(Self {
                width,
                height,
                premul_bgra,
            });
        }
        let scale = (max_dim as f32 / width.max(height) as f32).min(1.0);
        let dst_w = ((width as f32 * scale).round() as u32).max(1);
        let dst_h = ((height as f32 * scale).round() as u32).max(1);
        let scaled = downsample_box(&premul_bgra, width, height, dst_w, dst_h);
        Some(Self {
            width: dst_w,
            height: dst_h,
            premul_bgra: scaled,
        })
    }
}

/// Immutable memory-mapped shared icon atlas readable simultaneously by `KoraBar`,
/// `KoraLaunch`, and `KoraNotify` with zero per-process RSS duplication.
pub struct SharedIconAtlas {
    mmap: ReadOnlyMmap,
    generation: u64,
    index: HashMap<String, (u32, u32, usize, usize)>,
}

impl SharedIconAtlas {
    /// Atomically write a brand-new `icons.atlas` using `tmp.<pid>` + `sync_all` + `rename(2)`
    /// so concurrent `mmap` readers never suffer `SIGBUS`.
    pub fn write_atomic(
        atlas_path: &Path,
        generation: u64,
        icons: &[(String, RgbaIcon)],
    ) -> Result<()> {
        if let Some(parent) = atlas_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut buf = Vec::with_capacity(4096 + icons.len() * 2048);
        buf.extend_from_slice(ATLAS_MAGIC);
        buf.extend_from_slice(&ATLAS_VERSION.to_le_bytes());
        buf.extend_from_slice(&generation.to_le_bytes());
        buf.extend_from_slice(&(icons.len() as u32).to_le_bytes());

        for (name, icon) in icons {
            let nb = name.as_bytes();
            let nb_len = nb.len().min(u16::MAX as usize) as u16;
            buf.extend_from_slice(&nb_len.to_le_bytes());
            buf.extend_from_slice(&nb[..usize::from(nb_len)]);
            buf.extend_from_slice(&(icon.width as u16).to_le_bytes());
            buf.extend_from_slice(&(icon.height as u16).to_le_bytes());
            buf.extend_from_slice(&(icon.premul_bgra.len() as u32).to_le_bytes());
            buf.extend_from_slice(&icon.premul_bgra);
        }

        let tmp_path = atlas_path.with_extension(format!("atlas.tmp.{}", std::process::id()));
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp_path)
                .with_context(|| format!("creating temp atlas {}", tmp_path.display()))?;
            f.write_all(&buf)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp_path, atlas_path)
            .with_context(|| format!("atomically replacing {}", atlas_path.display()))?;
        Ok(())
    }

    /// Open and index a read-only `mmap` view of `icons.atlas`.
    pub fn open(atlas_path: &Path) -> Result<Self> {
        let mmap = ReadOnlyMmap::open(atlas_path)?;
        let bytes = mmap.as_bytes();
        if bytes.len() < 20 || &bytes[0..4] != ATLAS_MAGIC {
            bail!("invalid Kora icon atlas header");
        }
        let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        if version != ATLAS_VERSION {
            bail!("unsupported icon atlas version {version}");
        }
        let generation = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let count = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;

        let mut index = HashMap::with_capacity(count.min(2048));
        let mut cursor = 20usize;
        for _ in 0..count {
            if cursor + 2 > bytes.len() {
                break;
            }
            let name_len = u16::from_le_bytes([bytes[cursor], bytes[cursor + 1]]) as usize;
            cursor += 2;
            if cursor + name_len + 8 > bytes.len() {
                break;
            }
            let name = String::from_utf8_lossy(&bytes[cursor..cursor + name_len]).into_owned();
            cursor += name_len;
            let w = u16::from_le_bytes([bytes[cursor], bytes[cursor + 1]]) as u32;
            let h = u16::from_le_bytes([bytes[cursor + 2], bytes[cursor + 3]]) as u32;
            let data_len = u32::from_le_bytes(bytes[cursor + 4..cursor + 8].try_into().unwrap()) as usize;
            cursor += 8;
            if cursor + data_len > bytes.len() {
                break;
            }
            index.insert(name, (w, h, cursor, data_len));
            cursor += data_len;
        }

        Ok(Self {
            mmap,
            generation,
            index,
        })
    }

    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Zero-copy slice lookup inside the `mmap`'d `icons.atlas`.
    #[must_use]
    pub fn get_slice(&self, name: &str) -> Option<(u32, u32, &[u8])> {
        let &(w, h, off, len) = self.index.get(name)?;
        let bytes = self.mmap.as_bytes();
        Some((w, h, &bytes[off..off + len]))
    }

    /// Copy an icon out as an `Arc<RgbaIcon>` for uniform rendering.
    #[must_use]
    pub fn get_icon(&self, name: &str) -> Option<Arc<RgbaIcon>> {
        let (w, h, slice) = self.get_slice(name)?;
        Some(Arc::new(RgbaIcon {
            width: w,
            height: h,
            premul_bgra: slice.to_vec(),
        }))
    }
}

/// Bounded 64-entry RAM LRU backed optionally by a shared `mmap` `icons.atlas` and PNG/SVG fallback.
pub struct IconLruCache {
    capacity: usize,
    shared: Option<SharedIconAtlas>,
    entries: VecDeque<(String, Arc<RgbaIcon>)>,
}

impl IconLruCache {
    #[must_use]
    pub fn new(capacity: usize, atlas_path: Option<&Path>) -> Self {
        let shared = atlas_path.and_then(|p| SharedIconAtlas::open(p).ok());
        Self {
            capacity: capacity.clamp(8, MAX_LRU_ICONS),
            shared,
            entries: VecDeque::with_capacity(capacity.clamp(8, MAX_LRU_ICONS)),
        }
    }

    /// Reload the `mmap` handle after receiving `BusMessage::AtlasUpdated`.
    pub fn reload_atlas(&mut self, atlas_path: &Path) {
        self.shared = SharedIconAtlas::open(atlas_path).ok();
        self.entries.clear();
    }

    /// Resolve `icon_name` from RAM LRU -> shared `icons.atlas` -> filesystem PNG/SVG -> Identicon.
    pub fn get_or_load(&mut self, icon_name: &str, fallback_rgb: [u8; 3]) -> Arc<RgbaIcon> {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == icon_name) {
            if let Some(item) = self.entries.remove(pos) {
                let icon = Arc::clone(&item.1);
                self.entries.push_front(item);
                return icon;
            }
        }

        if let Some(shared) = &self.shared {
            if let Some(icon) = shared.get_icon(icon_name) {
                self.insert(icon_name.to_string(), Arc::clone(&icon));
                return icon;
            }
        }

        let mut did_svg = false;
        let loaded = resolve_icon_file(icon_name)
            .and_then(|p| {
                let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
                if ext.eq_ignore_ascii_case("png") {
                    decode_png_icon(&p, MAX_ICON_DIM)
                } else if ext.eq_ignore_ascii_case("svg") {
                    did_svg = true;
                    rasterize_svg_icon(&p, MAX_ICON_DIM, fallback_rgb)
                } else {
                    None
                }
            })
            .unwrap_or_else(|| generate_identicon(icon_name, MAX_ICON_DIM, fallback_rgb));

        if did_svg {
            kora_sys::trim_allocator();
        }
        self.insert(icon_name.to_string(), Arc::clone(&loaded));
        loaded
    }

    pub fn insert(&mut self, key: String, val: Arc<RgbaIcon>) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(pos);
        }
        if self.entries.len() >= self.capacity {
            self.entries.pop_back();
        }
        self.entries.push_front((key, val));
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Search standard Freedesktop icon themes (Breeze, Papirus, hicolor, pixmaps) for an icon file.
#[must_use]
pub fn resolve_icon_file(icon_name: &str) -> Option<PathBuf> {
    let trimmed = icon_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let direct = Path::new(trimmed);
    if direct.is_absolute() && direct.is_file() {
        return Some(direct.to_path_buf());
    }
    let bases = [
        "/usr/share/icons/breeze-dark/apps/32",
        "/usr/share/icons/breeze/apps/32",
        "/usr/share/icons/Papirus-Dark/32x32/apps",
        "/usr/share/icons/hicolor/48x48/apps",
        "/usr/share/icons/hicolor/32x32/apps",
        "/usr/share/icons/hicolor/scalable/apps",
        "/usr/share/pixmaps",
    ];
    for base in bases {
        for ext in ["png", "svg"] {
            let cand = Path::new(base).join(format!("{trimmed}.{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn downsample_box(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut dst = vec![0u8; (dw * dh * 4) as usize];
    let x_ratio = sw as f32 / dw as f32;
    let y_ratio = sh as f32 / dh as f32;

    for dy in 0..dh {
        let sy0 = ((dy as f32 * y_ratio).floor() as u32).min(sh - 1);
        let sy1 = (((dy + 1) as f32 * y_ratio).ceil() as u32).clamp(sy0 + 1, sh);
        for dx in 0..dw {
            let sx0 = ((dx as f32 * x_ratio).floor() as u32).min(sw - 1);
            let sx1 = (((dx + 1) as f32 * x_ratio).ceil() as u32).clamp(sx0 + 1, sw);
            let (mut c0, mut c1, mut c2, mut c3, mut count) = (0u32, 0u32, 0u32, 0u32, 0u32);
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let off = ((sy * sw + sx) * 4) as usize;
                    c0 += u32::from(src[off]);
                    c1 += u32::from(src[off + 1]);
                    c2 += u32::from(src[off + 2]);
                    c3 += u32::from(src[off + 3]);
                    count += 1;
                }
            }
            let count = count.max(1);
            let doff = ((dy * dw + dx) * 4) as usize;
            dst[doff] = ((c0 + count / 2) / count) as u8;
            dst[doff + 1] = ((c1 + count / 2) / count) as u8;
            dst[doff + 2] = ((c2 + count / 2) / count) as u8;
            dst[doff + 3] = ((c3 + count / 2) / count) as u8;
        }
    }
    dst
}

/// Decode a PNG icon into premultiplied Wayland `BGRA` downsampled to `max_dim`.
#[must_use]
pub fn decode_png_icon(path: &Path, max_dim: u32) -> Option<Arc<RgbaIcon>> {
    let file = std::fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(file);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let (w, h) = (info.width, info.height);
    let mut premul_bgra =
        Vec::with_capacity((w as usize).saturating_mul(h as usize).saturating_mul(4));

    match info.color_type {
        png::ColorType::Rgba => {
            for px in bytes.as_chunks::<4>().0 {
                let a = u16::from(px[3]);
                premul_bgra.push(((u16::from(px[2]) * a + 127) / 255) as u8);
                premul_bgra.push(((u16::from(px[1]) * a + 127) / 255) as u8);
                premul_bgra.push(((u16::from(px[0]) * a + 127) / 255) as u8);
                premul_bgra.push(px[3]);
            }
        }
        png::ColorType::Rgb => {
            for px in bytes.as_chunks::<3>().0 {
                premul_bgra.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for px in bytes.as_chunks::<2>().0 {
                let a = u16::from(px[1]);
                let v = ((u16::from(px[0]) * a + 127) / 255) as u8;
                premul_bgra.extend_from_slice(&[v, v, v, px[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in bytes {
                premul_bgra.extend_from_slice(&[g, g, g, 255]);
            }
        }
        _ => return None,
    }
    RgbaIcon::from_premul_bgra_downsampled(w, h, premul_bgra, max_dim).map(Arc::new)
}

/// Lightweight zero-C-dep SVG icon rasterizer for Breeze / Papirus / symbolic `.svg` files.
#[must_use]
pub fn rasterize_svg_icon(path: &Path, dim: u32, fallback_rgb: [u8; 3]) -> Option<Arc<RgbaIcon>> {
    let raw = std::fs::read_to_string(path).ok()?;
    let ss = (dim * 2).max(16);
    let mut hi_bgra = vec![0u8; (ss * ss * 4) as usize];
    let (vb_w, vb_h) = parse_svg_viewbox(&raw).unwrap_or((24.0, 24.0));
    let sx = ss as f32 / vb_w.max(1.0);
    let sy = ss as f32 / vb_h.max(1.0);
    let mut drew_any = false;

    for tag in raw.split('<').skip(1) {
        let Some(end_idx) = tag.find('>') else {
            continue;
        };
        let elem = &tag[..end_idx];
        let color = extract_svg_color(elem).unwrap_or(fallback_rgb);
        let bgra = [color[2], color[1], color[0], 255u8];

        if elem.starts_with("rect ") {
            let x = attr_f32(elem, "x").unwrap_or(0.0) * sx;
            let y = attr_f32(elem, "y").unwrap_or(0.0) * sy;
            let w = attr_f32(elem, "width").unwrap_or(0.0) * sx;
            let h = attr_f32(elem, "height").unwrap_or(0.0) * sy;
            if w >= 1.0 && h >= 1.0 {
                fill_rect_bgra(&mut hi_bgra, ss, x as i32, y as i32, w as i32, h as i32, bgra);
                drew_any = true;
            }
        } else if elem.starts_with("circle ") {
            let cx = attr_f32(elem, "cx").unwrap_or(vb_w * 0.5) * sx;
            let cy = attr_f32(elem, "cy").unwrap_or(vb_h * 0.5) * sy;
            let r = attr_f32(elem, "r").unwrap_or(0.0) * sx.min(sy);
            if r >= 1.0 {
                fill_circle_bgra(&mut hi_bgra, ss, cx, cy, r, bgra);
                drew_any = true;
            }
        } else if elem.starts_with("path ") {
            if let Some(d) = extract_xml_attr(elem, "d") {
                if stroke_svg_path(&mut hi_bgra, ss, d, sx, sy, bgra) {
                    drew_any = true;
                }
            }
        }
    }

    if !drew_any {
        return Some(generate_identicon(
            path.file_stem().and_then(|s| s.to_str()).unwrap_or("app"),
            dim,
            fallback_rgb,
        ));
    }

    RgbaIcon::from_premul_bgra_downsampled(ss, ss, hi_bgra, dim).map(Arc::new)
}

/// Generate a crisp deterministic 5×5 symmetric geometric Identicon avatar.
#[must_use]
pub fn generate_identicon(seed: &str, dim: u32, accent_rgb: [u8; 3]) -> Arc<RgbaIcon> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    seed.hash(&mut hasher);
    let bits = hasher.finish();

    let d = dim.max(16);
    let mut bgra = vec![0u8; (d * d * 4) as usize];
    let cell = (d / 7).max(2);
    let pad = (d - cell * 5) / 2;

    let r = ((u16::from(accent_rgb[0]) + ((bits & 0x3F) as u16)) / 2).clamp(70, 240) as u8;
    let g = ((u16::from(accent_rgb[1]) + (((bits >> 8) & 0x7F) as u16)) / 2).clamp(80, 240) as u8;
    let b = ((u16::from(accent_rgb[2]) + (((bits >> 16) & 0x7F) as u16)) / 2).clamp(90, 245) as u8;
    let fg = [b, g, r, 245u8];
    let bg = [b / 5, g / 5, r / 5, 180u8];

    fill_rect_bgra(&mut bgra, d, 1, 1, d as i32 - 2, d as i32 - 2, bg);

    for gy in 0..5u32 {
        for gx in 0..3u32 {
            let bit_idx = gy * 3 + gx;
            if ((bits >> bit_idx) & 1) == 1 {
                let x0 = (pad + gx * cell) as i32;
                let xm = (pad + (4 - gx) * cell) as i32;
                let y0 = (pad + gy * cell) as i32;
                fill_rect_bgra(&mut bgra, d, x0, y0, cell as i32, cell as i32, fg);
                fill_rect_bgra(&mut bgra, d, xm, y0, cell as i32, cell as i32, fg);
            }
        }
    }

    Arc::new(RgbaIcon {
        width: d,
        height: d,
        premul_bgra: bgra,
    })
}

fn parse_svg_viewbox(raw: &str) -> Option<(f32, f32)> {
    let idx = raw.find("viewBox=")?;
    let rest = &raw[idx + 8..];
    let q = rest.chars().next()?;
    if matches!(q, '"' | '\'') {
        let val = rest[1..].split(q).next()?;
        let nums: Vec<f32> = val
            .split([',', ' '])
            .filter_map(|t| t.trim().parse().ok())
            .collect();
        if nums.len() == 4 && nums[2] > 0.0 && nums[3] > 0.0 {
            return Some((nums[2], nums[3]));
        }
    }
    None
}

fn extract_xml_attr<'a>(elem: &'a str, name: &str) -> Option<&'a str> {
    let pat = format!("{name}=");
    let pos = elem.find(&pat)?;
    let rest = &elem[pos + pat.len()..];
    let q = rest.chars().next()?;
    if !matches!(q, '"' | '\'') {
        return None;
    }
    rest[1..].split(q).next()
}

fn attr_f32(elem: &str, name: &str) -> Option<f32> {
    extract_xml_attr(elem, name)?
        .trim_end_matches("px")
        .parse()
        .ok()
}

fn extract_svg_color(elem: &str) -> Option<[u8; 3]> {
    for key in ["fill", "stroke"] {
        if let Some(val) = extract_xml_attr(elem, key) {
            if let Some(hex) = val.strip_prefix('#') {
                if hex.len() == 6 {
                    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                    return Some([r, g, b]);
                }
            }
        }
    }
    None
}

fn fill_rect_bgra(buf: &mut [u8], dim: u32, x: i32, y: i32, w: i32, h: i32, bgra: [u8; 4]) {
    let x0 = x.clamp(0, dim as i32) as u32;
    let y0 = y.clamp(0, dim as i32) as u32;
    let x1 = (x + w).clamp(0, dim as i32) as u32;
    let y1 = (y + h).clamp(0, dim as i32) as u32;
    for py in y0..y1 {
        for px in x0..x1 {
            let off = ((py * dim + px) * 4) as usize;
            buf[off..off + 4].copy_from_slice(&bgra);
        }
    }
}

fn fill_circle_bgra(buf: &mut [u8], dim: u32, cx: f32, cy: f32, r: f32, bgra: [u8; 4]) {
    let r2 = r * r;
    for py in 0..dim {
        for px in 0..dim {
            let dx = px as f32 + 0.5 - cx;
            let dy = py as f32 + 0.5 - cy;
            if dx * dx + dy * dy <= r2 {
                let off = ((py * dim + px) * 4) as usize;
                buf[off..off + 4].copy_from_slice(&bgra);
            }
        }
    }
}

fn stroke_svg_path(
    buf: &mut [u8],
    dim: u32,
    d: &str,
    sx: f32,
    sy: f32,
    bgra: [u8; 4],
) -> bool {
    let mut cur = (0.0f32, 0.0f32);
    let mut start = (0.0f32, 0.0f32);
    let mut cmd = 'M';
    let mut drew = false;
    let mut tokens: Vec<Result<char, f32>> = Vec::new();
    let mut num = String::new();
    let push_num = |num: &mut String, tokens: &mut Vec<Result<char, f32>>| {
        if !num.is_empty() {
            if let Ok(v) = num.parse::<f32>() {
                tokens.push(Err(v));
            }
            num.clear();
        }
    };

    for ch in d.chars() {
        if ch.is_ascii_alphabetic() {
            push_num(&mut num, &mut tokens);
            tokens.push(Ok(ch));
        } else if matches!(ch, ',' | ' ' | '\t' | '\n' | '\r') {
            push_num(&mut num, &mut tokens);
        } else if ch == '-' && !num.is_empty() && !num.ends_with(['e', 'E']) {
            push_num(&mut num, &mut tokens);
            num.push(ch);
        } else {
            num.push(ch);
        }
    }
    push_num(&mut num, &mut tokens);

    let mut i = 0;
    while i < tokens.len() {
        match tokens[i] {
            Ok(c) => {
                cmd = c;
                i += 1;
                if matches!(cmd, 'Z' | 'z') {
                    draw_thick_line(buf, dim, cur, start, bgra);
                    cur = start;
                    drew = true;
                }
            }
            Err(_) => {
                let take = |idx: &mut usize| -> Option<f32> {
                    if let Some(Err(v)) = tokens.get(*idx) {
                        *idx += 1;
                        Some(*v)
                    } else {
                        None
                    }
                };
                match cmd {
                    'M' => {
                        let (Some(x), Some(y)) = (take(&mut i), take(&mut i)) else {
                            break;
                        };
                        cur = (x * sx, y * sy);
                        start = cur;
                        cmd = 'L';
                        drew = true;
                    }
                    'L' => {
                        let (Some(x), Some(y)) = (take(&mut i), take(&mut i)) else {
                            break;
                        };
                        let next = (x * sx, y * sy);
                        draw_thick_line(buf, dim, cur, next, bgra);
                        cur = next;
                        drew = true;
                    }
                    'H' => {
                        let Some(x) = take(&mut i) else { break };
                        let next = (x * sx, cur.1);
                        draw_thick_line(buf, dim, cur, next, bgra);
                        cur = next;
                        drew = true;
                    }
                    'V' => {
                        let Some(y) = take(&mut i) else { break };
                        let next = (cur.0, y * sy);
                        draw_thick_line(buf, dim, cur, next, bgra);
                        cur = next;
                        drew = true;
                    }
                    _ => i += 1,
                }
            }
        }
    }
    drew
}

fn draw_thick_line(buf: &mut [u8], dim: u32, a: (f32, f32), b: (f32, f32), bgra: [u8; 4]) {
    let steps = ((b.0 - a.0).abs().max((b.1 - a.1).abs()).ceil() as i32).max(1);
    for s in 0..=steps {
        let t = s as f32 / steps as f32;
        let px = (a.0 + (b.0 - a.0) * t).round() as i32;
        let py = (a.1 + (b.1 - a.1) * t).round() as i32;
        fill_rect_bgra(buf, dim, px - 1, py - 1, 3, 3, bgra);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_icon_atlas_atomic_swap_and_mmap_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let atlas_path = dir.path().join("icons.atlas");
        let icon1 = (*generate_identicon("firefox", 24, [56, 189, 248])).clone();
        let icon2 = (*generate_identicon("kora-shell", 24, [129, 140, 248])).clone();

        SharedIconAtlas::write_atomic(
            &atlas_path,
            1,
            &[("firefox".into(), icon1.clone()), ("kora-shell".into(), icon2)],
        )
        .unwrap();

        let reader_v1 = SharedIconAtlas::open(&atlas_path).unwrap();
        assert_eq!(reader_v1.generation(), 1);
        assert_eq!(reader_v1.len(), 2);

        // Atomically swap to generation 2 while reader_v1 stays mapped (must not SIGBUS!)
        SharedIconAtlas::write_atomic(&atlas_path, 2, &[("firefox".into(), icon1.clone())]).unwrap();
        assert_eq!(
            reader_v1.get_slice("firefox").unwrap().2,
            icon1.premul_bgra.as_slice()
        );

        let reader_v2 = SharedIconAtlas::open(&atlas_path).unwrap();
        assert_eq!(reader_v2.generation(), 2);
        assert_eq!(reader_v2.len(), 1);
    }
}
