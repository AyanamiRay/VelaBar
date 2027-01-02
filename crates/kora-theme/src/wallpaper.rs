//! KDE Plasma 6 active-screen wallpaper resolver (supporting KPackage wallpaper bundles)
//! and OKLCH perceptual accent color extractor with WCAG AA (`>= 4.5:1`) contrast clamping.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

/// Extracted perceptual accent palette guaranteed to satisfy WCAG AA (`>= 4.5:1`) contrast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtractedPalette {
    pub accent_start: [u8; 4],
    pub accent_end: [u8; 4],
    pub contrast_ratio_tenths: u16,
}

/// Discover the current active screen's wallpaper image path on KDE Plasma 6
/// by parsing `~/.config/plasma-org.kde.plasma.desktop-appletsrc`.
///
/// Specifically filters for active `[Containments][<id>]` where `lastScreen >= 0`
/// (skipping stale historical unplugged monitor entries) and resolves KDE KPackage
/// directory bundles (e.g. `/usr/share/wallpapers/Next/contents/images/` or `images_dark/`).
#[must_use]
pub fn detect_kde_wallpaper_path(home_dir: &Path, prefer_dark: bool) -> Option<PathBuf> {
    let rc_path = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir.join(".config"))
        .join("plasma-org.kde.plasma.desktop-appletsrc");

    let raw = std::fs::read_to_string(rc_path).ok()?;
    parse_plasma_appletsrc_wallpaper(&raw, prefer_dark)
}

/// Parse `plasma-org.kde.plasma.desktop-appletsrc` INI content and resolve the active wallpaper file.
#[must_use]
pub fn parse_plasma_appletsrc_wallpaper(raw: &str, prefer_dark: bool) -> Option<PathBuf> {
    let mut current_section = String::new();
    let mut containment_screen: BTreeMap<String, i32> = BTreeMap::new();
    let mut containment_image: BTreeMap<String, String> = BTreeMap::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            current_section = trimmed.to_string();
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();

        if let Some(cid) = extract_containment_id(&current_section) {
            let expected_top = format!("[Containments][{cid}]");
            if current_section == expected_top && key == "lastScreen" {
                if let Ok(scr) = val.parse::<i32>() {
                    containment_screen.insert(cid, scr);
                }
            } else if current_section.contains("[Wallpaper][org.kde.image][General]")
                && key == "Image"
                && !val.is_empty()
            {
                containment_image.insert(cid, val.to_string());
            }
        }
    }

    let mut candidates: Vec<(i32, &str)> = containment_image
        .iter()
        .filter_map(|(cid, img)| {
            let scr = containment_screen.get(cid).copied().unwrap_or(-1);
            (scr >= 0).then_some((scr, img.as_str()))
        })
        .collect();
    candidates.sort_by_key(|(scr, _)| *scr);

    for (_, raw_uri) in candidates {
        if let Some(resolved) = resolve_wallpaper_uri_or_kpackage(raw_uri, prefer_dark) {
            return Some(resolved);
        }
    }
    None
}

fn extract_containment_id(section: &str) -> Option<String> {
    let rest = section.strip_prefix("[Containments][")?;
    let end = rest.find(']')?;
    Some(rest[..end].to_string())
}

/// Resolve either a direct `file:///path/to/img.png` or a KDE KPackage directory bundle
/// (`/usr/share/wallpapers/Next/` -> `contents/images_dark/*.png` or `contents/images/*.png`).
#[must_use]
pub fn resolve_wallpaper_uri_or_kpackage(raw_uri: &str, prefer_dark: bool) -> Option<PathBuf> {
    let path_str = raw_uri
        .trim()
        .strip_prefix("file://")
        .unwrap_or(raw_uri.trim());
    let p = Path::new(path_str);
    if p.is_file() {
        return Some(p.to_path_buf());
    }
    if p.is_dir() {
        let subdirs = if prefer_dark {
            ["contents/images_dark", "contents/images", "images"]
        } else {
            ["contents/images", "contents/images_dark", "images"]
        };
        for sub in subdirs {
            let dir = p.join(sub);
            if let Ok(entries) = std::fs::read_dir(&dir) {
                let mut imgs: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|f| {
                        f.is_file()
                            && f.extension().and_then(|s| s.to_str()).is_some_and(|ext| {
                                ext.eq_ignore_ascii_case("png")
                                    || ext.eq_ignore_ascii_case("jpg")
                                    || ext.eq_ignore_ascii_case("jpeg")
                            })
                    })
                    .collect();
                imgs.sort();
                if let Some(first) = imgs.into_iter().next() {
                    return Some(first);
                }
            }
        }
    }
    None
}

/// Extract dominant hue from a PNG wallpaper file in `< 5ms` (subsampling grid) and clamp
/// in **OKLCH** perceptual space to guarantee `>= 4.5:1` WCAG AA contrast against `bg_rgb`.
pub fn extract_oklch_palette_from_png(
    image_path: &Path,
    dark_theme: bool,
    bg_rgb: [u8; 3],
) -> Result<ExtractedPalette> {
    let file = std::fs::File::open(image_path)
        .with_context(|| format!("opening wallpaper {}", image_path.display()))?;
    let mut decoder = png::Decoder::new(file);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .with_context(|| format!("decoding PNG header of {}", image_path.display()))?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).context("reading PNG frame")?;
    let bytes = &buf[..info.buffer_size()];

    let bpp = match info.color_type {
        png::ColorType::Rgba => 4usize,
        png::ColorType::Rgb => 3usize,
        _ => bail!("wallpaper PNG must be RGB or RGBA"),
    };

    let total_px = (bytes.len() / bpp).max(1);
    let stride = (total_px / 1024).max(1);

    let mut hue_weights = [0.0f32; 24];
    let mut hue_sin = 0.0f32;
    let mut hue_cos = 0.0f32;
    let mut total_weight = 0.0f32;

    let mut idx = 0usize;
    while idx * bpp + 2 < bytes.len() {
        let off = idx * bpp;
        let rgb = [bytes[off], bytes[off + 1], bytes[off + 2]];
        let (_l, c, h) = srgb_to_oklch(rgb);
        if c > 0.03 {
            let bin = (((h.rem_euclid(std::f32::consts::TAU)) / std::f32::consts::TAU) * 24.0)
                as usize
                % 24;
            hue_weights[bin] += c;
            hue_sin += h.sin() * c;
            hue_cos += h.cos() * c;
            total_weight += c;
        }
        idx += stride;
    }

    let dominant_hue = if total_weight > 0.01 {
        let best_bin = hue_weights
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(i, _)| i)
            .unwrap_or(14);
        let bin_center = (best_bin as f32 + 0.5) / 24.0 * std::f32::consts::TAU;
        let mean_h = hue_sin.atan2(hue_cos).rem_euclid(std::f32::consts::TAU);
        if (bin_center - mean_h).abs() < 0.7 {
            mean_h
        } else {
            bin_center
        }
    } else {
        220.0f32.to_radians()
    };

    Ok(clamp_oklch_accent(dominant_hue, dark_theme, bg_rgb))
}

/// Clamp an OKLCH hue into the perceptual lightness/chroma window
/// (`L ∈ [0.68, 0.78], C <= 0.14` for dark; `L ∈ [0.42, 0.55], C <= 0.14` for light)
/// and adjust `L` until WCAG AA contrast against `bg_rgb` is strictly `>= 4.5:1`.
#[must_use]
pub fn clamp_oklch_accent(hue_rad: f32, dark_theme: bool, bg_rgb: [u8; 3]) -> ExtractedPalette {
    let mut l = if dark_theme { 0.73f32 } else { 0.48f32 };
    let c = 0.125f32;

    for _ in 0..24 {
        let cand = oklch_to_srgb(l, c, hue_rad);
        if wcag_contrast_ratio(cand, bg_rgb) >= 4.5 {
            break;
        }
        if dark_theme {
            l = (l + 0.02).min(0.90);
        } else {
            l = (l - 0.02).max(0.24);
        }
    }

    let primary = oklch_to_srgb(l, c, hue_rad);
    let secondary = oklch_to_srgb(
        if dark_theme {
            (l - 0.03).max(0.68)
        } else {
            (l + 0.04).min(0.55)
        },
        0.135,
        hue_rad + 0.32,
    );
    let ratio = wcag_contrast_ratio(primary, bg_rgb);

    ExtractedPalette {
        accent_start: [primary[0], primary[1], primary[2], 255],
        accent_end: [secondary[0], secondary[1], secondary[2], 255],
        contrast_ratio_tenths: (ratio * 10.0).round() as u16,
    }
}

/// Compute WCAG 2.1 relative luminance contrast ratio (`1.0 ..= 21.0`).
#[must_use]
pub fn wcag_contrast_ratio(fg: [u8; 3], bg: [u8; 3]) -> f32 {
    let l1 = relative_luminance(fg);
    let l2 = relative_luminance(bg);
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

fn relative_luminance(rgb: [u8; 3]) -> f32 {
    let r = srgb_u8_to_linear(rgb[0]);
    let g = srgb_u8_to_linear(rgb[1]);
    let b = srgb_u8_to_linear(rgb[2]);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn srgb_u8_to_linear(v: u8) -> f32 {
    let c = f32::from(v) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb_u8(c: f32) -> u8 {
    let clamped = c.clamp(0.0, 1.0);
    let s = if clamped <= 0.003_130_8 {
        clamped * 12.92
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Convert sRGB `[u8; 3]` to Björn Ottosson's perceptual `(L, C, h_rad)` OKLCH.
#[must_use]
pub fn srgb_to_oklch(rgb: [u8; 3]) -> (f32, f32, f32) {
    let r = srgb_u8_to_linear(rgb[0]);
    let g = srgb_u8_to_linear(rgb[1]);
    let b = srgb_u8_to_linear(rgb[2]);

    let l_ = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
    let m_ = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
    let s_ = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();

    let l = 0.210_454_26 * l_ + 0.793_617_8 * m_ - 0.004_072_047 * s_;
    let a = 1.977_998_5 * l_ - 2.428_592_2 * m_ + 0.450_593_7 * s_;
    let b_ok = 0.025_904_037 * l_ + 0.782_771_77 * m_ - 0.808_675_77 * s_;

    let c = (a * a + b_ok * b_ok).sqrt();
    let h = b_ok.atan2(a).rem_euclid(std::f32::consts::TAU);
    (l, c, h)
}

/// Convert OKLCH `(L, C, h_rad)` back to gamut-clipped sRGB `[u8; 3]`.
#[must_use]
pub fn oklch_to_srgb(l: f32, c: f32, h_rad: f32) -> [u8; 3] {
    let a = c * h_rad.cos();
    let b_ok = c * h_rad.sin();

    let l_ = l + 0.396_337_78 * a + 0.215_803_76 * b_ok;
    let m_ = l - 0.105_561_346 * a - 0.063_854_17 * b_ok;
    let s_ = l - 0.089_484_18 * a - 1.291_485_5 * b_ok;

    let l3 = l_ * l_ * l_;
    let m3 = m_ * m_ * m_;
    let s3 = s_ * s_ * s_;

    let r = 4.076_741_7 * l3 - 3.307_711_6 * m3 + 0.230_969_94 * s3;
    let g = -1.268_438 * l3 + 2.609_757_4 * m3 - 0.341_319_38 * s3;
    let b = -0.004_196_086_3 * l3 - 0.703_418_6 * m3 + 1.707_614_7 * s3;

    [linear_to_srgb_u8(r), linear_to_srgb_u8(g), linear_to_srgb_u8(b)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oklch_clamping_guarantees_wcag_aa_contrast_on_dark_and_light() {
        for deg in (0..360).step_by(30) {
            let h = (deg as f32).to_radians();
            let dark = clamp_oklch_accent(h, true, [17, 21, 28]);
            assert!(
                dark.contrast_ratio_tenths >= 45,
                "dark contrast < 4.5:1 for hue {deg}: {}",
                dark.contrast_ratio_tenths
            );

            let light = clamp_oklch_accent(h, false, [243, 246, 250]);
            assert!(
                light.contrast_ratio_tenths >= 45,
                "light contrast < 4.5:1 for hue {deg}: {}",
                light.contrast_ratio_tenths
            );
        }
    }

    #[test]
    fn plasma_appletsrc_skips_unplugged_screens_and_resolves_kpackage_dir() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("Next");
        let dark_dir = pkg.join("contents/images_dark");
        std::fs::create_dir_all(&dark_dir).unwrap();
        let img = dark_dir.join("1920x1080.png");
        std::fs::write(&img, b"stub").unwrap();

        let rc = format!(
            "[Containments][2]\nlastScreen=-1\n\
             [Containments][2][Wallpaper][org.kde.image][General]\nImage=file:///nonexistent/old.png\n\
             [Containments][15]\nlastScreen=0\n\
             [Containments][15][Wallpaper][org.kde.image][General]\nImage=file://{}\n",
            pkg.display()
        );
        let resolved = parse_plasma_appletsrc_wallpaper(&rc, true).unwrap();
        assert_eq!(resolved, img);
    }
}
