use std::path::Path;

use anyhow::{Result, anyhow, bail};
use rustc_hash::FxHashMap;

use crate::git::{self, Sha};
use crate::layout::Meta;
use crate::segment::Reader;
use crate::{tokenize, varint};

const K1: f64 = 1.2;
const B: f64 = 0.75;
const SECONDS_PER_DAY: i64 = 86_400;
const SHORTEST_COMMIT_PREFIX: usize = 4;

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub path: String,
    pub score: f64,
}

pub struct Index {
    pub meta: Meta,
    segments: Vec<Reader>,
    position: FxHashMap<Sha, usize>,
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn end_of_day(date: &str) -> Option<i64> {
    let mut fields = date.split('-');
    let year: i64 = fields.next()?.parse().ok()?;
    let month: i64 = fields.next()?.parse().ok()?;
    let day: i64 = fields.next()?.parse().ok()?;
    if fields.next().is_some()
        || date.len() != 10
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
    {
        return None;
    }
    Some((days_from_civil(year, month, day) + 1) * SECONDS_PER_DAY - 1)
}

impl Index {
    pub fn open(dir: &Path) -> Result<Self> {
        let meta = Meta::load(dir)?;
        if meta.commits.is_empty() {
            bail!("the index at {} has no commits", dir.display());
        }
        let segments = meta
            .segments
            .iter()
            .map(|part| Reader::open(dir, part.id))
            .collect::<Result<_>>()?;
        let position = meta
            .commits
            .iter()
            .enumerate()
            .map(|(at, commit)| (commit.sha, at))
            .collect();
        Ok(Self {
            meta,
            segments,
            position,
        })
    }

    pub fn latest(&self) -> usize {
        self.meta.commits.len() - 1
    }

    pub fn terms_per_segment(&self) -> Vec<usize> {
        self.segments.iter().map(Reader::term_count).collect()
    }

    pub fn position_of(&self, sha: &Sha) -> Option<usize> {
        self.position.get(sha).copied()
    }

    pub fn resolve(&self, spec: &str) -> Result<usize> {
        if let Some(moment) = end_of_day(spec) {
            let before = self
                .meta
                .commits
                .partition_point(|commit| commit.time <= moment);
            return before
                .checked_sub(1)
                .ok_or_else(|| anyhow!("the index has no commit on or before {spec}"));
        }

        let lowered = spec.to_ascii_lowercase();
        if lowered.len() >= SHORTEST_COMMIT_PREFIX
            && lowered.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            let mut matches = self
                .meta
                .commits
                .iter()
                .enumerate()
                .filter(|(_, commit)| hex::encode(commit.sha).starts_with(&lowered));
            if let Some((at, _)) = matches.next() {
                if matches.next().is_some() {
                    bail!("{spec} matches more than one indexed commit");
                }
                return Ok(at);
            }
        }

        let sha = git::resolve(Path::new(&self.meta.repo), spec)?;
        self.position_of(&sha).ok_or_else(|| {
            anyhow!(
                "{} is not one of the {} mainline commits in this index",
                hex::encode(sha),
                self.meta.commits.len()
            )
        })
    }

    pub fn paths_at(&self, at: usize) -> Result<Vec<&str>> {
        let mut paths: Vec<&str> = self
            .meta
            .live_at(at)?
            .iter()
            .map(|entry| self.meta.paths[self.meta.entries[entry as usize].path as usize].as_str())
            .collect();
        paths.sort_unstable();
        Ok(paths)
    }

    pub fn search(&self, at: usize, query: &str, limit: usize) -> Result<Vec<Hit>> {
        let commit = &self.meta.commits[at];
        if commit.files == 0 {
            return Ok(Vec::new());
        }
        let files = f64::from(commit.files);
        let average_tokens = (commit.tokens as f64 / files).max(1.0);

        let mut live: Vec<(u32, u32)> = self
            .meta
            .live_at(at)?
            .iter()
            .map(|entry| {
                let entry = self.meta.entries[entry as usize];
                (entry.blob, entry.path)
            })
            .collect();
        live.sort_unstable();
        let mut scores = vec![0.0f64; live.len()];
        let mut matched: Vec<(usize, u32)> = Vec::new();

        for term in tokenize::query_terms(query) {
            matched.clear();
            let mut cursor = 0;
            for segment in &self.segments {
                let Some(list) = segment.find(&term) else {
                    continue;
                };
                let mut at_byte = 0;
                let mut blob = 0u32;
                while at_byte < list.bytes.len() && cursor < live.len() {
                    blob += varint::read(list.bytes, &mut at_byte);
                    let frequency = varint::read(list.bytes, &mut at_byte);
                    while cursor < live.len() && live[cursor].0 < blob {
                        cursor += 1;
                    }
                    while cursor < live.len() && live[cursor].0 == blob {
                        matched.push((cursor, frequency));
                        cursor += 1;
                    }
                }
            }
            if matched.is_empty() {
                continue;
            }
            let containing = matched.len() as f64;
            let weight = (1.0 + (files - containing + 0.5) / (containing + 0.5)).ln();
            for &(slot, frequency) in &matched {
                let tokens = f64::from(self.meta.blob_tokens[live[slot].0 as usize]);
                let norm = K1 * (1.0 - B + B * tokens / average_tokens);
                let frequency = f64::from(frequency);
                scores[slot] += weight * frequency * (K1 + 1.0) / (frequency + norm);
            }
        }

        let mut hits: Vec<Hit> = scores
            .iter()
            .zip(&live)
            .filter(|(score, _)| **score > 0.0)
            .map(|(&score, &(_, path))| Hit {
                path: self.meta.paths[path as usize].clone(),
                score,
            })
            .collect();
        hits.sort_unstable_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.path.cmp(&right.path))
        });
        hits.truncate(limit);
        Ok(hits)
    }
}

#[cfg(test)]
mod tests {
    use super::end_of_day;

    #[test]
    fn dates_resolve_to_the_last_second_of_that_day_in_utc() {
        assert_eq!(end_of_day("1970-01-01"), Some(86_399));
        assert_eq!(end_of_day("2026-03-01"), Some(1_772_409_599));
        assert_eq!(end_of_day("2026-13-01"), None);
        assert_eq!(end_of_day("abcdef12"), None);
    }
}
