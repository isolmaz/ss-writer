//! [MS-DOC] PlfLst (list definitions) + PlfLfo (list instances): bullet vs numbered per level,
//! and the running counters that number the items of ordered lists.

use std::collections::{HashMap, HashSet};

use super::fib::{Result, slice, u8_at, u16_at, u32_at};

#[derive(Debug, Clone, Copy)]
pub(super) struct Level {
    pub start_at: i32,
    /// Number format code: 0 arabic, 1 upper roman, 2 lower roman, 3 upper letter,
    /// 4 lower letter, 0x17 bullet, 0xFF none.
    pub nfc: u8,
}

#[derive(Debug, Clone)]
struct ListDef {
    levels: Vec<Level>,
}

/// A list instance (LFO): the list it belongs to and its LFOLVLs.
#[derive(Debug)]
struct Lfo {
    lsid: u32,
    overrides: Vec<LevelOverride>,
}

#[derive(Debug)]
struct LevelOverride {
    ilvl: u8,
    /// Number of the first item of this instance.
    start_at: Option<i32>,
    level: Option<Level>,
}

#[derive(Debug, Default)]
pub(super) struct Lists {
    lists: HashMap<u32, ListDef>,
    /// PlfLfo (`ilfo` is a 1-based index).
    lfos: Vec<Lfo>,
}

/// What a paragraph's list properties resolve to.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Marker {
    /// Not a list item (no list, or a level without a number or bullet).
    None,
    /// The list or level definition is missing from the tables.
    Dangling,
    Bullet,
    /// `format` is the `nfc` of the level; anything but 0 (arabic) is flattened to digits.
    Number {
        n: i32,
        format: u8,
    },
}

/// Item counters per list (`lsid`) and level: the instances of a list count on from each other.
#[derive(Debug, Default)]
pub(super) struct Numbering {
    counters: HashMap<u32, [Option<i32>; 9]>,
    /// `(ilfo, level)` of the items so far: the start value of an instance holds for its first.
    seen: HashSet<(i16, u8)>,
}

/// Reads the LVL at `*at` and moves `*at` behind it.
fn read_level(b: &[u8], at: &mut usize) -> Result<Level> {
    // LVLF (28): iStartAt(4) nfc(1) flags(1) rgbxchNums(9) ixchFollow(1)
    // dxaIndentSav(4) unused(4) cbGrpprlChpx(1) cbGrpprlPapx(1) ilvlRestartLim(1) grfhic(1)
    let level = Level {
        start_at: u32_at(b, *at)? as i32,
        nfc: u8_at(b, *at + 4)?,
    };
    let cb_chpx = usize::from(u8_at(b, *at + 24)?);
    let cb_papx = usize::from(u8_at(b, *at + 25)?);
    let text = *at + 28 + cb_papx + cb_chpx;
    // the level text (xst) is not needed: only bullet vs number matters
    *at = text + 2 + usize::from(u16_at(b, text)?) * 2;
    Ok(level)
}

/// Reads the LFOLVL at `*at` and moves `*at` behind it.
fn read_override(b: &[u8], at: &mut usize) -> Result<LevelOverride> {
    let start_at = u32_at(b, *at)? as i32;
    let flags = u8_at(b, *at + 4)?;
    *at += 8;
    let level = if flags & 0x20 != 0 {
        Some(read_level(b, at)?)
    } else {
        None
    };
    Ok(LevelOverride {
        ilvl: flags & 0x0F,
        // `iStartAt` is undefined when the LFOLVL carries a level of its own
        start_at: (flags & 0x10 != 0).then(|| level.map_or(start_at, |l| l.start_at)),
        level,
    })
}

impl Lists {
    pub fn parse(table: &[u8], lst: (u32, u32), lfo: (u32, u32)) -> Result<Lists> {
        let mut out = Lists::default();
        if lst.1 >= 2 {
            // lcbPlfLst only covers cLst + LSTF[]; the per-list LVL arrays follow it in the
            // Table stream up to PlfLfo (or the end of the stream when PlfLfo lies elsewhere).
            let start = lst.0 as usize;
            let stop = if lfo.1 >= 4 && lfo.0 as usize > start {
                (lfo.0 as usize).min(table.len())
            } else {
                table.len()
            };
            let b = slice(table, start, stop.saturating_sub(start).max(lst.1 as usize))?;
            // `b` holds at least `lst.1 >= 2` bytes
            let c_lst = usize::from(u16::from_le_bytes([b[0], b[1]]));
            let mut o = 2usize;
            let mut heads = Vec::new();
            for _ in 0..c_lst {
                let lsid = u32_at(b, o)?;
                let flags = u8_at(b, o + 26)?; // after lsid(4) tplc(4) rgistd(18)
                heads.push((lsid, flags & 1 != 0));
                o += 28;
            }
            // A truncated or garbled level array must not discard the lists already parsed.
            'lists: for (lsid, simple) in heads {
                let n = if simple { 1 } else { 9 };
                let mut levels = Vec::new();
                for _ in 0..n {
                    let Ok(level) = read_level(b, &mut o) else {
                        break 'lists;
                    };
                    levels.push(level);
                }
                out.lists.insert(lsid, ListDef { levels });
            }
        }
        if lfo.1 >= 4 {
            let b = slice(table, lfo.0 as usize, lfo.1 as usize)?;
            // `b` holds at least `lfo.1 >= 4` bytes: the count, then one 16-byte LFO per entry
            // (only the whole ones that are there are read), then one LFOData per LFO
            let n = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
            let entries = b[4..].as_chunks::<16>().0;
            let entries = &entries[..n.min(entries.len())];
            let mut o = 4 + 16 * entries.len();
            for entry in entries {
                let mut overrides = Vec::new();
                o += 4; // LFOData: cp, then `clfolvl` LFOLVLs
                for _ in 0..entry[12] {
                    let Ok(level) = read_override(b, &mut o) else {
                        break;
                    };
                    overrides.push(level);
                }
                out.lfos.push(Lfo {
                    lsid: u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]),
                    overrides,
                });
            }
        }
        Ok(out)
    }

    /// List, level and overriding start value of list instance `ilfo` (1-based, positive) at depth
    /// `ilvl`.
    fn level(&self, ilfo: u16, ilvl: u8) -> Option<(u32, Level, Option<i32>)> {
        let lfo = self.lfos.get(usize::from(ilfo) - 1)?;
        let def = self.lists.get(&lfo.lsid)?;
        // `parse` keeps a list only with all of its levels, which are one or nine.
        let level = def.levels[usize::from(ilvl).min(def.levels.len() - 1)];
        let own = lfo.overrides.iter().find(|o| o.ilvl == ilvl);
        Some((
            lfo.lsid,
            own.and_then(|o| o.level).unwrap_or(level),
            own.and_then(|o| o.start_at),
        ))
    }

    /// Resolves the list properties `(ilfo, ilvl)` of a paragraph, advancing the counters.
    pub fn marker(&self, ilfo: i16, ilvl: u8, numbering: &mut Numbering) -> Marker {
        // 0 = no list; negative values are legacy "special" markers that are not interpreted
        if ilfo <= 0 {
            return Marker::None;
        }
        let Some((lsid, level, start)) = self.level(ilfo.unsigned_abs(), ilvl) else {
            return Marker::Dangling;
        };
        match level.nfc {
            0xFF => Marker::None,
            0x17 => Marker::Bullet,
            format => {
                let ilvl = ilvl.min(8);
                let start = start.filter(|_| numbering.seen.insert((ilfo, ilvl)));
                Marker::Number {
                    n: numbering.next(lsid, ilvl, start, level.start_at),
                    format,
                }
            }
        }
    }
}

impl Numbering {
    /// The number of the next item at `lvl` of list `lsid`: `start` for the first item of an
    /// instance that has a start value of its own; deeper levels restart.
    fn next(&mut self, lsid: u32, lvl: u8, start: Option<i32>, start_at: i32) -> i32 {
        let c = self.counters.entry(lsid).or_insert([None; 9]);
        let following = c[lvl as usize].map_or(start_at, |n| n.saturating_add(1));
        let n = start.unwrap_or(following);
        c[lvl as usize] = Some(n);
        for deeper in &mut c[lvl as usize + 1..] {
            *deeper = None;
        }
        n
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// `(lsid, simple, [(start_at, nfc)])`.
    pub(crate) type ListDef = (u32, bool, Vec<(u32, u8)>);
    /// `(table, lst, lfo)`: the table bytes plus the `(fc, lcb)` pairs of the two structures.
    pub(crate) type Tables = (Vec<u8>, (u32, u32), (u32, u32));

    /// A PlfLst (heads + LVL arrays) followed by a PlfLfo; returns `(table, lst, lfo)`.
    /// `lists`: `(lsid, simple, [(start_at, nfc)])`; `lfos`: lsid per list instance.
    pub(crate) fn tables(lists: &[ListDef], lfos: &[u32]) -> Tables {
        let mut t = Vec::new();
        t.extend_from_slice(&(lists.len() as u16).to_le_bytes());
        for (lsid, simple, _) in lists {
            let mut head = vec![0u8; 28];
            head[0..4].copy_from_slice(&lsid.to_le_bytes());
            head[26] = u8::from(*simple);
            t.extend_from_slice(&head);
        }
        let lcb_lst = t.len() as u32;
        for (_, _, levels) in lists {
            for (start, nfc) in levels {
                let mut lvl = vec![0u8; 28];
                lvl[0..4].copy_from_slice(&start.to_le_bytes());
                lvl[4] = *nfc;
                lvl[24] = 1; // cbGrpprlChpx
                lvl[25] = 2; // cbGrpprlPapx
                t.extend_from_slice(&lvl);
                t.extend_from_slice(&[0xAA; 3]);
                t.extend_from_slice(&1u16.to_le_bytes());
                t.extend_from_slice(&[0x2022u16 as u8, 0x20]);
            }
        }
        let lfo_at = t.len() as u32;
        t.extend_from_slice(&(lfos.len() as u32).to_le_bytes());
        for lsid in lfos {
            let mut e = vec![0u8; 16];
            e[0..4].copy_from_slice(&lsid.to_le_bytes());
            t.extend_from_slice(&e);
        }
        let lcb_lfo = t.len() as u32 - lfo_at;
        (t, (0, lcb_lst), (lfo_at, lcb_lfo))
    }

    fn lists() -> Lists {
        let nine = |first: (u32, u8)| {
            let mut v = vec![first];
            v.extend((1..9).map(|_| (1u32, 0u8)));
            v
        };
        let (t, lst, lfo) = tables(
            &[
                (10, false, nine((1, 0x17))),
                (20, false, nine((5, 0))),
                (30, true, vec![(1, 2)]),
                (40, false, nine((1, 0xFF))),
            ],
            &[10, 20, 30, 40, 99],
        );
        Lists::parse(&t, lst, lfo).unwrap()
    }

    #[test]
    fn resolves_markers() {
        let l = lists();
        let mut n = Numbering::default();
        assert_eq!(l.marker(1, 0, &mut n), Marker::Bullet);
        assert_eq!(l.marker(2, 0, &mut n), Marker::Number { n: 5, format: 0 });
        assert_eq!(l.marker(2, 0, &mut n), Marker::Number { n: 6, format: 0 });
        assert_eq!(l.marker(2, 1, &mut n), Marker::Number { n: 1, format: 0 });
        assert_eq!(l.marker(2, 1, &mut n), Marker::Number { n: 2, format: 0 });
        // a new item at the outer level restarts the inner one
        assert_eq!(l.marker(2, 0, &mut n), Marker::Number { n: 7, format: 0 });
        assert_eq!(l.marker(2, 1, &mut n), Marker::Number { n: 1, format: 0 });
        // a one-level list reuses its only level for deeper ilvl, and keeps its format
        assert_eq!(l.marker(3, 4, &mut n), Marker::Number { n: 1, format: 2 });
        assert_eq!(l.marker(4, 0, &mut n), Marker::None);
        // ilvl above 8 is clamped for counting
        assert_eq!(l.marker(2, 12, &mut n), Marker::Number { n: 1, format: 0 });
    }

    /// An LFOLVL record: `(iStartAt, flags, LVL)`.
    type Override = (u32, u8, Option<(u32, u8)>);

    /// The PlfLst of one nine-level list (`lsid` 7, all levels arabic from 1) and a PlfLfo whose
    /// instances all belong to it, each with its overrides.
    fn instances(lfos: &[&[Override]]) -> Tables {
        let (mut t, lst, (lfo_at, _)) = tables(&[(7, false, vec![(1, 0); 9])], &[]);
        t.truncate(lfo_at as usize);
        t.extend_from_slice(&(lfos.len() as u32).to_le_bytes());
        for levels in lfos {
            let mut entry = [0u8; 16];
            entry[0] = 7;
            entry[12] = levels.len() as u8;
            t.extend_from_slice(&entry);
        }
        for levels in lfos {
            t.extend_from_slice(&u32::MAX.to_le_bytes());
            for (start, flags, level) in *levels {
                t.extend_from_slice(&start.to_le_bytes());
                t.extend_from_slice(&u32::from(*flags).to_le_bytes());
                if let Some((start, nfc)) = level {
                    let mut lvl = [0u8; 30]; // LVLF and an empty level text
                    lvl[0..4].copy_from_slice(&start.to_le_bytes());
                    lvl[4] = *nfc;
                    t.extend_from_slice(&lvl);
                }
            }
        }
        let lcb = t.len() as u32 - lfo_at;
        (t, lst, (lfo_at, lcb))
    }

    #[test]
    fn instances_of_a_list_count_on_unless_they_override_the_start() {
        const START: u8 = 0x10;
        const FORMAT: u8 = 0x20;
        let (t, lst, lfo) = instances(&[
            &[],
            &[],
            // restarts at 1 on level 0 and at 4 on level 1
            &[(1, START, None), (4, START | 1, None)],
            // its own level: lower-case letters from 3; `iStartAt` beside it is undefined
            &[(99, START | FORMAT, Some((3, 4)))],
            // `iStartAt` without `fStartAt` is undefined
            &[(99, 0, None)],
        ]);
        let l = Lists::parse(&t, lst, lfo).unwrap();
        let mut n = Numbering::default();
        let steps = [
            (1, 0, 1, 0),
            (1, 0, 2, 0),
            (2, 0, 3, 0),
            (3, 0, 1, 0),
            (3, 1, 4, 0),
            (3, 1, 5, 0),
            (3, 0, 2, 0),
            (3, 1, 1, 0),
            (1, 0, 3, 0),
            (4, 0, 3, 4),
            (4, 0, 4, 4),
            (5, 0, 5, 0),
        ];
        for (step, (ilfo, ilvl, number, format)) in steps.into_iter().enumerate() {
            let want = Marker::Number { n: number, format };
            assert_eq!(l.marker(ilfo, ilvl, &mut n), want, "step {step}");
        }
        // cut-off overrides are dropped, the instances stay
        for cut in 1..lfo.1 - 4 - 5 * 16 {
            let l = Lists::parse(&t, lst, (lfo.0, lfo.1 - cut)).unwrap();
            let first = l.marker(5, 0, &mut Numbering::default());
            assert_eq!(first, Marker::Number { n: 1, format: 0 });
        }
    }

    #[test]
    fn unresolvable_references() {
        let l = lists();
        let mut n = Numbering::default();
        for ilfo in [0, -1, i16::MIN] {
            assert_eq!(l.marker(ilfo, 0, &mut n), Marker::None);
        }
        assert_eq!(
            l.marker(5, 0, &mut n),
            Marker::Dangling,
            "lsid 99 has no definition"
        );
        assert_eq!(l.marker(6, 0, &mut n), Marker::Dangling, "no such LFO");
    }

    #[test]
    fn garbled_tables_degrade_without_failing() {
        // no tables at all
        let l = Lists::parse(&[], (0, 0), (0, 0)).unwrap();
        assert_eq!(l.marker(1, 0, &mut Numbering::default()), Marker::Dangling);
        // level array cut off in the middle: the list is dropped, earlier ones are kept
        let (t, lst, lfo) = tables(&[(1, true, vec![(1, 0)]), (2, true, vec![(1, 0)])], &[1, 2]);
        let cut_at = lst.1 as usize + 35 + 10; // inside the second list's LVL
        let mut cut = t[..cut_at].to_vec();
        cut.extend_from_slice(&t[lfo.0 as usize..]);
        let l = Lists::parse(&cut, lst, (cut_at as u32, lfo.1)).unwrap();
        let mut n = Numbering::default();
        assert_eq!(l.marker(1, 0, &mut n), Marker::Number { n: 1, format: 0 });
        assert_eq!(l.marker(2, 0, &mut n), Marker::Dangling);
        // truncated heads / out-of-range pointers are errors, not panics
        assert!(Lists::parse(&t, (u32::MAX, 10), (0, 0)).is_err());
        assert!(Lists::parse(&t, lst, (u32::MAX, 10)).is_err());
        assert!(
            Lists::parse(&[1, 0, 0], (0, 3), (0, 0)).is_err(),
            "head cut off"
        );
        for n in 0..t.len() {
            let _ = Lists::parse(&t[..n], (0, lst.1.min(n as u32)), (lfo.0.min(n as u32), 0));
        }
    }
}
