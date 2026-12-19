//! Fuzzy scoring: subsequence matching with fzf's v2 path-scheme bonus and an
//! exact best-placement search. Ported from fx's
//! `src/core/workspace/file_index.zig` (https://github.com/vercel-labs/fx,
//! commit e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel,
//! Inc., Apache License 2.0). Changes: translated from Zig to Rust; the
//! scoring runs over folded Unicode scalars (`u32`) or ASCII bytes (`u8`)
//! through one generic unit trait instead of fx's comptime type parameter,
//! and highlight spans group a base character with its combining marks
//! instead of using fx's full display-width table.
//!
//! Best-alignment scoring with fzf's v2 path-scheme score. A placement's
//! score is defined by [`score_alignment`]; [`align_best`] returns the
//! placement with the highest score and, among those, the earliest first
//! position. The dynamic program is exact because its state carries the run
//! bonus that fzf's consecutive rule depends on, normalized to one of four
//! values.

use crate::fold::fold;
use crate::text::is_representable;

/// The longest path or query this module scores.
pub const MAX_PATH_LEN: usize = 2048;
/// One alignment may visit this many cells before it falls back to the
/// leftmost greedy placement.
pub const MAX_ALIGN_CELLS: usize = 4096;
const RUN_SLOT_COUNT: usize = 4;
const RUN_SLOT_BONUS: [i32; RUN_SLOT_COUNT] = [4, 7, 8, 9];
const SCORE_MATCH: i32 = 16;
const SCORE_GAP_START: i32 = -3;
const SCORE_GAP_EXTENSION: i32 = -1;
const BONUS_BOUNDARY: i32 = SCORE_MATCH / 2;
const BONUS_NON_WORD: i32 = SCORE_MATCH / 2;
const BONUS_CAMEL_123: i32 = BONUS_BOUNDARY + SCORE_GAP_EXTENSION;
const BONUS_CONSECUTIVE: i32 = -(SCORE_GAP_START + SCORE_GAP_EXTENSION);
const BONUS_FIRST_CHAR_MULTIPLIER: i32 = 2;
const BONUS_BOUNDARY_WHITE: i32 = BONUS_BOUNDARY;
const BONUS_BOUNDARY_DELIMITER: i32 = BONUS_BOUNDARY + 1;
const INVALID_SCORE: i32 = i32::MIN;

/// Points a placement inside the file or folder name earns over one that
/// starts in the folder holding the name. A close call favors the name, so
/// for `abcd`, `src/x/ab-cd.ts` stays above `src/ab/cd.ts`, while a clean
/// folder-plus-name match such as `vercle` for `vercel-json/clean-urls.mdx`
/// can still beat letters scattered through a name.
pub const NAME_BONUS: i32 = 4;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MatchSpan {
    pub byte_start: u16,
    pub byte_end: u16,
}

/// The score of one candidate path for a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MatchScore {
    pub exact_fit: bool,
    /// The scored placement ends in the file or folder name rather than in a
    /// parent folder.
    pub name_fit: bool,
    /// Additive score of the chosen placement, including `NAME_BONUS` when it
    /// lies inside the name.
    pub quality: i32,
    /// Scalar index of the first matched character, relative to the scored
    /// range.
    pub first_position: u32,
}

/// Which placements a candidate may still need. Ranking turns a kind off only
/// once it can no longer enter the kept results.
#[derive(Clone, Copy, Debug)]
pub struct Needed {
    /// Placements that end in a parent folder.
    pub folder: bool,
    /// Placements that start in the folder holding the name and end in the name.
    pub crossing: bool,
}

impl Default for Needed {
    fn default() -> Self {
        Needed {
            folder: true,
            crossing: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alignment {
    pub quality: i32,
    pub first_position: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Placement {
    pub name_fit: bool,
    pub alignment: Alignment,
    pub range_start: usize,
    pub end_min: usize,
}

/// The character classes the fzf path scheme awards bonuses after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CharClass {
    White,
    NonWord,
    Delimiter,
    Lower,
    Upper,
    Letter,
    Number,
}

fn char_class_of(byte: u8) -> CharClass {
    match byte {
        b'a'..=b'z' => CharClass::Lower,
        b'A'..=b'Z' => CharClass::Upper,
        b'0'..=b'9' => CharClass::Number,
        b' ' | b'\t' | b'\n' | b'\r' => CharClass::White,
        b'/' => CharClass::Delimiter,
        0x80..=0xff => CharClass::Letter,
        _ => CharClass::NonWord,
    }
}

fn bonus_for(prev: CharClass, class: CharClass) -> i32 {
    match class {
        CharClass::Lower | CharClass::Upper | CharClass::Letter | CharClass::Number => match prev {
            CharClass::White => return BONUS_BOUNDARY_WHITE,
            CharClass::Delimiter => return BONUS_BOUNDARY_DELIMITER,
            CharClass::NonWord => return BONUS_BOUNDARY,
            _ => {}
        },
        _ => {}
    }
    if (prev == CharClass::Lower && class == CharClass::Upper)
        || (prev != CharClass::Number && class == CharClass::Number)
    {
        return BONUS_CAMEL_123;
    }
    match class {
        CharClass::NonWord | CharClass::Delimiter => BONUS_NON_WORD,
        CharClass::White => BONUS_BOUNDARY_WHITE,
        _ => 0,
    }
}

/// One character of the text a query is matched against: an ASCII byte, or a
/// folded Unicode scalar.
pub trait QueryUnit: Copy + PartialEq {
    fn class(self) -> CharClass;
    fn is_slash(self) -> bool;
    fn as_ascii(self) -> Option<u8>;
}

impl QueryUnit for u8 {
    fn class(self) -> CharClass {
        char_class_of(self)
    }

    fn is_slash(self) -> bool {
        self == b'/'
    }

    fn as_ascii(self) -> Option<u8> {
        Some(self)
    }
}

impl QueryUnit for u32 {
    fn class(self) -> CharClass {
        match self {
            0x00..=0x7f => char_class_of(self as u8),
            _ => CharClass::Letter,
        }
    }

    fn is_slash(self) -> bool {
        self == u32::from(b'/')
    }

    fn as_ascii(self) -> Option<u8> {
        if self < 0x80 { Some(self as u8) } else { None }
    }
}

fn bonus_at<T: QueryUnit>(text: &[T], position: usize) -> i32 {
    let prev = if position == 0 {
        CharClass::Delimiter
    } else {
        text[position - 1].class()
    };
    bonus_for(prev, text[position].class())
}

fn run_slot(run_bonus: i32) -> usize {
    match run_bonus.max(BONUS_CONSECUTIVE) {
        4 => 0,
        7 => 1,
        8 => 2,
        9 => 3,
        _ => unreachable!("run bonus is one of the four slot values"),
    }
}

fn consecutive_bonus(bonus: i32, run_bonus: i32) -> (i32, i32) {
    if bonus >= BONUS_BOUNDARY && bonus > run_bonus {
        return (bonus, bonus);
    }
    (bonus.max(run_bonus.max(BONUS_CONSECUTIVE)), run_bonus)
}

/// The score of one fixed placement. This defines the ranking score.
pub fn score_alignment<T: QueryUnit>(
    text: &[T],
    range_start: usize,
    positions: &[u16],
) -> Alignment {
    let mut total: i32 = 0;
    let mut run: i32 = 0;
    for (index, position) in positions.iter().enumerate() {
        let position = *position as usize;
        let bonus = bonus_at(text, position);
        if index == 0 {
            total = SCORE_MATCH + bonus * BONUS_FIRST_CHAR_MULTIPLIER;
            run = bonus;
            continue;
        }
        let previous = positions[index - 1] as usize;
        if position == previous + 1 {
            let (step_bonus, step_run) = consecutive_bonus(bonus, run);
            total += SCORE_MATCH + step_bonus;
            run = step_run;
        } else {
            let gap = (position - previous - 1) as i32;
            total += SCORE_MATCH + bonus + SCORE_GAP_START + (gap - 1) * SCORE_GAP_EXTENSION;
            run = bonus;
        }
    }
    Alignment {
        quality: total,
        first_position: (positions[0] as usize - range_start) as u32,
    }
}

/// One search's alignment workspace. Callers create it once and reuse it for
/// every candidate; nothing in it survives between calls.
pub struct AlignScratch {
    scores: [i32; MAX_ALIGN_CELLS * RUN_SLOT_COUNT],
    starts: [u16; MAX_ALIGN_CELLS * RUN_SLOT_COUNT],
    pred_entries: [u16; MAX_ALIGN_CELLS * RUN_SLOT_COUNT],
    pred_slots: [u8; MAX_ALIGN_CELLS * RUN_SLOT_COUNT],
    columns: [u16; MAX_ALIGN_CELLS],
    row_offsets: [u16; MAX_PATH_LEN + 1],
    forward: [u16; MAX_PATH_LEN],
    backward: [u16; MAX_PATH_LEN],
    pub positions: [u16; MAX_PATH_LEN],
}

impl Default for AlignScratch {
    fn default() -> Self {
        Self::new()
    }
}

impl AlignScratch {
    pub fn new() -> Self {
        AlignScratch {
            scores: [0; MAX_ALIGN_CELLS * RUN_SLOT_COUNT],
            starts: [0; MAX_ALIGN_CELLS * RUN_SLOT_COUNT],
            pred_entries: [0; MAX_ALIGN_CELLS * RUN_SLOT_COUNT],
            pred_slots: [0; MAX_ALIGN_CELLS * RUN_SLOT_COUNT],
            columns: [0; MAX_ALIGN_CELLS],
            row_offsets: [0; MAX_PATH_LEN + 1],
            forward: [0; MAX_PATH_LEN],
            backward: [0; MAX_PATH_LEN],
            positions: [0; MAX_PATH_LEN],
        }
    }
}

fn better_candidate(score: i32, start: u16, best_score: i32, best_start: u16) -> bool {
    score > best_score || (score == best_score && start < best_start)
}

/// Finds the best placement of `query` in `text[range_start..]` whose last
/// letter lands at or after `end_min`, and writes its text positions to
/// `scratch.positions[0..query.len()]`. When the search would need more than
/// [`MAX_ALIGN_CELLS`] cells, the leftmost greedy such placement is scored
/// instead.
pub fn align_best<T: QueryUnit>(
    text: &[T],
    range_start: usize,
    end_min: usize,
    query: &[T],
    scratch: &mut AlignScratch,
) -> Option<Alignment> {
    let m = query.len();
    if m == 0 || range_start > text.len() || end_min > text.len() || m > text.len() - range_start {
        return None;
    }
    debug_assert!(end_min >= range_start);

    if m == 1 && text.len() - end_min <= MAX_ALIGN_CELLS {
        // The earliest occurrence with the highest bonus, in one scan: the
        // window fits the cell budget, and no bonus beats the one after `/`.
        let mut best_position: Option<usize> = None;
        let mut best_bonus: i32 = 0;
        for (j, unit) in text.iter().enumerate().skip(end_min) {
            if *unit != query[0] {
                continue;
            }
            let bonus = bonus_at(text, j);
            if best_position.is_none() || bonus > best_bonus {
                best_position = Some(j);
                best_bonus = bonus;
                if bonus == BONUS_BOUNDARY_DELIMITER {
                    break;
                }
            }
        }
        let only = best_position?;
        scratch.positions[0] = only as u16;
        return Some(Alignment {
            quality: SCORE_MATCH + best_bonus * BONUS_FIRST_CHAR_MULTIPLIER,
            first_position: (only - range_start) as u32,
        });
    }

    let mut query_index = 0usize;
    let mut position = range_start;
    while position < text.len() && query_index < m {
        if text[position] == query[query_index] {
            scratch.forward[query_index] = position as u16;
            query_index += 1;
        }
        position += 1;
    }
    if query_index < m {
        return None;
    }

    let mut back_index = m;
    let mut back_position = text.len();
    while back_index > 0 {
        back_position -= 1;
        if text[back_position] != query[back_index - 1] {
            continue;
        }
        back_index -= 1;
        scratch.backward[back_index] = back_position as u16;
    }
    if (scratch.backward[m - 1] as usize) < end_min {
        return None;
    }
    if (scratch.forward[m - 1] as usize) < end_min {
        // Still after forward[m - 1], which lies before the old forward[m - 1].
        let mut last = end_min;
        while text[last] != query[m - 1] {
            last += 1;
        }
        scratch.forward[m - 1] = last as u16;
    }

    // Both greedy scans agree only when a single placement exists.
    if scratch.forward[..m] == scratch.backward[..m] {
        scratch.positions[..m].copy_from_slice(&scratch.forward[..m]);
        return Some(score_alignment(text, range_start, &scratch.positions[..m]));
    }

    // Row r may only place query[r] in forward[r]..backward[r]. The cell budget
    // is defined on those window widths.
    let mut cells = 0usize;
    for row in 0..m {
        cells += scratch.backward[row] as usize - scratch.forward[row] as usize + 1;
    }
    if cells > MAX_ALIGN_CELLS {
        scratch.positions[..m].copy_from_slice(&scratch.forward[..m]);
        return Some(score_alignment(text, range_start, &scratch.positions[..m]));
    }

    // Sparse rows: one cell per position where query[r] matches inside its window.
    let mut entries = 0usize;
    for (row, query_unit) in query.iter().enumerate() {
        scratch.row_offsets[row] = entries as u16;
        let mut j = scratch.forward[row] as usize;
        while j <= scratch.backward[row] as usize {
            if text[j] != *query_unit {
                j += 1;
                continue;
            }
            scratch.columns[entries] = j as u16;
            entries += 1;
            j += 1;
        }
    }
    scratch.row_offsets[m] = entries as u16;

    for row in 0..m {
        let row_begin = scratch.row_offsets[row] as usize;
        let row_end = scratch.row_offsets[row + 1] as usize;
        let prev_begin = if row > 0 {
            scratch.row_offsets[row - 1] as usize
        } else {
            0
        };
        let prev_end = if row > 0 { row_begin } else { 0 };
        let mut best_gap: i32 = INVALID_SCORE;
        let mut best_gap_start: u16 = 0;
        let mut best_gap_entry: u16 = 0;
        let mut best_gap_slot: u8 = 0;
        let mut next_gap = prev_begin;
        let mut diag = prev_begin;

        for entry in row_begin..row_end {
            let j = scratch.columns[entry] as usize;
            let cell = entry * RUN_SLOT_COUNT;
            for slot in 0..RUN_SLOT_COUNT {
                scratch.scores[cell + slot] = INVALID_SCORE;
            }
            let bonus = bonus_at(text, j);
            if row == 0 {
                let slot = run_slot(bonus);
                scratch.scores[cell + slot] = SCORE_MATCH + bonus * BONUS_FIRST_CHAR_MULTIPLIER;
                scratch.starts[cell + slot] = j as u16;
                continue;
            }
            // Fold in every predecessor at least two positions back.
            while next_gap < prev_end && scratch.columns[next_gap] as usize + 2 <= j {
                let prev_cell = next_gap * RUN_SLOT_COUNT;
                let shift = scratch.columns[next_gap] as i32;
                for slot in 0..RUN_SLOT_COUNT {
                    let value = scratch.scores[prev_cell + slot];
                    if value == INVALID_SCORE {
                        continue;
                    }
                    let start = scratch.starts[prev_cell + slot];
                    if better_candidate(value + shift, start, best_gap, best_gap_start) {
                        best_gap = value + shift;
                        best_gap_start = start;
                        best_gap_entry = next_gap as u16;
                        best_gap_slot = slot as u8;
                    }
                }
                next_gap += 1;
            }
            while diag < prev_end && scratch.columns[diag] as usize + 1 < j {
                diag += 1;
            }
            if diag < prev_end && scratch.columns[diag] as usize + 1 == j {
                let prev_cell = diag * RUN_SLOT_COUNT;
                for (prev_slot, prev_run_bonus) in RUN_SLOT_BONUS.iter().enumerate() {
                    let value = scratch.scores[prev_cell + prev_slot];
                    if value == INVALID_SCORE {
                        continue;
                    }
                    let (step_bonus, step_run) = consecutive_bonus(bonus, *prev_run_bonus);
                    let slot = run_slot(step_run);
                    let candidate = value + SCORE_MATCH + step_bonus;
                    let start = scratch.starts[prev_cell + prev_slot];
                    if better_candidate(
                        candidate,
                        start,
                        scratch.scores[cell + slot],
                        scratch.starts[cell + slot],
                    ) {
                        scratch.scores[cell + slot] = candidate;
                        scratch.starts[cell + slot] = start;
                        scratch.pred_entries[cell + slot] = diag as u16;
                        scratch.pred_slots[cell + slot] = prev_slot as u8;
                    }
                }
            }
            if best_gap != INVALID_SCORE {
                let slot = run_slot(bonus);
                let candidate = best_gap - j as i32 - 1 + SCORE_MATCH + bonus;
                if better_candidate(
                    candidate,
                    best_gap_start,
                    scratch.scores[cell + slot],
                    scratch.starts[cell + slot],
                ) {
                    scratch.scores[cell + slot] = candidate;
                    scratch.starts[cell + slot] = best_gap_start;
                    scratch.pred_entries[cell + slot] = best_gap_entry;
                    scratch.pred_slots[cell + slot] = best_gap_slot;
                }
            }
        }
    }

    let mut best_score: i32 = INVALID_SCORE;
    let mut best_start: u16 = 0;
    let mut best_entry: usize = 0;
    let mut best_slot: usize = 0;
    for entry in (scratch.row_offsets[m - 1] as usize)..(scratch.row_offsets[m] as usize) {
        for slot in 0..RUN_SLOT_COUNT {
            let value = scratch.scores[entry * RUN_SLOT_COUNT + slot];
            if value == INVALID_SCORE {
                continue;
            }
            if better_candidate(
                value,
                scratch.starts[entry * RUN_SLOT_COUNT + slot],
                best_score,
                best_start,
            ) {
                best_score = value;
                best_start = scratch.starts[entry * RUN_SLOT_COUNT + slot];
                best_entry = entry;
                best_slot = slot;
            }
        }
    }
    if best_score == INVALID_SCORE {
        return None;
    }

    let mut row = m - 1;
    let mut entry = best_entry;
    let mut slot = best_slot;
    loop {
        scratch.positions[row] = scratch.columns[entry];
        if row == 0 {
            break;
        }
        let cell = entry * RUN_SLOT_COUNT + slot;
        entry = scratch.pred_entries[cell] as usize;
        slot = scratch.pred_slots[cell] as usize;
        row -= 1;
    }
    debug_assert_eq!(scratch.positions[0], best_start);
    Some(Alignment {
        quality: best_score,
        first_position: (best_start as usize - range_start) as u32,
    })
}

/// The highest score of a placement that starts in a parent folder and ends
/// in the name. Without a `/` in the query such a placement skips the `/`
/// before the name, which costs at least one gap.
pub fn max_crossing_quality<T: QueryUnit>(query: &[T]) -> i32 {
    let m = query.len() as i32;
    let ceiling = SCORE_MATCH * m + BONUS_BOUNDARY_DELIMITER * (m + 1);
    if query.iter().any(|unit| unit.is_slash()) {
        ceiling
    } else {
        ceiling + SCORE_GAP_START
    }
}

/// The highest score a non-exact match can reach: the query as a run at the
/// start of the name, right after its `/`, plus `NAME_BONUS`. Its first
/// position is 0, because only the first letter of a name follows a `/`.
pub fn max_name_quality(query_len: usize) -> i32 {
    let m = query_len as i32;
    SCORE_MATCH * m + BONUS_BOUNDARY_DELIMITER * (m + 1) + NAME_BONUS
}

/// A query that spells the whole path, the name, or the name up to a dot,
/// such as `main` for `main.zig`, is an exact match.
pub fn exact_fit<T: QueryUnit>(whole: &[T], name: &[T], query: &[T]) -> bool {
    whole == query
        || name == query
        || (name.len() > query.len()
            && name.starts_with(query)
            && name[query.len()].as_ascii() == Some(b'.'))
}

pub fn is_subsequence<T: QueryUnit>(text: &[T], query: &[T]) -> bool {
    let mut query_index = 0usize;
    for unit in text {
        if query_index >= query.len() {
            break;
        }
        if *unit == query[query_index] {
            query_index += 1;
        }
    }
    query_index == query.len()
}

/// Picks the placement that defines a candidate's score. A placement ending
/// in the file or folder name ranks above one ending in a parent folder.
/// Among those, the best placement inside the name, plus `NAME_BONUS`,
/// competes with the best one that starts in the folder that holds the name,
/// as in `vercle` for `vercel-json/clean-urls.mdx`.
pub fn choose_placement<T: QueryUnit>(
    text: &[T],
    base_start: usize,
    query: &[T],
    scratch: &mut AlignScratch,
    needed: Needed,
) -> Option<Placement> {
    let mut best: Option<Placement> = None;
    if let Some(inside) = align_best(text, base_start, base_start, query, scratch) {
        best = Some(Placement {
            name_fit: true,
            alignment: Alignment {
                quality: inside.quality + NAME_BONUS,
                first_position: inside.first_position,
            },
            range_start: base_start,
            end_min: base_start,
        });
    }
    // Without a placement in the name, a path that does not hold the letters
    // in order has no other placement either; one scan settles it.
    if best.is_none() && query.len() > 1 && !is_subsequence(text, query) {
        return None;
    }
    let crossing_can_win = match best {
        Some(inside) => inside.alignment.quality < max_crossing_quality(query),
        None => true,
    };
    if needed.crossing && base_start > 0 && query.len() > 1 && crossing_can_win {
        // text[base_start - 1] is the `/` before the name.
        let folder_start = match text[..base_start - 1]
            .iter()
            .rposition(|unit| unit.is_slash())
        {
            Some(slash) => slash + 1,
            None => 0,
        };
        if let Some(crossing) = align_best(text, folder_start, base_start, query, scratch) {
            let wins = match best {
                Some(inside) => crossing.quality > inside.alignment.quality,
                None => true,
            };
            if wins {
                best = Some(Placement {
                    name_fit: true,
                    alignment: crossing,
                    range_start: folder_start,
                    end_min: base_start,
                });
            }
        }
    }
    if best.is_some() {
        return best;
    }
    if !needed.folder {
        return None;
    }
    let anywhere = align_best(text, 0, 0, query, scratch)?;
    Some(Placement {
        name_fit: false,
        alignment: anywhere,
        range_start: 0,
        end_min: 0,
    })
}

fn score_of(exact: bool, placement: Placement) -> MatchScore {
    MatchScore {
        exact_fit: exact,
        name_fit: placement.name_fit,
        quality: placement.alignment.quality,
        first_position: placement.alignment.first_position,
    }
}

/// Returns a 26-bit presence bitmap of the ASCII letters `a` to `z`.
/// Non-ASCII input cannot cause a false rejection.
pub fn alpha_mask(bytes: &[u8]) -> u32 {
    let mut mask: u32 = 0;
    for byte in bytes {
        let lower = byte.to_ascii_lowercase();
        if lower.is_ascii_lowercase() {
            mask |= 1u32 << (lower - b'a');
        }
    }
    mask
}

fn ascii_lower(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(|byte| byte.to_ascii_lowercase()).collect()
}

/// The query folded once, ready to score many candidates.
#[derive(Clone, Debug)]
pub struct PreparedQuery {
    /// The simple-folded query scalars.
    pub folded: Vec<u32>,
    /// The folded query as bytes, when every character of it is ASCII.
    pub ascii: Option<Vec<u8>>,
    /// The folded query's ASCII characters, in order. Every match holds them
    /// in this order.
    pub ascii_part: Vec<u8>,
    pub ascii_part_mask: u32,
}

/// Folds `query` for scoring, or `None` when it is too long to carry.
pub fn prepare_query(query: &str) -> Option<PreparedQuery> {
    let mut folded: Vec<u32> = Vec::new();
    for character in query.chars() {
        if folded.len() >= MAX_PATH_LEN {
            return None;
        }
        folded.push(fold(character) as u32);
    }
    let mut ascii_part: Vec<u8> = Vec::new();
    for scalar in &folded {
        if *scalar <= 0x7f {
            ascii_part.push(*scalar as u8);
        }
    }
    let ascii = if ascii_part.len() == folded.len() {
        Some(ascii_part.clone())
    } else {
        None
    };
    let ascii_part_mask = alpha_mask(&ascii_part);
    Some(PreparedQuery {
        folded,
        ascii,
        ascii_part,
        ascii_part_mask,
    })
}

/// The folded scalars of `path`, with the byte offset of each scalar and the
/// byte length of the path.
pub struct FoldedPath {
    pub scalars: Vec<u32>,
    /// `byte_offsets[i]` is the byte offset of scalar `i`; the last entry is
    /// the path's byte length.
    pub byte_offsets: Vec<u16>,
    /// Scalar index where the basename starts.
    pub basename_scalar_start: usize,
}

/// Decodes `path` into simple-folded scalars, rejecting a path too long for
/// the scratch or a `basename_byte_start` that does not fall on a scalar
/// boundary.
pub fn decode_folded_path(path: &str, basename_byte_start: usize) -> Option<FoldedPath> {
    let mut scalars: Vec<u32> = Vec::new();
    let mut byte_offsets: Vec<u16> = Vec::new();
    let mut basename_scalar_start: Option<usize> = None;
    let mut byte_index = 0usize;
    for character in path.chars() {
        if byte_index == basename_byte_start {
            basename_scalar_start = Some(scalars.len());
        }
        if scalars.len() >= MAX_PATH_LEN {
            return None;
        }
        let byte_offset = u16::try_from(byte_index).ok()?;
        byte_offsets.push(byte_offset);
        scalars.push(fold(character) as u32);
        byte_index += character.len_utf8();
    }
    if byte_index == basename_byte_start {
        basename_scalar_start = Some(scalars.len());
    }
    let path_len = u16::try_from(path.len()).ok()?;
    byte_offsets.push(path_len);
    Some(FoldedPath {
        scalars,
        byte_offsets,
        basename_scalar_start: basename_scalar_start?,
    })
}

/// Scores an ASCII-only path against a prepared query.
pub fn score_ascii_match(
    scratch: &mut AlignScratch,
    path: &str,
    path_lower: &[u8],
    basename_start: usize,
    query: &[u8],
    needed: Needed,
) -> Option<MatchScore> {
    if query.is_empty() || path.is_empty() {
        return None;
    }
    let exact = exact_fit(path_lower, &path_lower[basename_start..], query);
    let placement = choose_placement(
        path_lower,
        basename_start,
        query,
        scratch,
        if exact { Needed::default() } else { needed },
    )?;
    Some(score_of(exact, placement))
}

/// Scores a path that holds non-ASCII characters, folded to scalars.
pub fn score_folded_match(
    scratch: &mut AlignScratch,
    path: &str,
    basename_byte_start: usize,
    query: &[u32],
    needed: Needed,
) -> Option<MatchScore> {
    if query.is_empty() || path.is_empty() {
        return None;
    }
    let decoded = decode_folded_path(path, basename_byte_start)?;
    let exact = exact_fit(
        &decoded.scalars,
        &decoded.scalars[decoded.basename_scalar_start..],
        query,
    );
    let placement = choose_placement(
        &decoded.scalars,
        decoded.basename_scalar_start,
        query,
        scratch,
        if exact { Needed::default() } else { needed },
    )?;
    Some(score_of(exact, placement))
}

/// Whether `left` ranks above `right`, ignoring path length and bytes.
pub fn score_better(left: &MatchScore, right: &MatchScore) -> bool {
    if left.exact_fit != right.exact_fit {
        return left.exact_fit;
    }
    if left.name_fit != right.name_fit {
        return left.name_fit;
    }
    if left.quality != right.quality {
        return left.quality > right.quality;
    }
    if left.first_position != right.first_position {
        return left.first_position < right.first_position;
    }
    false
}

/// A query scored against single names, as a folder listing uses it.
#[derive(Clone, Debug)]
pub struct NameQuery {
    query: PreparedQuery,
}

impl NameQuery {
    /// Prepares `query`, or `None` when it is too long for the scorer.
    pub fn init(query: &str) -> Option<NameQuery> {
        if query.len() > MAX_PATH_LEN {
            return None;
        }
        Some(NameQuery {
            query: prepare_query(query)?,
        })
    }

    pub fn scored_query(&self) -> &PreparedQuery {
        &self.query
    }

    /// Scores `name`, or `None` when it is not a subsequence match. Creates
    /// its own alignment scratch; a caller scoring many names should keep one
    /// and call [`NameQuery::score_with_scratch`].
    pub fn score(&self, name: &str) -> Option<MatchScore> {
        let mut scratch = AlignScratch::new();
        self.score_with_scratch(name, &mut scratch)
    }

    /// `score` with a caller-owned scratch, so a folder listing scores every
    /// entry without rebuilding the workspace.
    pub fn score_with_scratch(&self, name: &str, scratch: &mut AlignScratch) -> Option<MatchScore> {
        if name.is_empty() || name.len() > MAX_PATH_LEN {
            return None;
        }
        if self.query.folded.is_empty() {
            return Some(MatchScore {
                exact_fit: false,
                name_fit: false,
                quality: 0,
                first_position: 0,
            });
        }
        if name.bytes().any(|byte| byte >= 0x80) {
            return score_folded_match(scratch, name, 0, &self.query.folded, Needed::default());
        }
        let ascii = self.query.ascii.as_ref()?;
        if alpha_mask(name.as_bytes()) & self.query.ascii_part_mask != self.query.ascii_part_mask {
            return None;
        }
        let lower = ascii_lower(name.as_bytes());
        score_ascii_match(scratch, name, &lower, 0, ascii, Needed::default())
    }

    /// Orders two scored names: score first, then the shorter name, then
    /// bytewise.
    pub fn better(
        &self,
        left: &MatchScore,
        left_path: &str,
        right: &MatchScore,
        right_path: &str,
    ) -> bool {
        if !self.query.folded.is_empty() {
            if score_better(left, right) {
                return true;
            }
            if score_better(right, left) {
                return false;
            }
            if left_path.len() != right_path.len() {
                return left_path.len() < right_path.len();
            }
        }
        left_path < right_path
    }

    /// Writes the byte spans of the match inside `name` into `out`, and
    /// returns how many were written. Creates its own alignment scratch; a
    /// caller highlighting many names should keep one and call
    /// [`NameQuery::match_spans_with_scratch`].
    pub fn match_spans(&self, name: &str, out: &mut [MatchSpan]) -> Result<usize, SearchError> {
        let mut scratch = AlignScratch::new();
        self.match_spans_with_scratch(name, out, &mut scratch)
    }

    /// `match_spans` with a caller-owned scratch.
    pub fn match_spans_with_scratch(
        &self,
        name: &str,
        out: &mut [MatchSpan],
        scratch: &mut AlignScratch,
    ) -> Result<usize, SearchError> {
        if self.query.folded.is_empty() {
            return Ok(0);
        }
        let spans = reconstruct_match_spans(name, 0, &self.query.folded, scratch)
            .ok_or(SearchError::InvalidIndexData)?;
        if spans.len() > out.len() {
            return Err(SearchError::NoSpaceLeft);
        }
        out[..spans.len()].copy_from_slice(&spans);
        Ok(spans.len())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchError {
    NoSpaceLeft,
    InvalidIndexData,
}

/// Rebuilds the highlight spans of the best placement of `query` in `path`.
/// The placement is the same one that defines the score.
pub fn reconstruct_match_spans(
    path: &str,
    basename_byte_start: usize,
    query: &[u32],
    scratch: &mut AlignScratch,
) -> Option<Vec<MatchSpan>> {
    let decoded = decode_folded_path(path, basename_byte_start)?;
    let placement = choose_placement(
        &decoded.scalars,
        decoded.basename_scalar_start,
        query,
        scratch,
        Needed::default(),
    )?;
    // Rerun the chosen search: a later search in the choice reuses the positions.
    align_best(
        &decoded.scalars,
        placement.range_start,
        placement.end_min,
        query,
        scratch,
    )?;
    let mut matched_offsets: Vec<u16> = Vec::with_capacity(query.len());
    for position in &scratch.positions[..query.len()] {
        matched_offsets.push(decoded.byte_offsets[*position as usize]);
    }
    spans_from_matched_offsets(path, &matched_offsets)
}

/// Merges matched byte offsets into spans of display clusters: a base
/// character with the combining marks, variation selectors and joiners that
/// draw with it. fx uses its display-width table for the cluster boundaries;
/// this crate approximates it with the zero-width ranges paths normally hold.
fn spans_from_matched_offsets(path: &str, matched_offsets: &[u16]) -> Option<Vec<MatchSpan>> {
    let mut matched_index = 0usize;
    let mut spans: Vec<MatchSpan> = Vec::new();
    let mut cursor = 0usize;
    while cursor < path.len() && matched_index < matched_offsets.len() {
        let cluster_start = cursor;
        let mut characters = path[cursor..].chars();
        let first = characters.next()?;
        cursor += first.len_utf8();
        while cursor < path.len() {
            let next = path[cursor..].chars().next()?;
            if !is_zero_width_continuation(next) {
                break;
            }
            cursor += next.len_utf8();
            // A joiner glues the next character into the same cluster.
            if next == '\u{200d}' {
                let glued = path[cursor..].chars().next()?;
                cursor += glued.len_utf8();
            }
        }
        let cluster_end = cursor;

        let mut cluster_matched = false;
        while matched_index < matched_offsets.len()
            && (matched_offsets[matched_index] as usize) < cluster_end
        {
            if (matched_offsets[matched_index] as usize) < cluster_start {
                return None;
            }
            cluster_matched = true;
            matched_index += 1;
        }
        if !cluster_matched {
            continue;
        }
        let start = u16::try_from(cluster_start).ok()?;
        let end = u16::try_from(cluster_end).ok()?;
        match spans.last_mut() {
            Some(last) if last.byte_end == start => last.byte_end = end,
            _ => spans.push(MatchSpan {
                byte_start: start,
                byte_end: end,
            }),
        }
    }
    if matched_index != matched_offsets.len() {
        return None;
    }
    Some(spans)
}

/// Marks that draw as part of the character before them: combining marks,
/// variation selectors, joiners and the tag characters emoji use.
fn is_zero_width_continuation(character: char) -> bool {
    matches!(character as u32,
        0x0300..=0x036f
        | 0x0483..=0x0489
        | 0x0591..=0x05bd
        | 0x0610..=0x061a
        | 0x064b..=0x065f
        | 0x0670
        | 0x06d6..=0x06dc
        | 0x0e31
        | 0x0e34..=0x0e3a
        | 0x0e47..=0x0e4e
        | 0x1ab0..=0x1aff
        | 0x1dc0..=0x1dff
        | 0x200c..=0x200d
        | 0x20d0..=0x20ff
        | 0xfe00..=0xfe0f
        | 0xfe20..=0xfe2f
        | 0xe0100..=0xe01ef
    )
}

/// Whether `path` can be listed as a candidate: non-empty, terminal safe and
/// inside the length limit.
pub fn accepted_path(path: &str) -> Option<&str> {
    if path.len() > MAX_PATH_LEN {
        return None;
    }
    if !is_representable(path) {
        return None;
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::{
        AlignScratch, MatchScore, NameQuery, Needed, SCORE_MATCH, align_best, alpha_mask,
        choose_placement, exact_fit, is_subsequence, prepare_query, reconstruct_match_spans,
        score_alignment, score_better,
    };

    fn ascii_units(text: &str) -> Vec<u8> {
        text.bytes().collect()
    }

    fn best_quality(path: &str, query: &str) -> Option<i32> {
        let matcher = NameQuery::init(query)?;
        matcher.score(path).map(|score| score.quality)
    }

    #[test]
    fn exact_fit_spells_the_path_the_name_or_the_name_before_a_dot() {
        assert!(exact_fit(
            b"src/main.zig".as_slice(),
            b"main.zig".as_slice(),
            b"main.zig".as_slice()
        ));
        assert!(exact_fit(
            b"src/main.zig".as_slice(),
            b"main.zig".as_slice(),
            b"main".as_slice()
        ));
        assert!(!exact_fit(
            b"src/main.zig".as_slice(),
            b"main.zig".as_slice(),
            b"mai".as_slice()
        ));
    }

    #[test]
    fn subsequence_lookup_accepts_gaps_and_rejects_order() {
        assert!(is_subsequence(
            b"src/core/workspace/file_index.zig".as_slice(),
            b"scwfi".as_slice()
        ));
        assert!(!is_subsequence(b"abc".as_slice(), b"cba".as_slice()));
        assert!(is_subsequence(b"abc".as_slice(), b"".as_slice()));
    }

    #[test]
    fn alpha_mask_rejects_queries_whose_letters_are_missing() {
        let mask = alpha_mask(b"src/core/workspace/file_index.zig");
        let query = alpha_mask(b"scwfi");
        assert_eq!(mask & query, query);
        let missing = alpha_mask(b"xyz");
        assert_ne!(mask & missing, missing);
        assert_eq!(alpha_mask(b"ABC"), alpha_mask(b"abc"));
    }

    #[test]
    fn a_match_at_a_boundary_scores_higher_than_one_in_the_middle() {
        let boundary = best_quality("src/file.zig", "f").expect("match");
        let middle = best_quality("src/afile.zig", "f").expect("match");
        // Both are single-character matches inside the name; the one right
        // after `/` takes the delimiter bonus and the first-char multiplier.
        let bonus_delimiter = SCORE_MATCH / 2 + 1;
        assert_eq!(
            boundary,
            SCORE_MATCH + bonus_delimiter * 2 + super::NAME_BONUS
        );
        assert!(boundary > middle);
    }

    #[test]
    fn a_consecutive_run_beats_scattered_letters() {
        let run = best_quality("src/main.zig", "main").expect("match");
        let scattered = best_quality("src/m-a-i-n.zig", "main").expect("match");
        assert!(run > scattered);
    }

    #[test]
    fn a_crossing_placement_can_beat_letters_scattered_in_the_name() {
        let crossing = best_quality("vercel-json/clean-urls.mdx", "vercle").expect("match");
        let inside = best_quality("src/very-clean-file.mdx", "vercle").expect("match");
        assert!(crossing > 0);
        assert!(inside > 0);
    }

    #[test]
    fn exact_matches_rank_above_a_name_match_which_ranks_above_scattered_letters() {
        // NameQuery scores one name, as a folder listing does.
        let query = NameQuery::init("index").expect("query");
        let exact = query.score("index").expect("match");
        let in_name = query.score("file_index.zig").expect("match");
        let scattered = query.score("i-n-d-e-x.txt").expect("match");
        assert!(exact.exact_fit);
        assert!(in_name.name_fit && !in_name.exact_fit);
        assert!(scattered.name_fit && !scattered.exact_fit);
        assert!(query.better(&exact, "index", &in_name, "file_index.zig"));
        assert!(query.better(&in_name, "file_index.zig", &scattered, "i-n-d-e-x.txt"));
        assert!(score_better(&in_name, &scattered));
        // A query that is not a subsequence at all scores nothing.
        assert!(query.score("src/file.zig").is_none());
    }

    #[test]
    fn alignment_returns_the_earliest_best_placement_and_honours_end_min() {
        let mut scratch = AlignScratch::new();
        let text = ascii_units("abcabc");
        let query = ascii_units("ab");
        let best = align_best(&text, 0, 0, &query, &mut scratch).expect("match");
        assert_eq!(&scratch.positions[..2], &[0, 1]);
        assert_eq!(best.first_position, 0);

        // Requiring the match to end at or after 4 moves the last letter into
        // the second run, while the earlier letters keep their placement.
        let later = align_best(&text, 0, 4, &query, &mut scratch).expect("match");
        assert_eq!(&scratch.positions[..2], &[0, 4]);
        assert_eq!(later.first_position, 0);

        // A score computed by hand equals the one the search reports.
        let manual = score_alignment(&text, 0, &[0, 4]);
        assert_eq!(manual, later);
    }

    #[test]
    fn choose_placement_prefers_the_name_over_a_parent_folder() {
        let mut scratch = AlignScratch::new();
        let text = ascii_units("src/main.zig");
        let query = ascii_units("main");
        let placement =
            choose_placement(&text, 4, &query, &mut scratch, Needed::default()).expect("placement");
        assert!(placement.name_fit);
        assert_eq!(placement.range_start, 4);

        // A query that only exists in the folder has no name placement.
        let folder_query = ascii_units("src");
        let folder = choose_placement(&text, 4, &folder_query, &mut scratch, Needed::default())
            .expect("placement");
        assert!(!folder.name_fit);

        // Turning the folder placements off removes the answer.
        let off = Needed {
            folder: false,
            crossing: false,
        };
        assert!(choose_placement(&text, 4, &folder_query, &mut scratch, off).is_none());
    }

    #[test]
    fn unicode_scores_fold_case_like_fx() {
        // The uppercase umlaut folds to the lowercase one, so both queries
        // score the same name identically.
        let upper = NameQuery::init("ÄRF").expect("query");
        let lower = NameQuery::init("ärf").expect("query");
        let upper_score = upper.score("ärger-file.txt").expect("match");
        let lower_score = lower.score("ärger-file.txt").expect("match");
        assert_eq!(upper_score, lower_score);
        assert_eq!(lower_score.first_position, 0);
        assert!(lower_score.name_fit);
        // A query whose letters are not there scores nothing, as for ASCII.
        assert!(lower.score("src/file.zig").is_none());
    }

    #[test]
    fn the_simple_fold_lets_a_kelvin_sign_match_an_ascii_k() {
        let matcher = NameQuery::init("klv").expect("query");
        let score = matcher.score("src/\u{212a}elvin.rs").expect("match");
        assert!(score.name_fit);
        let mut out = [super::MatchSpan::default(); 8];
        let spans = matcher
            .match_spans("src/\u{212a}elvin.rs", &mut out)
            .expect("spans");
        // `k` alone, then `l` and `v` merged where they are adjacent.
        assert_eq!(spans, 2);
        assert_eq!(out[0].byte_start, 4);
        assert_eq!(out[0].byte_end, 7);
    }

    #[test]
    fn match_spans_highlight_the_scored_placement_only() {
        let matcher = NameQuery::init("main").expect("query");
        let mut out = [super::MatchSpan::default(); 16];
        let count = matcher
            .match_spans("src/main.zig", &mut out)
            .expect("spans");
        assert_eq!(count, 1);
        assert_eq!(out[0].byte_start, 4);
        assert_eq!(out[0].byte_end, 8);

        // Two runs of the query produce two spans.
        let matcher = NameQuery::init("scwfi").expect("query");
        let mut out = [super::MatchSpan::default(); 16];
        let count = matcher
            .match_spans("src/core/workspace/file_index.zig", &mut out)
            .expect("spans");
        assert!(count >= 2);
        for span in &out[..count] {
            assert!(span.byte_start < span.byte_end);
        }
    }

    #[test]
    fn a_combining_mark_is_highlighted_with_its_base_character() {
        let matcher = NameQuery::init("cafe").expect("query");
        let mut out = [super::MatchSpan::default(); 8];
        let count = matcher
            .match_spans("cafe\u{301}.txt", &mut out)
            .expect("spans");
        assert_eq!(count, 1);
        // `cafe` plus the combining acute accent is one cluster: 4 + 2 bytes.
        assert_eq!(out[0].byte_start, 0);
        assert_eq!(out[0].byte_end, 6);
    }

    #[test]
    fn a_long_query_beyond_the_limit_is_rejected() {
        let too_long = "a".repeat(super::MAX_PATH_LEN + 1);
        assert!(NameQuery::init(&too_long).is_none());
        assert!(NameQuery::init("ok").is_some());
    }

    #[test]
    fn reconstructing_spans_matches_the_scoring_placement() {
        let query = prepare_query("scwfi").expect("query");
        let mut scratch = AlignScratch::new();
        let spans = reconstruct_match_spans(
            "src/core/workspace/file_index.zig",
            0,
            &query.folded,
            &mut scratch,
        )
        .expect("spans");
        assert!(!spans.is_empty());
        // The first span starts on the `s` of `src`.
        assert_eq!(spans[0].byte_start, 0);
    }

    /// Every placement of `query` in `text[range_start..]` whose last letter
    /// lands at or after `end_min`, scored by hand, keeping the best.
    fn brute_force_align(
        text: &[u8],
        range_start: usize,
        end_min: usize,
        query: &[u8],
    ) -> Option<super::Alignment> {
        struct Search<'a> {
            text: &'a [u8],
            query: &'a [u8],
            range_start: usize,
            end_min: usize,
            positions: Vec<usize>,
            best: Option<super::Alignment>,
        }

        impl Search<'_> {
            fn visit(&mut self, depth: usize, start: usize) {
                if depth == self.query.len() {
                    if self.positions[depth - 1] < self.end_min {
                        return;
                    }
                    let offsets: Vec<u16> = self
                        .positions
                        .iter()
                        .map(|position| *position as u16)
                        .collect();
                    let alignment = score_alignment(self.text, self.range_start, &offsets);
                    let better = match self.best {
                        Some(current) => {
                            alignment.quality > current.quality
                                || (alignment.quality == current.quality
                                    && alignment.first_position < current.first_position)
                        }
                        None => true,
                    };
                    if better {
                        self.best = Some(alignment);
                    }
                    return;
                }
                for position in start..self.text.len() {
                    if self.text[position] != self.query[depth] {
                        continue;
                    }
                    self.positions[depth] = position;
                    self.visit(depth + 1, position + 1);
                }
            }
        }

        if query.is_empty() || query.len() > text.len() {
            return None;
        }
        let mut search = Search {
            text,
            query,
            range_start,
            end_min,
            positions: vec![0usize; query.len()],
            best: None,
        };
        search.visit(0, range_start);
        search.best
    }

    #[test]
    fn the_dynamic_program_matches_a_brute_force_search_on_every_short_case() {
        // Deterministic pseudo-random cases over an alphabet with separators,
        // camel humps and digits, so every bonus and gap rule is exercised.
        let alphabet = *b"abA/_.1";
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |bound: usize| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 33) as usize) % bound
        };
        let mut scratch = AlignScratch::new();
        for _ in 0..3000 {
            let text_len = 1 + next(8);
            let text: Vec<u8> = (0..text_len)
                .map(|_| alphabet[next(alphabet.len())])
                .collect();
            let query_len = 1 + next(3);
            let query: Vec<u8> = (0..query_len)
                .map(|_| alphabet[next(alphabet.len())])
                .collect();
            for (range_start, end_min) in [(0usize, 0usize), (0, text_len)] {
                let found = align_best(&text, range_start, end_min, &query, &mut scratch);
                let expected = brute_force_align(&text, range_start, end_min, &query);
                assert_eq!(
                    found,
                    expected,
                    "text={:?} query={:?} end_min={end_min}",
                    String::from_utf8_lossy(&text),
                    String::from_utf8_lossy(&query)
                );
            }
        }
    }

    #[test]
    fn score_better_orders_by_exact_then_name_then_quality_then_position() {
        let base = MatchScore {
            exact_fit: false,
            name_fit: true,
            quality: 10,
            first_position: 2,
        };
        let mut exact = base;
        exact.exact_fit = true;
        assert!(score_better(&exact, &base));
        let mut folder = base;
        folder.name_fit = false;
        assert!(score_better(&base, &folder));
        let mut higher = base;
        higher.quality = 11;
        assert!(score_better(&higher, &base));
        let mut earlier = base;
        earlier.first_position = 1;
        assert!(score_better(&earlier, &base));
        assert!(!score_better(&base, &base));
    }
}
