use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};

pub type Sha = [u8; 20];

const COMMIT_MARK: u8 = 1;
const REGULAR_FILE_MODES: [&str; 2] = ["100644", "100755"];

pub struct Change {
    pub path: String,
    pub blob: Option<Sha>,
}

pub struct Commit {
    pub sha: Sha,
    pub time: i64,
    pub changes: Vec<Change>,
}

pub fn parse_sha(text: &str) -> Result<Sha> {
    let mut sha = [0u8; 20];
    hex::decode_to_slice(text.trim(), &mut sha)
        .with_context(|| format!("not a commit id: {text}"))?;
    Ok(sha)
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .context("could not start git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

pub fn resolve(repo: &Path, rev: &str) -> Result<Sha> {
    let out = git(
        repo,
        &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
    )?;
    parse_sha(std::str::from_utf8(&out)?)
}

pub fn absolute(repo: &Path) -> Result<PathBuf> {
    let out = git(repo, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(String::from_utf8(out)?.trim()))
}

fn blob_of(mode: &str, sha: &str) -> Result<Option<Sha>> {
    if REGULAR_FILE_MODES.contains(&mode) {
        Ok(Some(parse_sha(sha)?))
    } else {
        Ok(None)
    }
}

pub fn tree(repo: &Path, commit: &Sha) -> Result<Vec<Change>> {
    let out = git(repo, &["ls-tree", "-r", "-z", &hex::encode(commit)])?;
    let mut files = Vec::new();
    for record in out
        .split(|&byte| byte == 0)
        .filter(|record| !record.is_empty())
    {
        let record = std::str::from_utf8(record).context("path is not utf-8")?;
        let (meta, path) = record
            .split_once('\t')
            .ok_or_else(|| anyhow!("unexpected ls-tree line"))?;
        let mut fields = meta.split(' ');
        let mode = fields.next().unwrap_or_default();
        let sha = fields.nth(1).unwrap_or_default();
        if let Some(blob) = blob_of(mode, sha)? {
            files.push(Change {
                path: path.to_string(),
                blob: Some(blob),
            });
        }
    }
    Ok(files)
}

fn log(repo: &Path, range: &str, last: Option<usize>) -> Result<Vec<Commit>> {
    let mut args = vec![
        "log".to_string(),
        "--first-parent".into(),
        "--reverse".into(),
        "--diff-merges=first-parent".into(),
        "--root".into(),
        "--raw".into(),
        "--no-renames".into(),
        "--no-abbrev".into(),
        "-z".into(),
        "--format=%x01%H %ct".into(),
    ];
    if let Some(last) = last {
        args.push(format!("-n{last}"));
    }
    args.push(range.to_string());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = git(repo, &args)?;

    let mut commits: Vec<Commit> = Vec::new();
    let mut records = out.split(|&byte| byte == 0);
    while let Some(record) = records.next() {
        let record = match record.iter().position(|&byte| byte != b'\n') {
            Some(start) => &record[start..],
            None => continue,
        };
        if record[0] == COMMIT_MARK {
            let line = std::str::from_utf8(&record[1..])?;
            let (sha, time) = line
                .split_once(' ')
                .ok_or_else(|| anyhow!("unexpected log line"))?;
            commits.push(Commit {
                sha: parse_sha(sha)?,
                time: time.trim().parse()?,
                changes: Vec::new(),
            });
        } else if record[0] == b':' {
            let line = std::str::from_utf8(&record[1..])?;
            let fields: Vec<&str> = line.split(' ').collect();
            if fields.len() < 5 {
                bail!("unexpected raw diff line: {line}");
            }
            let path = records
                .next()
                .ok_or_else(|| anyhow!("raw diff line without a path"))?;
            let path = std::str::from_utf8(path)
                .context("path is not utf-8")?
                .to_string();
            let blob = if fields[4].starts_with('D') {
                None
            } else {
                blob_of(fields[1], fields[3])?
            };
            let commit = commits
                .last_mut()
                .ok_or_else(|| anyhow!("diff before any commit"))?;
            commit.changes.push(Change { path, blob });
        }
    }
    Ok(commits)
}

pub fn history(repo: &Path, rev: &str, last: Option<usize>) -> Result<Vec<Commit>> {
    let mut commits = log(repo, rev, last)?;
    if let Some(first) = commits.first_mut() {
        first.changes = tree(repo, &first.sha)?;
    }
    Ok(commits)
}

pub fn history_after(repo: &Path, indexed: &Sha, rev: &str) -> Result<Vec<Commit>> {
    let from = hex::encode(indexed);
    let commits = log(repo, &format!("{from}..{rev}"), None)?;
    let continues = match commits.first() {
        Some(first) => {
            resolve(repo, &format!("{}^", hex::encode(first.sha))).ok() == Some(*indexed)
        }
        None => resolve(repo, rev)? == *indexed,
    };
    if !continues {
        bail!(
            "the first-parent history of {rev} does not continue from the last indexed commit {from}; build a new index"
        );
    }
    Ok(commits)
}

pub struct Blobs {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Blobs {
    pub fn open(repo: &Path) -> Result<Self> {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("could not start git cat-file")?;
        let stdin = child.stdin.take().expect("stdin was piped");
        let stdout =
            BufReader::with_capacity(1 << 20, child.stdout.take().expect("stdout was piped"));
        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    pub fn read(&mut self, sha: &Sha, content: &mut Vec<u8>) -> Result<()> {
        writeln!(self.stdin, "{}", hex::encode(sha))?;
        self.stdin.flush()?;
        let mut header = String::new();
        self.stdout.read_line(&mut header)?;
        let size: usize = header
            .split_whitespace()
            .nth(2)
            .and_then(|size| size.parse().ok())
            .ok_or_else(|| anyhow!("git could not read {}: {}", hex::encode(sha), header.trim()))?;
        content.clear();
        content.resize(size, 0);
        self.stdout.read_exact(content)?;
        let mut newline = [0u8; 1];
        self.stdout.read_exact(&mut newline)?;
        Ok(())
    }
}

impl Drop for Blobs {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
