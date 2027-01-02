//! Versioned font path & TTC `face_index` cache (`$XDG_CACHE_HOME/kora/font_paths.cache`)
//! with read-only `mmap` loading.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use kora_sys::ReadOnlyMmap;
use serde::{Deserialize, Serialize};
use swash::{FontDataRef, StringId};

pub const FONT_CACHE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedFontEntry {
    pub path: PathBuf,
    pub face_index: u32,
    pub mtime_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FontPathsCache {
    pub schema_version: u32,
    pub preferred_family: String,
    pub primary: Option<CachedFontEntry>,
    pub cjk: Option<CachedFontEntry>,
    pub symbol: Option<CachedFontEntry>,
}

/// Memory-mapped font set (at most 3 mapped files: Primary + CJK SC + Symbol/Emoji).
pub struct MappedFontSet {
    pub primary: Option<(ReadOnlyMmap, u32)>,
    pub cjk: Option<(ReadOnlyMmap, u32)>,
    pub symbol: Option<(ReadOnlyMmap, u32)>,
}

impl MappedFontSet {
    /// Load or rebuild the versioned font cache and read-only `mmap` up to 3 font files.
    #[must_use]
    pub fn load_or_discover(cache_path: &Path, preferred_family: &str) -> Self {
        let cache = load_valid_cache(cache_path, preferred_family).unwrap_or_else(|| {
            let built = discover_system_fonts(preferred_family);
            let _ = save_cache(cache_path, &built);
            built
        });

        Self {
            primary: cache.primary.and_then(map_entry),
            cjk: cache.cjk.and_then(map_entry),
            symbol: cache.symbol.and_then(map_entry),
        }
    }

    #[must_use]
    pub fn empty() -> Self {
        Self {
            primary: None,
            cjk: None,
            symbol: None,
        }
    }

    #[must_use]
    pub fn loaded_count(&self) -> usize {
        usize::from(self.primary.is_some())
            + usize::from(self.cjk.is_some())
            + usize::from(self.symbol.is_some())
    }
}

fn map_entry(entry: CachedFontEntry) -> Option<(ReadOnlyMmap, u32)> {
    let mmap = ReadOnlyMmap::open(&entry.path).ok()?;
    let data = FontDataRef::new(mmap.as_bytes())?;
    if entry.face_index >= data.len() as u32 {
        return None;
    }
    Some((mmap, entry.face_index))
}

fn load_valid_cache(cache_path: &Path, preferred_family: &str) -> Option<FontPathsCache> {
    let raw = std::fs::read_to_string(cache_path).ok()?;
    let parsed: FontPathsCache = serde_json::from_str(&raw).ok()?;
    if parsed.schema_version != FONT_CACHE_SCHEMA_VERSION
        || parsed.preferred_family != preferred_family.trim()
    {
        return None;
    }
    let check = |opt: &Option<CachedFontEntry>| -> bool {
        match opt {
            None => true,
            Some(e) => file_mtime_secs(&e.path).is_some_and(|m| m == e.mtime_secs),
        }
    };
    if check(&parsed.primary) && check(&parsed.cjk) && check(&parsed.symbol) {
        Some(parsed)
    } else {
        None
    }
}

fn save_cache(cache_path: &Path, cache: &FontPathsCache) -> std::io::Result<()> {
    if let Some(parent) = cache_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(cache).map_err(std::io::Error::other)?;
    let tmp = cache_path.with_extension("cache.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, cache_path)
}

/// Discover primary Sans/Mono, Simplified Chinese (`SC`) CJK fallback, and Symbol/Emoji font.
#[must_use]
pub fn discover_system_fonts(preferred_family: &str) -> FontPathsCache {
    let mut all_files = Vec::new();
    for root in font_search_roots() {
        collect_font_files(&root, 0, &mut all_files);
    }

    let pref_lower = preferred_family.trim().to_ascii_lowercase();
    let mut primary: Option<(i32, CachedFontEntry)> = None;
    let mut cjk: Option<(i32, CachedFontEntry)> = None;
    let mut symbol: Option<(i32, CachedFontEntry)> = None;

    for path in &all_files {
        let Some(mtime_secs) = file_mtime_secs(path) else {
            continue;
        };
        let fname = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        let maybe_primary = (!pref_lower.is_empty() && fname.contains(&pref_lower))
            || fname.contains("inter")
            || fname.contains("notosans-regular")
            || fname.contains("dejavusans.ttf")
            || fname.contains("dejavusansmono.ttf")
            || fname.contains("liberation")
            || fname.contains("ubuntu")
            || fname.contains("cantarell")
            || fname.contains("jetbrainsmono");
        let maybe_cjk = fname.contains("cjk")
            || fname.contains("sc")
            || fname.contains("wqy")
            || fname.contains("wenquanyi")
            || fname.contains("droidsansfallback")
            || fname.contains("sourcehansans");
        let maybe_sym =
            fname.contains("emoji") || fname.contains("nerd") || fname.contains("symbols");

        if !maybe_primary && !maybe_cjk && !maybe_sym && !pref_lower.is_empty() {
            if !fname.ends_with(".ttf") && !fname.ends_with(".otf") {
                continue;
            }
        } else if !maybe_primary && !maybe_cjk && !maybe_sym {
            continue;
        }

        let Ok(mmap) = ReadOnlyMmap::open(path) else {
            continue;
        };
        let Some(data) = FontDataRef::new(mmap.as_bytes()) else {
            continue;
        };

        for idx in 0..data.len() {
            let Some(font) = data.get(idx) else {
                continue;
            };
            let family = localized_string(&font, StringId::Family).to_ascii_lowercase();
            let full = localized_string(&font, StringId::Full).to_ascii_lowercase();
            if full.contains("italic") || full.contains("oblique") {
                continue;
            }
            let entry = CachedFontEntry {
                path: path.clone(),
                face_index: idx as u32,
                mtime_secs,
            };

            let mut p_score = 0;
            if !pref_lower.is_empty() && (family == pref_lower || full.contains(&pref_lower)) {
                p_score = 1000;
            } else if family == "inter" || family == "noto sans" || family == "cantarell" {
                p_score = 500;
            } else if family == "dejavu sans" || family == "ubuntu" || family == "liberation sans" {
                p_score = 450;
            } else if family.contains("dejavu sans mono") || family.contains("jetbrains mono") {
                p_score = 400;
            }
            if p_score > 0 && (full.contains("regular") || !full.contains("bold")) {
                p_score += 20;
            }
            if p_score > 0 && primary.as_ref().is_none_or(|(best, _)| p_score > *best) {
                primary = Some((p_score, entry.clone()));
            }

            if maybe_cjk || family.contains("cjk") || family.contains("wenquanyi") {
                let mut c_score = 100;
                if family.ends_with(" sc") || full.contains(" cjk sc") || family.contains("hans") {
                    c_score = 900;
                } else if family.contains("wenquanyi") || family.contains("micro hei") {
                    c_score = 700;
                } else if family.ends_with(" jp") || family.ends_with(" kr") {
                    c_score = 50;
                }
                if full.contains("regular") || !full.contains("bold") {
                    c_score += 20;
                }
                if cjk.as_ref().is_none_or(|(best, _)| c_score > *best) {
                    cjk = Some((c_score, entry.clone()));
                }
            }

            if maybe_sym || family.contains("emoji") || family.contains("symbols") {
                let mut s_score = 100;
                if family.contains("nerd") || family.contains("symbols nerd") {
                    s_score = 800;
                } else if family.contains("noto color emoji") {
                    s_score = 700;
                }
                if symbol.as_ref().is_none_or(|(best, _)| s_score > *best) {
                    symbol = Some((s_score, entry));
                }
            }
        }
    }

    FontPathsCache {
        schema_version: FONT_CACHE_SCHEMA_VERSION,
        preferred_family: preferred_family.trim().to_string(),
        primary: primary.map(|(_, e)| e),
        cjk: cjk.map(|(_, e)| e),
        symbol: symbol.map(|(_, e)| e),
    }
}

fn localized_string(font: &swash::FontRef<'_>, id: StringId) -> String {
    font.localized_strings()
        .find_by_id(id, None)
        .map(|s| s.chars().collect())
        .unwrap_or_default()
}

fn font_search_roots() -> Vec<PathBuf> {
    let mut roots = vec![
        PathBuf::from("/usr/share/fonts"),
        PathBuf::from("/usr/local/share/fonts"),
    ];
    if let Some(data) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        roots.insert(0, PathBuf::from(data).join("fonts"));
    } else if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        roots.insert(0, PathBuf::from(&home).join(".local/share/fonts"));
        roots.push(PathBuf::from(home).join(".fonts"));
    }
    roots
}

fn collect_font_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 || out.len() >= 1024 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_font_files(&p, depth + 1, out);
        } else if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
            if matches!(
                ext.to_ascii_lowercase().as_str(),
                "ttf" | "otf" | "ttc" | "otc"
            ) {
                out.push(p);
            }
        }
    }
}

fn file_mtime_secs(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_cache_serializes_with_schema_version_and_face_index() {
        let dir = tempfile::tempdir().unwrap();
        let cache_file = dir.path().join("font_paths.cache");
        let sample = FontPathsCache {
            schema_version: FONT_CACHE_SCHEMA_VERSION,
            preferred_family: "Inter".into(),
            primary: None,
            cjk: Some(CachedFontEntry {
                path: PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
                face_index: 2,
                mtime_secs: 1_700_000_000,
            }),
            symbol: None,
        };
        save_cache(&cache_file, &sample).unwrap();
        let raw = std::fs::read_to_string(&cache_file).unwrap();
        let back: FontPathsCache = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.schema_version, FONT_CACHE_SCHEMA_VERSION);
        assert_eq!(back.cjk.unwrap().face_index, 2);
    }
}
