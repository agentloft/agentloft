//! Git through the `git` CLI (ADR-0008): checkpoints captured into hidden
//! refs without touching the user's index or branches, and diffs between
//! them. All functions are blocking; call them from `spawn_blocking`.

use anyhow::{Context as _, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub mod worktree;

pub const REF_PREFIX: &str = "refs/agentloft/checkpoints";

/// The empty tree object, used as the base when a repo has no commits.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    cmd
}

fn run(cmd: &mut Command) -> Result<String> {
    let out = cmd.output().context("run git")?;
    if !out.status.success() {
        // Some failures (`commit` with nothing to commit) explain on stdout.
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let why = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        bail!(
            "git {:?} failed: {}",
            cmd.get_args().collect::<Vec<_>>(),
            why
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Root of the work tree containing `dir`, if it is inside a git repo.
pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    let out = run(git(dir).args(["rev-parse", "--show-toplevel"])).ok()?;
    let root = out.trim();
    (!root.is_empty()).then(|| PathBuf::from(root))
}

fn head(dir: &Path) -> Option<String> {
    run(git(dir).args(["rev-parse", "--verify", "-q", "HEAD"]))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Write the current work tree (tracked + untracked, honoring .gitignore)
/// as a tree object via a temporary index. Returns the tree id.
pub fn snapshot_tree(dir: &Path) -> Result<String> {
    Ok(snapshot(dir)?.0)
}

/// Our own index from the last snapshot, in the git directory (each work
/// tree has its own). Only ever a way to read fewer files: deleting it
/// costs one slower snapshot.
const KEPT_INDEX: &str = "agentloft-index";

/// The tree of [`snapshot_tree`], and the `HEAD` it was made on.
///
/// The tree is always `HEAD`'s with everything under `dir` added to it.
/// What that takes is the difference: an index made from `HEAD` alone knows
/// nothing about the files on disk, so git has to read and hash every
/// tracked file to find the ones that changed (seconds in a large
/// repository, before and after every turn and for every look at the
/// changes). An index that has seen the files before only needs their sizes
/// and times. So the index of the last snapshot is kept, and the first one
/// starts from the checkout's own.
fn snapshot(dir: &Path) -> Result<(String, Option<String>)> {
    let git_dir = PathBuf::from(run(git(dir).args(["rev-parse", "--absolute-git-dir"]))?.trim());
    // Snapshots run side by side (a checkpoint, a look at the changes), and
    // the clock alone doesn't tell two of them apart.
    static TAKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = TAKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = git_dir.join(format!("agentloft-index-{}-{at}-{n}", std::process::id()));
    let kept = git_dir.join(KEPT_INDEX);
    let head = head(dir);
    // Taken before any file is looked at: see `keep_index`.
    let started = clock_of(&tmp);

    // An index that knows the files: ours from last time (taken, not
    // copied, so two snapshots at once never share one), else the
    // checkout's. Not without commits: there is no tree to start from.
    let known = head.is_some()
        && started.is_some()
        && (std::fs::rename(&kept, &tmp).is_ok() || copy_checkout_index(dir, &git_dir, &tmp));
    let mut tree = if known {
        index_tree(dir, &tmp, Seed::Known)
    } else {
        Err(anyhow::anyhow!("no index to start from"))
    };
    if tree.is_err() {
        // The first time, without commits, or whatever was wrong with the
        // index we had: from `HEAD` alone, as slow as it is sure.
        let _ = std::fs::remove_file(&tmp);
        let seed = if head.is_some() {
            Seed::Head
        } else {
            Seed::Empty
        };
        tree = index_tree(dir, &tmp, seed);
    }
    match (&tree, started) {
        (Ok(_), Some(started)) if head.is_some() => keep_index(&tmp, &kept, started),
        _ => {
            let _ = std::fs::remove_file(&tmp);
        }
    }
    Ok((tree?, head))
}

/// What the temporary index holds before the work tree is added to it.
enum Seed {
    /// An index that has seen the work tree: made into `HEAD`'s tree, but
    /// keeping what it knows of the files `HEAD` has unchanged.
    Known,
    /// `HEAD`'s tree, knowing nothing of the files.
    Head,
    /// Nothing (a repository without commits).
    Empty,
}

fn index_tree(dir: &Path, index: &Path, seed: Seed) -> Result<String> {
    let git = || {
        let mut cmd = git(dir);
        cmd.env("GIT_INDEX_FILE", index);
        cmd
    };
    match seed {
        // `-m` with one tree: the index becomes that tree, and an entry
        // that already had the tree's content keeps what it knows of the
        // file. `-i`: the index is not the work tree's, don't compare.
        Seed::Known => run(git().args(["read-tree", "-i", "-m", "HEAD"]))?,
        Seed::Head => run(git().args(["read-tree", "HEAD"]))?,
        Seed::Empty => String::new(),
    };
    run(git().args(["add", "-A", "--", "."]))?;
    Ok(run(git().arg("write-tree"))?.trim().to_owned())
}

/// Start `tmp` as a copy of the checkout's own index, if every entry in it
/// is an ordinary one. Files the user told git to assume unchanged or to
/// skip, and conflicts, are left to the slow way: `git add` would pass the
/// first two by.
fn copy_checkout_index(dir: &Path, git_dir: &Path, tmp: &Path) -> bool {
    let index = git_dir.join("index");
    // Git decides which entries to double-check from the index file's own
    // time (see `keep_index`): the copy has to carry the original's.
    let copied = (|| -> std::io::Result<()> {
        let written = std::fs::metadata(&index)?.modified()?;
        std::fs::copy(&index, tmp)?;
        std::fs::File::options()
            .write(true)
            .open(tmp)?
            .set_modified(written)
    })();
    let ordinary = copied.is_ok()
        && run(git(dir).env("GIT_INDEX_FILE", tmp).args(["ls-files", "-v"]))
            .is_ok_and(|entries| entries.lines().all(|entry| entry.starts_with("H ")));
    if !ordinary {
        let _ = std::fs::remove_file(tmp);
    }
    ordinary
}

/// The time by the clock that stamps files where `near` is (on a network
/// volume, not necessarily ours).
fn clock_of(near: &Path) -> Option<std::time::SystemTime> {
    let mut probe = near.as_os_str().to_owned();
    probe.push(".clock");
    let probe = PathBuf::from(probe);
    let time = std::fs::File::create(&probe)
        .and_then(|f| f.metadata())
        .and_then(|m| m.modified());
    let _ = std::fs::remove_file(&probe);
    time.ok()
}

/// Keep `tmp` as the index the next snapshot starts from.
///
/// Git believes an index about a file whose size and times are as the index
/// recorded them, unless the file's time is not before the index's own: such
/// a file may have changed after it was read, within the same tick of the
/// clock, and git reads it again. The index is written when the snapshot
/// ends, so a file changed while the snapshot ran (an agent is at work)
/// would slip through. Dated to before the snapshot began (with room for
/// coarse file times), every file touched since is read again next time.
fn keep_index(tmp: &Path, kept: &Path, started: std::time::SystemTime) {
    let dated = (|| -> std::io::Result<()> {
        let before = started
            .checked_sub(std::time::Duration::from_secs(2))
            .unwrap_or(started);
        std::fs::File::options()
            .write(true)
            .open(tmp)?
            .set_modified(before)?;
        std::fs::rename(tmp, kept)
    })();
    if dated.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
}

/// Capture a checkpoint commit of the work tree under `ref_name`
/// (e.g. `refs/agentloft/checkpoints/<thread>/<n>`). Returns the commit id.
pub fn checkpoint(dir: &Path, ref_name: &str, message: &str) -> Result<String> {
    let (tree, head) = snapshot(dir)?;
    let mut cmd = git(dir);
    cmd.args(["commit-tree", &tree, "-m", message])
        .env("GIT_AUTHOR_NAME", "Agentloft")
        .env("GIT_AUTHOR_EMAIL", "checkpoints@agentloft.local")
        .env("GIT_COMMITTER_NAME", "Agentloft")
        .env("GIT_COMMITTER_EMAIL", "checkpoints@agentloft.local");
    if let Some(parent) = &head {
        cmd.args(["-p", parent]);
    }
    let commit = run(&mut cmd)?.trim().to_owned();
    run(git(dir).args(["update-ref", ref_name, &commit]))?;
    Ok(commit)
}

/// Make the work tree under `dir` match `commit` again (revert to a
/// checkpoint): files added since are removed, changed or deleted ones are
/// restored. The index and `HEAD` are untouched. Returns the paths changed.
pub fn restore_worktree(dir: &Path, commit: &str) -> Result<Vec<String>> {
    let now = snapshot_tree(dir)?;
    let out = run(git(dir).args([
        "diff",
        "--no-renames",
        "--relative",
        "--name-status",
        "-z",
        commit,
        &now,
    ]))?;
    let mut fields = out.split('\0').filter(|f| !f.is_empty());
    let mut removed = Vec::new();
    let mut restore = Vec::new();
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        match status {
            // Added since the checkpoint: delete it.
            "A" => removed.push(path.to_owned()),
            _ => restore.push(path.to_owned()),
        }
    }
    for path in &removed {
        let file = dir.join(path);
        if std::fs::remove_file(&file).is_ok() {
            // Drop directories the agent created and left empty.
            let mut parent = file.parent();
            while let Some(p) = parent {
                if p == dir || std::fs::remove_dir(p).is_err() {
                    break;
                }
                parent = p.parent();
            }
        }
    }
    if !restore.is_empty() {
        let mut cmd = git(dir);
        cmd.args(["restore", "--worktree", "--source", commit, "--"])
            .args(&restore);
        run(&mut cmd)?;
    }
    let mut changed = removed;
    changed.extend(restore);
    changed.sort();
    Ok(changed)
}

/// Delete all checkpoint refs under `prefix` (e.g. when a thread is deleted).
pub fn delete_refs(dir: &Path, prefix: &str) -> Result<()> {
    let refs = run(git(dir).args(["for-each-ref", "--format=%(refname)", prefix]))?;
    for r in refs.lines().filter(|l| !l.is_empty()) {
        run(git(dir).args(["update-ref", "-d", r]))?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStat {
    pub path: String,
    pub added: u32,
    pub removed: u32,
    pub binary: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Diff {
    pub patch: String,
    pub files: Vec<FileStat>,
}

/// Diff between two tree-ish ids (commits or trees).
pub fn diff(dir: &Path, from: &str, to: &str) -> Result<Diff> {
    let common = ["--no-color", "--no-ext-diff", "-M", "--relative"];
    // Side by side: each compares the two trees from scratch.
    let (patch, numstat) = std::thread::scope(|scope| {
        let patch = scope.spawn(|| run(git(dir).arg("diff").args(common).args([from, to])));
        let numstat = run(git(dir)
            .arg("diff")
            .args(common)
            .arg("--numstat")
            .args([from, to]));
        (patch.join(), numstat)
    });
    let patch =
        patch.map_err(|_| anyhow::anyhow!("git diff: the thread running it panicked"))??;
    Ok(Diff {
        patch,
        files: parse_numstat(&numstat?),
    })
}

/// Per-file line counts between two tree-ish ids (no patch text).
pub fn diff_stat(dir: &Path, from: &str, to: &str) -> Result<Vec<FileStat>> {
    let numstat = run(git(dir)
        .arg("diff")
        .args([
            "--no-color",
            "--no-ext-diff",
            "-M",
            "--relative",
            "--numstat",
        ])
        .args([from, to]))?;
    Ok(parse_numstat(&numstat))
}

/// What a turn changed between its two checkpoints, leaving out files that
/// only came in with commits it didn't make (a `git pull` or rebase while
/// it ran). `with_patch: false` skips the patch text.
pub fn turn_diff(dir: &Path, from: &str, to: &str, with_patch: bool) -> Result<Diff> {
    let all = diff_stat(dir, from, to)?;
    // If this can't be worked out, show everything rather than nothing.
    let authored = authored_paths(dir, from, to).unwrap_or_else(|err| {
        tracing::debug!(%err, "authored paths");
        None
    });
    let Some(authored) = authored else {
        let patch = if with_patch {
            diff(dir, from, to)?.patch
        } else {
            String::new()
        };
        return Ok(Diff { patch, files: all });
    };
    let files: Vec<FileStat> = all
        .into_iter()
        .filter(|f| authored.contains(&f.path))
        .collect();
    let mut patch = String::new();
    if with_patch {
        // Only the kept files' patches, a batch of paths at a time.
        for batch in files.chunks(200) {
            let mut cmd = git(dir);
            cmd.args(["diff", "--no-color", "--no-ext-diff", "-M", "--relative"])
                .args([from, to, "--"])
                .args(batch.iter().map(|f| format!(":(literal){}", f.path)));
            patch.push_str(&run(&mut cmd)?);
        }
    }
    Ok(Diff { patch, files })
}

/// The paths a turn could have written, when `HEAD` moved between its
/// checkpoints (whose parent is the `HEAD` they were taken on); `None` when
/// it didn't, as then every change is the turn's. They are the files
/// uncommitted when it started or ended, those of commits made while it ran
/// and those of commits it dropped; a merge counts only for what it changed
/// beyond a clean merge (conflict fixes).
pub fn authored_paths(
    dir: &Path,
    from: &str,
    to: &str,
) -> Result<Option<std::collections::HashSet<String>>> {
    let heads = run(git(dir).args([
        "log",
        "--no-walk=unsorted",
        "--format=%P %ct",
        &format!("{from}^{{commit}}"),
        &format!("{to}^{{commit}}"),
    ]))?;
    let mut lines = heads.lines();
    let (Some(first), Some(last)) = (lines.next(), lines.next()) else {
        return Ok(None);
    };
    let mut first = first.split(' ');
    let (start_head, started) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    let end_head = last.split(' ').next().unwrap_or("");
    if start_head.is_empty() || end_head.is_empty() || start_head == end_head {
        return Ok(None);
    }
    let list = |args: &[&str]| -> Result<Vec<String>> {
        let out = run(git(dir)
            .args(["-c", "log.showSignature=false"])
            .args(args)
            .args([
                "--relative",
                "--name-only",
                "-z",
                "--no-renames",
                "--no-ext-diff",
            ]))?;
        Ok(out
            .split(['\0', '\n'])
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect())
    };
    let since = format!("--since=@{started}");
    let mut paths = std::collections::HashSet::new();
    for args in [
        vec!["diff", start_head, from],
        vec!["diff", end_head, to],
        vec![
            "log",
            "--format=",
            "--diff-merges=remerge",
            &format!("{end_head}..{start_head}"),
        ],
        vec![
            "log",
            "--format=",
            "--diff-merges=remerge",
            &since,
            &format!("{start_head}..{end_head}"),
        ],
    ] {
        paths.extend(list(&args)?);
    }
    Ok(Some(paths))
}

/// Uncommitted work-tree changes (including untracked files) vs `HEAD`.
pub fn diff_working_tree(dir: &Path) -> Result<Diff> {
    let tree = snapshot_tree(dir)?;
    let base = head(dir).unwrap_or_else(|| EMPTY_TREE.to_owned());
    diff(dir, &base, &tree)
}

/// Diff from a commit to the current work tree.
pub fn diff_to_working_tree(dir: &Path, from: &str) -> Result<Diff> {
    let tree = snapshot_tree(dir)?;
    diff(dir, from, &tree)
}

/// Where the checkout left the remote: the merge base of `HEAD` with its
/// upstream (else `origin/<default branch>`), and that branch's name.
/// Uses the remote-tracking refs as last fetched.
pub fn origin_base(dir: &Path) -> Option<(String, String)> {
    let trimmed = |s: String| Some(s.trim().to_owned()).filter(|s| !s.is_empty());
    let upstream = run(git(dir).args([
        "rev-parse",
        "--abbrev-ref",
        "--symbolic-full-name",
        "@{upstream}",
    ]))
    .ok()
    .and_then(trimmed)
    .or_else(|| {
        let name = format!("origin/{}", worktree::default_branch(dir)?);
        run(git(dir).args([
            "rev-parse",
            "--verify",
            "-q",
            &format!("refs/remotes/{name}"),
        ]))
        .ok()?;
        Some(name)
    })?;
    let base = run(git(dir).args(["merge-base", "HEAD", &upstream]))
        .ok()
        .and_then(trimmed)?;
    Some((base, upstream))
}

/// Most of one file's changes a patch carries (1 MiB): a generated page, a
/// data dump or a vendored build past it is listed, not shown.
const MAX_FILE_PATCH: usize = 1024 * 1024;
/// Most patch text in one diff (8 MiB).
const MAX_PATCH: usize = 8 * 1024 * 1024;

/// `patch` without the changes of files too large to show (over 1 MiB, or
/// past 8 MiB in all), and those files' paths. Their headers stay, so they
/// are still listed (as an empty file's addition is).
pub fn bound_patch(patch: String) -> (String, Vec<String>) {
    if patch.len() <= MAX_PATCH
        && !file_patches(&patch)
            .iter()
            .any(|f| f.len() > MAX_FILE_PATCH)
    {
        return (patch, Vec::new());
    }
    let mut out = String::with_capacity(MAX_PATCH.min(patch.len()));
    let mut omitted = Vec::new();
    for file in file_patches(&patch) {
        if file.len() <= MAX_FILE_PATCH && out.len() + file.len() <= MAX_PATCH {
            out.push_str(file);
            continue;
        }
        let mut path = None;
        for line in file.split_inclusive('\n') {
            let bare = line.trim_end_matches(['\n', '\r']);
            // Where the changes start: the `---`/`+++` pair, a hunk, or a
            // binary marker.
            if bare.starts_with("--- ")
                || bare.starts_with("@@")
                || bare.starts_with("Binary files ")
                || bare == "GIT binary patch"
            {
                break;
            }
            if path.is_none()
                && let Some(rest) = bare.strip_prefix("diff --git ")
            {
                path = rest.rsplit_once(" b/").map(|(_, b)| b.to_owned());
            }
            out.push_str(line);
        }
        omitted.push(path.unwrap_or_else(|| "(a file)".to_owned()));
    }
    (out, omitted)
}

/// The per-file sections of a patch (`diff --git …` to the next one).
fn file_patches(patch: &str) -> Vec<&str> {
    let mut starts: Vec<usize> = patch
        .match_indices("diff --git ")
        .map(|(i, _)| i)
        .filter(|&i| i == 0 || patch.as_bytes()[i - 1] == b'\n')
        .collect();
    if starts.first() != Some(&0) {
        starts.insert(0, 0);
    }
    let ends = starts.iter().skip(1).copied().chain([patch.len()]);
    starts
        .iter()
        .zip(ends)
        .map(|(&start, end)| &patch[start..end])
        .filter(|section| !section.is_empty())
        .collect()
}

fn parse_numstat(text: &str) -> Vec<FileStat> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let added = parts.next()?;
            let removed = parts.next()?;
            let path = parts.next()?.to_owned();
            let binary = added == "-" && removed == "-";
            Some(FileStat {
                path: normalize_rename(&path),
                added: added.parse().unwrap_or(0),
                removed: removed.parse().unwrap_or(0),
                binary,
            })
        })
        .collect()
}

/// `src/{a => b}.rs` / `a => b` → the new path.
fn normalize_rename(path: &str) -> String {
    if let (Some(open), Some(close)) = (path.find('{'), path.find('}'))
        && let Some(arrow) = path[open..close].find(" => ")
    {
        let new = &path[open + arrow + 4..close];
        return format!("{}{}{}", &path[..open], new, &path[close + 1..]).replace("//", "/");
    }
    match path.split_once(" => ") {
        Some((_, new)) => new.to_owned(),
        None => path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        run(git(d).args(["init", "-q"])).unwrap();
        // Git for Windows turns line endings into CRLF by default.
        run(git(d).args(["config", "core.autocrlf", "false"])).unwrap();
        std::fs::write(d.join("a.txt"), "one\ntwo\n").unwrap();
        run(git(d).args(["add", "."])).unwrap();
        run(git(d).args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ]))
        .unwrap();
        dir
    }

    #[test]
    fn a_file_too_large_to_show_is_listed_not_sent() {
        let dir = repo();
        let d = dir.path();
        std::fs::write(d.join("a.txt"), "one\nTWO\n").unwrap();
        // A generated page: 2 MiB of text, untracked.
        let line = "<p>".to_owned() + &"x".repeat(1020) + "</p>\n";
        std::fs::write(d.join("big page.htm"), line.repeat(2048)).unwrap();
        std::fs::write(d.join("z.txt"), "last\n").unwrap();
        let whole = diff_working_tree(d).unwrap();
        assert!(whole.patch.len() > 2 * 1024 * 1024);

        let (patch, omitted) = bound_patch(whole.patch.clone());
        assert_eq!(omitted, ["big page.htm"]);
        assert!(patch.len() < 4096, "{} bytes left", patch.len());
        // The others are whole; the big one keeps its header only.
        assert!(patch.contains("+TWO\n") && patch.contains("+last\n"));
        assert!(patch.contains("diff --git a/big page.htm b/big page.htm\nnew file mode"));
        assert!(!patch.contains("<p>") && !patch.contains("+++ b/big page.htm"));

        // Nothing to cut: the patch comes back as it was.
        std::fs::remove_file(d.join("big page.htm")).unwrap();
        let small = diff_working_tree(d).unwrap().patch;
        assert_eq!(bound_patch(small.clone()), (small, vec![]));
    }

    #[test]
    fn origin_base_counts_what_is_not_pushed() {
        let dir = repo();
        let d = dir.path();
        assert_eq!(origin_base(d), None, "no remote yet");
        let branch = head_branch(d);
        let pushed = head(d).unwrap();
        // As if fetched: origin has the first commit, with no upstream set.
        run(git(d).args([
            "update-ref",
            &format!("refs/remotes/origin/{branch}"),
            &pushed,
        ]))
        .unwrap();
        std::fs::write(d.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        commit_all(d, "local", None);
        std::fs::write(d.join("b.txt"), "new\n").unwrap();
        let (base, name) = origin_base(d).unwrap();
        assert_eq!(
            (base.as_str(), name.clone()),
            (pushed.as_str(), format!("origin/{branch}"))
        );
        let diff = diff_to_working_tree(d, &base).unwrap();
        let mut paths: Vec<_> = diff.files.iter().map(|f| f.path.as_str()).collect();
        paths.sort();
        assert_eq!(
            paths,
            ["a.txt", "b.txt"],
            "the unpushed commit and the uncommitted file"
        );
        // An upstream wins over origin's default branch.
        run(git(d).args(["update-ref", "refs/remotes/origin/feature", &pushed])).unwrap();
        run(git(d).args(["remote", "add", "origin", "/nonexistent"])).unwrap();
        run(git(d).args(["branch", "-u", "origin/feature"])).unwrap();
        assert_eq!(origin_base(d).unwrap().1, "origin/feature");
    }

    fn head_branch(d: &Path) -> String {
        run(git(d).args(["branch", "--show-current"]))
            .unwrap()
            .trim()
            .to_owned()
    }

    fn commit_all(d: &Path, message: &str, date: Option<&str>) {
        run(git(d).args(["add", "-A"])).unwrap();
        let mut cmd = git(d);
        cmd.args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            message,
        ]);
        if let Some(date) = date {
            cmd.env("GIT_COMMITTER_DATE", date)
                .env("GIT_AUTHOR_DATE", date);
        }
        run(&mut cmd).unwrap();
    }

    #[test]
    fn a_pull_during_a_turn_is_not_the_turns_work() {
        let dir = repo();
        let d = dir.path();
        // Upstream work made before the turn, on another branch.
        run(git(d).args(["checkout", "-qb", "upstream"])).unwrap();
        std::fs::write(d.join("pulled.txt"), "from upstream\n").unwrap();
        commit_all(d, "upstream", Some("2020-01-01T00:00:00Z"));
        run(git(d).args(["checkout", "-q", "-"])).unwrap();

        let before = checkpoint(d, "refs/agentloft/checkpoints/t/1-before", "before").unwrap();
        // The agent edits a file, commits another, and pulls.
        std::fs::write(d.join("committed.txt"), "agent\n").unwrap();
        commit_all(d, "agent", None);
        run(git(d).args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "merge",
            "-q",
            "--no-edit",
            "upstream",
        ]))
        .unwrap();
        std::fs::write(d.join("a.txt"), "edited\n").unwrap();
        let after = checkpoint(d, "refs/agentloft/checkpoints/t/1-after", "after").unwrap();

        let all: Vec<_> = diff_stat(d, &before, &after)
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(all, vec!["a.txt", "committed.txt", "pulled.txt"]);
        let turn = turn_diff(d, &before, &after, true).unwrap();
        let kept: Vec<_> = turn.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(kept, vec!["a.txt", "committed.txt"]);
        assert!(turn.patch.contains("+edited") && !turn.patch.contains("pulled"));

        // HEAD didn't move: everything is the turn's.
        let later = checkpoint(d, "refs/agentloft/checkpoints/t/2-before", "before").unwrap();
        std::fs::write(d.join("pulled.txt"), "changed by the agent\n").unwrap();
        let end = checkpoint(d, "refs/agentloft/checkpoints/t/2-after", "after").unwrap();
        assert_eq!(authored_paths(d, &later, &end).unwrap(), None);
        assert_eq!(turn_diff(d, &later, &end, false).unwrap().files.len(), 1);
    }

    #[test]
    fn restore_worktree_to_checkpoint() {
        let dir = repo();
        let d = dir.path();
        std::fs::write(d.join("keep.txt"), "user's untracked file\n").unwrap();
        let before = checkpoint(d, "refs/agentloft/checkpoints/t/1-before", "before").unwrap();
        // The agent edits, deletes and creates files.
        std::fs::write(d.join("a.txt"), "changed\n").unwrap();
        std::fs::remove_file(d.join("keep.txt")).unwrap();
        std::fs::create_dir_all(d.join("src/new")).unwrap();
        std::fs::write(d.join("src/new/mod.rs"), "x").unwrap();
        let index_before = run(git(d).args(["diff", "--cached", "--name-only"])).unwrap();
        let changed = restore_worktree(d, &before).unwrap();
        assert_eq!(changed, vec!["a.txt", "keep.txt", "src/new/mod.rs"]);
        assert_eq!(
            std::fs::read_to_string(d.join("a.txt")).unwrap(),
            "one\ntwo\n"
        );
        assert_eq!(
            std::fs::read_to_string(d.join("keep.txt")).unwrap(),
            "user's untracked file\n"
        );
        assert!(!d.join("src").exists(), "empty dirs removed");
        assert_eq!(
            run(git(d).args(["diff", "--cached", "--name-only"])).unwrap(),
            index_before
        );
        assert!(
            restore_worktree(d, &before).unwrap().is_empty(),
            "idempotent"
        );
    }

    #[test]
    fn checkpoints_and_diffs_without_touching_index() {
        let dir = repo();
        let d = dir.path();
        let before = checkpoint(d, "refs/agentloft/checkpoints/t/1", "before").unwrap();
        std::fs::write(d.join("a.txt"), "one\nTWO\nthree\n").unwrap();
        std::fs::write(d.join("new.txt"), "hello\n").unwrap();
        std::fs::write(d.join(".gitignore"), "ignored.log\n").unwrap();
        std::fs::write(d.join("ignored.log"), "x\n").unwrap();
        let after = checkpoint(d, "refs/agentloft/checkpoints/t/2", "after").unwrap();

        let diff = diff(d, &before, &after).unwrap();
        let paths: Vec<_> = diff.files.iter().map(|f| f.path.as_str()).collect();
        assert!(
            paths.contains(&"a.txt") && paths.contains(&"new.txt"),
            "{paths:?}"
        );
        assert!(!paths.contains(&"ignored.log"));
        let a = diff.files.iter().find(|f| f.path == "a.txt").unwrap();
        assert_eq!((a.added, a.removed), (2, 1));
        assert!(diff.patch.contains("+TWO"));

        // The user's index is untouched: nothing staged.
        let staged = run(git(d).args(["diff", "--cached", "--name-only"])).unwrap();
        assert!(staged.trim().is_empty(), "{staged}");

        let wt = diff_working_tree(d).unwrap();
        assert_eq!(wt.files.len(), 3); // a.txt, new.txt, .gitignore

        delete_refs(d, "refs/agentloft/checkpoints/t").unwrap();
        let left = run(git(d).args(["for-each-ref", REF_PREFIX])).unwrap();
        assert!(left.trim().is_empty());
    }

    /// The tree a snapshot has to come to: from `HEAD` alone, with every
    /// file read (how all snapshots were once made).
    fn slow_tree(d: &Path) -> String {
        let index = git_dir(d).join("slow-index");
        let tree = index_tree(d, &index, Seed::Head).unwrap();
        std::fs::remove_file(&index).unwrap();
        tree
    }

    fn git_dir(d: &Path) -> PathBuf {
        PathBuf::from(
            run(git(d).args(["rev-parse", "--absolute-git-dir"]))
                .unwrap()
                .trim(),
        )
    }

    #[test]
    fn a_snapshot_from_a_kept_index_is_the_tree_of_one_that_reads_every_file() {
        let dir = repo();
        let d = dir.path();
        std::fs::write(d.join(".gitignore"), "ignored.log\n").unwrap();
        std::fs::write(d.join("untracked.txt"), "new\n").unwrap();
        std::fs::write(d.join("ignored.log"), "x\n").unwrap();

        // The first starts from the checkout's index, the rest from ours.
        let kept = git_dir(d).join(KEPT_INDEX);
        assert!(!kept.exists());
        assert_eq!(snapshot_tree(d).unwrap(), slow_tree(d));
        assert!(kept.exists(), "kept for the next snapshot");
        assert_eq!(snapshot_tree(d).unwrap(), slow_tree(d));

        // An edit, a new file in a new folder, a deletion.
        std::fs::write(d.join("a.txt"), "one\nTWO\nthree\n").unwrap();
        std::fs::create_dir_all(d.join("src/deep")).unwrap();
        std::fs::write(d.join("src/deep/mod.rs"), "x").unwrap();
        std::fs::remove_file(d.join("untracked.txt")).unwrap();
        let edited = snapshot_tree(d).unwrap();
        assert_eq!(edited, slow_tree(d));

        // `HEAD` moves (the kept index was made on the old one), with work
        // on top of it.
        commit_all(d, "more", None);
        assert_eq!(snapshot_tree(d).unwrap(), edited, "committed, not changed");
        std::fs::write(d.join("src/deep/mod.rs"), "y").unwrap();
        std::fs::write(d.join("a.txt"), "one\n").unwrap();
        assert_eq!(snapshot_tree(d).unwrap(), slow_tree(d));

        // And back to an older commit, with what that leaves staged.
        run(git(d).args(["checkout", "-q", "HEAD~1", "--", "."])).unwrap();
        run(git(d).args(["reset", "-q", "--soft", "HEAD~1"])).unwrap();
        let staged = || run(git(d).args(["diff", "--cached", "--raw"])).unwrap();
        let staged_before = staged();
        assert!(!staged_before.is_empty());
        assert_eq!(snapshot_tree(d).unwrap(), slow_tree(d));
        // The user's own index was read, never written.
        assert_eq!(staged(), staged_before);
        // Nothing of ours is left behind but the kept index.
        let ours: Vec<String> = std::fs::read_dir(git_dir(d))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("agentloft-index"))
            .collect();
        assert_eq!(ours, [KEPT_INDEX]);
    }

    #[test]
    fn a_kept_index_is_dated_before_its_snapshot_began() {
        let dir = repo();
        let d = dir.path();
        let before = std::time::SystemTime::now();
        snapshot_tree(d).unwrap();
        let dated = std::fs::metadata(git_dir(d).join(KEPT_INDEX))
            .unwrap()
            .modified()
            .unwrap();
        assert!(dated < before, "{dated:?} is not before {before:?}");
    }

    /// What an index can't see by a file's size and times: a change that
    /// leaves both as they were (in life: a second write within the same
    /// tick of the clock as the one the index saw).
    #[test]
    fn a_change_that_keeps_size_and_time_is_still_seen() {
        let dir = repo();
        let d = dir.path();
        // Without this git would notice by the inode's change time, which
        // can't be put back.
        run(git(d).args(["config", "core.trustctime", "false"])).unwrap();
        let file = d.join("a.txt");
        let set_time = |to: std::time::SystemTime| {
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(to)
                .unwrap();
        };
        let touched = std::time::SystemTime::now();
        set_time(touched);
        let first = snapshot_tree(d).unwrap();
        let second = snapshot_tree(d).unwrap();
        assert_eq!(first, second);
        if touched
            .elapsed()
            .is_ok_and(|waited| waited.as_millis() > 1500)
        {
            // The machine stalled: the file is no longer "just written" as
            // the snapshots saw it, and the rest would test nothing.
            return;
        }
        std::fs::write(&file, "ONE\ntwo\n").unwrap();
        set_time(touched);
        let third = snapshot_tree(d).unwrap();
        assert_ne!(third, second, "the rewrite was missed");
        assert_eq!(third, slow_tree(d));
    }

    #[test]
    fn a_file_git_was_told_to_assume_unchanged_is_still_captured() {
        let dir = repo();
        let d = dir.path();
        run(git(d).args(["update-index", "--assume-unchanged", "a.txt"])).unwrap();
        std::fs::write(d.join("a.txt"), "changed all the same\n").unwrap();
        // Twice: from the checkout's index (which says to pass the file
        // by), then from what the first left.
        for _ in 0..2 {
            let wt = diff_working_tree(d).unwrap();
            assert_eq!(wt.files.len(), 1, "{:?}", wt.files);
            assert!(wt.patch.contains("+changed all the same"));
        }
    }

    #[test]
    fn snapshots_at_the_same_time_each_get_the_tree() {
        let dir = repo();
        let d = dir.path();
        for i in 0..40 {
            std::fs::write(d.join(format!("f{i}.txt")), format!("{i}\n")).unwrap();
        }
        let expected = snapshot_tree(d).unwrap();
        let trees: Vec<String> = std::thread::scope(|scope| {
            let running: Vec<_> = (0..6)
                .map(|_| scope.spawn(|| snapshot_tree(d).unwrap()))
                .collect();
            running.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(trees.iter().all(|t| *t == expected), "{trees:?}");
    }

    #[test]
    fn a_linked_work_tree_keeps_an_index_of_its_own() {
        let dir = repo();
        let d = dir.path();
        let linked = tempfile::tempdir().unwrap();
        let w = linked.path().join("w");
        run(git(d).args(["worktree", "add", "-q", "--detach"]).arg(&w)).unwrap();
        std::fs::write(w.join("a.txt"), "theirs\n").unwrap();
        std::fs::write(w.join("new.txt"), "n\n").unwrap();
        let main = snapshot_tree(d).unwrap();
        let theirs = snapshot_tree(&w).unwrap();
        assert_ne!(main, theirs);
        assert_eq!(theirs, slow_tree(&w));
        std::fs::write(w.join("new.txt"), "m\n").unwrap();
        assert_eq!(snapshot_tree(&w).unwrap(), slow_tree(&w));
        assert!(git_dir(&w).join(KEPT_INDEX).exists());
        assert_ne!(git_dir(&w), git_dir(d));
    }

    #[test]
    fn works_in_repo_without_commits_and_detects_non_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert!(repo_root(dir.path()).is_none());
        run(git(dir.path()).args(["init", "-q"])).unwrap();
        std::fs::write(dir.path().join("x"), "1\n").unwrap();
        let wt = diff_working_tree(dir.path()).unwrap();
        assert_eq!(wt.files.len(), 1);
        assert!(repo_root(dir.path()).is_some());
    }

    #[test]
    fn rename_paths() {
        assert_eq!(normalize_rename("src/{a => b}.rs"), "src/b.rs");
        assert_eq!(normalize_rename("old.rs => new.rs"), "new.rs");
        assert_eq!(normalize_rename("src/{ => sub}/x.rs"), "src/sub/x.rs");
    }
}

/// A new, empty repository at `dir` (created) on branch `main`.
pub fn init_repo(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    run(git(dir).args(["init", "--quiet", "--initial-branch=main"]))?;
    Ok(())
}

/// A README naming the project and, when git knows who's committing, a
/// first commit. Returns whether it committed.
pub fn first_commit(
    dir: &Path,
    name: &str,
    env: &std::collections::HashMap<String, String>,
) -> Result<bool> {
    std::fs::write(dir.join("README.md"), format!("# {name}\n"))
        .with_context(|| format!("write README in {}", dir.display()))?;
    let who = |key: &str| {
        let mut c = git(dir);
        c.envs(env).args(["config", key]);
        run(&mut c).map(|v| !v.trim().is_empty()).unwrap_or(false)
    };
    if !who("user.name") || !who("user.email") {
        return Ok(false);
    }
    let mut add = git(dir);
    add.envs(env).args(["add", "-A"]);
    run(&mut add)?;
    let mut commit = git(dir);
    commit
        .envs(env)
        .args(["commit", "--quiet", "-m", "Initial commit"]);
    run(&mut commit)?;
    Ok(true)
}

/// A private GitHub repository named `name` for the repo at `dir`, added
/// as `origin` (and pushed when it has commits), through `gh`.
pub fn publish_github(
    dir: &Path,
    name: &str,
    push: bool,
    env: &std::collections::HashMap<String, String>,
) -> Result<()> {
    if !which("gh", env) {
        bail!("the GitHub CLI (gh) isn't installed");
    }
    let mut cmd = Command::new("gh");
    cmd.args(["repo", "create", name, "--private", "--source", "."])
        .args(["--remote", "origin"]);
    if push {
        cmd.arg("--push");
    }
    cmd.current_dir(dir)
        .envs(env)
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null());
    let out = cmd.output().context("run gh")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// The GitHub account `gh` is signed in to, if any.
pub fn github_login(env: &std::collections::HashMap<String, String>) -> Option<String> {
    if !which("gh", env) {
        return None;
    }
    let out = Command::new("gh")
        .args(["api", "user", "--jq", ".login"])
        .envs(env)
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let login = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !login.is_empty()).then_some(login)
}

/// Clone `url` into `dest` (which must not exist yet). `env` is the login
/// environment (credentials, SSH agent); GitHub `owner/repo` goes through
/// `gh` when it's installed (private repos), else plain https.
pub fn clone_repo(
    source: &CloneSource,
    dest: &Path,
    env: &std::collections::HashMap<String, String>,
) -> Result<()> {
    if dest.exists() {
        bail!("{} already exists", dest.display());
    }
    let parent = dest.parent().context("no parent folder")?;
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let mut cmd = match source {
        CloneSource::GitHub(repo) if which("gh", env) => {
            let mut c = Command::new("gh");
            c.args(["repo", "clone", repo]).arg(dest);
            c
        }
        CloneSource::GitHub(repo) => {
            let mut c = Command::new("git");
            c.args([
                "clone",
                "--quiet",
                "--",
                &format!("https://github.com/{repo}.git"),
            ])
            .arg(dest);
            c
        }
        CloneSource::Url(url) => {
            let mut c = Command::new("git");
            // `--`: a URL is never read as an option (`--upload-pack=…`).
            c.args(["clone", "--quiet", "--", url]).arg(dest);
            c
        }
    };
    cmd.current_dir(parent)
        .envs(env)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    let out = cmd.output().context("run clone")?;
    if !out.status.success() {
        bail!(
            "clone failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Where to clone from.
pub enum CloneSource {
    Url(String),
    /// `owner/repo`.
    GitHub(String),
}

impl CloneSource {
    /// The folder name a clone gets: the repo's name.
    pub fn name(&self) -> String {
        let s = match self {
            CloneSource::Url(u) | CloneSource::GitHub(u) => u.trim_end_matches('/'),
        };
        let last = s.rsplit(['/', ':']).next().unwrap_or(s);
        last.strip_suffix(".git").unwrap_or(last).to_owned()
    }
}

fn which(bin: &str, env: &std::collections::HashMap<String, String>) -> bool {
    let path = env
        .get("PATH")
        .cloned()
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    std::env::split_paths(&path).any(|d| d.join(bin).is_file())
}

/// Stage a single path (added, modified, or deleted) into the git index.
pub fn stage_file(dir: &Path, rel_path: &str) -> Result<()> {
    run(git(dir).args(["add", "--", rel_path]))?;
    Ok(())
}

/// Unstage a single path from the git index without modifying the working tree.
pub fn unstage_file(dir: &Path, rel_path: &str) -> Result<()> {
    if head(dir).is_some() {
        run(git(dir).args(["reset", "-q", "HEAD", "--", rel_path]))?;
    } else {
        run(git(dir).args(["rm", "--cached", "-q", "--ignore-unmatch", "--", rel_path]))?;
    }
    Ok(())
}

/// Discard working-tree and staged changes for a single path: restores tracked
/// files to `HEAD` and removes newly added / untracked files.
pub fn discard_file(dir: &Path, rel_path: &str) -> Result<()> {
    let in_head = head(dir).is_some()
        && run(git(dir).args(["ls-tree", "--name-only", "HEAD", "--", rel_path]))
            .is_ok_and(|out| !out.trim().is_empty());
    if in_head {
        run(git(dir).args(["checkout", "HEAD", "--", rel_path]))?;
        return Ok(());
    }
    // Staged new file or purely untracked file.
    let _ = run(git(dir).args(["rm", "-f", "--ignore-unmatch", "--", rel_path]));
    let root = repo_root(dir).unwrap_or_else(|| dir.to_path_buf());
    let full = root.join(rel_path);
    if let Ok(meta) = std::fs::symlink_metadata(&full) {
        if meta.file_type().is_symlink() {
            // Remove the symlink itself without following its target.
            if let Some(parent) = full.parent()
                && let (Ok(c_root), Ok(c_parent)) = (root.canonicalize(), parent.canonicalize())
                && !c_parent.starts_with(&c_root)
            {
                bail!("path resolves outside repository");
            }
            std::fs::remove_file(&full)
                .with_context(|| format!("remove untracked symlink {rel_path}"))?;
        } else {
            if let (Ok(c_root), Ok(c_full)) = (root.canonicalize(), full.canonicalize())
                && !c_full.starts_with(&c_root)
            {
                bail!("path resolves outside repository");
            }
            if meta.is_dir() {
                std::fs::remove_dir_all(&full)
                    .with_context(|| format!("remove untracked dir {rel_path}"))?;
            } else {
                std::fs::remove_file(&full)
                    .with_context(|| format!("remove untracked file {rel_path}"))?;
            }
        }
    }
    Ok(())
}

/// Apply a unified diff patch against the index (`cached`) or working tree,
/// optionally reversed (`reverse`) for hunk-level staging or discarding.
pub fn apply_patch(dir: &Path, patch: &str, cached: bool, reverse: bool) -> Result<()> {
    use std::io::Write as _;
    let mut cmd = git(dir);
    cmd.arg("apply")
        .arg("--unidiff-zero")
        .arg("--whitespace=nowarn");
    if cached {
        cmd.arg("--cached");
    }
    if reverse {
        cmd.arg("-R");
    }
    cmd.arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("spawn git apply")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(patch.as_bytes())
            .context("write patch to git apply")?;
    }
    let out = child.wait_with_output().context("wait git apply")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git apply failed: {}", stderr.trim());
    }
    Ok(())
}

#[cfg(test)]
mod source_tests {
    use super::CloneSource;

    #[test]
    fn a_url_is_never_taken_for_an_option() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let url = format!("--upload-pack=touch {}", marker.display());
        let source = CloneSource::Url(url);
        let err = super::clone_repo(&source, &dir.path().join("x"), &Default::default())
            .unwrap_err()
            .to_string();
        assert!(!marker.exists());
        // git looked for a repository by that name.
        assert!(err.contains("clone failed"), "{err}");
        assert!(!err.contains("unknown option"), "{err}");
    }

    #[test]
    fn clone_folders_are_named_after_the_repo() {
        assert_eq!(
            CloneSource::Url("https://github.com/a/b.git".into()).name(),
            "b"
        );
        assert_eq!(
            CloneSource::Url("git@github.com:a/tool.git".into()).name(),
            "tool"
        );
        assert_eq!(
            CloneSource::Url("https://x.org/repo/".into()).name(),
            "repo"
        );
        assert_eq!(
            CloneSource::GitHub("zed-industries/zed".into()).name(),
            "zed"
        );
    }

    #[test]
    fn stage_unstage_and_discard_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        super::run(super::git(p).args(["init", "-q"])).unwrap();
        super::run(super::git(p).args(["config", "user.email", "t@e.com"])).unwrap();
        super::run(super::git(p).args(["config", "user.name", "Test"])).unwrap();
        // Git for Windows turns line endings into CRLF by default.
        super::run(super::git(p).args(["config", "core.autocrlf", "false"])).unwrap();

        std::fs::write(p.join("tracked.txt"), "v1\n").unwrap();
        super::stage_file(p, "tracked.txt").unwrap();
        super::run(super::git(p).args(["commit", "-q", "-m", "init"])).unwrap();

        // Modify tracked file, stage, unstage, then discard.
        std::fs::write(p.join("tracked.txt"), "v2\n").unwrap();
        super::stage_file(p, "tracked.txt").unwrap();
        let staged = super::run(super::git(p).args(["diff", "--cached", "--name-only"])).unwrap();
        assert_eq!(staged.trim(), "tracked.txt");

        super::unstage_file(p, "tracked.txt").unwrap();
        let staged = super::run(super::git(p).args(["diff", "--cached", "--name-only"])).unwrap();
        assert!(staged.trim().is_empty());
        assert_eq!(
            std::fs::read_to_string(p.join("tracked.txt")).unwrap(),
            "v2\n"
        );

        super::discard_file(p, "tracked.txt").unwrap();
        assert_eq!(
            std::fs::read_to_string(p.join("tracked.txt")).unwrap(),
            "v1\n"
        );

        // Untracked file discard deletes it cleanly.
        std::fs::write(p.join("untracked.txt"), "temp\n").unwrap();
        super::discard_file(p, "untracked.txt").unwrap();
        assert!(!p.join("untracked.txt").exists());
    }

    #[test]
    fn apply_patch_stages_and_discards_single_hunk() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        super::run(super::git(p).args(["init", "-q"])).unwrap();
        super::run(super::git(p).args(["config", "user.email", "t@e.com"])).unwrap();
        super::run(super::git(p).args(["config", "user.name", "Test"])).unwrap();
        // Git for Windows turns line endings into CRLF by default.
        super::run(super::git(p).args(["config", "core.autocrlf", "false"])).unwrap();

        let orig = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\n";
        std::fs::write(p.join("f.txt"), orig).unwrap();
        super::stage_file(p, "f.txt").unwrap();
        super::run(super::git(p).args(["commit", "-q", "-m", "init"])).unwrap();

        let edited = "L1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nL10\n";
        std::fs::write(p.join("f.txt"), edited).unwrap();

        // Stage only the first hunk.
        let hunk1 = concat!(
            "diff --git a/f.txt b/f.txt\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@ -1,2 +1,2 @@\n",
            "-l1\n",
            "+L1\n",
            " l2\n",
        );
        super::apply_patch(p, hunk1, true, false).unwrap();
        let cached = super::run(super::git(p).args(["diff", "--cached"])).unwrap();
        assert!(cached.contains("+L1"));
        assert!(!cached.contains("+L10"));

        // Discard only the second hunk in working tree.
        let hunk2 = concat!(
            "diff --git a/f.txt b/f.txt\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@ -9,2 +9,2 @@\n",
            " l9\n",
            "-l10\n",
            "+L10\n",
        );
        super::apply_patch(p, hunk2, false, true).unwrap();
        let now = std::fs::read_to_string(p.join("f.txt")).unwrap();
        assert!(now.starts_with("L1\n"));
        assert!(now.ends_with("l10\n"));
    }
}
