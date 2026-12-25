// SPDX-License-Identifier: GPL-3.0-or-later

//! Repairing more damage than CTDB's parity can locate, by finding the
//! errors the drive concealed.
//!
//! `npar` parity words correct `npar / 2` errors in a column when nothing is
//! known about them, but `npar` when their positions are: half of the parity
//! goes into locating them. A drive that can't read a sample usually conceals
//! it, putting the mean of its neighbours (or one of them) in its place, which
//! shows in the audio. About 1 sample in 75 looks that way by chance, but a
//! scratch damages the same few places turn after turn, and the columns that
//! can be corrected without help tell where those are.
//!
//! 1. Correct the columns that [`parity::column_fixes`] can, and count the
//!    errors in each sector.
//! 2. Decode the files with those sectors again, keeping their audio and that
//!    of the ones next to them.
//! 3. For each column left, take the samples there that look concealed as
//!    the possible errors, and solve for what they should have been. With
//!    more of them than parity words, every choice of `npar` is tried. The
//!    right one changes samples about as much as the errors already
//!    corrected; a wrong one gives noise, over the whole 16-bit range.
//! 4. What that corrects tells more about where the damage is, so repeat.
//! 5. A column may have an error where no other column has shown any. Two
//!    parity words locate one such error; if its sector's audio wasn't kept,
//!    go back to step 2 for it.
//! 6. Columns with one error too many even so have one solution for each
//!    value of a 16-bit word, few enough to try them all the same way.
//!
//! None of this has to be certain: the caller only accepts corrections that
//! give the audio CTDB's CRC32.

use crate::disc::SECTOR_FRAMES;
use crate::parity::{self, Fix, Galois, Geometry, MAX_NPAR, ParityEncoder};

/// 16-bit words in a CD sector.
const SECTOR_WORDS: usize = SECTOR_FRAMES as usize * 2;

/// The most sectors of audio kept to search (about 94 MB).
const MAX_KEPT: usize = 40_000;

/// Columns tried before the rest, to see whether it's worth going on.
const SAMPLE: usize = 512;

/// The most times to decode the album for more of its sectors.
const MAX_READS: usize = 4;

/// At least one in this many damaged columns must be correctable without
/// help. In a rip that doesn't line up with the entry, almost none are.
const MIN_CORRECTABLE: usize = 10;

/// The most choices of a column's errors to try.
const MAX_CHOICES: usize = 30_000;

/// The same for columns with one error too many, where each takes 65536
/// tries, and the most such columns.
const MAX_CHOICES_BEYOND: usize = 250;
const MAX_COLUMNS_BEYOND: usize = 100;

/// The most times to go over the columns that are left.
const MAX_ROUNDS: usize = 30;

/// How likely a solution must be, as the log of its odds against noise, and
/// by how much it must beat the next one. An error where none was known costs
/// it `STRAY`, more if the sample doesn't look concealed.
const MIN_SCORE: f32 = 3.0;
const MIN_LEAD: f32 = 5.0;
const STRAY: f32 = 5.0;
const UNCONCEALED: f32 = 5.0;

/// `ln(65536)`: what each parity word that a solution didn't need, but
/// agrees with, adds to its score.
const WORD: f32 = 11.090_355;

/// The audio of some of an album's sectors.
pub struct Kept {
    /// For each sector, where it is in `words`, in sectors.
    index: Vec<Option<u32>>,
    words: Vec<i16>,
}

impl Kept {
    /// Of an album of `sectors` sectors, none yet.
    fn new(sectors: usize) -> Kept {
        Kept {
            index: vec![None; sectors],
            words: Vec::new(),
        }
    }

    /// Also keeps `sectors`, once they're fed.
    fn keep(&mut self, sectors: &[usize]) {
        for &s in sectors {
            if self.index[s].is_none() {
                self.index[s] = Some((self.words.len() / SECTOR_WORDS) as u32);
                self.words.resize(self.words.len() + SECTOR_WORDS, 0);
            }
        }
    }

    /// Takes the album's frames from `pos` on.
    pub fn push(&mut self, pos: u64, frames: &[u32]) {
        let sector = SECTOR_FRAMES as usize;
        let mut pos = pos as usize;
        let mut rest = frames;
        while !rest.is_empty() {
            let (run, after) = rest.split_at(rest.len().min(sector - pos % sector));
            if let Some(&Some(k)) = self.index.get(pos / sector) {
                let at = (k as usize * sector + pos % sector) * 2;
                let out = self.words[at..].as_chunks_mut::<2>().0;
                for (o, f) in out.iter_mut().zip(run) {
                    *o = [*f as u16 as i16, (*f >> 16) as u16 as i16];
                }
            }
            pos += run.len();
            rest = after;
        }
    }

    /// Word `word` of the album, if it was kept.
    fn get(&self, word: usize) -> Option<i16> {
        let k = (*self.index.get(word / SECTOR_WORDS)?)?;
        let at = k as usize * SECTOR_WORDS + word % SECTOR_WORDS;
        self.words.get(at).copied()
    }

    /// Whether word `word` is what a drive conceals an error with: the mean
    /// of the channel's samples before and after it, rounded either way, or
    /// one of them.
    fn concealed(&self, word: usize) -> bool {
        let around = || {
            let before = self.get(word.checked_sub(2)?)?;
            Some((before, self.get(word)?, self.get(word + 2)?))
        };
        around().is_some_and(|(a, x, b)| {
            let sum = a as i32 + b as i32;
            x == a || x == b || [sum >> 1, (sum + 1) >> 1].contains(&(x as i32))
        })
    }

    /// The album's words that were kept.
    fn kept_words(&self) -> impl Iterator<Item = usize> {
        let sectors = self.index.iter().enumerate().filter(|s| s.1.is_some());
        sectors.flat_map(|(s, _)| s * SECTOR_WORDS..(s + 1) * SECTOR_WORDS)
    }

    /// How much XORing `diff` into word `word` changes the sample.
    fn change(&self, word: usize, diff: u16) -> usize {
        let old = self.get(word).unwrap_or(0);
        ((old as u16 ^ diff) as i16).abs_diff(old) as usize
    }
}

/// A sample that may be an error of its column.
#[derive(Debug, Clone, Copy)]
struct Suspect {
    word: usize,
    /// Its position in the column, as the exponent of its locator.
    pos: usize,
}

/// A column that can't be corrected without help.
struct Column {
    index: usize,
    syn: Vec<u32>,
    /// Its samples that look concealed.
    suspects: Vec<Suspect>,
    /// A correction using up all the parity (so that nothing confirms it),
    /// and of samples that don't look concealed: likely a wrong one.
    doubtful: Option<Vec<Fix>>,
}

/// What to allow for in a column's errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effort {
    /// Only suspects.
    Suspects,
    /// One that isn't a suspect.
    Stray,
    /// One more than there are parity words, all of them suspects.
    Beyond,
}

/// Like [`parity::compute_fixes`], for damage that is too much for it.
/// `read` decodes the album again, or at least the sectors listed, into the
/// audio kept; it returns `None` if it can't.
pub fn compute_fixes(
    enc: &ParityEncoder,
    db_syn: &[u16],
    npar: usize,
    offset: i64,
    mut read: impl FnMut(&mut Kept, &[usize]) -> Option<()>,
) -> Option<Vec<Fix>> {
    let geo = enc.geometry();
    let syn = parity::syndrome_diff(enc, db_syn, npar, offset);
    let column = |c: usize| &syn[c * npar..(c + 1) * npar];
    let correct = |c: usize| parity::column_fixes(geo, column(c), c, offset);
    // An odd step, so that both channels are sampled.
    let sample = (0..geo.stride).step_by((geo.stride / SAMPLE) | 1);
    if !worthwhile(sample.map(correct)) {
        return None;
    }
    let corrected: Vec<Option<Vec<Fix>>> = (0..geo.stride).map(correct).collect();
    if !worthwhile(corrected.iter().cloned()) {
        return None;
    }
    // A correction using up all the parity may be a wrong one, of samples
    // anywhere on the disc: its sectors take another error to count.
    let mut damage = Damage::new(geo.words.div_ceil(SECTOR_WORDS));
    damage.add(corrected.iter().flatten().flatten());
    let sure = corrected.iter().flatten().filter(|f| f.len() < npar / 2);
    let mut damaged: Vec<usize> = sure.flatten().map(|f| f.word / SECTOR_WORDS).collect();
    damaged.extend((0..damage.errors.len()).filter(|&s| damage.errors[s] > 1));
    let mut audio = Kept::new(damage.errors.len());
    for _ in 0..MAX_READS {
        // The damaged sectors and those next to them, but for the ones that
        // were read before.
        let mut wanted: Vec<usize> = damaged
            .iter()
            .flat_map(|&s| s.saturating_sub(1)..(s + 2).min(audio.index.len()))
            .filter(|&s| audio.index[s].is_none())
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        if audio.words.len() / SECTOR_WORDS + wanted.len() > MAX_KEPT {
            return None;
        }
        audio.keep(&wanted);
        read(&mut audio, &wanted)?;
        match attempt(geo, &syn, npar, offset, corrected.clone(), &audio)? {
            Attempt::Corrected(fixes) => return Some(fixes),
            Attempt::Elsewhere(strays) => {
                damaged = strays.iter().map(|f| f.word / SECTOR_WORDS).collect();
            }
        }
    }
    None
}

enum Attempt {
    Corrected(Vec<Fix>),
    /// There are errors, such as these, in sectors that weren't kept.
    Elsewhere(Vec<Fix>),
}

/// Steps 3 to 6, given the columns `corrected` without help and the `audio`
/// around their errors.
fn attempt(
    geo: Geometry,
    syn: &[u16],
    npar: usize,
    offset: i64,
    mut corrected: Vec<Option<Vec<Fix>>>,
    audio: &Kept,
) -> Option<Attempt> {
    // Whether this drive conceals errors so that they can be told, and how
    // far off that leaves the samples.
    let fixes = || corrected.iter().flatten().flatten();
    let mut changes: Vec<usize> = fixes()
        .filter(|f| audio.concealed(f.word))
        .map(|f| audio.change(f.word, f.diff))
        .collect();
    if changes.is_empty() || changes.len() * 4 < fixes().count() * 3 {
        return None;
    }
    let middle = changes.len() / 2;
    let typical = *changes.select_nth_unstable(middle).1;

    let mut left: Vec<Column> = Vec::new();
    // Each column's place in `left`.
    let mut place: Vec<Option<usize>> = vec![None; geo.stride];
    for (c, fixes) in corrected.iter_mut().enumerate() {
        let doubtful =
            fixes.take_if(|f| f.len() == npar / 2 && !f.iter().all(|f| audio.concealed(f.word)));
        if fixes.is_none() {
            place[c] = Some(left.len());
            let syn = &syn[c * npar..(c + 1) * npar];
            left.push(Column {
                index: c,
                syn: syn.iter().map(|&s| s as u32).collect(),
                suspects: Vec::new(),
                doubtful,
            });
        }
    }
    let mut damage = Damage::new(audio.index.len());
    damage.add(corrected.iter().flatten().flatten());
    for word in audio.kept_words().filter(|&w| audio.concealed(w)) {
        damage.concealed[word / SECTOR_WORDS] += 1;
        if let Some((c, pos)) = parity::locate(geo, word, offset)
            && let Some(k) = place[c]
        {
            left[k].suspects.push(Suspect { word, pos });
        }
    }

    let mut fixes: Vec<Fix> = corrected.into_iter().flatten().flatten().collect();
    let mut solver = Solver::new(geo, npar, offset, audio, typical, damage);
    let mut effort = Effort::Suspects;
    for _ in 0..MAX_ROUNDS {
        if left.is_empty() {
            fixes.sort_by_key(|f| f.word);
            return Some(Attempt::Corrected(fixes));
        }
        if effort == Effort::Beyond && left.len() > MAX_COLUMNS_BEYOND {
            return None;
        }
        let mut found: Vec<Fix> = Vec::new();
        let mut strays: Vec<Fix> = Vec::new();
        solver.survey();
        left.retain(|column| {
            let Some(f) = solver.solve(column, effort) else {
                return true;
            };
            let before = strays.len();
            strays.extend(f.iter().filter(|f| audio.get(f.word).is_none()));
            let known = strays.len() == before;
            if known {
                found.extend(f);
            }
            !known
        });
        if !strays.is_empty() {
            return Some(Attempt::Elsewhere(strays));
        }
        effort = match effort {
            // The damage found may be all it takes for the rest.
            _ if !found.is_empty() => Effort::Suspects,
            Effort::Suspects => Effort::Stray,
            Effort::Stray => Effort::Beyond,
            // Out of ideas, except that the doubtful ones may be right.
            Effort::Beyond => {
                for column in left.drain(..) {
                    found.extend(column.doubtful?);
                }
                Effort::Beyond
            }
        };
        solver.damage.add(&found);
        fixes.append(&mut found);
    }
    None
}

/// Whether enough of the damaged columns were corrected to go by.
fn worthwhile(columns: impl Iterator<Item = Option<Vec<Fix>>>) -> bool {
    let (mut damaged, mut corrected) = (0, 0);
    for fixes in columns {
        damaged += usize::from(fixes.as_ref().is_none_or(|f| !f.is_empty()));
        corrected += usize::from(fixes.is_some_and(|f| !f.is_empty()));
    }
    corrected > 0 && corrected * MIN_CORRECTABLE >= damaged
}

/// Where the damage is.
struct Damage {
    /// Errors found in each sector.
    errors: Vec<u32>,
    /// Samples in each sector that look concealed, by chance or not.
    concealed: Vec<u32>,
}

impl Damage {
    fn new(sectors: usize) -> Damage {
        Damage {
            errors: vec![0; sectors],
            concealed: vec![0; sectors],
        }
    }

    fn add<'a>(&mut self, fixes: impl IntoIterator<Item = &'a Fix>) {
        for f in fixes {
            self.errors[f.word / SECTOR_WORDS] += 1;
        }
    }

    /// The log of how likely a sample that looks concealed in `sector` is to
    /// be an error.
    fn odds(&self, sector: usize) -> f32 {
        let errors = self.errors[sector] as f32;
        // Even where none was found yet, there may be one.
        ((errors + 0.02) / (self.concealed[sector] as f32).max(errors + 1.0)).ln()
    }
}

struct Solver<'a> {
    geo: Geometry,
    npar: usize,
    offset: i64,
    audio: &'a Kept,
    damage: Damage,
    /// [`Damage::odds`] of each sector.
    odds: Vec<f32>,
    /// For each amount a sample can change by, the log of how much likelier
    /// a correction is to change it so than noise is: a Cauchy distribution,
    /// as errors in loud, high-pitched passages can be far off.
    likely: Vec<f32>,
}

/// The two best solutions of a column so far.
struct Best {
    score: f32,
    fixes: Vec<Fix>,
    runner_up: f32,
}

impl Best {
    fn new() -> Best {
        Best {
            score: f32::NEG_INFINITY,
            fixes: Vec::new(),
            runner_up: f32::NEG_INFINITY,
        }
    }

    fn offer(&mut self, score: f32, fixes: impl Iterator<Item = Fix>) {
        if score <= self.runner_up {
            return;
        }
        let fixes: Vec<Fix> = fixes.collect();
        // Choices of errors that differ only in samples that turn out to be
        // right have the same solution (listed in the same order).
        if fixes == self.fixes {
            return;
        }
        if score > self.score {
            self.runner_up = self.score;
            self.score = score;
            self.fixes = fixes;
        } else {
            self.runner_up = score;
        }
    }

    /// Solutions scoring less than this change nothing.
    fn floor(&self) -> f32 {
        self.score.max(MIN_SCORE) - MIN_LEAD
    }

    fn take(self) -> Option<Vec<Fix>> {
        (self.score >= MIN_SCORE && self.score - self.runner_up >= MIN_LEAD).then_some(self.fixes)
    }
}

impl<'a> Solver<'a> {
    fn new(
        geo: Geometry,
        npar: usize,
        offset: i64,
        audio: &'a Kept,
        typical: usize,
        damage: Damage,
    ) -> Solver<'a> {
        let typical = typical.max(1) as f32;
        let peak = (65536.0 / (std::f32::consts::PI * typical)).ln();
        Solver {
            geo,
            npar,
            offset,
            audio,
            damage,
            odds: Vec::new(),
            likely: (0..=u16::MAX)
                .map(|x| peak - (x as f32 / typical).powi(2).ln_1p())
                .collect(),
        }
    }

    /// Takes in the damage found since.
    fn survey(&mut self) {
        self.odds = (0..self.damage.errors.len())
            .map(|s| self.damage.odds(s))
            .collect();
    }

    /// The corrections of a column, if one solution stands out.
    fn solve(&self, column: &Column, effort: Effort) -> Option<Vec<Fix>> {
        let mut suspects = column.suspects.clone();
        // The likeliest first, for when there are too many to try.
        let odds = |s: &Suspect| self.odds[s.word / SECTOR_WORDS];
        suspects.sort_by(|a, b| odds(b).total_cmp(&odds(a)));
        let (errors, max) = match effort {
            Effort::Suspects => (self.npar.min(suspects.len()), MAX_CHOICES),
            Effort::Stray => (self.npar.checked_sub(2)?.min(suspects.len()), MAX_CHOICES),
            Effort::Beyond => (self.npar + 1, MAX_CHOICES_BEYOND),
        };
        while choices(suspects.len(), errors) > max {
            suspects.pop();
        }
        let mut best = Best::new();
        for_each_choice(&suspects, errors, &mut |chosen| match effort {
            Effort::Suspects => self.try_choice(column, chosen, &mut best),
            Effort::Stray => {
                if let Some(stray) = self.find_stray(column, chosen) {
                    self.try_choice(column, &[chosen, &[stray]].concat(), &mut best);
                }
            }
            Effort::Beyond => self.try_beyond(column, chosen, &mut best),
        });
        best.take()
    }

    /// The log of the odds that `diff` corrects an error at `s`.
    fn rate(&self, s: &Suspect, diff: u16) -> f32 {
        self.likely[self.audio.change(s.word, diff)] + self.odds[s.word / SECTOR_WORDS]
    }

    /// The same for an error that isn't a suspect, which took another parity
    /// word to locate.
    fn rate_stray(&self, s: &Suspect, diff: u16) -> f32 {
        let seen = match self.audio.get(s.word) {
            None => 0.0,
            Some(_) if self.audio.concealed(s.word) => self.likely[self.audio.change(s.word, diff)],
            Some(_) => self.likely[self.audio.change(s.word, diff)] - UNCONCEALED,
        };
        seen - STRAY - WORD
    }

    /// The one error that isn't among `chosen` (at most `npar - 2`), if they
    /// and it are all there are.
    fn find_stray(&self, column: &Column, chosen: &[Suspect]) -> Option<Suspect> {
        let g = Galois::get();
        // Cancel the errors at `chosen` out of the syndrome, a word each.
        // What's left is a geometric sequence, of the stray's locator.
        let mut syn = column.syn.clone();
        for s in chosen {
            for i in 1..syn.len() {
                syn[i - 1] = syn[i] ^ g.mul_exp(syn[i - 1], s.pos);
            }
            syn.pop();
        }
        if syn.contains(&0) {
            return None;
        }
        let pos = g.log(g.div(syn[1], syn[0]));
        let word = parity::word_at(self.geo, column.index, pos, self.offset)?;
        let new = chosen.iter().all(|s| s.word != word);
        // That the rest of the sequence agrees, `try_choice` checks.
        new.then_some(Suspect { word, pos })
    }

    /// Solves for the errors being among `chosen`, at most `npar` samples.
    fn try_choice(&self, column: &Column, chosen: &[Suspect], best: &mut Best) {
        let g = Galois::get();
        let mut diffs = [0u32; MAX_NPAR + 1];
        let diffs = &mut diffs[..chosen.len()];
        for (j, d) in diffs.iter_mut().enumerate() {
            let (sum, scale) = quotient(g, chosen, j, &column.syn);
            *d = g.mul(sum, scale);
        }
        // The parity words not needed to solve for them must agree.
        let agrees = |n: usize| {
            let sum = chosen.iter().zip(&*diffs).fold(0, |sum, (s, &d)| {
                sum ^ g.mul_exp(d, s.pos * n % parity::MAX)
            });
            sum == column.syn[n]
        };
        if !(chosen.len()..self.npar).all(agrees) {
            return;
        }
        // Samples that turn out to be right aren't errors after all.
        let errors = || {
            let all = chosen.iter().zip(&*diffs);
            all.filter(|e| *e.1 != 0).map(|(s, &d)| (s, d as u16))
        };
        let spare = self.npar - errors().count();
        let rate = |(s, d): (&Suspect, u16)| match column.suspects.iter().any(|c| c.word == s.word)
        {
            true => self.rate(s, d),
            false => self.rate_stray(s, d),
        };
        let score = spare as f32 * WORD + errors().map(rate).sum::<f32>();
        let mut fixes: Vec<Fix> = errors()
            .map(|(s, diff)| Fix { word: s.word, diff })
            .collect();
        fixes.sort_by_key(|f| f.word);
        best.offer(score, fixes.into_iter());
    }

    /// Solves for the errors being all of `chosen`, one more than there are
    /// parity words, for each value the next parity word could have.
    fn try_beyond(&self, column: &Column, chosen: &[Suspect], best: &mut Best) {
        let g = Galois::get();
        // The correction of each is `sum ^ next * scale`.
        let parts: Vec<(u32, u32)> = (0..chosen.len())
            .map(|j| {
                let (sum, scale) = quotient(g, chosen, j, &column.syn);
                (g.mul(sum, scale), scale)
            })
            .collect();
        // The most that the errors from each on can add to the score.
        let mut most = vec![0.0; chosen.len() + 1];
        for (j, s) in chosen.iter().enumerate().rev() {
            most[j] = most[j + 1] + self.likely[0] + self.odds[s.word / SECTOR_WORDS];
        }
        'next: for next in 0..=u16::MAX as u32 {
            let mut score = -WORD;
            let floor = best.floor();
            for (j, (s, &(sum, scale))) in chosen.iter().zip(&parts).enumerate() {
                let diff = sum ^ g.mul(next, scale);
                score += self.rate(s, diff as u16);
                // With one of them right, it's no more than `npar` errors.
                if diff == 0 || score + most[j + 1] < floor {
                    continue 'next;
                }
            }
            let fixes = chosen.iter().zip(&parts).map(|(s, &(sum, scale))| Fix {
                word: s.word,
                diff: (sum ^ g.mul(next, scale)) as u16,
            });
            best.offer(score, fixes);
        }
    }
}

/// For errors at `chosen`, what correcting the `j`th takes: with `q` the
/// polynomial whose roots are the others' locators, `Σ q[i] syn[i]` over the
/// parity words there are, and `1 / q(locator)`. Their product is the
/// correction, as every other error cancels out of the sum.
fn quotient(g: &Galois, chosen: &[Suspect], j: usize, syn: &[u32]) -> (u32, u32) {
    let mut q = [0u32; MAX_NPAR + 1];
    q[0] = 1;
    let others = chosen.iter().enumerate().filter(|o| o.0 != j);
    for (degree, (_, s)) in others.enumerate() {
        for i in (0..=degree).rev() {
            q[i + 1] ^= q[i];
            q[i] = g.mul_exp(q[i], s.pos);
        }
        // `q` was multiplied by `x + locator`: shifted up, plus scaled.
    }
    let sum = q.iter().zip(syn).fold(0, |sum, (&q, &s)| sum ^ g.mul(q, s));
    let pos = chosen[j].pos;
    let value = (0..chosen.len()).fold(0, |v, i| v ^ g.mul_exp(q[i], pos * i % parity::MAX));
    (sum, g.div(1, value))
}

/// The ways to choose `k` of `n`.
fn choices(n: usize, k: usize) -> usize {
    if k > n {
        return 0;
    }
    (0..k).fold(1usize, |c, i| c.saturating_mul(n - i) / (i + 1))
}

/// Calls `f` with each choice of `k` of `items`, in order, those of the first
/// items first.
fn for_each_choice<T: Copy>(items: &[T], k: usize, f: &mut impl FnMut(&[T])) {
    if k > items.len() {
        return;
    }
    let mut at: Vec<usize> = (0..k).collect();
    let mut chosen: Vec<T> = items[..k].to_vec();
    loop {
        f(&chosen);
        // The first index that can move up without meeting the next one;
        // those before it start over.
        let Some(i) = (0..k).find(|&i| at[i] + 1 < at.get(i + 1).copied().unwrap_or(items.len()))
        else {
            return;
        };
        at[i] += 1;
        for (n, a) in at[..i].iter_mut().enumerate() {
            *a = n;
        }
        for n in 0..=i {
            chosen[n] = items[at[n]];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STRIDE: usize = SECTOR_WORDS * 2;
    const NPAR: usize = 8;

    struct Rand(u64);

    impl Rand {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    /// Something like music: two tones and some noise, in words.
    fn music(words: usize) -> Vec<i16> {
        let mut rand = Rand(0x1234_5678_9abc_def1);
        (0..words)
            .map(|w| {
                let t = (w / 2) as f32;
                let tones = (t * 0.031).sin() * 7000.0 + (t * 0.17 + (w % 2) as f32).sin() * 2000.0;
                tones as i16 + rand.below(800) as i16 - 400
            })
            .collect()
    }

    fn frames(words: &[i16]) -> Vec<u32> {
        let pairs = words.as_chunks::<2>().0.iter();
        pairs
            .map(|&[l, r]| l as u16 as u32 | (r as u16 as u32) << 16)
            .collect()
    }

    fn encode(words: &[i16]) -> ParityEncoder {
        let frames = frames(words);
        let mut enc = ParityEncoder::new(Geometry::new(frames.len() as u64, STRIDE));
        enc.push(&frames);
        enc
    }

    /// Conceals word `w` as an error, if it can be told from its neighbours'.
    fn conceal(words: &mut [i16], hit: &mut Vec<usize>, w: usize) -> bool {
        let mean = ((words[w - 2] as i32 + words[w + 2] as i32) >> 1) as i16;
        let free = [w - 2, w, w + 2].iter().all(|w| !hit.contains(w));
        if free && mean != words[w] {
            words[w] = mean;
            hit.push(w);
            return true;
        }
        false
    }

    #[test]
    fn repairs_concealed_damage() {
        // The entry's rip starts `SHIFT` frames after ours.
        const SHIFT: usize = 5;
        let len = STRIDE * 40;
        let disc = music(len + SHIFT * 2);
        let clean = &disc[..len];
        let entry = encode(&disc[SHIFT * 2..]);
        let offset = -(SHIFT as i64);
        let geo = entry.geometry();
        let db_syn = entry.syndrome(NPAR, STRIDE, 0);

        let mut rip = clean.to_vec();
        let mut hit = Vec::new();
        let mut rand = Rand(99);
        // A scratch over ten turns, a sector each.
        let rows: Vec<usize> = (0..10).map(|k| 3 + k * 3).collect();
        for &row in &rows {
            for w in row * STRIDE..row * STRIDE + SECTOR_WORDS {
                if rand.below(100) < 45 {
                    conceal(&mut rip, &mut hit, w);
                }
            }
        }
        let count = |hit: &[usize], c: usize| hit.iter().filter(|&&w| w % STRIDE == c).count();
        // A column with an error more than there are parity words...
        let full = (4..SECTOR_WORDS - 4)
            .find(|&c| {
                let (mut rip, mut hit) = (rip.clone(), hit.clone());
                for &row in &rows {
                    if count(&hit, c) <= NPAR {
                        conceal(&mut rip, &mut hit, row * STRIDE + c);
                    }
                }
                count(&hit, c) == NPAR + 1
            })
            .expect("some column has room for them");
        for &row in &rows {
            if count(&hit, full) <= NPAR {
                conceal(&mut rip, &mut hit, row * STRIDE + full);
            }
        }
        // ... and one with an error where there is no other.
        let stray = (4..SECTOR_WORDS - 4)
            .find(|&c| {
                count(&hit, c) == NPAR / 2 + 1 && conceal(&mut rip, &mut hit, 35 * STRIDE + c)
            })
            .map(|c| 35 * STRIDE + c)
            .expect("some column has enough errors");

        let enc = encode(&rip);
        assert!(parity::compute_fixes(&enc, &db_syn, NPAR, offset).is_none());
        let all = frames(&rip);
        let mut reads = Vec::new();
        let fixes = compute_fixes(&enc, &db_syn, NPAR, offset, |audio, sectors| {
            reads.push(sectors.to_vec());
            for (n, run) in all.chunks(1000).enumerate() {
                audio.push(n as u64 * 1000, run);
            }
            Some(())
        })
        .expect("repairable");
        for f in &fixes {
            rip[f.word] = (rip[f.word] as u16 ^ f.diff) as i16;
        }
        assert!(rip == clean, "the fixes must restore the audio");
        assert_eq!(fixes.len(), hit.len());
        assert!(fixes.is_sorted_by_key(|f| f.word));
        // The stray error's sector was read once the error was located.
        let sector = stray / SECTOR_WORDS;
        assert_eq!(reads.len(), 2, "{reads:?}");
        assert!(!reads[0].contains(&sector));
        assert_eq!(reads[1], [sector - 1, sector, sector + 1]);
        assert_eq!(geo.stride, STRIDE);
    }

    #[test]
    fn leaves_other_audio_alone() {
        let clean = music(STRIDE * 40);
        let entry = encode(&clean);
        let db_syn = entry.syndrome(NPAR, STRIDE, 0);
        // Out of line with the entry from the middle on: not worth a decode.
        let mut slipped = clean.clone();
        slipped[STRIDE * 20..].rotate_left(2);
        let enc = encode(&slipped);
        let read = |_: &mut Kept, _: &[usize]| panic!("nothing to read for");
        assert!(compute_fixes(&enc, &db_syn, NPAR, 0, read).is_none());

        // Errors a drive let through as they were can't be told.
        let mut rand = Rand(7);
        let mut noisy = clean;
        for row in (3..33).step_by(3) {
            for w in &mut noisy[row * STRIDE..row * STRIDE + SECTOR_WORDS] {
                if rand.below(100) < 35 {
                    *w = rand.below(65536) as u16 as i16;
                }
            }
        }
        let enc = encode(&noisy);
        let all = frames(&noisy);
        let mut reads = 0;
        let fixes = compute_fixes(&enc, &db_syn, NPAR, 0, |audio, _| {
            reads += 1;
            audio.push(0, &all);
            Some(())
        });
        assert!(fixes.is_none());
        assert_eq!(reads, 1);
    }

    #[test]
    fn copes_with_any_parity_data() {
        let clean = music(STRIDE * 12);
        let entry = encode(&clean);
        let half = (STRIDE / 4) as i64;
        let mut rand = Rand(3);
        let mut tried = 0;
        for npar in 1..=MAX_NPAR {
            for offset in [0, 1 - half, half - 1] {
                // An entry that has our audio at this offset, but for errors
                // in two rows (some concealed) and, in some columns, noise.
                let mut db_syn = entry.syndrome(npar, STRIDE, -offset);
                for _ in 0..STRIDE / 40 {
                    let at = rand.below(db_syn.len());
                    db_syn[at] ^= rand.below(65536) as u16;
                }
                let (mut rip, mut hit) = (clean.clone(), Vec::new());
                for _ in 0..STRIDE / 2 {
                    let w = (4 + 4 * rand.below(2)) * STRIDE + rand.below(STRIDE);
                    match rand.below(20) {
                        0 => rip[w] ^= 77,
                        _ => _ = conceal(&mut rip, &mut hit, w),
                    }
                }
                let all = frames(&rip);
                _ = compute_fixes(&encode(&rip), &db_syn, npar, offset, |audio, _| {
                    tried += 1;
                    audio.push(0, &all);
                    Some(())
                });
            }
        }
        assert!(tried > 20, "only {tried} got as far as reading the audio");
    }

    #[test]
    fn keeps_the_sectors_asked_for() {
        let words = music(SECTOR_WORDS * 6);
        let mut kept = Kept::new(6);
        kept.keep(&[4, 1]);
        for (n, run) in frames(&words).chunks(700).enumerate() {
            kept.push(n as u64 * 700, run);
        }
        // Adding one leaves the others as they were.
        kept.keep(&[1, 2]);
        kept.push(588 * 2, &frames(&words)[588 * 2..588 * 3]);
        for (w, &x) in words.iter().enumerate() {
            let want = [1, 2, 4].contains(&(w / SECTOR_WORDS)).then_some(x);
            assert_eq!(kept.get(w), want, "word {w}");
        }
        assert_eq!(kept.get(words.len()), None);
        assert_eq!(kept.kept_words().count(), SECTOR_WORDS * 3);
    }

    #[test]
    fn tries_every_choice_once() {
        for (n, k) in [(5, 3), (6, 6), (7, 1), (4, 0), (3, 4)] {
            let items: Vec<usize> = (0..n).collect();
            let mut seen = std::collections::HashSet::new();
            for_each_choice(&items, k, &mut |c| {
                assert!(c.is_sorted() && c.len() == k);
                assert!(seen.insert(c.to_vec()), "{c:?} twice");
            });
            assert_eq!(seen.len(), choices(n, k), "{k} of {n}");
        }
        assert_eq!(choices(17, 8), 24310);
    }
}
