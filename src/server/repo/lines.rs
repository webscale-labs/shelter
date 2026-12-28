//! What jj's comparison of lines costs, counted before jj does it.
//!
//! jj compares versions of a file line by line to merge, to show and to blame them
//! ([`ContentDiff`](jj_lib::diff::ContentDiff)). That takes about as long as the versions are long
//! while they resemble each other. But lines that all versions have in another order take the
//! square of their number, and jj recurses once for each step into the changed areas. Two files of
//! a few hundred kilobytes are enough for minutes of work, or for more stack than a job has.
//!
//! So this module goes through the same steps on numbers instead of lines, and stops at
//! [`Limits::max_line_steps`] or [`MAX_DEPTH`]. jj also keeps its tables of every area around the one
//! it is in, so nested areas that stay large take many times the memory, up to
//! [`Limits::max_merge_bytes`]. It never takes longer than jj, and nothing for short
//! files.
//!
//! [`Limits::max_line_steps`]: crate::server::project::Limits::max_line_steps
//! [`Limits::max_merge_bytes`]: crate::server::project::Limits::max_merge_bytes

use std::ops::Range;

use bstr::ByteSlice as _;
use hashbrown::HashMap;
use jj_lib::files::MergeResult;
use jj_lib::files::merge_hunks;
use jj_lib::merge::Merge;
use jj_lib::tree_merge::MergeOptions;

use crate::server::project::Limits;
use crate::server::repo::job;
use crate::server::repo::merges::TooComplex;

/// jj doesn't look for lines that are in a version more often than this.
const MAX_OCCURRENCES: u8 = 100;

/// Steps that a line takes each time jj goes through an area: jj looks it up in two tables.
const LINE_STEPS: u64 = 32;

/// How deep jj may recurse into the changed areas. The files of six real projects
/// stay at 6.
const MAX_DEPTH: u32 = 200;

/// Memory jj takes for each line of every version, and for each line that a version shares with the
/// base.
const LINE_BYTES: u64 = 32;
const SHARED_LINE_BYTES: u64 = 40;

/// Memory of jj's tables for each line of an area.
const AREA_LINE_BYTES: u64 = 110;

/// The comparisons of the versions of one file.
#[derive(Default)]
pub struct Work {
    steps: u64,
    held: u64,
}

impl Work {
    /// The steps so far.
    #[cfg(test)]
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// Counts the comparison of `other` with `base`.
    pub fn compare(
        &mut self,
        limits: &Limits,
        base: &[u8],
        other: &[u8],
    ) -> Result<(), TooComplex> {
        let (base_lines, other_lines) = (line_count(base), line_count(other));
        self.held += LINE_BYTES * (base_lines + other_lines) + SHARED_LINE_BYTES * base_lines;
        if self.held > limits.max_merge_bytes {
            return Err(TooComplex::Bytes);
        }
        // Each step into an area takes a line that both sides have, so it goes no deeper than the
        // shorter one is long, and never takes more than this.
        let shorter = base_lines.min(other_lines);
        let most = shorter * (LINE_STEPS * (base_lines + other_lines) + shorter * shorter);
        let deepest = (shorter + 1) * (base_lines + other_lines) * AREA_LINE_BYTES;
        if shorter <= u64::from(MAX_DEPTH)
            && self.steps + most <= limits.max_line_steps
            && self.held + deepest <= limits.large_merge_bytes
        {
            self.steps += LINE_STEPS * (base_lines + other_lines);
            return Ok(());
        }
        let (base, other, count) = number(base, other);
        let mut areas = Areas {
            base,
            other,
            in_base: vec![0; count],
            in_other: vec![0; count],
            slots: vec![0; count],
            steps: &mut self.steps,
            limit: limits.max_line_steps,
            most_lines: (limits.max_merge_bytes - self.held) / AREA_LINE_BYTES,
            nested_lines: 0,
        };
        areas.run()?;
        job::hold(self.held + areas.nested_lines * AREA_LINE_BYTES)
    }

    /// Counts the merge of `versions`, all of one file: jj compares each with the first base.
    pub fn merge<T: AsRef<[u8]>>(
        &mut self,
        limits: &Limits,
        versions: &Merge<T>,
    ) -> Result<(), TooComplex> {
        let mut inputs = versions.removes().chain(versions.adds());
        let Some(base) = inputs.next().filter(|_| !versions.is_resolved()) else {
            return Ok(());
        };
        for other in inputs {
            self.compare(limits, base.as_ref(), other.as_ref())?;
        }
        Ok(())
    }

    /// Counts writing `versions` as a conflict with jj's diff-style markers: the merge, and in each
    /// conflict the comparison of each base with the sides that it may be shown against. Answers how
    /// many conflicts it writes.
    pub fn conflict<T: AsRef<[u8]>>(
        &mut self,
        limits: &Limits,
        versions: &Merge<T>,
        options: &MergeOptions,
    ) -> Result<usize, TooComplex> {
        self.merge(limits, versions)?;
        let MergeResult::Conflict(hunks) = merge_hunks(versions, options) else {
            return Ok(0);
        };
        for hunk in hunks.iter().filter(|hunk| !hunk.is_resolved()) {
            let sides: Vec<_> = hunk.adds().collect();
            for (base, sides) in hunk.removes().zip(sides.windows(2)) {
                for side in sides {
                    self.compare(limits, base, side)?;
                }
            }
            // jj drops what it compared in one conflict before the next.
            self.held = 0;
        }
        Ok(hunks.iter().filter(|hunk| !hunk.is_resolved()).count())
    }
}

fn line_count(text: &[u8]) -> u64 {
    text.lines_with_terminator().count() as u64
}

/// The lines of both versions as numbers, the same for the same line, and how many there are.
fn number(base: &[u8], other: &[u8]) -> (Vec<u32>, Vec<u32>, usize) {
    let lines: Vec<&[u8]> = base.lines_with_terminator().collect();
    let mut numbers = HashMap::with_capacity(lines.len());
    let mut number_of = |line, at: usize| {
        let next = numbers.len() as u32;
        *numbers.entry(line).or_insert((next, at))
    };
    let first: Vec<(u32, usize)> = lines
        .iter()
        .enumerate()
        .map(|(at, line)| number_of(*line, at))
        .collect();
    let base: Vec<u32> = first.iter().map(|(number, _)| *number).collect();
    // Most lines follow the one that the line before was the same as, and need no lookup.
    let mut expected = 0;
    let other = (other.lines_with_terminator())
        .map(|line| {
            let (number, at) = match lines.get(expected) {
                Some(same) if *same == line => (base[expected], expected),
                _ => number_of(line, usize::MAX - 1),
            };
            expected = at + 1;
            number
        })
        .collect();
    (base, other, numbers.len())
}

/// jj's `collect_unchanged_words`, without the positions it finds.
struct Areas<'a> {
    base: Vec<u32>,
    other: Vec<u32>,
    /// How often each line is in the area, up to one more than [`MAX_OCCURRENCES`]; 0 between areas.
    in_base: Vec<u8>,
    in_other: Vec<u8>,
    /// Where the positions of a line start in `Areas::matches`.
    slots: Vec<u32>,
    steps: &'a mut u64,
    limit: u64,
    /// How many lines the areas around one and itself may have together, and the most there were.
    most_lines: u64,
    nested_lines: u64,
}

impl Areas<'_> {
    /// Goes through all areas, and answers how many lines both sides share.
    fn run(&mut self) -> Result<usize, TooComplex> {
        let mut same = 0;
        let mut todo = vec![(0..self.base.len(), 0..self.other.len(), 0, 0)];
        while let Some((base, other, depth, around)) = todo.pop() {
            if base.is_empty() || other.is_empty() {
                continue;
            }
            if depth > MAX_DEPTH {
                return Err(TooComplex::Lines);
            }
            let around = around + (base.len() + other.len()) as u64;
            self.nested_lines = self.nested_lines.max(around);
            if around > self.most_lines {
                return Err(TooComplex::Bytes);
            }
            self.step(LINE_STEPS * (base.len() + other.len()) as u64)?;
            let Some(shared) = self.count(&base, &other) else {
                self.clear(&base, &other);
                // jj takes the lines that both areas start and end with.
                let (base, other) = (&self.base[base], &self.other[other]);
                let start = base.iter().zip(other).take_while(|(a, b)| a == b).count();
                let rest = base[start..].iter().rev().zip(other[start..].iter().rev());
                same += start + rest.take_while(|(a, b)| a == b).count();
                continue;
            };
            let (base_at, other_at, order) = self.matches(&base, &other, shared);
            self.clear(&base, &other);
            let (mut base_from, mut other_from) = (base.start, other.start);
            for (left, right) in self.longest_chain(&order)? {
                same += 1;
                let (left, right) = (base_at[left], other_at[right]);
                todo.push((base_from..left, other_from..right, depth + 1, around));
                (base_from, other_from) = (left + 1, right + 1);
            }
            todo.push((
                base_from..base.end,
                other_from..other.end,
                depth + 1,
                around,
            ));
        }
        Ok(same)
    }

    fn step(&mut self, count: u64) -> Result<(), TooComplex> {
        *self.steps += count;
        if *self.steps > self.limit {
            return Err(TooComplex::Lines);
        }
        Ok(())
    }

    /// Counts the lines of an area, and answers how often those are there that jj matches: the
    /// rarest that both sides have equally often.
    fn count(&mut self, base: &Range<usize>, other: &Range<usize>) -> Option<u8> {
        for (lines, counts) in [
            (&self.base[base.clone()], &mut self.in_base),
            (&self.other[other.clone()], &mut self.in_other),
        ] {
            for &line in lines {
                let count = &mut counts[line as usize];
                *count = (*count + 1).min(MAX_OCCURRENCES + 1);
            }
        }
        let lines = || self.base[base.clone()].iter().map(|&line| line as usize);
        if lines().all(|line| self.in_base[line] > MAX_OCCURRENCES) {
            return None;
        }
        lines()
            .filter(|&line| self.in_base[line] == self.in_other[line])
            .map(|line| self.in_base[line])
            .min()
    }

    /// The positions in both sides of the lines that are in each `count` times, and for each one in
    /// `other` which of those in `base` it is.
    fn matches(
        &mut self,
        base: &Range<usize>,
        other: &Range<usize>,
        count: u8,
    ) -> (Vec<usize>, Vec<usize>, Vec<usize>) {
        const SEEN: u32 = 1 << 31;
        let step = usize::from(count);
        let (mut base_at, mut other_at, mut order) = (Vec::new(), Vec::new(), Vec::new());
        // The index in `base_at` of each occurrence of a line, after how many were met so far.
        let mut occurrences: Vec<usize> = Vec::new();
        for at in base.clone() {
            let line = self.base[at] as usize;
            if self.in_base[line] != count || self.in_other[line] != count {
                continue;
            }
            if self.slots[line] & SEEN == 0 {
                self.slots[line] = SEEN | occurrences.len() as u32;
                occurrences.resize(occurrences.len() + step + 1, 0);
            }
            let slot = (self.slots[line] & !SEEN) as usize;
            let met = occurrences[slot];
            // A line that is there too often has more occurrences than jj keeps.
            if met < step {
                occurrences[slot + 1 + met] = base_at.len();
                occurrences[slot] += 1;
                base_at.push(at);
            }
        }
        for at in other.clone() {
            let line = self.other[at] as usize;
            if self.slots[line] & SEEN == 0 {
                continue;
            }
            let slot = (self.slots[line] & !SEEN) as usize;
            let left = occurrences[slot];
            if left > 0 {
                order.push(occurrences[slot + 1 + step - left]);
                occurrences[slot] -= 1;
                other_at.push(at);
            }
        }
        (base_at, other_at, order)
    }

    fn clear(&mut self, base: &Range<usize>, other: &Range<usize>) {
        for &line in &self.base[base.clone()] {
            self.in_base[line as usize] = 0;
            self.slots[line as usize] = 0;
        }
        for &line in &self.other[other.clone()] {
            self.in_other[line as usize] = 0;
        }
    }

    /// jj's `find_lcs`: the pairs of a longest run of matches in the order of both sides.
    fn longest_chain(&mut self, order: &[usize]) -> Result<Vec<(usize, usize)>, TooComplex> {
        // For each match: how long the longest chain up to it is, and the match before it.
        let mut chain: Vec<(usize, usize)> = Vec::with_capacity(order.len());
        let (mut longest, mut last) = (0, 0);
        for (right, &left) in order.iter().enumerate() {
            let mut best = (1, usize::MAX);
            let mut steps = 1;
            for before in (0..right).rev() {
                steps += 1;
                let len = chain[before].0 + 1;
                if order[before] < left && len > best.0 {
                    best = (len, before);
                    if len > longest {
                        (longest, last) = (len, right);
                        break;
                    }
                }
            }
            chain.push(best);
            self.step(steps)?;
        }
        let mut pairs = Vec::new();
        while let Some(&(_, before)) = chain.get(last) {
            pairs.push((order[last], last));
            last = before;
        }
        pairs.reverse();
        Ok(pairs)
    }
}

#[cfg(test)]
mod tests {
    use jj_lib::diff::ContentDiff;
    use jj_lib::diff::DiffHunkKind;

    use super::*;

    /// A line for each of `numbers`.
    fn text(numbers: impl IntoIterator<Item = usize>) -> Vec<u8> {
        numbers
            .into_iter()
            .flat_map(|n| format!("{n}\n").into_bytes())
            .collect()
    }

    fn areas<'a>(base: &[u8], other: &[u8], steps: &'a mut u64, limit: u64) -> Areas<'a> {
        let (base, other, count) = number(base, other);
        let (in_base, in_other, slots) = (vec![0; count], vec![0; count], vec![0; count]);
        Areas {
            base,
            other,
            in_base,
            in_other,
            slots,
            steps,
            limit,
            most_lines: u64::MAX,
            nested_lines: 0,
        }
    }

    /// It finds as many shared lines as jj does, so it goes the same way.
    #[test]
    fn it_walks_as_jj_does() {
        let mut seed = 1u64;
        let mut random = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below as u64) as usize
        };
        for round in 0..3000 {
            let len = if round % 100 == 0 {
                3000
            } else {
                1 + random(60)
            };
            let words = 1 + random([3, 20, 200][round % 3]);
            let base: Vec<usize> = (0..len).map(|_| random(words)).collect();
            let mut other = base.clone();
            for _ in 0..random(12) {
                let (at, to) = (random(other.len()), random(other.len()));
                match random(4) {
                    0 => other[at] = random(words),
                    1 => other.swap(at, to),
                    2 => other.insert(at, random(words)),
                    _ => other[at.min(to)..at.max(to)].reverse(),
                }
            }
            let (base, other) = (text(base), text(other));
            let mut steps = 0;
            let same = areas(&base, &other, &mut steps, u64::MAX).run().unwrap();
            let diff = ContentDiff::by_line([&base, &other]);
            let matching = diff
                .hunks()
                .filter(|hunk| hunk.kind == DiffHunkKind::Matching);
            let shared: u64 = matching.map(|hunk| line_count(hunk.contents[0])).sum();
            assert_eq!(same as u64, shared, "round {round}");
        }
    }

    /// The work of lines in another order is counted before it is done.
    #[test]
    fn it_stops_at_the_limit() {
        let limits = |max_line_steps| Limits {
            max_line_steps,
            ..Limits::default()
        };
        let count = 4_000;
        let (base, other) = (text(0..count), text((0..count).rev()));
        let count = count as u64;
        let mut work = Work::default();
        work.compare(&limits(u64::MAX), &base, &other).unwrap();
        let steps = work.steps();
        assert!(steps > count * count / 2, "{steps}");
        assert_eq!(
            Work::default().compare(&limits(steps), &base, &other),
            Ok(())
        );
        let mut work = Work::default();
        assert_eq!(
            work.compare(&limits(steps - 1), &base, &other),
            Err(TooComplex::Lines)
        );
        // It stops within the row of the last match, not after all of them.
        let mut work = Work::default();
        assert_eq!(
            work.compare(&limits(steps / 10), &base, &other),
            Err(TooComplex::Lines)
        );
        assert!(work.steps() < steps / 10 + count + 1, "{}", work.steps());
    }

    /// Versions that make jj recurse once for each line.
    fn nested(depth: usize) -> (Vec<u8>, Vec<u8>) {
        // Each line is in `base` a second time until the area before it is split off.
        let base = (0..depth).flat_map(|n| [n + 1, n]);
        (text(base), text(0..depth))
    }

    /// The deepest recursion allowed fits in the stack of a job, with half of it left.
    #[test]
    fn it_stops_before_the_stack_ends() {
        let limits = Limits::default();
        let (base, other) = nested(MAX_DEPTH as usize);
        Work::default().compare(&limits, &base, &other).unwrap();
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(move || drop(ContentDiff::by_line([&base, &other])))
            .unwrap()
            .join()
            .unwrap();
        let (base, other) = nested(2 * MAX_DEPTH as usize + 2);
        let refused = Work::default().compare(&limits, &base, &other);
        assert_eq!(refused, Err(TooComplex::Lines));
    }
}
