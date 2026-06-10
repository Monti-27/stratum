use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde::Deserialize;

use stratum::builder::{self, Builder, Summary};
use stratum::fresh::Snapshot;
use stratum::git;
use stratum::index::{Hit, Index};
use stratum::layout::Meta;
use stratum::segment;

const PROGRESS_EVERY_COMMITS: usize = 1_000;
const SCORE_TOLERANCE: f64 = 1e-9;

#[derive(Parser)]
#[command(about = "Keyword search over a git repository as it was at any commit")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Index {
        repo: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value = "HEAD")]
        rev: String,
        #[arg(long)]
        last: Option<usize>,
        #[arg(long = "ext")]
        suffixes: Vec<String>,
    },
    Update {
        index: PathBuf,
        #[arg(long, default_value = "HEAD")]
        rev: String,
    },
    Compact {
        index: PathBuf,
    },
    Search {
        index: PathBuf,
        query: String,
        #[arg(long)]
        at: Option<String>,
        #[arg(short = 'k', long, default_value_t = 10)]
        limit: usize,
    },
    Stats {
        index: PathBuf,
    },
    Verify {
        index: PathBuf,
        #[arg(long)]
        queries: PathBuf,
        #[arg(long, default_value_t = 20)]
        commits: usize,
        #[arg(short = 'k', long, default_value_t = 10)]
        limit: usize,
    },
    Bench {
        index: PathBuf,
        #[arg(long)]
        queries: PathBuf,
        #[arg(long, default_value_t = 50)]
        commits: usize,
        #[arg(long, default_value_t = 3)]
        baseline: usize,
        #[arg(short = 'k', long, default_value_t = 10)]
        limit: usize,
    },
    Batch {
        index: PathBuf,
        #[arg(short = 'k', long, default_value_t = 10)]
        limit: usize,
    },
}

#[derive(Deserialize)]
struct Request {
    at: String,
    query: String,
}

fn megabytes(bytes: u64) -> f64 {
    bytes as f64 / 1_048_576.0
}

fn apply_all(builder: &mut Builder, commits: &[git::Commit], started: Instant) -> Result<()> {
    for (done, commit) in commits.iter().enumerate() {
        builder.apply(commit)?;
        if (done + 1) % PROGRESS_EVERY_COMMITS == 0 {
            eprintln!(
                "{}/{} commits, {} distinct contents, {:.0}s",
                done + 1,
                commits.len(),
                builder.summary.blobs_indexed,
                started.elapsed().as_secs_f64()
            );
        }
    }
    Ok(())
}

fn report(summary: Summary, started: Instant) {
    println!("commits            {}", summary.commits);
    println!("contents indexed   {}", summary.blobs_indexed);
    println!("contents skipped   {}", summary.blobs_skipped);
    println!("source read        {:.1} MB", megabytes(summary.bytes_read));
    println!("postings           {}", summary.postings);
    println!("segments written   {}", summary.segments_written);
    println!("seconds            {:.1}", started.elapsed().as_secs_f64());
}

fn build(
    repo: &Path,
    out: &Path,
    rev: &str,
    last: Option<usize>,
    suffixes: Vec<String>,
) -> Result<()> {
    let started = Instant::now();
    let mut builder = Builder::create(repo, out, suffixes)?;
    let commits = git::history(repo, rev, last)?;
    if commits.is_empty() {
        bail!("{rev} has no commits");
    }
    eprintln!(
        "read {} commits from git in {:.1}s",
        commits.len(),
        started.elapsed().as_secs_f64()
    );
    apply_all(&mut builder, &commits, started)?;
    report(builder.finish()?, started);
    Ok(())
}

fn update(dir: &Path, rev: &str) -> Result<()> {
    let started = Instant::now();
    let mut builder = Builder::resume(dir)?;
    let newest = builder.newest().context("the index has no commits")?;
    let commits = git::history_after(builder.repo(), &newest, rev)?;
    if commits.is_empty() {
        println!("already up to date at {}", &hex::encode(newest)[..10]);
        return Ok(());
    }
    apply_all(&mut builder, &commits, started)?;
    report(builder.finish()?, started);
    Ok(())
}

fn compact(dir: &Path) -> Result<()> {
    let started = Instant::now();
    match builder::compact(dir)? {
        Some(terms) => println!(
            "merged into one segment with {terms} terms in {:.1}s",
            started.elapsed().as_secs_f64()
        ),
        None => println!("nothing to merge"),
    }
    Ok(())
}

fn show(hits: &[Hit]) {
    for hit in hits {
        println!("{:8.3}  {}", hit.score, hit.path);
    }
}

fn stats(dir: &Path) -> Result<()> {
    let index = Index::open(dir)?;
    let meta = &index.meta;
    let changes: usize = meta
        .commits
        .iter()
        .map(|commit| commit.added.len() + commit.removed.len())
        .sum();
    let newest = &meta.commits[index.latest()];
    let postings_bytes: u64 = meta
        .segments
        .iter()
        .map(|part| segment::bytes_on_disk(dir, part.id))
        .sum();
    println!("repository         {}", meta.repo);
    println!("commits            {}", meta.commits.len());
    println!("newest commit      {}", hex::encode(newest.sha));
    println!("paths ever seen    {}", meta.paths.len());
    println!("distinct contents  {}", meta.blob_tokens.len());
    println!("file versions      {}", meta.entries.len());
    println!("files at newest    {}", newest.files);
    println!("changes recorded   {}", changes);
    println!("checkpoints        {}", meta.checkpoints.len());
    println!("segments           {}", meta.segments.len());
    for (part, terms) in meta.segments.iter().zip(index.terms_per_segment()) {
        println!(
            "  segment {:<5}    {} contents, {} terms, {:.1} MB",
            part.id,
            part.blobs,
            terms,
            megabytes(segment::bytes_on_disk(dir, part.id))
        );
    }
    println!("postings on disk   {:.1} MB", megabytes(postings_bytes));
    println!(
        "metadata on disk   {:.1} MB",
        megabytes(fs::metadata(Meta::path(dir))?.len())
    );
    Ok(())
}

fn read_queries(path: &Path) -> Result<Vec<String>> {
    let queries: Vec<String> = fs::read_to_string(path)
        .with_context(|| format!("could not read {}", path.display()))?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(String::from)
        .collect();
    if queries.is_empty() {
        bail!("{} has no queries in it", path.display());
    }
    Ok(queries)
}

fn evenly_spaced(newest: usize, wanted: usize) -> Vec<usize> {
    let samples = wanted.clamp(1, newest + 1);
    if samples == 1 {
        return vec![newest];
    }
    (0..samples)
        .map(|sample| sample * newest / (samples - 1))
        .collect()
}

fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * fraction).round() as usize]
}

fn bench(dir: &Path, queries: &Path, commits: usize, baseline: usize, limit: usize) -> Result<()> {
    let index = Index::open(dir)?;
    let queries = read_queries(queries)?;
    let positions = evenly_spaced(index.latest(), commits);

    let mut millis = Vec::with_capacity(positions.len() * queries.len());
    for &at in &positions {
        for query in &queries {
            let started = Instant::now();
            index.search(at, query, limit)?;
            millis.push(started.elapsed().as_secs_f64() * 1e3);
        }
    }
    millis.sort_unstable_by(f64::total_cmp);
    println!(
        "{} searches over {} commits and {} queries",
        millis.len(),
        positions.len(),
        queries.len()
    );
    println!("median             {:.2} ms", percentile(&millis, 0.50));
    println!("95th percentile    {:.2} ms", percentile(&millis, 0.95));
    println!("99th percentile    {:.2} ms", percentile(&millis, 0.99));
    println!("slowest            {:.2} ms", millis[millis.len() - 1]);

    let repo = PathBuf::from(&index.meta.repo);
    let mut seconds = Vec::new();
    for at in evenly_spaced(index.latest(), baseline.max(1))
        .into_iter()
        .take(baseline)
    {
        let started = Instant::now();
        let snapshot = Snapshot::read(&repo, &index.meta.commits[at].sha, &index.meta.suffixes)?;
        snapshot.search(&queries[0], limit);
        seconds.push(started.elapsed().as_secs_f64());
    }
    if !seconds.is_empty() {
        let mean = seconds.iter().sum::<f64>() / seconds.len() as f64;
        println!(
            "indexing one commit from scratch, mean of {}: {:.2} s",
            seconds.len(),
            mean
        );
    }
    Ok(())
}

fn same(left: &[Hit], right: &[Hit]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a.path == b.path && (a.score - b.score).abs() <= SCORE_TOLERANCE)
}

fn verify(dir: &Path, queries: &Path, commits: usize, limit: usize) -> Result<()> {
    let index = Index::open(dir)?;
    let queries = read_queries(queries)?;
    let repo = PathBuf::from(&index.meta.repo);

    let mut compared = 0usize;
    let mut different = 0usize;
    for at in evenly_spaced(index.latest(), commits) {
        let commit = &index.meta.commits[at];
        let snapshot = Snapshot::read(&repo, &commit.sha, &index.meta.suffixes)?;

        let mut wrong_here = usize::from(index.paths_at(at)? != snapshot.paths());

        for query in &queries {
            compared += 1;
            if !same(
                &index.search(at, query, limit)?,
                &snapshot.search(query, limit),
            ) {
                wrong_here += 1;
            }
        }
        different += wrong_here;
        println!(
            "{}  commit {:>6}  {:>6} files  {}",
            &hex::encode(commit.sha)[..10],
            at,
            snapshot.len(),
            if wrong_here == 0 {
                "identical".to_string()
            } else {
                format!("{wrong_here} DIFFERENT")
            }
        );
    }
    println!(
        "{compared} rankings compared against indexes built from scratch, {different} different"
    );
    if different > 0 {
        bail!("the versioned index disagrees with a from-scratch index");
    }
    Ok(())
}

fn batch(dir: &Path, limit: usize) -> Result<()> {
    let index = Index::open(dir)?;
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let started = Instant::now();
    let mut answered = 0usize;
    for line in io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Request = serde_json::from_str(&line)
            .context("each line must be {\"at\": ..., \"query\": ...}")?;
        let at = index.resolve(&request.at)?;
        let paths: Vec<String> = index
            .search(at, &request.query, limit)?
            .into_iter()
            .map(|hit| hit.path)
            .collect();
        writeln!(out, "{}", serde_json::to_string(&paths)?)?;
        answered += 1;
    }
    eprintln!(
        "{answered} queries in {:.2}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Index {
            repo,
            out,
            rev,
            last,
            suffixes,
        } => build(&repo, &out, &rev, last, suffixes),
        Command::Update { index, rev } => update(&index, &rev),
        Command::Compact { index } => compact(&index),
        Command::Bench {
            index,
            queries,
            commits,
            baseline,
            limit,
        } => bench(&index, &queries, commits, baseline, limit),
        Command::Search {
            index,
            query,
            at,
            limit,
        } => {
            let index = Index::open(&index)?;
            let at = match at {
                Some(spec) => index.resolve(&spec)?,
                None => index.latest(),
            };
            let started = Instant::now();
            let hits = index.search(at, &query, limit)?;
            let elapsed = started.elapsed();
            let commit = &index.meta.commits[at];
            eprintln!(
                "{} ({} files), {:.1} ms",
                &hex::encode(commit.sha)[..10],
                commit.files,
                elapsed.as_secs_f64() * 1e3
            );
            show(&hits);
            Ok(())
        }
        Command::Stats { index } => stats(&index),
        Command::Verify {
            index,
            queries,
            commits,
            limit,
        } => verify(&index, &queries, commits, limit),
        Command::Batch { index, limit } => batch(&index, limit),
    }
}
