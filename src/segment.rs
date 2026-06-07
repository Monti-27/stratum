use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fst::Streamer;
use memmap2::Mmap;

use crate::varint;

const RECORD_BYTES: usize = 20;
const KINDS: [&str; 3] = ["fst", "tbl", "bin"];

#[derive(Default)]
pub struct Postings {
    pub last_blob: u32,
    pub count: u32,
    pub bytes: Vec<u8>,
}

impl Postings {
    pub fn push(&mut self, blob: u32, frequency: u32) {
        varint::write(&mut self.bytes, blob - self.last_blob);
        varint::write(&mut self.bytes, frequency);
        self.last_blob = blob;
        self.count += 1;
    }
}

#[derive(Clone, Copy)]
pub struct List<'a> {
    pub bytes: &'a [u8],
    pub count: u32,
    pub last_blob: u32,
}

fn file(dir: &Path, id: u32, kind: &str) -> PathBuf {
    dir.join(format!("segment-{id:05}.{kind}"))
}

pub fn bytes_on_disk(dir: &Path, id: u32) -> u64 {
    KINDS
        .iter()
        .filter_map(|kind| fs::metadata(file(dir, id, kind)).ok())
        .map(|meta| meta.len())
        .sum()
}

pub fn remove(dir: &Path, id: u32) -> Result<()> {
    for kind in KINDS {
        fs::remove_file(file(dir, id, kind))?;
    }
    Ok(())
}

struct Writer {
    dictionary: fst::MapBuilder<BufWriter<File>>,
    table: BufWriter<File>,
    postings: BufWriter<File>,
    terms: u64,
    offset: u64,
}

impl Writer {
    fn create(dir: &Path, id: u32) -> Result<Self> {
        Ok(Self {
            dictionary: fst::MapBuilder::new(BufWriter::new(File::create(file(dir, id, "fst"))?))?,
            table: BufWriter::new(File::create(file(dir, id, "tbl"))?),
            postings: BufWriter::new(File::create(file(dir, id, "bin"))?),
            terms: 0,
            offset: 0,
        })
    }

    fn start(&mut self, term: &[u8]) -> Result<()> {
        self.dictionary.insert(term, self.terms)?;
        self.terms += 1;
        Ok(())
    }

    fn append(&mut self, bytes: &[u8]) -> Result<u32> {
        self.postings.write_all(bytes)?;
        Ok(bytes.len() as u32)
    }

    fn end(&mut self, length: u32, count: u32, last_blob: u32) -> Result<()> {
        self.table.write_all(&self.offset.to_le_bytes())?;
        self.table.write_all(&length.to_le_bytes())?;
        self.table.write_all(&count.to_le_bytes())?;
        self.table.write_all(&last_blob.to_le_bytes())?;
        self.offset += u64::from(length);
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.dictionary.finish()?;
        self.table.flush()?;
        self.postings.flush()?;
        self.table.get_ref().sync_all()?;
        self.postings.get_ref().sync_all()?;
        Ok(())
    }
}

pub fn write(dir: &Path, id: u32, mut terms: Vec<(String, Postings)>) -> Result<()> {
    terms.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    let mut writer = Writer::create(dir, id)?;
    for (term, list) in &terms {
        writer.start(term.as_bytes())?;
        let length = writer.append(&list.bytes)?;
        writer.end(length, list.count, list.last_blob)?;
    }
    writer.finish()
}

pub struct Reader {
    terms: fst::Map<Mmap>,
    table: Mmap,
    postings: Mmap,
}

fn map(path: PathBuf) -> Result<Mmap> {
    let file = File::open(&path).with_context(|| format!("could not open {}", path.display()))?;
    Ok(unsafe { Mmap::map(&file)? })
}

impl Reader {
    pub fn open(dir: &Path, id: u32) -> Result<Self> {
        Ok(Self {
            terms: fst::Map::new(map(file(dir, id, "fst"))?)?,
            table: map(file(dir, id, "tbl"))?,
            postings: map(file(dir, id, "bin"))?,
        })
    }

    pub fn term_count(&self) -> usize {
        self.terms.len()
    }

    fn list(&self, index: usize) -> List<'_> {
        let record = &self.table[index * RECORD_BYTES..(index + 1) * RECORD_BYTES];
        let offset = u64::from_le_bytes(record[0..8].try_into().unwrap()) as usize;
        let length = u32::from_le_bytes(record[8..12].try_into().unwrap()) as usize;
        List {
            bytes: &self.postings[offset..offset + length],
            count: u32::from_le_bytes(record[12..16].try_into().unwrap()),
            last_blob: u32::from_le_bytes(record[16..20].try_into().unwrap()),
        }
    }

    pub fn find(&self, term: &str) -> Option<List<'_>> {
        self.terms.get(term).map(|index| self.list(index as usize))
    }
}

pub fn merge(dir: &Path, sources: &[Reader], id: u32) -> Result<u64> {
    let mut writer = Writer::create(dir, id)?;
    let mut union = sources
        .iter()
        .map(|source| source.terms.stream())
        .collect::<fst::map::OpBuilder>()
        .union();
    let mut parts: Vec<(usize, u64)> = Vec::new();
    let mut rebased = Vec::new();

    while let Some((term, found)) = union.next() {
        parts.clear();
        parts.extend(found.iter().map(|part| (part.index, part.value)));
        parts.sort_unstable();

        writer.start(term)?;
        let mut length = 0;
        let mut count = 0;
        let mut last_blob = 0;
        for &(source, index) in &parts {
            let list = sources[source].list(index as usize);
            let mut at = 0;
            let first_blob = varint::read(list.bytes, &mut at);
            rebased.clear();
            varint::write(&mut rebased, first_blob - last_blob);
            length += writer.append(&rebased)?;
            length += writer.append(&list.bytes[at..])?;
            count += list.count;
            last_blob = list.last_blob;
        }
        writer.end(length, count, last_blob)?;
    }
    let terms = writer.terms;
    writer.finish()?;
    Ok(terms)
}
