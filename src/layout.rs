use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};

use crate::git::Sha;

const META: &str = "meta.bin";
const META_IN_PROGRESS: &str = "meta.bin.partial";

#[derive(Serialize, Deserialize, Clone, Copy)]
pub struct Entry {
    pub path: u32,
    pub blob: u32,
}

#[derive(Serialize, Deserialize)]
pub struct Commit {
    pub sha: Sha,
    pub time: i64,
    pub added: Vec<u32>,
    pub removed: Vec<u32>,
    pub files: u32,
    pub tokens: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
pub struct Segment {
    pub id: u32,
    pub first_blob: u32,
    pub blobs: u32,
}

#[derive(Serialize, Deserialize)]
pub struct Meta {
    pub repo: String,
    pub suffixes: Vec<String>,
    pub checkpoint_every: usize,
    pub paths: Vec<String>,
    pub entries: Vec<Entry>,
    pub blob_shas: Vec<Sha>,
    pub blob_tokens: Vec<u32>,
    pub skipped: Vec<Sha>,
    pub commits: Vec<Commit>,
    pub checkpoints: Vec<Vec<u8>>,
    pub segments: Vec<Segment>,
    pub next_segment: u32,
}

impl Meta {
    pub fn exists(dir: &Path) -> bool {
        dir.join(META).exists()
    }

    pub fn path(dir: &Path) -> PathBuf {
        dir.join(META)
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let file =
            File::open(dir.join(META)).with_context(|| format!("no index at {}", dir.display()))?;
        Ok(bincode::deserialize_from(BufReader::new(file))?)
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let partial = dir.join(META_IN_PROGRESS);
        let mut writer = BufWriter::new(File::create(&partial)?);
        bincode::serialize_into(&mut writer, self)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        fs::rename(partial, dir.join(META))?;
        Ok(())
    }

    pub fn live_at(&self, at: usize) -> Result<RoaringBitmap> {
        let checkpoint = at / self.checkpoint_every;
        let mut live = RoaringBitmap::deserialize_from(&self.checkpoints[checkpoint][..])?;
        for commit in &self.commits[checkpoint * self.checkpoint_every + 1..=at] {
            for &entry in &commit.removed {
                live.remove(entry);
            }
            for &entry in &commit.added {
                live.insert(entry);
            }
        }
        Ok(live)
    }
}
