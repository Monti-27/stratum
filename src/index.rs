use std::path::Path;

use anyhow::{Result, bail};
use rustc_hash::FxHashMap;

use crate::git::Sha;
use crate::layout::Meta;
use crate::segment::Reader;
use crate::{tokenize, varint};

const K1: f64 = 1.2;
const B: f64 = 0.75;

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
