use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use roaring::RoaringBitmap;
use rustc_hash::FxHashMap;

use crate::git::{self, Blobs, Sha};
use crate::layout::{self, Entry, Meta, Segment};
use crate::segment::{self, Postings};
use crate::tokenize;

pub const MAX_FILE_BYTES: usize = 400_000;
pub const CHECKPOINT_EVERY: usize = 64;
pub const SEGMENT_BYTES: usize = 256 << 20;
const BINARY_SNIFF_BYTES: usize = 8_000;

pub fn looks_binary(content: &[u8]) -> bool {
    content[..content.len().min(BINARY_SNIFF_BYTES)].contains(&0)
}

pub fn wanted(path: &str, suffixes: &[String]) -> bool {
    suffixes.is_empty()
        || suffixes
            .iter()
            .any(|suffix| path.ends_with(suffix.as_str()))
}

#[derive(Default, Debug, Clone, Copy)]
pub struct Summary {
    pub commits: usize,
    pub blobs_indexed: usize,
    pub blobs_skipped: usize,
    pub bytes_read: u64,
    pub postings: u64,
    pub segments_written: usize,
}

pub struct Builder {
    dir: PathBuf,
    meta: Meta,
    segment_bytes: usize,
    blobs: Blobs,
    blob_ids: FxHashMap<Sha, Option<u32>>,
    path_ids: FxHashMap<String, u32>,
    entry_ids: FxHashMap<(u32, u32), u32>,
    entry_at_path: FxHashMap<u32, u32>,
    live: RoaringBitmap,
    live_tokens: u64,
    terms: FxHashMap<String, Postings>,
    pending_bytes: usize,
    pending_first_blob: u32,
    content: Vec<u8>,
    counts: FxHashMap<String, u32>,
    pub summary: Summary,
}

impl Builder {
    pub fn create(repo: &Path, dir: &Path, suffixes: Vec<String>) -> Result<Self> {
        if Meta::exists(dir) {
            bail!(
                "{} already holds an index; use `stratum update` to add commits to it",
                dir.display()
            );
        }
        fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
        let meta = Meta {
            repo: git::absolute(repo)?.to_string_lossy().into_owned(),
            suffixes,
            checkpoint_every: CHECKPOINT_EVERY,
            paths: Vec::new(),
            entries: Vec::new(),
            blob_shas: Vec::new(),
            blob_tokens: Vec::new(),
            skipped: Vec::new(),
            commits: Vec::new(),
            checkpoints: Vec::new(),
            segments: Vec::new(),
            next_segment: 0,
        };
        Self::over(dir, meta)
    }

    pub fn resume(dir: &Path) -> Result<Self> {
        Self::over(dir, Meta::load(dir)?)
    }

    fn over(dir: &Path, meta: Meta) -> Result<Self> {
        let mut blob_ids: FxHashMap<Sha, Option<u32>> = meta
            .blob_shas
            .iter()
            .enumerate()
            .map(|(id, sha)| (*sha, Some(id as u32)))
            .collect();
        blob_ids.extend(meta.skipped.iter().map(|sha| (*sha, None)));
        let path_ids = meta
            .paths
            .iter()
            .enumerate()
            .map(|(id, path)| (path.clone(), id as u32))
            .collect();
        let entry_ids = meta
            .entries
            .iter()
            .enumerate()
            .map(|(id, entry)| ((entry.path, entry.blob), id as u32))
            .collect();

        let (live, live_tokens) = match meta.commits.len().checked_sub(1) {
            Some(newest) => (meta.live_at(newest)?, meta.commits[newest].tokens),
            None => (RoaringBitmap::new(), 0),
        };
        let entry_at_path = live
            .iter()
            .map(|entry| (meta.entries[entry as usize].path, entry))
            .collect();

        Ok(Self {
            dir: dir.to_path_buf(),
            blobs: Blobs::open(Path::new(&meta.repo))?,
            pending_first_blob: meta.blob_tokens.len() as u32,
            meta,
            segment_bytes: SEGMENT_BYTES,
            blob_ids,
            path_ids,
            entry_ids,
            entry_at_path,
            live,
            live_tokens,
            terms: FxHashMap::default(),
            pending_bytes: 0,
            content: Vec::new(),
            counts: FxHashMap::default(),
            summary: Summary::default(),
        })
    }

    pub fn segment_bytes(mut self, bytes: usize) -> Self {
        self.segment_bytes = bytes;
        self
    }

    pub fn repo(&self) -> &Path {
        Path::new(&self.meta.repo)
    }

    pub fn newest(&self) -> Option<Sha> {
        self.meta.commits.last().map(|commit| commit.sha)
    }

    fn path_id(&mut self, path: &str) -> u32 {
        if let Some(&id) = self.path_ids.get(path) {
            return id;
        }
        let id = self.meta.paths.len() as u32;
        self.meta.paths.push(path.to_string());
        self.path_ids.insert(path.to_string(), id);
        id
    }

    fn blob_id(&mut self, sha: &Sha) -> Result<Option<u32>> {
        if let Some(&known) = self.blob_ids.get(sha) {
            return Ok(known);
        }
        self.blobs.read(sha, &mut self.content)?;
        self.summary.bytes_read += self.content.len() as u64;

        let usable = !self.content.is_empty()
            && self.content.len() <= MAX_FILE_BYTES
            && !looks_binary(&self.content);
        if !usable {
            self.summary.blobs_skipped += 1;
            self.meta.skipped.push(*sha);
            self.blob_ids.insert(*sha, None);
            return Ok(None);
        }

        let id = self.meta.blob_tokens.len() as u32;
        let total = tokenize::count(&self.content, &mut self.counts);
        self.meta.blob_tokens.push(total);
        self.meta.blob_shas.push(*sha);
        for (term, &frequency) in &self.counts {
            let postings = match self.terms.get_mut(term) {
                Some(postings) => postings,
                None => self.terms.entry(term.clone()).or_default(),
            };
            let before = postings.bytes.len();
            postings.push(id, frequency);
            self.pending_bytes += postings.bytes.len() - before;
        }
        self.summary.postings += self.counts.len() as u64;
        self.summary.blobs_indexed += 1;
        self.blob_ids.insert(*sha, Some(id));
        Ok(Some(id))
    }

    fn entry_id(&mut self, path: u32, blob: u32) -> u32 {
        if let Some(&id) = self.entry_ids.get(&(path, blob)) {
            return id;
        }
        let id = self.meta.entries.len() as u32;
        self.meta.entries.push(Entry { path, blob });
        self.entry_ids.insert((path, blob), id);
        id
    }

    fn tokens_of(&self, entry: u32) -> u64 {
        u64::from(self.meta.blob_tokens[self.meta.entries[entry as usize].blob as usize])
    }

    fn flush_segment(&mut self) -> Result<()> {
        let next_blob = self.meta.blob_tokens.len() as u32;
        if next_blob == self.pending_first_blob {
            return Ok(());
        }
        let id = self.meta.next_segment;
        segment::write(
            &self.dir,
            id,
            std::mem::take(&mut self.terms).into_iter().collect(),
        )?;
        self.meta.segments.push(Segment {
            id,
            first_blob: self.pending_first_blob,
            blobs: next_blob - self.pending_first_blob,
        });
        self.meta.next_segment += 1;
        self.pending_first_blob = next_blob;
        self.pending_bytes = 0;
        self.summary.segments_written += 1;
        Ok(())
    }

    pub fn apply(&mut self, commit: &git::Commit) -> Result<()> {
        let mut added = Vec::new();
        let mut removed = Vec::new();

        for change in &commit.changes {
            if !wanted(&change.path, &self.meta.suffixes) {
                continue;
            }
            let path = self.path_id(&change.path);
            let before = self.entry_at_path.remove(&path);
            let after = match &change.blob {
                Some(sha) => self.blob_id(sha)?.map(|blob| self.entry_id(path, blob)),
                None => None,
            };
            if let Some(entry) = after {
                self.entry_at_path.insert(path, entry);
            }
            if before == after {
                continue;
            }
            if let Some(entry) = before {
                self.live.remove(entry);
                self.live_tokens -= self.tokens_of(entry);
                removed.push(entry);
            }
            if let Some(entry) = after {
                self.live.insert(entry);
                self.live_tokens += self.tokens_of(entry);
                added.push(entry);
            }
        }

        added.sort_unstable();
        removed.sort_unstable();
        if self
            .meta
            .commits
            .len()
            .is_multiple_of(self.meta.checkpoint_every)
        {
            let mut bytes = Vec::with_capacity(self.live.serialized_size());
            self.live.serialize_into(&mut bytes)?;
            self.meta.checkpoints.push(bytes);
        }
        self.meta.commits.push(layout::Commit {
            sha: commit.sha,
            time: commit.time,
            added,
            removed,
            files: self.live.len() as u32,
            tokens: self.live_tokens,
        });
        self.summary.commits += 1;

        if self.pending_bytes >= self.segment_bytes {
            self.flush_segment()?;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Summary> {
        self.flush_segment()?;
        self.meta.save(&self.dir)?;
        Ok(self.summary)
    }
}

pub fn compact(dir: &Path) -> Result<Option<u64>> {
    let mut meta = Meta::load(dir)?;
    if meta.segments.len() < 2 {
        return Ok(None);
    }
    let sources: Vec<segment::Reader> = meta
        .segments
        .iter()
        .map(|part| segment::Reader::open(dir, part.id))
        .collect::<Result<_>>()?;
    let id = meta.next_segment;
    let terms = segment::merge(dir, &sources, id)?;
    drop(sources);

    let replaced = std::mem::replace(
        &mut meta.segments,
        vec![Segment {
            id,
            first_blob: 0,
            blobs: meta.blob_tokens.len() as u32,
        }],
    );
    meta.next_segment += 1;
    meta.save(dir)?;
    for part in replaced {
        segment::remove(dir, part.id)?;
    }
    Ok(Some(terms))
}
