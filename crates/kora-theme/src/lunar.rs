//! Compact, zero-dependency Chinese Lunar Calendar & Festival lookup (2020..=2040).
//!
//! Used by the Calendar popup to display lunar day labels (e.g. `初一`, `十五`,
//! `春节`, `中秋`, `清明`) and lunar year/month headers cleanly alongside Gregorian dates.

use chrono::NaiveDate;

const START_YEAR: i32 = 2020;

/// Bit-packed lunar year data for 2020..=2040 (21 years).
///
/// Encoding (standard Chinese calendar bitfield):
/// - Bits 0..=3: leap month number (1..=12, or 0 if no leap month)
/// - Bits 4..=15: 12 regular months (bit 15 = month 1, bit 4 = month 12; 1 = 30 days, 0 = 29 days)
/// - Bit 16: leap month length (1 = 30 days, 0 = 29 days)
/// - Also paired with the Gregorian `(month, day)` of Lunar New Year (正月初一).
const LUNAR_YEARS: &[(u32, u32, u32)] = &[
    // (bitmask, cny_month, cny_day)
    (0x095B4, 1, 25), // 2020 (leap 4)
    (0x049B0, 2, 12), // 2021
    (0x0A4B0, 2, 1),  // 2022
    (0x1A4B2, 1, 22), // 2023 (leap 2)
    (0x06A50, 2, 10), // 2024
    (0x06D46, 1, 29), // 2025 (leap 6)
    (0x0AB60, 2, 17), // 2026
    (0x09570, 2, 6),  // 2027
    (0x052F5, 1, 26), // 2028 (leap 5)
    (0x04970, 2, 13), // 2029
    (0x064B0, 2, 3),  // 2030
    (0x074A3, 1, 23), // 2031 (leap 3)
    (0x0EA50, 2, 11), // 2032
    (0x06B5B, 1, 31), // 2033 (leap 11)
    (0x05AC0, 2, 19), // 2034
    (0x0AB60, 2, 8),  // 2035
    (0x096D6, 1, 28), // 2036 (leap 6)
    (0x092E0, 2, 15), // 2037
    (0x0C960, 2, 4),  // 2038
    (0x0D955, 1, 24), // 2039 (leap 5)
    (0x0D4A0, 2, 12), // 2040
];

const STEMS: [&str; 10] = ["甲", "乙", "丙", "丁", "戊", "己", "庚", "辛", "壬", "癸"];
const BRANCHES: [&str; 12] = ["子", "丑", "寅", "卯", "辰", "巳", "午", "未", "申", "酉", "戌", "亥"];
const ZODIAC: [&str; 12] = ["鼠", "牛", "虎", "兔", "龙", "蛇", "马", "羊", "猴", "鸡", "狗", "猪"];

const MONTH_NAMES: [&str; 12] = [
    "正月", "二月", "三月", "四月", "五月", "六月",
    "七月", "八月", "九月", "十月", "冬月", "腊月",
];

const DAY_NAMES: [&str; 30] = [
    "初一", "初二", "初三", "初四", "初五", "初六", "初七", "初八", "初九", "初十",
    "十一", "十二", "十三", "十四", "十五", "十六", "十七", "十八", "十九", "二十",
    "廿一", "廿二", "廿三", "廿四", "廿五", "廿六", "廿七", "廿八", "廿九", "三十",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LunarDate {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub is_leap: bool,
}

/// Convert a Gregorian date (2020..=2040) to a Chinese Lunar Date.
#[must_use]
pub fn to_lunar(date: NaiveDate) -> Option<LunarDate> {
    let year = date.year();
    if !(START_YEAR..START_YEAR + LUNAR_YEARS.len() as i32).contains(&year) {
        return None;
    }

    // Find which lunar year this date belongs to
    let idx = (year - START_YEAR) as usize;
    let (_, cny_m, cny_d) = LUNAR_YEARS[idx];
    let cny = NaiveDate::from_ymd_opt(year, cny_m, cny_d)?;

    let (lunar_year, start_idx, mut offset) = if date >= cny {
        (year, idx, (date - cny).num_days())
    } else if idx > 0 {
        let prev_idx = idx - 1;
        let (_, pm, pd) = LUNAR_YEARS[prev_idx];
        let prev_cny = NaiveDate::from_ymd_opt(year - 1, pm, pd)?;
        (year - 1, prev_idx, (date - prev_cny).num_days())
    } else {
        return None;
    };

    let mask = LUNAR_YEARS[start_idx].0;
    let leap_month = mask & 0xF;
    let leap_days: i64 = if (mask & 0x10000) != 0 { 30 } else { 29 };

    for m in 1..=12u32 {
        let m_days: i64 = if (mask & (0x8000 >> (m - 1))) != 0 {
            30
        } else {
            29
        };
        if offset < m_days {
            return Some(LunarDate {
                year: lunar_year,
                month: m,
                day: (offset + 1) as u32,
                is_leap: false,
            });
        }
        offset -= m_days;

        if leap_month == m {
            if offset < leap_days {
                return Some(LunarDate {
                    year: lunar_year,
                    month: m,
                    day: (offset + 1) as u32,
                    is_leap: true,
                });
            }
            offset -= leap_days;
        }
    }

    None
}

/// Short 2-character label suitable for a compact calendar cell.
#[must_use]
pub fn short_label(date: NaiveDate) -> Option<&'static str> {
    // Check fixed solar festivals & key solar terms first
    match (date.month(), date.day()) {
        (1, 1) => return Some("元旦"),
        (4, 4 | 5) if is_qingming(date.year(), date.day()) => return Some("清明"),
        (5, 1) => return Some("劳动"),
        (10, 1) => return Some("国庆"),
        (12, 21 | 22) if is_dongzhi(date.year(), date.day()) => return Some("冬至"),
        _ => {}
    }

    let lunar = to_lunar(date)?;
    if !lunar.is_leap {
        match (lunar.month, lunar.day) {
            (1, 1) => return Some("春节"),
            (1, 15) => return Some("元宵"),
            (5, 5) => return Some("端午"),
            (7, 7) => return Some("七夕"),
            (8, 15) => return Some("中秋"),
            (9, 9) => return Some("重阳"),
            (12, 8) => return Some("腊八"),
            _ => {}
        }
    }
    if lunar.day == 1 {
        let m_idx = (lunar.month.saturating_sub(1) as usize).min(11);
        return Some(MONTH_NAMES[m_idx]);
    }
    let d_idx = (lunar.day.saturating_sub(1) as usize).min(29);
    Some(DAY_NAMES[d_idx])
}

/// Full formatted Chinese lunar date (e.g. `丁未羊年 十一月廿四`).
#[must_use]
pub fn full_date_string(date: NaiveDate) -> Option<String> {
    let lunar = to_lunar(date)?;
    let cycle = (lunar.year - 4).rem_euclid(60) as usize;
    let stem = STEMS[cycle % 10];
    let branch = BRANCHES[cycle % 12];
    let animal = ZODIAC[cycle % 12];
    let leap = if lunar.is_leap { "闰" } else { "" };
    let m = MONTH_NAMES[(lunar.month.saturating_sub(1) as usize).min(11)];
    let d = DAY_NAMES[(lunar.day.saturating_sub(1) as usize).min(29)];
    Some(format!("{stem}{branch}{animal}年 {leap}{m}{d}"))
}

fn is_qingming(year: i32, day: u32) -> bool {
    let d = if year % 4 == 0 { 4 } else { 5 };
    day == d
}

fn is_dongzhi(year: i32, day: u32) -> bool {
    let d = if year % 4 == 0 { 21 } else { 22 };
    day == d
}

use chrono::Datelike;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_known_lunar_new_years_accurately() {
        for (y, m, d) in [(2024, 2, 10), (2025, 1, 29), (2026, 2, 17), (2027, 2, 6)] {
            let dt = NaiveDate::from_ymd_opt(y, m, d).unwrap();
            let l = to_lunar(dt).expect("date in range");
            assert_eq!((l.year, l.month, l.day, l.is_leap), (y, 1, 1, false));
            assert_eq!(short_label(dt), Some("春节"));
        }
    }

    #[test]
    fn formats_full_lunar_date() {
        let dt = NaiveDate::from_ymd_opt(2026, 2, 17).unwrap();
        let full = full_date_string(dt).unwrap();
        assert!(full.contains("丙午马年"), "{full}");
        assert!(full.contains("正月初一"), "{full}");
    }
}
