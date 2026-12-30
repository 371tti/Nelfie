//! Offline word segmentation. See dictionary.py for the packed representation.
use super::kanji;

const DICT: &[u8] = include_bytes!("../readings.bin");
const BUCKETS: usize = 0xa001 - 0x3000;
const MASK: usize = (1 << 23) - 1;

fn number(index: usize) -> usize {
    u32::from_le_bytes(DICT[4 * index..4 * index + 4].try_into().unwrap()) as usize
}

fn entry(i: usize) -> (&'static [u8], &'static [u8], usize) {
    let data = &DICT[(BUCKETS + number(BUCKETS - 1) + 1) * 4..];
    let start = number(BUCKETS + i);
    let end = number(BUCKETS + i + 1) & MASK;
    let (key, kana) = data[start & MASK..end].split_at(((start >> 23) & 31) * 2);
    (key, kana, start >> 28)
}

// Visit every matching prefix in the first character's bucket. After a miss
// only common prefix units of the preceding key and query can still match.
fn prefixes(first: char, mut query: &[u8], mut visit: impl FnMut(usize, &'static [u8], usize)) {
    let bucket = first as usize - 0x3000;
    let start = number(bucket);
    let mut hi = number(bucket + 1);
    while hi > start {
        let mut lo = start;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if entry(mid).0 <= query {
                lo = mid + 1
            } else {
                hi = mid
            }
        }
        if lo == start {
            break;
        }
        hi = lo - 1;
        let (key, kana, cost) = entry(hi);
        if query.starts_with(key) {
            visit(key.len() / 2 + 1, kana, cost);
            if key.is_empty() {
                break;
            }
            query = &key[..key.len() - 2];
        } else {
            let n = key.iter().zip(query).take_while(|(a, b)| a == b).count();
            query = &query[..n & !1];
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Step {
    pub end: usize,
    pub kana: Option<&'static [u8]>,
    // Break ties by leaving fewer unmatched kana. E.g. 声 + 聞く wins over
    // 声聞 + く, so that a verb ending cannot become the next line.
    cost: (usize, usize),
}

// Minimise the total cost of the whole run, rather than taking a long but
// unlikely match that consumes the beginning of the next word.
pub(super) fn segment(chars: &[char]) -> Vec<Step> {
    let key: Vec<_> = chars
        .iter()
        .flat_map(|&c| (c as u16).to_be_bytes())
        .collect();
    let mut path = vec![Step::default(); chars.len() + 1];
    for (i, &c) in chars.iter().enumerate().rev() {
        let (cost, unmatched) = path[i + 1].cost;
        let mut best = Step {
            end: i + 1,
            kana: None,
            cost: (cost + if kanji(c) { 100 } else { 3 }, unmatched + 1),
        };
        prefixes(c, &key[2 * (i + 1)..], |len, kana, weight| {
            let (remaining, unmatched) = path[i + len].cost;
            let cost = (remaining + weight, unmatched);
            if cost < best.cost {
                best = Step {
                    end: i + len,
                    kana: Some(kana),
                    cost,
                };
            }
        });
        path[i] = best;
    }
    path
}
