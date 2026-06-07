use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use stratum::builder::{self, Builder};
use stratum::fresh::Snapshot;
use stratum::git;
use stratum::index::Index;
use stratum::layout::Meta;
use tempfile::TempDir;

const QUERIES: [&str; 6] = [
    "parse http response",
    "unused_import",
    "retryBudget",
    "tokenizer for camelCase words",
    "connection pool",
    "nothing matches zzqx",
];

struct Repo {
    dir: TempDir,
    clock: i64,
}

impl Repo {
    fn new() -> Self {
        let repo = Self {
            dir: TempDir::new().unwrap(),
            clock: 1_700_000_000,
        };
        repo.git(&["init", "-q", "-b", "main"]);
        repo
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn git(&self, args: &[&str]) {
        let date = format!("{} +0000", self.clock);
        let status = Command::new("git")
            .current_dir(self.path())
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn write(&self, path: &str, content: impl AsRef<[u8]>) {
        let full = self.path().join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }

    fn commit(&mut self, message: &str) {
        self.clock += 86_400;
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", message]);
    }
}

fn sample() -> Repo {
    let mut repo = Repo::new();
    repo.write(
        "src/http.rs",
        "fn parse_http_response(raw: &str) -> Response { parseHeaders(raw) }\n",
    );
    repo.write(
        "src/lint.rs",
        "pub fn unused_import(checker: &Checker) { checker.report(UnusedImport) }\n",
    );
    repo.write(
        "README.md",
        "A tokenizer for camelCase words and a connection pool.\n",
    );
    repo.commit("start");

    repo.write(
        "src/pool.rs",
        "struct ConnectionPool { idle: Vec<Connection>, retryBudget: u32 }\n",
    );
    repo.write(
        "src/http.rs",
        "fn parse_http_response(raw: &str) -> Response { parse_headers(raw); parse_body(raw) }\n",
    );
    repo.commit("pool and body parsing");

    repo.write("logo.bin", [0u8, 159, 146, 150, 0, 1, 2]);
    repo.write(
        "src/copy_of_lint.rs",
        "pub fn unused_import(checker: &Checker) { checker.report(UnusedImport) }\n",
    );
    repo.commit("a binary file and a duplicate");

    repo.git(&["mv", "src", "crates"]);
    repo.commit("move every source file");

    fs::remove_file(repo.path().join("crates/pool.rs")).unwrap();
    repo.write(
        "crates/http.rs",
        "fn parse_http_response(raw: &str) -> Response { parseHeaders(raw) }\n",
    );
    repo.commit("drop the pool, restore old parsing");

    repo.commit("nothing changed");

    repo.write(
        "crates/retry.rs",
        "const RETRY_BUDGET: u32 = 3;\nfn retryBudget() -> u32 { RETRY_BUDGET }\n",
    );
    repo.write("README.md", "A tokenizer for camelCase words.\n");
    repo.commit("retries");
    repo
}

fn build(repo: &Path, out: &Path, rev: &str, suffixes: &[&str], segment_bytes: usize) {
    let suffixes = suffixes.iter().map(|suffix| suffix.to_string()).collect();
    let mut builder = Builder::create(repo, out, suffixes)
        .unwrap()
        .segment_bytes(segment_bytes);
    for commit in git::history(repo, rev, None).unwrap() {
        builder.apply(&commit).unwrap();
    }
    builder.finish().unwrap();
}

fn update(out: &Path, rev: &str, segment_bytes: usize) -> usize {
    let mut builder = Builder::resume(out).unwrap().segment_bytes(segment_bytes);
    let newest = builder.newest().unwrap();
    let commits = git::history_after(builder.repo(), &newest, rev).unwrap();
    for commit in &commits {
        builder.apply(commit).unwrap();
    }
    builder.finish().unwrap();
    commits.len()
}

fn assert_matches_from_scratch(out: &Path) {
    let index = Index::open(out).unwrap();
    let repo = PathBuf::from(&index.meta.repo);
    for at in 0..=index.latest() {
        let commit = &index.meta.commits[at];
        let snapshot = Snapshot::read(&repo, &commit.sha, &index.meta.suffixes).unwrap();
        assert_eq!(
            index.paths_at(at).unwrap(),
            snapshot.paths(),
            "files at commit {at}"
        );
        assert_eq!(commit.files as usize, snapshot.len());
        for query in QUERIES {
            assert_eq!(
                index.search(at, query, 10).unwrap(),
                snapshot.search(query, 10),
                "{query:?} at commit {at}"
            );
        }
    }
}

#[test]
fn every_commit_matches_an_index_built_from_that_commit_alone() {
    let repo = sample();
    let out = TempDir::new().unwrap();
    build(repo.path(), out.path(), "HEAD", &[], usize::MAX);

    let index = Index::open(out.path()).unwrap();
    assert_eq!(index.meta.commits.len(), 7);
    assert_eq!(index.meta.segments.len(), 1);
    assert_matches_from_scratch(out.path());
}

#[test]
fn search_sees_only_what_existed_at_that_commit() {
    let repo = sample();
    let out = TempDir::new().unwrap();
    build(repo.path(), out.path(), "HEAD", &[], usize::MAX);
    let index = Index::open(out.path()).unwrap();

    let paths = |at: usize, query: &str| -> Vec<String> {
        index
            .search(at, query, 10)
            .unwrap()
            .into_iter()
            .map(|hit| hit.path)
            .collect()
    };
    assert!(
        paths(0, "connection pool retryBudget")
            .iter()
            .all(|path| path != "src/pool.rs")
    );
    assert_eq!(paths(1, "retryBudget"), ["src/pool.rs"]);
    assert_eq!(paths(3, "retryBudget"), ["crates/pool.rs"]);
    assert!(paths(4, "retryBudget").is_empty());
    assert_eq!(paths(6, "retryBudget"), ["crates/retry.rs"]);
    assert_eq!(
        paths(2, "unused_import"),
        ["src/copy_of_lint.rs", "src/lint.rs"]
    );
}

#[test]
fn moving_or_restoring_a_file_indexes_no_new_content() {
    let repo = sample();
    let out = TempDir::new().unwrap();
    build(repo.path(), out.path(), "HEAD", &[], usize::MAX);
    let meta = Meta::load(out.path()).unwrap();

    assert_eq!(meta.blob_tokens.len(), 7);
    assert_eq!(meta.skipped.len(), 1);
    assert!(meta.entries.len() > meta.blob_tokens.len());
    assert!(meta.commits[5].added.is_empty() && meta.commits[5].removed.is_empty());
}

#[test]
fn suffix_filter_leaves_other_files_out() {
    let repo = sample();
    let out = TempDir::new().unwrap();
    build(repo.path(), out.path(), "HEAD", &[".rs"], usize::MAX);

    let index = Index::open(out.path()).unwrap();
    assert!(
        index
            .paths_at(index.latest())
            .unwrap()
            .iter()
            .all(|path| path.ends_with(".rs"))
    );
    assert_matches_from_scratch(out.path());
}

#[test]
fn small_segments_give_the_same_answers_as_one() {
    let repo = sample();
    let out = TempDir::new().unwrap();
    build(repo.path(), out.path(), "HEAD", &[], 1);

    assert!(Meta::load(out.path()).unwrap().segments.len() > 2);
    assert_matches_from_scratch(out.path());
}

#[test]
fn updating_gives_the_same_answers_as_building_in_one_go() {
    let repo = sample();
    let grown = TempDir::new().unwrap();
    build(repo.path(), grown.path(), "HEAD~4", &[], usize::MAX);
    assert_eq!(update(grown.path(), "HEAD~2", usize::MAX), 2);
    assert_eq!(update(grown.path(), "HEAD", usize::MAX), 2);
    assert_eq!(update(grown.path(), "HEAD", usize::MAX), 0);

    let meta = Meta::load(grown.path()).unwrap();
    assert_eq!(meta.commits.len(), 7);
    assert_eq!(meta.segments.len(), 2);
    assert_matches_from_scratch(grown.path());
}

#[test]
fn compacting_keeps_every_answer_and_leaves_one_segment() {
    let repo = sample();
    let out = TempDir::new().unwrap();
    build(repo.path(), out.path(), "HEAD", &[], 1);
    let before = Meta::load(out.path()).unwrap().segments.len();

    assert!(builder::compact(out.path()).unwrap().is_some());
    assert_eq!(Meta::load(out.path()).unwrap().segments.len(), 1);
    assert!(builder::compact(out.path()).unwrap().is_none());

    let segment_files = fs::read_dir(out.path()).unwrap().filter(|entry| {
        entry
            .as_ref()
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("segment-")
    });
    assert_eq!(segment_files.count(), 3);
    assert!(before > 1);
    assert_matches_from_scratch(out.path());
}

#[test]
fn update_refuses_a_history_that_does_not_continue() {
    let mut repo = sample();
    let out = TempDir::new().unwrap();
    build(repo.path(), out.path(), "HEAD", &[], usize::MAX);

    repo.git(&["reset", "-q", "--hard", "HEAD~2"]);
    repo.write("crates/other.rs", "fn other() {}\n");
    repo.commit("a different future");

    let builder = Builder::resume(out.path()).unwrap();
    let newest = builder.newest().unwrap();
    assert!(git::history_after(builder.repo(), &newest, "HEAD").is_err());
}

#[test]
fn building_over_an_existing_index_is_refused() {
    let repo = sample();
    let out = TempDir::new().unwrap();
    build(repo.path(), out.path(), "HEAD", &[], usize::MAX);
    assert!(Builder::create(repo.path(), out.path(), Vec::new()).is_err());
}

#[test]
fn commits_resolve_by_date_prefix_and_git_name() {
    let repo = sample();
    let out = TempDir::new().unwrap();
    build(repo.path(), out.path(), "HEAD", &[], usize::MAX);
    let index = Index::open(out.path()).unwrap();

    assert_eq!(index.resolve("HEAD").unwrap(), 6);
    assert_eq!(index.resolve("HEAD~3").unwrap(), 3);
    assert_eq!(index.resolve("2023-11-16").unwrap(), 1);
    assert!(index.resolve("2023-11-14").is_err());
    let full = hex::encode(index.meta.commits[2].sha);
    assert_eq!(index.resolve(&full[..12]).unwrap(), 2);
}
