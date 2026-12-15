//! Unicode 9 DUCET CE triples for the base utf8mb4_0900_as_cs collation.
//! Data: https://www.unicode.org/Public/UCA/9.0.0/allkeys.txt
//! Copyright 2016 Unicode, Inc.; https://www.unicode.org/license.txt.
//! This table adds an unimplemented collation; existing key encodings stay unchanged.
static DATA: &[u8] = include_bytes!("charset_uca9_as_cs.bin");
const COUNT: usize = 29985;

fn u32_at(pos: usize) -> u32 {
    u32::from_le_bytes(DATA[pos..pos + 4].try_into().unwrap())
}
fn entry(cp: u32) -> Option<(usize, usize)> {
    let mut lo = 0;
    let mut hi = COUNT;
    while lo < hi {
        let mid = (lo + hi) / 2;
        if u32_at(mid * 10) < cp {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    (lo < COUNT && u32_at(lo * 10) == cp).then(|| {
        (
            u32_at(lo * 10 + 4) as usize,
            u16::from_le_bytes(DATA[lo * 10 + 8..lo * 10 + 10].try_into().unwrap()) as usize,
        )
    })
}
fn single(cp: u32, level: u8, emit: &mut impl FnMut(u16)) {
    // A bounded once-only BMP index keeps ordinary identifier comparisons
    // independent of binary-search depth. Supplementary scalars use the table.
    static BMP: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    let item = if cp < 65536 {
        let packed = BMP.get_or_init(|| {
            let mut index = vec![0; 65536];
            for row in 0..COUNT {
                let cp = u32_at(row * 10) as usize;
                if cp >= 65536 {
                    break;
                }
                let start = u32_at(row * 10 + 4);
                let count =
                    u16::from_le_bytes(DATA[row * 10 + 8..row * 10 + 10].try_into().unwrap());
                index[cp] = (u32::from(count) << 24) | (start + 1);
            }
            index
        })[cp as usize];
        (packed != 0).then(|| (((packed & 0xffffff) - 1) as usize, (packed >> 24) as usize))
    } else {
        entry(cp)
    };
    if let Some((start, count)) = item {
        for at in start..start + count {
            let pos = COUNT * 10 + at * 6 + usize::from(level) * 2;
            let weight = u16::from_le_bytes([DATA[pos], DATA[pos + 1]]);
            if weight != 0 {
                emit(weight);
            }
        }
    } else if level == 0 {
        super::uca9::scalar(char::from_u32(cp).unwrap(), emit);
    } else {
        emit(if level == 1 { 0x20 } else { 2 });
    }
}

pub(super) fn scalar(ch: char, level: u8, emit: &mut impl FnMut(u16)) {
    let cp = ch as u32;
    if (0xd700..=0xd7af).contains(&cp) {
        single(cp, level, emit);
    } else if (0xac00..=0xd7a3).contains(&cp) {
        let index = cp - 0xac00;
        single(0x1100 + index / 588, level, emit);
        single(0x1161 + (index % 588) / 28, level, emit);
        if index % 28 != 0 {
            single(0x11a7 + index % 28, level, emit);
        }
    } else {
        single(cp, level, emit);
    }
}
