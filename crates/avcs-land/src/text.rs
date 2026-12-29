//! Merging the lines of a file.

use avcs_reducer::merge3::{Hunk, OnConflict, diff_hunks, merge3_exact};

/// A file with more lines than this is no text. What follows the last line break counts as one.
pub const MOST_LINES: usize = 50_000;
/// A file with more bytes than this is not merged by lines either.
pub const MOST_TEXT_BYTES: usize = 16 * 1024 * 1024;

/// Lines that both sides changed, as `[start, end)` in each of the three files. The first line is 0,
/// and what follows the last line break is a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    /// In the file that the change began with.
    pub base: [usize; 2],
    /// In the file that there is now.
    pub head: [usize; 2],
    /// In the file of the change.
    pub change: [usize; 2],
}

/// `content` as text, if its lines can be merged.
pub(crate) fn as_text(content: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(content).ok()?;
    let is_long = text.split('\n').nth(MOST_LINES).is_some();
    (!is_long && !text.contains('\0')).then_some(text)
}

/// Where the lines `[start, end)` of the base are after `hunks`. No hunk is partly in them. Lines
/// that are put in right before them belong to them, unless those before them were changed as well
/// (`is_taken`): then they belong to these.
fn place(hunks: &[Hunk], [start, end]: [usize; 2], is_taken: bool) -> [usize; 2] {
    let (mut added, mut taken) = (0, 0);
    let mut within = end - start;
    for h in hunks {
        let is_before = h.end <= start && (h.start < start || is_taken);
        if is_before {
            added += h.lines.len();
            taken += h.end - h.start;
        } else if h.end <= end {
            within = within + h.lines.len() - (h.end - h.start);
        }
    }
    let at = start + added - taken;
    [at, at + within]
}

/// Merge the lines of two versions of `base`, or tell which of them both have changed. To delete
/// lines and to leave one empty line instead are different changes.
pub(crate) fn merge_lines(base: &str, head: &str, change: &str) -> Result<String, Vec<Region>> {
    let merged = merge3_exact(base, &[head, change], OnConflict::Base);
    if merged.conflicts.is_empty() {
        return Ok(merged.merged);
    }
    let lines = |text| str::split(text, '\n').collect::<Vec<&str>>();
    let (base, head, change) = (lines(base), lines(head), lines(change));
    let (in_head, in_change) = (diff_hunks(&base, &head), diff_hunks(&base, &change));
    let regions = merged.conflicts.iter().map(|c| {
        let base = [c.base_start, c.base_end];
        let mut all = in_head.iter().chain(&in_change);
        let is_taken = all.any(|h| h.start < h.end && h.end == c.base_start);
        Region {
            base,
            head: place(&in_head, base, is_taken),
            change: place(&in_change, base, is_taken),
        }
    });
    Err(regions.collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_region_has_the_lines_that_the_merge_compared() {
        let mut seed = 7u32;
        let mut pick = |n: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) % n
        };
        let (mut seen, mut empty) = (0, 0);
        for _ in 0..60_000 {
            // One line in five is empty.
            let mut line = |_| match pick(5) {
                0 => String::new(),
                n => n.to_string(),
            };
            let base: Vec<String> = (0..9).map(&mut line).collect();
            let base = &base[..pick(10) as usize];
            let mut edit = || {
                let mut lines = Vec::new();
                for line in base {
                    match pick(7) {
                        0 => lines.push(format!("x{}", pick(2))),
                        1 => {}
                        2 => lines.extend([format!("y{}", pick(2)), line.clone()]),
                        3 => lines.push(String::new()),
                        _ => lines.push(line.clone()),
                    }
                }
                lines.join("\n")
            };
            let (head, change) = (edit(), edit());
            let base = base.join("\n");
            let merged = merge3_exact(&base, &[&head, &change], OnConflict::Base);
            let swapped = merge_lines(&base, &change, &head);
            let regions = match merge_lines(&base, &head, &change) {
                Err(regions) => regions,
                Ok(text) => {
                    assert!(merged.conflicts.is_empty());
                    assert_eq!(swapped, Ok(text), "{base:?} {head:?} {change:?}");
                    continue;
                }
            };
            let swap = |r: &Region| Region {
                head: r.change,
                change: r.head,
                ..*r
            };
            assert_eq!(swapped, Err(regions.iter().map(swap).collect()));
            assert_eq!(regions.len(), merged.conflicts.len());
            for (region, conflict) in regions.iter().zip(&merged.conflicts) {
                let count = |text: &str, [start, end]: [usize; 2]| {
                    text.split('\n').skip(start).take(end - start).count()
                };
                let cut = |text: &str, [start, end]: [usize; 2]| {
                    text.split('\n').collect::<Vec<_>>()[start..end].join("\n")
                };
                let side = |n| {
                    let mut options = conflict.options.iter();
                    &options.find(|o| o.sides.contains(&n)).unwrap().text
                };
                let what = format!("{base:?} {head:?} {change:?} {region:?}");
                assert_eq!(cut(&base, region.base), conflict.base, "{what}");
                assert_eq!(&cut(&head, region.head), side(0), "{what}");
                assert_eq!(&cut(&change, region.change), side(1), "{what}");
                // The same text only as no line and an empty one.
                if side(0) == side(1) {
                    let counts = [count(&head, region.head), count(&change, region.change)];
                    assert!(matches!(counts, [0, 1] | [1, 0]), "{what}");
                    empty += 1;
                }
                seen += 1;
            }
            let ordered = |of: fn(&Region) -> [usize; 2]| {
                regions
                    .windows(2)
                    .all(|two| of(&two[0])[1] <= of(&two[1])[0])
            };
            assert!(ordered(|r| r.base) && ordered(|r| r.head) && ordered(|r| r.change));
        }
        assert!(seen > 10_000 && empty > 100, "{seen} {empty}");
    }
}
