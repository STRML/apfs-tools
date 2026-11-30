use crate::disk::{u16le, u32le};
use std::borrow::Cow;

const UCD: &[u8] = include_bytes!("unicode16.bin");

struct Table<'a> {
    index: &'a [u8],
    values: &'a [u8],
}

impl<'a> Table<'a> {
    fn split(bytes: &'a [u8]) -> (Self, &'a [u8]) {
        let index_end = 8 + u32le(bytes, 0) as usize * 7;
        let values_end = index_end + u32le(bytes, 4) as usize;
        let table = Self {
            index: &bytes[8..index_end],
            values: &bytes[index_end..values_end],
        };
        (table, &bytes[values_end..])
    }

    fn get(&self, cp: u32) -> Option<&str> {
        let entry = search(self.index, 7, cp)?;
        let at = u16le(entry, 4) as usize;
        Some(std::str::from_utf8(&self.values[at..at + entry[6] as usize]).unwrap())
    }
}

fn search(bytes: &[u8], width: usize, cp: u32) -> Option<&[u8]> {
    let mut first = 0;
    let mut end = bytes.len() / width;
    while first < end {
        let mid = (first + end) / 2;
        let value = &bytes[mid * width..(mid + 1) * width];
        match u32le(value, 0).cmp(&cp) {
            std::cmp::Ordering::Less => first = mid + 1,
            std::cmp::Ordering::Greater => end = mid,
            std::cmp::Ordering::Equal => return Some(value),
        }
    }
    None
}

pub fn key(name: &str, fold: bool, normalize: bool) -> Cow<'_, str> {
    if !normalize && !fold {
        return Cow::Borrowed(name);
    }
    if name.is_ascii() {
        return if fold {
            name.to_ascii_lowercase().into()
        } else {
            name.into()
        };
    }

    let (canonical, remaining) = Table::split(UCD);
    let (folded, classes) = Table::split(remaining);
    let mut units = Vec::new();
    for ch in name.chars() {
        let cp = ch as u32;
        if (0xac00..=0xd7a3).contains(&cp) {
            hangul(cp - 0xac00, &mut units);
            continue;
        }
        if let Some(mapped) = fold
            .then(|| folded.get(cp))
            .flatten()
            .or_else(|| canonical.get(cp))
        {
            for ch in mapped.chars() {
                insert(&mut units, ch, classes);
            }
        } else {
            insert(&mut units, ch, classes);
        }
    }
    units
        .into_iter()
        .map(|(ch, _)| ch)
        .collect::<String>()
        .into()
}

fn hangul(cp: u32, units: &mut Vec<(char, u8)>) {
    for ch in [0x1100 + cp / 588, 0x1161 + cp % 588 / 28] {
        units.push((char::from_u32(ch).unwrap(), 0));
    }
    if !cp.is_multiple_of(28) {
        units.push((char::from_u32(0x11a7 + cp % 28).unwrap(), 0));
    }
}

fn insert(units: &mut Vec<(char, u8)>, ch: char, classes: &[u8]) {
    let class = search(classes, 5, ch as u32).map_or(0, |entry| entry[4]);
    let mut at = units.len();
    while at > 0 && class != 0 && units[at - 1].1 > class {
        at -= 1;
    }
    units.insert(at, (ch, class));
}

pub fn hash(name: &str) -> u32 {
    let mut crc = u32::MAX;
    for ch in name.chars() {
        for byte in (ch as u32).to_le_bytes() {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0x82f63b78 & 0u32.wrapping_sub(crc & 1));
            }
        }
    }
    crc << 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_names_according_to_volume_policy() {
        assert_eq!(key("Straße", true, true), key("STRASSE", true, true));
        assert_eq!(key("É", false, true), key("E\u{301}", false, true));
        assert_ne!(key("É", false, false), key("E\u{301}", false, false));
        assert_ne!(key("É", false, true), key("é", false, true));
        assert_eq!(key("각", false, true), key("각", false, true));
        assert_eq!(
            key("e\u{301}\u{327}", false, true),
            key("e\u{327}\u{301}", false, true)
        );
        assert_ne!(key("\u{2fa1d}", false, true), key("\u{2a600}", false, true));
        assert_eq!(
            hash(&key("VM.HDS", true, true)),
            hash(&key("vm.hds", true, true))
        );
    }
}
