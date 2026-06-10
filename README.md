# Stratum

Keyword search over a git repository as it was at any commit.

```
$ stratum index ../cpython --out cpython.idx
$ stratum search cpython.idx "asyncio event loop closes socket twice" --at 2015-06-01
1b12c554e5 (3888 files), 0.8 ms
  32.364  Doc/library/asyncio-protocol.rst
  27.146  Lib/test/test_asyncio/test_windows_events.py
  27.001  Lib/test/test_asyncio/test_proactor_events.py
```

You index a repository once. After that, a search at any commit in its history takes about a millisecond and returns exactly what a fresh index of that one commit would return.

## Why I built it

I wrote a benchmark called [Locus](https://github.com/Monti-27/Locus) that asks search systems to find the file behind a bug report. To keep it honest, every system has to search the repository as it was just before the bug was fixed. That meant 928 different snapshots of the same codebase.

Search tools are built around one version of the code. Mine was too. For each bug I read the whole tree, tokenized whatever I had not seen before and scored everything in Python. It worked, and it was the slowest and most awkward part of the project. Nearly every file is identical from one commit to the next, and I was paying for all of them each time.

Stratum is the index I wanted then. It stores each distinct file content once, remembers which commits it was part of, and answers a search at any commit from that.

## Numbers

The tables below were measured on a 2-core Linux VM with 7 GB of memory. Every index covers the full first-parent history of the default branch.

On my Apple Silicon MacBook Pro, the same ruff build (19,023 commits by then) took 36 seconds, the median search was 1.30 ms and the slowest was 4.58 ms. `stratum verify` compared 520 rankings at 20 commits there and found no differences.

| Repository | Commits | Files indexed | Source read | Build time | Peak memory | Index size |
|---|---|---|---|---|---|---|
| uv | 11,654 | all text files | 3.8 GB | 29 s | 152 MB | 60 MB |
| polars | 16,707 | all text files | 2.9 GB | 39 s | 238 MB | 93 MB |
| ruff | 18,998 | all text files | 4.6 GB | 38 s | 307 MB | 128 MB |
| cpython | 99,199 | all text files | 14.8 GB | 169 s | 688 MB | 577 MB |

Search time, from 1,300 searches per repository (26 queries at each of 50 commits spread evenly through the history):

| Repository | Files at the newest commit | Median | 95th percentile | Slowest | One commit indexed from scratch |
|---|---|---|---|---|---|
| uv | 1,836 | 0.33 ms | 0.90 ms | 1.43 ms | 0.19 s |
| polars | 3,721 | 0.50 ms | 1.27 ms | 2.49 ms | 0.28 s |
| ruff | 9,360 | 1.05 ms | 2.48 ms | 3.47 ms | 0.55 s |
| cpython | 5,436 | 1.19 ms | 3.44 ms | 6.68 ms | 0.71 s |

The last column is the alternative: read one commit's tree out of git, tokenize it and search it, using the same tokenizer and the same scoring in the same language. That is between 500 and 600 times slower than asking Stratum.

The other alternative is to keep one index per commit. A single-commit index of ruff is 7.2 MB. Multiply by 18,998 commits and you get about 137 GB. Stratum's index of all of them is 128 MB.

Keeping an index current is cheap. Adding 500 new ruff commits to an existing index took 0.9 seconds.

## Is it correct?

A fast answer that is slightly wrong would be useless for a benchmark, so this is the part I spent the most care on. There are three checks.

**Against a from-scratch index.** `stratum verify` picks commits spread through the history. For each one it throws away everything Stratum knows, reads that commit's files straight from git, builds a plain index and runs the same queries. The file list has to match and every ranking has to match, scores included, to nine decimal places. Across the four repositories above that is 988 rankings at 38 commits with no differences, plus the 520 on my laptop.

**Against a separate implementation.** Locus has its own BM25, written in Python before Stratum existed. I ran every Locus task through Stratum and compared the top 20 files with what Locus had recorded:

| Repository | Tasks | Identical top-20 rankings | Time for all of them |
|---|---|---|---|
| ruff | 928 | 928 | 4.1 s |
| uv | 728 | 728 | 2.4 s |

Two implementations in two languages, written at different times, agree on all 1,656. `scripts/check_against_locus.py` reruns this.

**On a repository built to be awkward.** The integration tests create a small git history with a moved directory, a file restored to an earlier version, the same content at two paths, a binary file, a deleted file and a commit that changes nothing. Every query at every commit is compared with a from-scratch index, then again after splitting the index into many segments, after growing it in three separate updates, and after compacting it.

## How it works

**Content is indexed once.** Git already names every file content by its hash. Stratum gives each distinct content a number the first time it appears, tokenizes it, and never looks at it again. Moving a file, or a whole directory, indexes nothing. Ruff has 162,561 file versions across its history and only 148,529 distinct contents.

**A commit is a set of files, stored as a difference.** Each commit records which (path, content) pairs appeared and which went away compared with its parent. Every 64th commit also stores the complete set as a compressed bitmap. To find out what existed at a commit, Stratum loads the nearest earlier bitmap and replays at most 63 small differences.

**Postings cover all of history, and the commit filters them.** For each word there is one list of the contents that contain it, in the order they were first seen. A search walks that list alongside the sorted list of contents alive at the chosen commit and keeps the overlap.

**Statistics are computed for the commit you asked about.** BM25 needs to know how many files contain each word and how long the average file is. Those numbers change from commit to commit. Stratum counts document frequency during the walk above, over the live files only, and stores the file count and total length with each commit. That is why the results are identical to a from-scratch index instead of close to it.

**The index is a list of segments.** While building, postings collect in memory and are written out as a segment whenever they pass 256 MB, which is what keeps memory flat. Cpython came out as three segments. `stratum update` adds new commits as a new segment and leaves the old ones untouched. `stratum compact` merges them, which took 1.6 seconds for cpython. Each segment is a term dictionary stored as a finite-state transducer, a table of fixed-size records and a file of delta-encoded postings, all memory-mapped.

**Updates cannot leave a broken index.** Segment files are written first. The metadata that refers to them is written to a temporary file, flushed to disk and renamed into place. If the process dies at any point, the old index is still intact.

## What it costs, and where it stops

**Search gets slower as history grows, slowly.** Words like `fn` or `self` appear in almost every content ever indexed, and the walk over their postings covers all of history, not only the commit you asked about. Searching the newest ruff commit, with every file type indexed:

| Commits in the index | Distinct contents | Median |
|---|---|---|
| 1 | 8,885 | 0.79 ms |
| 1,000 | 16,462 | 1.10 ms |
| 5,000 | 43,771 | 1.39 ms |
| 18,998 | 148,529 | 2.02 ms |

Seventeen times more content costs two and a half times the search time. Skip pointers in the postings would flatten this further. I have not added them because two milliseconds did not justify it.

**The first search after a build can be slow.** I saw 450 ms once, right after building another large index had pushed this one out of the page cache. The next search took 2 ms. All the numbers above are warm.

**Only the main line of history is indexed.** Stratum follows first parents from the commit you give it. A commit that only ever lived on a side branch cannot be searched. For repositories that squash their pull requests, which all four of these do, that is every commit that matters.

**Keyword search only.** No embeddings. The same structure would work for them, since a vector belongs to a content exactly the way a posting does, and that is the obvious next thing to build.

**Things I have not done.**

- Skip pointers, as above.
- Locking. Two updates at the same time would both write a segment and one would lose.
- Lazy metadata. All commit differences load at startup, which is 28 MB and about a tenth of a second for cpython. A million-commit repository would want that paged.
- Paths that are not valid UTF-8 stop the build with an error.
- Files over 400 KB and binary files are skipped.
- Measurements on a repository larger than cpython.

## Using it

```
cargo build --release

stratum index <repo> --out <dir>                 index the whole history
stratum index <repo> --out <dir> --ext .rs       only some file types
stratum index <repo> --out <dir> --last 2000     only recent history
stratum update <dir>                             add commits made since
stratum compact <dir>                            merge segments into one

stratum search <dir> "query"                     at the newest indexed commit
stratum search <dir> "query" --at 3f2a1c9        at a commit
stratum search <dir> "query" --at 2024-06-01     at the last commit on or before a date
stratum search <dir> "query" --at v0.4.0         at anything git can resolve

stratum stats <dir>
stratum verify <dir> --queries queries/ruff.txt --commits 20
stratum bench <dir> --queries queries/ruff.txt
```

`stratum batch <dir>` reads one JSON object per line from standard input, `{"at": "...", "query": "..."}`, and writes one JSON array of paths per line. That is how the Locus comparison runs.

The `queries` directory has the query sets used for the numbers above: bug report titles for ruff and uv, commit subjects for polars and cpython.

## Layout

```
src/git.rs        reading history, trees and file contents out of git
src/tokenize.rs   splitting code into words, including camelCase and snake_case
src/varint.rs     variable-length integers
src/segment.rs    one immutable piece of the index: dictionary, table, postings, and merging
src/layout.rs     the metadata file and rebuilding the set of files at a commit
src/builder.rs    indexing commits, starting fresh or resuming, and compaction
src/index.rs      opening an index, resolving a commit, and BM25 search
src/fresh.rs      the from-scratch reference that everything is checked against
src/main.rs       the command line
tests/history.rs  integration tests on a real git repository
```

## Notes

Most of the numbers in this file come from a cloud Linux VM, so expect different absolute times on other hardware.
