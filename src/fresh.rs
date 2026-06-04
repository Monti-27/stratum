use std::path::Path;

use anyhow::Result;
use rustc_hash::FxHashMap;

use crate::builder::{MAX_FILE_BYTES, looks_binary, wanted};
use crate::git::{self, Blobs, Sha};
use crate::index::Hit;
use crate::tokenize;

const K1: f64 = 1.2;
const B: f64 = 0.75;

struct File {
    path: String,
    counts: FxHashMap<String, u32>,
    tokens: u32,
}

pub struct Snapshot {
    files: Vec<File>,
}

impl Snapshot {
    pub fn read(repo: &Path, commit: &Sha, suffixes: &[String]) -> Result<Self> {
        let mut blobs = Blobs::open(repo)?;
        let mut content = Vec::new();
        let mut files = Vec::new();
        for change in git::tree(repo, commit)? {
            let Some(sha) = change.blob else { continue };
            if !wanted(&change.path, suffixes) {
                continue;
            }
            blobs.read(&sha, &mut content)?;
            if content.is_empty() || content.len() > MAX_FILE_BYTES || looks_binary(&content) {
                continue;
            }
            let mut counts = FxHashMap::default();
            let tokens = tokenize::count(&content, &mut counts);
            files.push(File {
                path: change.path,
                counts,
                tokens,
            });
        }
        Ok(Self { files })
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn paths(&self) -> Vec<&str> {
        let mut paths: Vec<&str> = self.files.iter().map(|file| file.path.as_str()).collect();
        paths.sort_unstable();
        paths
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<Hit> {
        if self.files.is_empty() {
            return Vec::new();
        }
        let files = self.files.len() as f64;
        let total_tokens: u64 = self.files.iter().map(|file| u64::from(file.tokens)).sum();
        let average_tokens = (total_tokens as f64 / files).max(1.0);

        let mut scores = vec![0.0f64; self.files.len()];
        for term in tokenize::query_terms(query) {
            let containing = self
                .files
                .iter()
                .filter(|file| file.counts.contains_key(&term))
                .count() as f64;
            if containing == 0.0 {
                continue;
            }
            let weight = (1.0 + (files - containing + 0.5) / (containing + 0.5)).ln();
            for (file, score) in self.files.iter().zip(&mut scores) {
                if let Some(&frequency) = file.counts.get(&term) {
                    let norm = K1 * (1.0 - B + B * f64::from(file.tokens) / average_tokens);
                    let frequency = f64::from(frequency);
                    *score += weight * frequency * (K1 + 1.0) / (frequency + norm);
                }
            }
        }

        let mut hits: Vec<Hit> = self
            .files
            .iter()
            .zip(&scores)
            .filter(|(_, score)| **score > 0.0)
            .map(|(file, &score)| Hit {
                path: file.path.clone(),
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
        hits
    }
}
