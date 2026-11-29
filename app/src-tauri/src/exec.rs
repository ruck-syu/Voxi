//! Runs a confirmed plan step by step and records how to reverse each step.

use crate::fsx::{self, FileIdentity, Publication, PublishError, Roots, file_name};
use crate::history::Inverse;
use crate::model::{Action, RunOutcome};
use crate::{pdf, trash};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) struct Outcome {
    pub done: Vec<Action>,
    /// Reverses known effects, newest step first.
    pub inverse: Vec<Inverse>,
    pub terminal: RunOutcome,
    pub entry_id: Option<u64>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Effect {
    pub action: Action,
    pub inverse: Vec<Inverse>,
}

impl Effect {
    fn reversible(action: Action, inverse: Action, identities: &[FileIdentity]) -> Result<Self, StepError> {
        let inverse = Inverse::capture(inverse, identities).map_err(StepError::Uncertain)?;
        Ok(Self { action, inverse: vec![inverse] })
    }

    fn irreversible(action: &Action) -> Self {
        Self { action: action.clone(), inverse: vec![] }
    }
}

/// Internal sentinel used by cancellable tools writing only to private staging.
const CANCELLED: &str = "Execution cancelled.";

#[derive(Debug, PartialEq)]
pub(crate) enum StepError {
    Cancelled,
    Failed(String),
    Partial { message: String, effect: Box<Effect> },
    Uncertain(String),
}

impl From<String> for StepError {
    fn from(message: String) -> Self {
        if message == CANCELLED { Self::Cancelled } else { Self::Failed(message) }
    }
}

fn check_cancel(is_cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    if is_cancelled() { Err(CANCELLED.into()) } else { Ok(()) }
}

fn never_cancel() -> bool {
    false
}

pub(crate) fn run(actions: &[Action], roots: &Roots) -> Outcome {
    run_with_cancel(actions, roots, &never_cancel)
}

pub(crate) fn run_with_cancel(actions: &[Action], roots: &Roots, is_cancelled: &dyn Fn() -> bool) -> Outcome {
    let mut out = Outcome { done: vec![], inverse: vec![], terminal: RunOutcome::Completed, entry_id: None };
    for action in actions {
        let (effect, terminal) = match step(action, roots, is_cancelled) {
            Ok(effect) => (Some(effect), RunOutcome::Completed),
            Err(StepError::Cancelled) => (None, RunOutcome::Cancelled),
            Err(StepError::Failed(error)) => (None, RunOutcome::Failed { error, partial: !out.done.is_empty() }),
            Err(StepError::Partial { message, effect }) => (Some(*effect), RunOutcome::Failed { error: message, partial: true }),
            Err(StepError::Uncertain(error)) => (None, RunOutcome::NeedsReview { error }),
        };
        if let Some(effect) = effect {
            out.done.push(effect.action);
            out.inverse.splice(0..0, effect.inverse);
        }
        if !matches!(terminal, RunOutcome::Completed) {
            out.terminal = terminal;
            break;
        }
    }
    out
}

fn guard(roots: &Roots, paths: &[&Path]) -> Result<(), String> {
    for p in paths {
        if !roots.is_allowed(p) || p.parent().is_some_and(|parent| !roots.is_allowed(parent)) {
            return Err(format!("Stopped: {} is outside the allowed folders.", roots.display(p)));
        }
    }
    Ok(())
}

/// Opening a folder is harmless: an allowed root itself may be opened. Only
/// this read-only action gets the exemption; moves, renames and trash still
/// use `guard`, whose parent check keeps roots out of destructive actions.
fn guard_open(roots: &Roots, path: &Path) -> Result<(), String> {
    if !roots.is_allowed_entry(path) {
        return Err(format!("Stopped: {} is outside the allowed folders.", roots.display(path)));
    }
    Ok(())
}

fn stopped(p: &Path) -> String {
    format!("Stopped: {} appeared since the preview. Nothing was overwritten.", p.display())
}

fn fresh(p: &Path) -> Result<(), String> {
    if p.symlink_metadata().is_ok() { Err(stopped(p)) } else { Ok(()) }
}

fn io_err(what: &str, p: &Path) -> impl Fn(io::Error) -> String {
    let msg = format!("Couldn't {what} {}", file_name(p));
    move |e| format!("{msg}: {e}")
}

/// Retained bytes per stdout/stderr stream; excess output is drained/discarded.
const TOOL_CAPTURE_BYTES: usize = 64 * 1024;
fn tool(cmd: &str, args: &[&std::ffi::OsStr]) -> Result<(), String> {
    bounded_tool(cmd, args, std::time::Duration::from_secs(120), || Ok(()))
}
fn bounded_tool(
    cmd: &str,
    args: &[&std::ffi::OsStr],
    deadline: std::time::Duration,
    mut check: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    check()?;
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("Couldn't run {cmd}: {e}"))?;
    let mut stdout = child.stdout.take().ok_or("Tool stdout pipe missing")?;
    let mut stderr = child.stderr.take().ok_or("Tool stderr pipe missing")?;
    // Nonblocking reads avoid
    // reader threads hanging on inherited pipes after the direct child exits.
    for fd in [stdout.as_raw_fd(), stderr.as_raw_fd()] {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            terminate_tool(&mut child);
            return Err("Cannot configure tool pipes".into());
        }
    }
    fn drain(reader: &mut dyn Read, kept: &mut Vec<u8>) -> io::Result<()> {
        let mut buf = [0; 8192];
        // Bound each polling iteration even if the writer never stops.
        for _ in 0..32 {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => kept.extend_from_slice(&buf[..n.min(TOOL_CAPTURE_BYTES - kept.len())]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    let start = std::time::Instant::now();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = loop {
        if let Err(e) = drain(&mut stdout, &mut out).and_then(|()| drain(&mut stderr, &mut err)) {
            break Err(e.to_string());
        }
        if start.elapsed() >= deadline {
            break Err(format!("{cmd} timed out after {} seconds", deadline.as_secs_f64()));
        }
        if let Err(e) = check() {
            break Err(e);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = drain(&mut stdout, &mut out);
                let _ = drain(&mut stderr, &mut err);
                // try_wait reaped the leader: its pgid may now be reused.
                // Drop our pipes on return; descendants need not close theirs.
                return if status.success() { Ok(()) } else { Err(format!("{cmd} failed: {}", String::from_utf8_lossy(&err))) };
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(e) => break Err(e.to_string()),
        }
    };
    // Only error paths with an un-reaped leader may signal the group.
    terminate_tool(&mut child);
    result
}

fn terminate_tool(child: &mut std::process::Child) {
    // The un-reaped leader reserves its pid/pgid until after this signal.
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    let _ = child.wait();
}

/// Maximum members, including directory entries, accepted from a ZIP.
const ARCHIVE_ENTRIES: usize = 10_000;
/// Maximum declared and observed bytes in any regular file (1 GiB).
const ARCHIVE_FILE_BYTES: u64 = 1024 * 1024 * 1024;
/// Maximum declared and observed aggregate output (5 GiB).
const ARCHIVE_TOTAL_BYTES: u64 = 5 * ARCHIVE_FILE_BYTES;
/// Maximum expansion per entry and across the archive.
const ARCHIVE_RATIO: u64 = 100;
/// Free space reserved beyond declared output and the private archive snapshot.
const ARCHIVE_DISK_MARGIN: u64 = 256 * 1024 * 1024;
#[derive(Clone, Copy)]
struct ArchiveLimits {
    entries: usize,
    file: u64,
    total: u64,
    ratio: u64,
    margin: u64,
}
impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            entries: ARCHIVE_ENTRIES,
            file: ARCHIVE_FILE_BYTES,
            total: ARCHIVE_TOTAL_BYTES,
            ratio: ARCHIVE_RATIO,
            margin: ARCHIVE_DISK_MARGIN,
        }
    }
}

/// Strict classic-ZIP central/local header validation. ZIP64, encryption,
/// non-UTF8 names, special files and ambiguous separators fail closed.
/// Read headers individually so malicious metadata cannot allocate unbounded RAM.
fn inspect_archive(path: &Path, limits: ArchiveLimits, is_cancelled: &dyn Fn() -> bool) -> Result<u64, String> {
    use std::io::{Read, Seek, SeekFrom};
    let invalid = || "Unsafe, unsupported, or over-budget ZIP archive".to_string();
    let mut f = fs::File::open(path).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let tail_len = len.min(65557) as usize;
    f.seek(SeekFrom::End(-(tail_len as i64))).map_err(|e| e.to_string())?;
    let mut tail = vec![0; tail_len];
    f.read_exact(&mut tail).map_err(|e| e.to_string())?;
    let u16at = |b: &[u8], n| u16::from_le_bytes([b[n], b[n + 1]]) as u64;
    let u32at = |b: &[u8], n| u32::from_le_bytes([b[n], b[n + 1], b[n + 2], b[n + 3]]) as u64;
    let end = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|&n| tail[n..].starts_with(b"PK\x05\x06") && n + 22 + u16at(&tail, n + 20) as usize == tail.len())
        .ok_or_else(invalid)?;
    let e = &tail[end..];
    let count = u16at(e, 10) as usize;
    let offset = u32at(e, 16);
    let size = u32at(e, 12);
    if u16at(e, 4) != 0
        || u16at(e, 6) != 0
        || u16at(e, 8) as usize != count
        || count == 65535
        || count > limits.entries
        || offset.checked_add(size) != Some(len - tail_len as u64 + end as u64)
    {
        return Err(invalid());
    }
    let mut pos = offset;
    let mut total = 0u64;
    let mut compressed = 0u64;
    let mut names = std::collections::HashSet::new();
    for _ in 0..count {
        check_cancel(is_cancelled)?;
        f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
        let mut h = [0; 46];
        f.read_exact(&mut h).map_err(|e| e.to_string())?;
        if &h[..4] != b"PK\x01\x02" {
            return Err(invalid());
        }
        let flags = u16at(&h, 8);
        let method = u16at(&h, 10);
        let packed = u32at(&h, 20);
        let bytes = u32at(&h, 24);
        let n = u16at(&h, 28) as usize;
        let local = u32at(&h, 42);
        let mode = (u32at(&h, 38) >> 16) & 0o170000;
        if n == 0
            || n > 4096
            || flags & !0x080e != 0
            || ![0, 8].contains(&method)
            || ![0, 0o100000, 0o040000].contains(&mode)
            || (method == 0 && bytes != packed)
            || bytes > limits.file
            || bytes > packed.saturating_mul(limits.ratio)
            || u16at(&h, 34) != 0
        {
            return Err(invalid());
        }
        let mut name = vec![0; n];
        f.read_exact(&mut name).map_err(|e| e.to_string())?;
        let name_str = std::str::from_utf8(&name).map_err(|_| invalid())?;
        if name_str.trim_end_matches('/').split('/').any(|c| c.is_empty())
            || name_str.starts_with('/')
            || name_str.contains(['\\', ':', '\0'])
            || name_str.split('/').any(|c| c == ".." || c == ".")
            || name_str.split('/').count() > 64
            || !names.insert(name_str.trim_end_matches('/').to_lowercase())
        {
            return Err(invalid());
        }
        fn safe_extra(f: &mut fs::File, size: usize) -> Result<(), String> {
            let mut extra = vec![0; size];
            f.read_exact(&mut extra).map_err(|e| e.to_string())?;
            let mut at = 0;
            while at < extra.len() {
                if at + 4 > extra.len() {
                    return Err("Malformed ZIP extra field".into());
                }
                let id = u16::from_le_bytes([extra[at], extra[at + 1]]);
                let n = u16::from_le_bytes([extra[at + 2], extra[at + 3]]) as usize;
                // These fields can override names or encode link targets.
                if [0x7075, 0x000d, 0x756e, 0x0001].contains(&id) {
                    return Err("Unsupported ZIP path/link/ZIP64 extra field".into());
                }
                at += 4 + n;
                if at > extra.len() {
                    return Err("Malformed ZIP extra field".into());
                }
            }
            Ok(())
        }
        safe_extra(&mut f, u16at(&h, 30) as usize)?;
        pos += 46 + n as u64 + u16at(&h, 30) + u16at(&h, 32);
        if pos > offset + size {
            return Err(invalid());
        }
        // The extractor must see the same member name and method locally.
        f.seek(SeekFrom::Start(local)).map_err(|e| e.to_string())?;
        let mut l = [0; 30];
        f.read_exact(&mut l).map_err(|e| e.to_string())?;
        if &l[..4] != b"PK\x03\x04"
            || u16at(&l, 6) != flags
            || u16at(&l, 8) != method
            || u16at(&l, 26) as usize != n
            || local + 30 + n as u64 + u16at(&l, 28) + packed > offset
        {
            return Err(invalid());
        }
        let mut lname = vec![0; n];
        f.read_exact(&mut lname).map_err(|e| e.to_string())?;
        if lname != name {
            return Err(invalid());
        }
        safe_extra(&mut f, u16at(&l, 28) as usize)?;
        if flags & 8 == 0 && (u32at(&l, 18) != packed || u32at(&l, 22) != bytes) {
            return Err(invalid());
        }
        total = total.checked_add(bytes).ok_or_else(invalid)?;
        compressed = compressed.checked_add(packed).ok_or_else(invalid)?;
        if total > limits.total {
            return Err(invalid());
        }
    }
    if pos != offset + size || total > compressed.saturating_mul(limits.ratio) {
        return Err(invalid());
    }
    Ok(total)
}

/// Polling detects byte/member overruns but cannot prevent transient writes
/// between polls or stop a blocked filesystem syscall. This is not a disk quota.
fn verify_extracted(root: &Path, limits: ArchiveLimits, extracting: bool, is_cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    // ditto consumes and removes temporary AppleDouble files while restoring
    // metadata. A polling scan may race with those removals; the final scan
    // remains strict once the extractor has exited.
    fn observed<T>(result: io::Result<T>, extracting: bool) -> Result<Option<T>, String> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(e) if extracting && e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
    let mut pending = vec![root.to_path_buf()];
    let mut entries = 0;
    let mut total = 0u64;
    while let Some(dir) = pending.pop() {
        let Some(children) = observed(fs::read_dir(dir), extracting)? else {
            continue;
        };
        for entry in children {
            check_cancel(is_cancelled)?;
            let Some(entry) = observed(entry, extracting)? else {
                continue;
            };
            let p = entry.path();
            let Some(m) = observed(fs::symlink_metadata(&p), extracting)? else {
                continue;
            };
            entries += 1;
            if entries > limits.entries || m.file_type().is_symlink() || (!m.is_file() && !m.is_dir()) {
                return Err("Unsafe extracted member or entry limit exceeded".into());
            }
            let Some(canonical) = observed(fs::canonicalize(&p), extracting)? else {
                continue;
            };
            if !canonical.starts_with(root) {
                return Err("Unsafe extracted member or entry limit exceeded".into());
            }
            if m.is_dir() {
                pending.push(p);
            } else {
                total = total.saturating_add(m.len());
                if m.len() > limits.file || total > limits.total {
                    return Err("Extracted byte limit exceeded".into());
                }
            }
        }
    }
    Ok(())
}
fn extract_archive(path: &Path, destination: &Path, limits: ArchiveLimits, is_cancelled: &dyn Fn() -> bool) -> Publication {
    use std::os::unix::fs::OpenOptionsExt;
    let stage = fsx::Staging::new(destination)?;
    let result = (|| {
        let snapshot = stage.dir.join("archive.zip");
        // O_NOFOLLOW on the input's final component; ancestors remain path based.
        let mut input = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).map_err(|e| e.to_string())?;
        let meta = input.metadata().map_err(|e| e.to_string())?;
        let archive_bytes = meta.len();
        if !meta.is_file() || archive_bytes > limits.total.saturating_add(64 * 1024 * 1024) {
            return Err("ZIP input is not a regular file or exceeds snapshot budget".into());
        }
        let space = fsx::available_space(&stage.dir)?;
        if archive_bytes.saturating_add(limits.margin) > space {
            return Err("Insufficient free disk space for ZIP snapshot".into());
        }
        let mut output = fs::OpenOptions::new().write(true).create_new(true).open(&snapshot).map_err(|e| e.to_string())?;
        use std::io::Write;
        let snapshot_started = std::time::Instant::now();
        let mut remaining = archive_bytes;
        let mut buffer = [0; 65536];
        while remaining > 0 {
            check_cancel(is_cancelled)?;
            if snapshot_started.elapsed() > std::time::Duration::from_secs(60) {
                return Err("ZIP snapshot timed out".into());
            }
            let count = input.read(&mut buffer[..remaining.min(65536) as usize]).map_err(|e| e.to_string())?;
            if count == 0 {
                return Err("ZIP input changed while snapshotting".into());
            }
            output.write_all(&buffer[..count]).map_err(|e| e.to_string())?;
            remaining -= count as u64;
        }
        drop(output);
        let total = inspect_archive(&snapshot, limits, is_cancelled)?;
        // Available space already excludes the allocated archive snapshot. Thus
        // this reserves snapshot + extraction + margin across the two checks.
        if total.saturating_add(limits.margin) > fsx::available_space(&stage.dir)? {
            return Err("Insufficient free disk space for extraction".into());
        }
        // ditto restores AppleDouble metadata but can report success for a bad
        // member CRC. Test every member without writing files before extraction.
        // Both decompression passes share the extraction time budget.
        let extraction_started = std::time::Instant::now();
        let extraction_budget = std::time::Duration::from_secs(60);
        check_cancel(is_cancelled)?;
        // Both tools write only to private staging, so stopping them is safe.
        bounded_tool("/usr/bin/unzip", &["-tqq".as_ref(), snapshot.as_os_str()], extraction_budget, || check_cancel(is_cancelled))?;
        check_cancel(is_cancelled)?;
        fs::create_dir(&stage.path).map_err(|e| e.to_string())?;
        let observed = ArchiveLimits { total: total.min(limits.total), ..limits };
        bounded_tool(
            "/usr/bin/ditto",
            &["-x".as_ref(), "-k".as_ref(), snapshot.as_os_str(), stage.path.as_os_str()],
            extraction_budget.saturating_sub(extraction_started.elapsed()),
            || {
                check_cancel(is_cancelled)?;
                verify_extracted(&stage.path, observed, true, &never_cancel)?;
                if fsx::available_space(&stage.dir)? < limits.margin {
                    return Err("Extraction disk-space reserve exhausted".into());
                }
                Ok(())
            },
        )?;
        check_cancel(is_cancelled)?;
        verify_extracted(&stage.path, observed, false, is_cancelled)?;
        // Release the snapshot before making the extracted payload visible.
        fs::remove_file(&snapshot).map_err(|e| e.to_string())?;
        check_cancel(is_cancelled)?;
        Ok(())
    })();
    stage.finish(result.map_err(PublishError::Clean).and_then(|()| stage.publish(destination)))
}

/// The fallback tool may have copied or removed files before returning an
/// error. Its output must be reviewed whenever success cannot be confirmed.
fn mv_no_clobber(from: &Path, to: &Path) -> Publication {
    mv_no_clobber_with(from, to, || {})
}

/// One item inside a folder being moved or copied, relative to its root.
struct Item {
    relative: PathBuf,
    kind: ItemKind,
    identity: FileIdentity,
}

enum ItemKind {
    Folder,
    File { size: u64, apple_double: bool },
    Link { target: PathBuf },
}

/// "._name" beside "name": where macOS keeps a file's extra attributes on
/// drives that can't store them (ExFAT, FAT32). Copying to a drive that can
/// folds it into "name", so it may not arrive as a file of its own.
fn is_apple_double(path: &Path, name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    let Some(base) = name.strip_prefix("._").filter(|base| !base.is_empty()) else { return false };
    if path.with_file_name(base).symlink_metadata().is_err() {
        return false;
    }
    let mut magic = [0; 4];
    fs::File::open(path).and_then(|mut file| file.read_exact(&mut magic)).is_ok() && magic == [0x00, 0x05, 0x16, 0x07]
}

/// Everything under `root`, parents before their contents. Links are not followed.
fn folder_manifest(root: &Path) -> Result<Vec<Item>, String> {
    let mut items = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let folder = root.join(&relative);
        let mut entries: Vec<_> =
            fs::read_dir(&folder).map_err(io_err("read", &folder))?.collect::<Result<_, _>>().map_err(io_err("read", &folder))?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let relative = relative.join(entry.file_name());
            let path = entry.path();
            let meta = path.symlink_metadata().map_err(io_err("read", &path))?;
            let identity = FileIdentity::from_metadata(&meta);
            let kind = if meta.is_dir() {
                pending.push(relative.clone());
                ItemKind::Folder
            } else if meta.file_type().is_symlink() {
                ItemKind::Link { target: fs::read_link(&path).map_err(io_err("read link", &path))? }
            } else {
                ItemKind::File { size: meta.len(), apple_double: is_apple_double(&path, &entry.file_name()) }
            };
            items.push(Item { relative, kind, identity });
        }
    }
    Ok(items)
}

/// Checks that `copy` holds exactly the items in `manifest`. A drive that
/// treats two names as one ("Report.txt" and "report.txt", "Σ" and "ς") merges
/// them, which shows up as a folder with fewer entries than the source had.
/// Hard links (two names, one file) still arrive as two entries.
fn verify_folder_copy(name: &str, manifest: &[Item], copy: &Path) -> Result<(), String> {
    let mut expected: HashMap<PathBuf, Vec<&Item>> = HashMap::from([(PathBuf::new(), Vec::new())]);
    for item in manifest {
        if matches!(item.kind, ItemKind::Folder) {
            expected.entry(item.relative.clone()).or_default();
        }
        expected.entry(item.relative.parent().map(Path::to_path_buf).unwrap_or_default()).or_default().push(item);
    }
    for (folder, children) in &expected {
        let (mut arrived, mut problem) = (0, None);
        for item in children {
            let path = copy.join(&item.relative);
            let Ok(meta) = path.symlink_metadata() else {
                if !matches!(item.kind, ItemKind::File { apple_double: true, .. }) {
                    problem.get_or_insert_with(|| format!("“{}” didn't arrive in the copy of {name}.", item.relative.display()));
                }
                continue;
            };
            arrived += 1;
            let intact = match &item.kind {
                ItemKind::Folder => meta.is_dir(),
                ItemKind::File { size, .. } => meta.is_file() && meta.len() == *size,
                ItemKind::Link { target } => meta.file_type().is_symlink() && fs::read_link(&path).is_ok_and(|t| t == *target),
            };
            if !intact {
                problem.get_or_insert_with(|| format!("“{}” didn't arrive intact in the copy of {name}.", item.relative.display()));
            }
        }
        let dir = copy.join(folder);
        let listed = fs::read_dir(&dir).map_err(io_err("check the copy of", &dir))?.count();
        if let Some(problem) = problem.filter(|_| listed >= arrived) {
            return Err(problem);
        }
        if listed < arrived {
            // Two names now resolve to one entry: name a pair that did.
            let mut landed: HashMap<(u64, u64), &Path> = HashMap::new();
            let mut pair = None;
            for item in children {
                if let Ok(meta) = copy.join(&item.relative).symlink_metadata()
                    && let Some(other) = landed.insert((meta.dev(), meta.ino()), &item.relative)
                {
                    pair = Some((other, &item.relative));
                    break;
                }
            }
            let names = pair.map_or_else(String::new, |(a, b)| format!(" (“{}” and “{}”)", a.display(), b.display()));
            return Err(format!(
                "The destination drive treats some names in {name} as the same name{names}, so one would be lost. Rename one of them first."
            ));
        }
    }
    Ok(())
}

/// Copies a folder to another drive and verifies the copy before publishing
/// it, then removes only the source items that are still exactly as copied.
/// Something added or changed in the source meanwhile is left where it is.
fn move_folder_across_drives(from: &Path, to: &Path, before_publish: impl FnOnce()) -> Publication {
    let source = FileIdentity::read(from).map_err(|e| PublishError::Clean(io_err("move", from)(e)))?;
    let manifest = folder_manifest(from).map_err(PublishError::Clean)?;
    let name = file_name(from);
    let mut before_publish = Some(before_publish);
    let identity = fsx::staged_output(to, |out| {
        tool("/usr/bin/ditto", &[from.as_os_str(), out.as_os_str()])?;
        verify_folder_copy(&name, &manifest, out)?;
        if let Some(hook) = before_publish.take() {
            hook();
        }
        Ok(())
    })?;
    let (mut removed, mut changed, mut locked) = (0, 0, 0);
    let mut remove = |path: &Path, recorded: &FileIdentity, folder: bool| {
        let result = match FileIdentity::read(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Ok(current) if (folder && current.same_object(recorded)) || current == *recorded => {
                if folder {
                    fs::remove_dir(path)
                } else {
                    fs::remove_file(path)
                }
            }
            _ => Err(io::Error::other("changed")),
        };
        match result {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => locked += 1,
            // A folder that still holds something kept is counted by that item.
            Err(_) if folder => {}
            Err(_) => changed += 1,
        }
    };
    for item in manifest.iter().rev() {
        remove(&from.join(&item.relative), &item.identity, matches!(item.kind, ItemKind::Folder));
    }
    remove(from, &source, true);
    if changed + locked == 0 {
        return Ok(identity);
    }
    let count = |n: usize| if n == 1 { "1 item".to_string() } else { format!("{n} items") };
    let reasons = [
        (changed > 0).then(|| format!("{} changed during the move", count(changed))),
        (locked > 0).then(|| format!("{} couldn't be removed (no permission)", count(locked))),
    ];
    let reasons = reasons.into_iter().flatten().collect::<Vec<_>>().join(" and ");
    let message = format!("Copied {name} to {}, but {reasons}, so they were left in the original folder.", to.display());
    // Nothing removed: the source is whole, so this was simply a copy. Some
    // removed: neither side is whole, so undo can't safely put it back.
    Err(if removed == 0 { PublishError::Published { identity, message } } else { PublishError::Uncertain(message) })
}

fn mv_no_clobber_with(from: &Path, to: &Path, before_mv: impl FnOnce()) -> Publication {
    fresh(to)?;
    let source_meta = fs::symlink_metadata(from).map_err(|e| PublishError::Clean(io_err("move", from)(e)))?;
    // `mv` copies a folder to another drive and deletes the original without
    // checking that every file arrived, so verify the copy ourselves.
    if source_meta.is_dir() {
        return move_folder_across_drives(from, to, before_mv);
    }
    let source_had_nested = source_meta.is_dir() && from.join(file_name(from)).symlink_metadata().is_ok();
    before_mv();
    tool("/bin/mv", &["-n".as_ref(), from.as_os_str(), to.as_os_str()]).map_err(PublishError::Uncertain)?;
    if !matches!(fs::symlink_metadata(from), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return Err(PublishError::Uncertain(format!("Couldn't confirm that {} moved to {}.", from.display(), to.display())));
    }
    let dest_meta = fs::symlink_metadata(to).map_err(|e| PublishError::Uncertain(io_err("check moved output", to)(e)))?;
    let matches_source = if source_meta.is_file() {
        dest_meta.is_file() && dest_meta.len() == source_meta.len()
    } else if source_meta.file_type().is_symlink() {
        dest_meta.file_type().is_symlink() && dest_meta.len() == source_meta.len()
    } else if source_meta.is_dir() {
        dest_meta.is_dir() && (source_had_nested || to.join(file_name(from)).symlink_metadata().is_err())
    } else {
        dest_meta.file_type() == source_meta.file_type()
    };
    if !matches_source {
        return Err(PublishError::Uncertain(format!(
            "Couldn't confirm that {} landed directly at {} rather than inside another directory.",
            from.display(),
            to.display()
        )));
    }
    Ok(FileIdentity::from_metadata(&dest_meta))
}

fn move_path(from: &Path, to: &Path) -> Publication {
    let source_parent = fs::canonicalize(from.parent().ok_or_else(|| "Missing source parent".to_string())?).map_err(|e| e.to_string())?;
    fsx::revalidate_parent(from, &source_parent)?;
    match fsx::rename_exclusive(from, to) {
        Err(PublishError::CrossDevice(_)) => mv_no_clobber(from, to),
        result => result,
    }
}

fn copy_path(from: &Path, to: &Path) -> Publication {
    fresh(to)?;
    fsx::staged_output(to, |out| {
        if fs::symlink_metadata(from).map_err(io_err("copy", from))?.is_symlink() {
            let target = fs::read_link(from).map_err(io_err("read link", from))?;
            std::os::unix::fs::symlink(target, out).map_err(io_err("copy link", from))
        } else if fs::symlink_metadata(from).map_err(io_err("copy", from))?.is_dir() {
            let manifest = folder_manifest(from)?;
            tool("/usr/bin/ditto", &[from.as_os_str(), out.as_os_str()])?;
            verify_folder_copy(&file_name(from), &manifest, out)
        } else {
            tool("/usr/bin/ditto", &[from.as_os_str(), out.as_os_str()])
        }
    })
}

const MAX_ZIP_DIR_DEPTH: usize = 128;

#[cfg(test)]
thread_local! {
    static FORCE_ZIP_COPY_FALLBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Gathers the items side by side in a private staging folder (hard links
/// where possible), then archives that folder so each sits at the zip root.
fn zip_many(paths: &[PathBuf], output: &Path, is_cancelled: &dyn Fn() -> bool) -> Publication {
    let out_parent = match output.parent().ok_or("Missing parent") {
        Ok(parent) => fsx::canonical(parent),
        Err(error) => return Err(error.to_string().into()),
    };
    let mut checked = Vec::with_capacity(paths.len());
    for p in paths {
        let meta = fs::symlink_metadata(p).map_err(io_err("read", p))?;
        if meta.file_type().is_symlink() || !(meta.is_file() || meta.is_dir()) {
            return Err(format!("Stopped: {} isn't a regular file or folder, so it wasn't zipped.", file_name(p)).into());
        }
        if meta.is_dir() && out_parent.starts_with(fsx::canonical(p)) {
            return Err(format!("Stopped: {} can't be saved inside {} while zipping it.", file_name(output), file_name(p)).into());
        }
        checked.push((p, meta));
    }
    let stage = fsx::Staging::new(output)?;
    let prepared = (|| -> Result<(), String> {
        let contents = stage.dir.join("contents");
        fs::create_dir(&contents).map_err(io_err("create", &contents))?;
        let mut used = std::collections::HashSet::new();
        let limit = std::time::Duration::from_secs(120);
        for (p, meta) in checked {
            check_cancel(is_cancelled)?;
            let dest = fsx::unique_path(&contents, &file_name(p), &mut used);
            if meta.is_file() {
                stage_regular_file(p, &meta, &dest, is_cancelled)?;
            } else {
                stage_directory(p, &meta, &dest, is_cancelled)?;
            }
        }
        let args: [&std::ffi::OsStr; 5] =
            ["-c".as_ref(), "-k".as_ref(), "--sequesterRsrc".as_ref(), contents.as_os_str(), stage.path.as_os_str()];
        bounded_tool("/usr/bin/ditto", &args, limit, || check_cancel(is_cancelled))?;
        check_cancel(is_cancelled)
    })();
    stage.finish(prepared.map_err(PublishError::Clean).and_then(|()| stage.publish(output)))
}

fn open_stage_err(path: &Path, err: io::Error) -> String {
    if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
        format!("Stopped: {} changed before zipping.", file_name(path))
    } else {
        io_err("read", path)(err)
    }
}

fn c_path(path: &Path, action: &str) -> Result<std::ffi::CString, String> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| format!("Couldn't {action} {}: invalid path.", file_name(path)))
}

fn open_nofollow_file(src: &Path) -> Result<fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(src)
        .map_err(|e| open_stage_err(src, e))
}

fn open_nofollow_dir(src: &Path) -> Result<fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(src)
        .map_err(|e| open_stage_err(src, e))
}

fn openat_nofollow(dir: &fs::File, name: &std::ffi::CStr, extra_flags: libc::c_int, display: &Path) -> Result<fs::File, String> {
    use std::os::unix::io::{AsRawFd, FromRawFd};
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | extra_flags;
    // SAFETY: `dir` is an open directory fd and `name` is NUL-terminated.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        Err(open_stage_err(display, io::Error::last_os_error()))
    } else {
        // SAFETY: `fd` was just opened by `openat` and ownership transfers to `File`.
        Ok(unsafe { fs::File::from_raw_fd(fd) })
    }
}

fn stat_identity(st: &libc::stat) -> (u64, u64) {
    #[allow(clippy::unnecessary_cast)]
    (st.st_dev as u64, st.st_ino as u64)
}

fn clear_errno() {
    #[cfg(target_os = "macos")]
    // SAFETY: `__error` returns the thread-local errno pointer on macOS.
    unsafe {
        *libc::__error() = 0;
    }
    #[cfg(target_os = "linux")]
    // SAFETY: `__errno_location` returns the thread-local errno pointer on Linux.
    unsafe {
        *libc::__errno_location() = 0;
    }
}

struct DirStream(*mut libc::DIR);

impl Drop for DirStream {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an open directory stream owned by this guard.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
}

fn read_dir_names(dir: &fs::File, display: &Path) -> Result<Vec<std::ffi::CString>, String> {
    use std::os::unix::io::AsRawFd;
    // Duplicate so `closedir` does not close `dir`'s file descriptor.
    // SAFETY: `dir` is a valid open file descriptor.
    let dup_fd = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(io_err("read", display)(io::Error::last_os_error()));
    }
    // SAFETY: `dup_fd` is owned here; on failure we close it explicitly.
    let raw = unsafe { libc::fdopendir(dup_fd) };
    if raw.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so `dup_fd` is still unowned and open.
        unsafe {
            libc::close(dup_fd);
        }
        return Err(io_err("read", display)(err));
    }
    let stream = DirStream(raw);
    let mut names = Vec::new();
    loop {
        clear_errno();
        // SAFETY: `stream.0` is valid and `readdir` on this dedicated stream is unshared.
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                return Err(io_err("read", display)(err));
            }
            break;
        }
        // SAFETY: `readdir` guarantees a NUL-terminated `d_name` while `entry` is valid.
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() == b"." || name.to_bytes() == b".." {
            continue;
        }
        names.push(name.to_owned());
    }
    drop(stream);
    Ok(names)
}

fn copy_times_and_mode(meta: &fs::Metadata, dest_file: &fs::File, display: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mut times = fs::FileTimes::new();
    if let Ok(accessed) = meta.accessed() {
        times = times.set_accessed(accessed);
    }
    if let Ok(modified) = meta.modified() {
        times = times.set_modified(modified);
    }
    dest_file.set_times(times).map_err(io_err("copy", display))?;
    dest_file.set_permissions(fs::Permissions::from_mode(meta.permissions().mode() & 0o777)).map_err(io_err("copy", display))?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn copy_xattrs_fd(src: &fs::File, dest: &fs::File, display: &Path, is_cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    use std::os::unix::io::AsRawFd;
    let mut list_buf = None;
    for _ in 0..4 {
        check_cancel(is_cancelled)?;
        // SAFETY: querying list size on an open fd with null buffer and zero size.
        let list_len = unsafe { libc::flistxattr(src.as_raw_fd(), std::ptr::null_mut(), 0, 0) };
        if list_len < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOTSUP) {
                return Ok(());
            }
            return Err(io_err("read", display)(err));
        }
        if list_len == 0 {
            return Ok(());
        }
        let mut buf = vec![0u8; list_len as usize];
        // SAFETY: `buf` has length `list_len` and receives NUL-delimited UTF-8 attribute names.
        let got = unsafe { libc::flistxattr(src.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if got < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ERANGE) {
                continue;
            }
            if err.raw_os_error() == Some(libc::ENOTSUP) {
                return Ok(());
            }
            return Err(io_err("read", display)(err));
        }
        buf.truncate(got as usize);
        list_buf = Some(buf);
        break;
    }
    let Some(list_buf) = list_buf else {
        return Err(format!("Stopped: {} changed while reading extended attributes.", file_name(display)));
    };
    for name_bytes in list_buf.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        check_cancel(is_cancelled)?;
        let name_c = std::ffi::CString::new(name_bytes).map_err(|_| io_err("read", display)(io::ErrorKind::InvalidData.into()))?;
        if name_bytes == b"com.apple.ResourceFork" {
            // SAFETY: querying ResourceFork size on an open fd.
            let val_len = unsafe { libc::fgetxattr(src.as_raw_fd(), name_c.as_ptr(), std::ptr::null_mut(), 0, 0, 0) };
            if val_len < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ENOATTR) {
                    return Err(format!("Stopped: {} changed before zipping.", file_name(display)));
                }
                return Err(io_err("read", display)(err));
            }
            let total = val_len as usize;
            if total == 0 {
                // SAFETY: writing a zero-length ResourceFork xattr on an open fd.
                if unsafe { libc::fsetxattr(dest.as_raw_fd(), name_c.as_ptr(), std::ptr::null(), 0, 0, 0) } < 0 {
                    return Err(io_err("copy", display)(io::Error::last_os_error()));
                }
                continue;
            }
            let mut chunk_buf = [0u8; 65_536];
            let mut offset = 0usize;
            while offset < total {
                check_cancel(is_cancelled)?;
                let pos = u32::try_from(offset)
                    .map_err(|_| format!("Stopped: {} has a resource fork that is too large to zip.", file_name(display)))?;
                let chunk = (total - offset).min(chunk_buf.len());
                // SAFETY: `chunk_buf` has `chunk` writable bytes.
                let got = unsafe { libc::fgetxattr(src.as_raw_fd(), name_c.as_ptr(), chunk_buf.as_mut_ptr().cast(), chunk, pos, 0) };
                if got < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::ENOATTR) {
                        return Err(format!("Stopped: {} changed before zipping.", file_name(display)));
                    }
                    return Err(io_err("read", display)(err));
                }
                if got == 0 {
                    return Err(format!("Stopped: {} changed before zipping.", file_name(display)));
                }
                // SAFETY: `chunk_buf` holds `got` valid bytes read above.
                if unsafe { libc::fsetxattr(dest.as_raw_fd(), name_c.as_ptr(), chunk_buf.as_ptr().cast(), got as usize, pos, 0) } < 0 {
                    return Err(io_err("copy", display)(io::Error::last_os_error()));
                }
                offset += got as usize;
            }
            continue;
        }
        let mut copied = false;
        for _ in 0..4 {
            check_cancel(is_cancelled)?;
            // SAFETY: querying attribute size on an open fd.
            let val_len = unsafe { libc::fgetxattr(src.as_raw_fd(), name_c.as_ptr(), std::ptr::null_mut(), 0, 0, 0) };
            if val_len < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ENOATTR) {
                    return Err(format!("Stopped: {} changed before zipping.", file_name(display)));
                }
                return Err(io_err("read", display)(err));
            }
            let mut val_buf = vec![0u8; val_len as usize];
            let ptr = if val_buf.is_empty() { std::ptr::null_mut() } else { val_buf.as_mut_ptr().cast() };
            // SAFETY: `ptr` points to `val_buf.len()` writable bytes (or null when empty).
            let got = unsafe { libc::fgetxattr(src.as_raw_fd(), name_c.as_ptr(), ptr, val_buf.len(), 0, 0) };
            if got < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ERANGE) {
                    continue;
                }
                if err.raw_os_error() == Some(libc::ENOATTR) {
                    return Err(format!("Stopped: {} changed before zipping.", file_name(display)));
                }
                return Err(io_err("read", display)(err));
            }
            let out_ptr = if got == 0 { std::ptr::null() } else { val_buf.as_ptr().cast() };
            // SAFETY: `out_ptr` points to `got` initialized bytes (or null when empty).
            if unsafe { libc::fsetxattr(dest.as_raw_fd(), name_c.as_ptr(), out_ptr, got as usize, 0, 0) } < 0 {
                return Err(io_err("copy", display)(io::Error::last_os_error()));
            }
            copied = true;
            break;
        }
        if !copied {
            return Err(format!("Stopped: {} changed while reading extended attributes.", file_name(display)));
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn copy_xattrs_fd(_src: &fs::File, _dest: &fs::File, _display: &Path, _is_cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    Ok(())
}

fn try_link_open_file(
    dir_entry: Option<(libc::c_int, &std::ffi::CStr)>,
    display: &Path,
    fd_meta: &fs::Metadata,
    dest: &Path,
) -> Result<bool, String> {
    #[cfg(test)]
    if FORCE_ZIP_COPY_FALLBACK.with(|force| force.get()) {
        return Ok(false);
    }
    let c_dest = c_path(dest, "copy")?;
    let link_res = match dir_entry {
        Some((dir_fd, name_c)) => {
            // SAFETY: `dir_fd` is an open directory fd, `name_c` and `c_dest` are NUL-terminated; `flags = 0` never follows symlinks.
            unsafe { libc::linkat(dir_fd, name_c.as_ptr(), libc::AT_FDCWD, c_dest.as_ptr(), 0) }
        }
        None => {
            let c_src = c_path(display, "read")?;
            // SAFETY: both C paths are NUL-terminated; `flags = 0` never follows symlinks.
            unsafe { libc::linkat(libc::AT_FDCWD, c_src.as_ptr(), libc::AT_FDCWD, c_dest.as_ptr(), 0) }
        }
    };
    if link_res == 0 {
        let linked = fs::symlink_metadata(dest).map_err(io_err("copy", display))?;
        if !linked.is_file() || linked.dev() != fd_meta.dev() || linked.ino() != fd_meta.ino() {
            let _ = fs::remove_file(dest);
            return Err(format!("Stopped: {} changed before zipping.", file_name(display)));
        }
        return Ok(true);
    }
    Ok(false)
}

fn stage_open_regular_file(
    dir_entry: Option<(libc::c_int, &std::ffi::CStr)>,
    display: &Path,
    mut input: fs::File,
    fd_meta: &fs::Metadata,
    dest: &Path,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    use std::io::Write;
    if try_link_open_file(dir_entry, display, fd_meta, dest)? {
        return Ok(());
    }
    let mut out = fs::OpenOptions::new().read(true).write(true).create_new(true).open(dest).map_err(io_err("copy", display))?;
    let mut buf = [0u8; 65_536];
    loop {
        check_cancel(is_cancelled)?;
        match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.write_all(&buf[..n]).map_err(io_err("copy", display))?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_err("read", display)(e)),
        }
    }
    copy_xattrs_fd(&input, &out, display, is_cancelled)?;
    copy_times_and_mode(fd_meta, &out, display)?;
    Ok(())
}

fn stage_regular_file(src: &Path, expected: &fs::Metadata, dest: &Path, is_cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    check_cancel(is_cancelled)?;
    let input = open_nofollow_file(src)?;
    let fd_meta = input.metadata().map_err(io_err("read", src))?;
    if !fd_meta.is_file() || fd_meta.dev() != expected.dev() || fd_meta.ino() != expected.ino() {
        return Err(format!("Stopped: {} changed before zipping.", file_name(src)));
    }
    stage_open_regular_file(None, src, input, &fd_meta, dest, is_cancelled)
}

fn stage_open_directory(
    src_dir: &fs::File,
    src_meta: &fs::Metadata,
    display: &Path,
    dest: &Path,
    depth: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;
    if depth > MAX_ZIP_DIR_DEPTH {
        return Err("Stopped: folder nesting is too deep to zip.".into());
    }
    check_cancel(is_cancelled)?;
    let dest_dir = open_nofollow_dir(dest)?;
    for name in read_dir_names(src_dir, display)? {
        check_cancel(is_cancelled)?;
        let os_name = std::ffi::OsStr::from_bytes(name.as_bytes());
        let child_display = display.join(os_name);
        let child_dest = dest.join(os_name);
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `src_dir` is an open directory fd and `name` is NUL-terminated.
        if unsafe { libc::fstatat(src_dir.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            return Err(io_err("read", &child_display)(io::Error::last_os_error()));
        }
        // SAFETY: `fstatat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        let (st_dev, st_ino) = stat_identity(&st);
        match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => {
                let file = openat_nofollow(src_dir, &name, 0, &child_display)?;
                let fd_meta = file.metadata().map_err(io_err("read", &child_display))?;
                if !fd_meta.is_file() || fd_meta.dev() != st_dev || fd_meta.ino() != st_ino {
                    return Err(format!("Stopped: {} changed before zipping.", file_name(&child_display)));
                }
                stage_open_regular_file(Some((src_dir.as_raw_fd(), &name)), &child_display, file, &fd_meta, &child_dest, is_cancelled)?;
            }
            libc::S_IFDIR => {
                let child_dir = openat_nofollow(src_dir, &name, libc::O_DIRECTORY, &child_display)?;
                let child_meta = child_dir.metadata().map_err(io_err("read", &child_display))?;
                if !child_meta.is_dir() || child_meta.dev() != st_dev || child_meta.ino() != st_ino {
                    return Err(format!("Stopped: {} changed before zipping.", file_name(&child_display)));
                }
                fs::create_dir(&child_dest).map_err(io_err("create", &child_dest))?;
                stage_open_directory(&child_dir, &child_meta, &child_display, &child_dest, depth + 1, is_cancelled)?;
            }
            _ => {
                return Err(format!("Stopped: {} isn't a regular file or folder, so it wasn't zipped.", file_name(&child_display)));
            }
        }
    }
    copy_xattrs_fd(src_dir, &dest_dir, display, is_cancelled)?;
    copy_times_and_mode(src_meta, &dest_dir, display)?;
    Ok(())
}

fn stage_directory(src: &Path, expected: &fs::Metadata, dest: &Path, is_cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    check_cancel(is_cancelled)?;
    let root_dir = open_nofollow_dir(src)?;
    let fd_meta = root_dir.metadata().map_err(io_err("read", src))?;
    if !fd_meta.is_dir() || fd_meta.dev() != expected.dev() || fd_meta.ino() != expected.ino() {
        return Err(format!("Stopped: {} changed before zipping.", file_name(src)));
    }
    fs::create_dir(dest).map_err(io_err("create", dest))?;
    stage_open_directory(&root_dir, &fd_meta, src, dest, 0, is_cancelled)
}

/// Undoing something Voxi created puts it in the Trash.
fn trash_inverse(p: &Path) -> Action {
    Action::Trash { path: p.to_path_buf() }
}

fn partial(effect: Effect, message: String) -> StepError {
    StepError::Partial { message, effect: Box::new(effect) }
}

fn published_effect(
    result: Publication,
    complete: impl FnOnce(FileIdentity) -> Result<Effect, StepError>,
    incomplete: impl FnOnce(FileIdentity) -> Result<Effect, StepError>,
) -> Result<Effect, StepError> {
    match result {
        Ok(identity) => complete(identity),
        Err(PublishError::Published { identity, message }) => Err(partial(incomplete(identity)?, message)),
        Err(PublishError::Clean(message) | PublishError::CrossDevice(message)) => Err(message.into()),
        Err(PublishError::Uncertain(message)) => Err(StepError::Uncertain(message)),
    }
}

fn created(a: &Action, output: &Path, result: Publication) -> Result<Effect, StepError> {
    let effect = |identity| Effect::reversible(a.clone(), trash_inverse(output), &[identity]);
    published_effect(result, effect, effect)
}

fn moved(a: &Action, from: &Path, to: &Path, inverse: Action) -> Result<Effect, StepError> {
    published_effect(
        move_path(from, to),
        |identity| Effect::reversible(a.clone(), inverse, &[identity]),
        |identity| {
            let copy = Action::Copy { from: from.to_path_buf(), to: to.to_path_buf() };
            Effect::reversible(copy, trash_inverse(to), &[identity])
        },
    )
}

fn trash_with_identity(path: &Path, roots: &Roots) -> Result<(PathBuf, FileIdentity), StepError> {
    let original = FileIdentity::read(path).map_err(io_err("check before moving to Trash", path))?;
    let landed = trash::to_trash(path, &roots.home).map_err(StepError::Uncertain)?;
    let identity = FileIdentity::read(&landed).map_err(|error| StepError::Uncertain(io_err("check Trash", &landed)(error)))?;
    if identity != original {
        return Err(StepError::Uncertain(format!("Couldn't verify the file moved to {}.", landed.display())));
    }
    Ok((landed, identity))
}

fn resize(a: &Action, path: &Path, backup: &Path, width: u32, roots: &Roots) -> Result<Effect, StepError> {
    let original = FileIdentity::read(path).map_err(io_err("check before resizing", path))?;
    if let Some(dir) = backup.parent() {
        fs::create_dir_all(dir).map_err(io_err("create", dir))?;
    }
    let copied = Action::Copy { from: path.to_path_buf(), to: backup.to_path_buf() };
    let backup_id = match copy_path(path, backup) {
        Ok(identity) => identity,
        result => return created(&copied, backup, result),
    };
    let resize = (|| -> Publication {
        let stage = fsx::Staging::new(path)?;
        let prepared = (|| {
            tool("/usr/bin/ditto", &[backup.as_os_str(), stage.path.as_os_str()])?;
            tool("/usr/bin/sips", &["--resampleWidth".as_ref(), width.to_string().as_ref(), stage.path.as_os_str()])?;
            guard(roots, &[path])
        })();
        stage.finish(prepared.map_err(PublishError::Clean).and_then(|()| stage.replace(path, &original)))
    })();
    let resized = |identity| {
        Effect::reversible(
            a.clone(),
            Action::Restore { from: backup.to_path_buf(), to: path.to_path_buf() },
            &[backup_id.clone(), identity],
        )
    };
    match resize {
        Err(PublishError::Clean(message)) => {
            let effect = Effect::reversible(copied, trash_inverse(backup), &[backup_id])?;
            Err(partial(effect, format!("{message}; original backup retained at {}", backup.display())))
        }
        result => published_effect(result, resized, resized),
    }
}

fn restore(a: &Action, from: &Path, to: &Path, roots: &Roots) -> Result<Effect, StepError> {
    fs::symlink_metadata(from).map_err(io_err("restore", from))?;
    let trashed = match fs::symlink_metadata(to) {
        Ok(_) => {
            let (landed, identity) = trash_with_identity(to, roots)?;
            Some(
                Inverse::capture(Action::RestoreFromTrash { from: landed, to: to.to_path_buf() }, &[identity])
                    .map_err(StepError::Uncertain)?,
            )
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_err("check restore destination", to)(e).into()),
    };
    match move_path(from, to) {
        Ok(identity) => Effect::reversible(a.clone(), trash_inverse(to), &[identity]),
        Err(PublishError::Clean(message) | PublishError::CrossDevice(message)) => match trashed {
            Some(put_back) => Err(partial(Effect { action: trash_inverse(to), inverse: vec![put_back] }, message)),
            None => Err(message.into()),
        },
        Err(PublishError::Published { identity, message }) => {
            let mut effect =
                Effect::reversible(Action::Copy { from: from.to_path_buf(), to: to.to_path_buf() }, trash_inverse(to), &[identity])?;
            effect.inverse.extend(trashed);
            Err(partial(effect, message))
        }
        Err(PublishError::Uncertain(message)) => Err(StepError::Uncertain(message)),
    }
}

/// Runs one step and captures the identities of the files its inverse can touch.
pub(crate) fn step(a: &Action, roots: &Roots, is_cancelled: &dyn Fn() -> bool) -> Result<Effect, StepError> {
    check_cancel(is_cancelled)?;
    roots.check_whole_tree_exclusions(a)?;
    match a {
        Action::Move { from, to } => {
            guard(roots, &[from, to])?;
            moved(a, from, to, Action::Move { from: to.clone(), to: from.clone() })
        }
        Action::Copy { from, to } => {
            guard(roots, &[from, to])?;
            created(a, to, copy_path(from, to))
        }
        Action::Rename { path, new_name } => {
            let to = path.with_file_name(new_name);
            guard(roots, &[path, &to])?;
            if path == &to {
                return Ok(Effect::irreversible(a));
            }
            moved(a, path, &to, Action::Rename { path: to.clone(), new_name: file_name(path) })
        }
        Action::Trash { path } => {
            guard(roots, &[path])?;
            let (landed, identity) = trash_with_identity(path, roots)?;
            Effect::reversible(a.clone(), Action::RestoreFromTrash { from: landed, to: path.clone() }, &[identity])
        }
        Action::RestoreFromTrash { from, to } => {
            guard(roots, &[to])?;
            if !trash::is_in_trash(from) {
                return Err(format!("Stopped: {} isn't in the Trash.", from.display()).into());
            }
            moved(a, from, to, trash_inverse(to))
        }
        Action::CreateFolder { path } => {
            guard(roots, &[path])?;
            match fs::create_dir(path) {
                Ok(()) => {
                    let identity = FileIdentity::read(path).map_err(|e| StepError::Uncertain(io_err("check created folder", path)(e)))?;
                    Effect::reversible(a.clone(), Action::RemoveEmptyFolder { path: path.clone() }, &[identity])
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(Effect::irreversible(a)),
                Err(e) => Err(io_err("create", path)(e).into()),
            }
        }
        Action::RemoveEmptyFolder { path } => {
            guard(roots, &[path])?;
            match fs::remove_dir(path) {
                Ok(()) => Ok(Effect::irreversible(a)),
                Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(Effect::irreversible(a)),
                Err(e) => Err(io_err("remove empty folder", path)(e).into()),
            }
        }
        Action::ConvertImage { path, format, output } => {
            guard(roots, &[path, output])?;
            created(
                a,
                output,
                fsx::staged_output(output, |out| {
                    tool(
                        "/usr/bin/sips",
                        &[
                            "-s".as_ref(),
                            "format".as_ref(),
                            format.sips_name().as_ref(),
                            path.as_os_str(),
                            "--out".as_ref(),
                            out.as_os_str(),
                        ],
                    )
                }),
            )
        }
        Action::ResizeImage { path, max_width_px, backup } => {
            guard(roots, &[path, backup])?;
            resize(a, path, backup, *max_width_px, roots)
        }
        Action::Restore { from, to } => {
            guard(roots, &[from, to])?;
            restore(a, from, to, roots)
        }
        Action::MergePdf { paths, output } => {
            guard(roots, &[output])?;
            guard(roots, &paths.iter().map(PathBuf::as_path).collect::<Vec<_>>())?;
            fresh(output)?;
            created(
                a,
                output,
                fsx::staged_output(output, |out| {
                    pdf::merge(paths, out, &|| check_cancel(is_cancelled))?;
                    check_cancel(is_cancelled)
                }),
            )
        }
        Action::ImagesToPdf { paths, output } => {
            guard(roots, &[output])?;
            guard(roots, &paths.iter().map(PathBuf::as_path).collect::<Vec<_>>())?;
            fresh(output)?;
            created(
                a,
                output,
                fsx::staged_output(output, |out| {
                    pdf::images_to_pdf(paths, out, &|| check_cancel(is_cancelled))?;
                    check_cancel(is_cancelled)
                }),
            )
        }
        Action::SplitPdf { path, output_dir } => {
            guard(roots, &[path, output_dir])?;
            fresh(output_dir)?;
            created(
                a,
                output_dir,
                fsx::staged_output(output_dir, |out| {
                    fs::create_dir(out).map_err(|e| e.to_string())?;
                    pdf::split(path, out, &|| check_cancel(is_cancelled)).map(|_| ())
                }),
            )
        }
        Action::ExtractPages { path, from, to, output } => {
            guard(roots, &[path, output])?;
            fresh(output)?;
            created(a, output, fsx::staged_output(output, |out| pdf::extract(path, *from, *to, out)))
        }
        Action::Zip { path, output } => {
            guard(roots, &[path, output])?;
            fresh(output)?;
            created(
                a,
                output,
                fsx::staged_output(output, |out| {
                    tool(
                        "/usr/bin/ditto",
                        &[
                            "-c".as_ref(),
                            "-k".as_ref(),
                            "--sequesterRsrc".as_ref(),
                            "--keepParent".as_ref(),
                            path.as_os_str(),
                            out.as_os_str(),
                        ],
                    )
                }),
            )
        }
        Action::ZipMany { paths, output } => {
            guard(roots, &[output])?;
            guard(roots, &paths.iter().map(PathBuf::as_path).collect::<Vec<_>>())?;
            fresh(output)?;
            if paths.is_empty() {
                return Err("No files to zip.".to_string().into());
            }
            created(a, output, zip_many(paths, output, is_cancelled))
        }
        Action::Unzip { path, destination } => {
            guard(roots, &[path, destination])?;
            fresh(destination)?;
            created(a, destination, extract_archive(path, destination, ArchiveLimits::default(), is_cancelled))
        }
        Action::OpenInFinder { path, reveal } => {
            guard_open(roots, path)?;
            let mut args: Vec<&std::ffi::OsStr> = Vec::new();
            if *reveal {
                args.push("-R".as_ref());
            }
            args.push(path.as_os_str());
            tool("/usr/bin/open", &args)?;
            Ok(Effect::irreversible(a))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::History;
    use crate::parse::parse;
    use crate::plan::{Planned, Planner};
    use std::collections::HashMap;

    fn setup() -> (tempfile::TempDir, Roots) {
        let dir = tempfile::tempdir().unwrap();
        let h = fsx::canonical(dir.path());
        for d in ["Desktop", "Downloads", "Documents", "Pictures"] {
            fs::create_dir(h.join(d)).unwrap();
        }
        let roots = Roots::new(&h, None, &[]);
        (dir, roots)
    }

    fn plan_and_run(roots: &Roots, history: &History, cmd: &str) -> Outcome {
        let choices = HashMap::new();
        let Ok(Planned::Steps { actions, .. }) = Planner::new(roots, &choices).plan(&parse(cmd).unwrap(), history) else {
            panic!("no plan for {cmd}")
        };
        run(&actions, roots)
    }

    #[test]
    fn restore_missing_backup_preserves_current_file() {
        let (_dir, roots) = setup();
        let current = roots.home.join("Documents/current");
        fs::write(&current, b"modified version").unwrap();
        let out = run(&[Action::Restore { from: roots.home.join("Documents/missing"), to: current.clone() }], &roots);
        assert!(out.terminal.error().is_some());
        assert!(out.done.is_empty());
        assert_eq!(fs::read(current).unwrap(), b"modified version");
    }

    #[test]
    fn rename_and_restore_reject_destinations_created_after_preview() {
        let (_d, roots) = setup();
        let from = roots.home.join("Documents/source");
        let to = roots.home.join("Documents/target");
        for directory in [false, true] {
            if directory {
                fs::create_dir(&from).unwrap();
            } else {
                fs::write(&from, b"source").unwrap();
            }
            let action = Action::Rename { path: from.clone(), new_name: "target".into() };
            fs::write(&to, b"concurrent creator").unwrap();
            assert!(run(&[action], &roots).terminal.error().is_some());
            assert_eq!(fs::read(&to).unwrap(), b"concurrent creator");
            fs::remove_file(&to).unwrap();
            let landed = trash::to_trash(&from, &roots.home).unwrap();
            let action = Action::RestoreFromTrash { from: landed.clone(), to: to.clone() };
            fs::write(&to, b"concurrent creator").unwrap();
            assert!(run(&[action], &roots).terminal.error().is_some());
            assert!(landed.exists());
            assert_eq!(fs::read(&to).unwrap(), b"concurrent creator");
            fs::remove_file(&to).unwrap();
        }
    }

    #[test]
    fn staged_publication_cannot_clobber_and_cleans_failures() {
        let d = tempfile::tempdir().unwrap();
        let output = d.path().join("out");
        assert!(
            fsx::staged_output(&output, |stage| {
                fs::write(stage, b"generated").unwrap();
                fs::write(&output, b"winner").unwrap();
                Ok(())
            })
            .is_err()
        );
        assert_eq!(fs::read(&output).unwrap(), b"winner");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
        fs::remove_file(&output).unwrap();
        assert!(
            fsx::staged_output(&output, |stage| {
                fs::create_dir(stage).unwrap();
                fs::write(stage.join("partial"), b"x").unwrap();
                Err("injected extraction failure".into())
            })
            .is_err()
        );
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0);
    }

    #[test]
    fn staged_publication_rejects_parent_swap() {
        let d = tempfile::tempdir().unwrap();
        let parent = d.path().join("parent");
        let moved = d.path().join("moved");
        fs::create_dir(&parent).unwrap();
        let stage = fsx::Staging::new(&parent.join("out")).unwrap();
        fs::write(&stage.path, b"generated").unwrap();
        fs::rename(&parent, &moved).unwrap();
        fs::create_dir(&parent).unwrap();
        // An identity check catches replacement even at the same spelling.
        assert!(stage.publish(&parent.join("out")).is_err());
        fs::remove_dir(&parent).unwrap();
        std::os::unix::fs::symlink(&moved, &parent).unwrap();
        assert!(stage.publish(&parent.join("out")).is_err());
        assert!(!moved.join("out").exists());
    }

    #[test]
    fn steps_never_touch_an_excluded_folder() {
        let d = tempfile::tempdir().unwrap();
        let h = fsx::canonical(d.path());
        fs::create_dir_all(h.join("Documents/Archive")).unwrap();
        fs::write(h.join("Documents/Archive/a.pdf"), b"a").unwrap();
        let roots = Roots::new(&h, None, &[]).with_exclusions(&[h.join("Documents/Archive")]);
        let trash = Action::Trash { path: h.join("Documents/Archive/a.pdf") };
        assert!(matches!(step(&trash, &roots, &never_cancel), Err(StepError::Failed(m)) if m.starts_with("Stopped:")));
        let into = Action::CreateFolder { path: h.join("Documents/Archive/new") };
        assert!(matches!(step(&into, &roots, &never_cancel), Err(StepError::Failed(_))));
        assert!(h.join("Documents/Archive/a.pdf").exists() && !h.join("Documents/Archive/new").exists());
    }

    #[test]
    fn step_reports_cancellation_as_a_variant_and_failures_with_their_message() {
        let d = tempfile::tempdir().unwrap();
        let roots = Roots::new(d.path(), None, &[]);
        let path = d.path().join("Documents/new");
        fs::create_dir(d.path().join("Documents")).unwrap();
        let create = Action::CreateFolder { path: path.clone() };
        assert_eq!(step(&create, &roots, &|| true), Err(StepError::Cancelled));
        assert!(!path.exists());
        let outside = Action::CreateFolder { path: PathBuf::from("/private/var/voxi-outside") };
        assert!(matches!(step(&outside, &roots, &never_cancel), Err(StepError::Failed(m)) if m.starts_with("Stopped:")));
    }

    #[test]
    fn tools_have_deadlines_cancellation_and_bounded_errors() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let err = bounded_tool("/bin/sleep", &["2".as_ref()], Duration::from_millis(30), || Ok(())).unwrap_err();
        assert!(err.contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(1));
        let err = bounded_tool(
            "/bin/sh",
            &["-c".as_ref(), "head -c 200000 /dev/zero; head -c 200000 /dev/zero >&2; exit 1".as_ref()],
            Duration::from_secs(5),
            || Ok(()),
        )
        .unwrap_err();
        assert!(err.len() <= 65536 + 100, "{}", err.len());
        let check = || check_cancel(&|| true);
        assert_eq!(bounded_tool("/bin/sleep", &["2".as_ref()], Duration::from_secs(5), check).unwrap_err(), CANCELLED);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let started = Instant::now();
        assert_eq!(
            bounded_tool("/bin/sleep", &["2".as_ref()], Duration::from_secs(5), || {
                let cancelled = stop.swap(true, std::sync::atomic::Ordering::Relaxed);
                check_cancel(&|| cancelled)
            })
            .unwrap_err(),
            CANCELLED
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn normal_tool_exit_leaves_descendants_and_does_not_wait_for_pipe_eof() {
        use std::time::{Duration, Instant};
        let d = tempfile::tempdir().unwrap();
        let marker = d.path().join("descendant-finished");
        bounded_tool(
            "/bin/sh",
            &["-c".as_ref(), "(/bin/sleep 1; /usr/bin/touch \"$1\") & exit 0".as_ref(), "test".as_ref(), marker.as_os_str()],
            Duration::from_secs(5),
            || Ok(()),
        )
        .unwrap();
        assert!(!marker.exists(), "tool must return while the descendant retains its pipes");
        let start = Instant::now();
        while !marker.exists() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(marker.exists(), "normal exit must not kill the reaped leader's process group");
    }

    // Tiny metadata-only ZIP fixtures: validation must reject before invoking
    // any decompressor. A real system-zip fixture below tests extraction.
    fn zip_fixture(path: &Path, name: &[u8], bytes: u32, packed: u32, mode: u32) {
        let mut local = vec![0u8; 30];
        local[..4].copy_from_slice(b"PK\x03\x04");
        if bytes != packed {
            local[8..10].copy_from_slice(&8u16.to_le_bytes());
        }
        local[18..22].copy_from_slice(&packed.to_le_bytes());
        local[22..26].copy_from_slice(&bytes.to_le_bytes());
        local[26..28].copy_from_slice(&(name.len() as u16).to_le_bytes());
        let mut data = local;
        data.extend_from_slice(name);
        data.resize(data.len() + packed as usize, 0);
        let offset = data.len() as u32;
        let mut central = vec![0u8; 46];
        central[..4].copy_from_slice(b"PK\x01\x02");
        if bytes != packed {
            central[10..12].copy_from_slice(&8u16.to_le_bytes());
        }
        central[20..24].copy_from_slice(&packed.to_le_bytes());
        central[24..28].copy_from_slice(&bytes.to_le_bytes());
        central[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
        central[38..42].copy_from_slice(&(mode << 16).to_le_bytes());
        data.extend(central);
        data.extend_from_slice(name);
        let size = data.len() as u32 - offset;
        let mut end = vec![0u8; 22];
        end[..4].copy_from_slice(b"PK\x05\x06");
        end[8..10].copy_from_slice(&1u16.to_le_bytes());
        end[10..12].copy_from_slice(&1u16.to_le_bytes());
        end[12..16].copy_from_slice(&size.to_le_bytes());
        end[16..20].copy_from_slice(&offset.to_le_bytes());
        data.extend(end);
        fs::write(path, data).unwrap();
    }
    #[test]
    fn hostile_zip_metadata_is_rejected() {
        let d = tempfile::tempdir().unwrap();
        let zip = d.path().join("test.zip");
        let limits = ArchiveLimits::default();
        for name in [b"../escape".as_slice(), b"/absolute", b"a/../../x", b"a\\evil"] {
            zip_fixture(&zip, name, 1, 1, 0o100644);
            assert!(inspect_archive(&zip, limits, &|| false).is_err());
        }
        zip_fixture(&zip, b"link", 1, 1, 0o120777);
        assert!(inspect_archive(&zip, limits, &|| false).is_err());
        zip_fixture(&zip, b"ok", 101, 1, 0o100644);
        assert!(inspect_archive(&zip, limits, &|| false).is_err());
        zip_fixture(&zip, b"ok", 2, 2, 0o100644);
        assert_eq!(inspect_archive(&zip, limits, &|| false).unwrap(), 2);
        assert!(inspect_archive(&zip, ArchiveLimits { entries: 0, ..limits }, &|| false).is_err());
        assert!(inspect_archive(&zip, ArchiveLimits { file: 1, ..limits }, &|| false).is_err());
        assert!(inspect_archive(&zip, ArchiveLimits { total: 1, ..limits }, &|| false).is_err());
    }
    #[test]
    fn extraction_polling_tolerates_removed_directories_but_final_scan_is_strict() {
        let d = tempfile::tempdir().unwrap();
        let temporary = d.path().join("__MACOSX");
        fs::create_dir(&temporary).unwrap();
        fs::remove_dir(&temporary).unwrap();
        let limits = ArchiveLimits::default();
        // Model a metadata directory removed after it was queued for scanning.
        assert!(verify_extracted(&temporary, limits, true, &never_cancel).is_ok());
        assert!(verify_extracted(&temporary, limits, false, &never_cancel).is_err());
        // Polling still rejects unsafe members and enforces observed limits.
        let link = d.path().join("link");
        std::os::unix::fs::symlink(d.path(), &link).unwrap();
        assert!(verify_extracted(d.path(), limits, true, &never_cancel).is_err());
        fs::remove_file(link).unwrap();
        fs::write(d.path().join("file"), b"too large").unwrap();
        assert!(verify_extracted(d.path(), ArchiveLimits { file: 1, ..limits }, true, &never_cancel).is_err());
    }

    #[test]
    fn system_zip_limits_and_disk_margin() {
        let d = tempfile::tempdir().unwrap();
        let input = d.path().join("input");
        fs::write(&input, b"hello archive").unwrap();
        let zip = d.path().join("a.zip");
        tool("/usr/bin/zip", &["-j".as_ref(), zip.as_os_str(), input.as_os_str()]).unwrap();
        let destination = d.path().join("out");
        let zip_link = d.path().join("archive-link.zip");
        std::os::unix::fs::symlink(&zip, &zip_link).unwrap();
        assert!(extract_archive(&zip_link, &destination, ArchiveLimits::default(), &|| false).is_err());
        assert!(!destination.exists());
        assert!(extract_archive(&zip, &destination, ArchiveLimits { margin: u64::MAX, ..ArchiveLimits::default() }, &|| false).is_err());
        assert!(!destination.exists());
        extract_archive(&zip, &destination, ArchiveLimits::default(), &|| false).unwrap();
        assert_eq!(fs::read(destination.join("input")).unwrap(), b"hello archive");
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&input, &link).unwrap();
        let hostile = d.path().join("links.zip");
        tool("/usr/bin/zip", &["-y".as_ref(), "-j".as_ref(), hostile.as_os_str(), link.as_os_str()]).unwrap();
        let rejected = d.path().join("rejected");
        assert!(extract_archive(&hostile, &rejected, ArchiveLimits::default(), &|| false).is_err());
        assert!(!rejected.exists());
        // ditto alone accepts this bad CRC: integrity validation must reject it.
        zip_fixture(&hostile, b"bad-crc", 2, 2, 0o100644);
        let Err(PublishError::Clean(err)) = extract_archive(&hostile, &rejected, ArchiveLimits::default(), &|| false) else {
            panic!("expected clean failure")
        };
        assert!(err.contains("/usr/bin/unzip failed"), "{err}");
        assert!(!rejected.exists());
        assert!(!fs::read_dir(d.path()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with(".voxi-stage")));
    }

    #[test]
    fn move_then_undo_restores_everything() {
        let (_d, roots) = setup();
        let h = &roots.home;
        fs::write(h.join("Downloads/a.pdf"), b"a").unwrap();
        fs::write(h.join("Downloads/b.pdf"), b"b").unwrap();
        fs::create_dir_all(h.join("Downloads/nested/deep")).unwrap();
        fs::write(h.join("Downloads/nested/deep/a.pdf"), b"nested").unwrap();
        let mut history = History::load(h.join("history.json"));

        let out = plan_and_run(&roots, &history, "move PDFs from Downloads to Archive");
        assert!(out.terminal.error().is_none());
        assert!(h.join("Downloads/Archive/a.pdf").exists());
        assert!(!h.join("Downloads/Archive/a 2.pdf").exists(), "files in subfolders stay put");
        history.push(crate::history::Entry {
            done: out.done,
            state: crate::history::EntryState::with_inverses(out.inverse),
            ..crate::history::Entry::new(1, "move".into(), None)
        });

        let undo = plan_and_run(&roots, &history, "undo last");
        assert!(undo.terminal.error().is_none(), "{:?}", undo.terminal.error());
        assert!(h.join("Downloads/a.pdf").exists());
        assert!(h.join("Downloads/b.pdf").exists());
        assert_eq!(fs::read(h.join("Downloads/nested/deep/a.pdf")).unwrap(), b"nested");
        assert!(!h.join("Downloads/Archive").exists(), "the folder Voxi created is removed once empty");
    }

    #[test]
    fn delete_never_removes_data() {
        let (_d, roots) = setup();
        let h = &roots.home;
        fs::write(h.join("Downloads/setup.dmg"), b"x").unwrap();
        let history = History::load(h.join("history.json"));
        let out = plan_and_run(&roots, &history, "delete installers from Downloads");
        assert!(out.terminal.error().is_none());
        assert!(!h.join("Downloads/setup.dmg").exists());
        assert_eq!(fs::read(h.join(".Trash/setup.dmg")).unwrap(), b"x", "in the (stand-in) Trash, not deleted");
        // And undo takes it back out.
        let back = run(&out.inverse.into_iter().map(|inverse| inverse.action).collect::<Vec<_>>(), &roots);
        assert!(back.terminal.error().is_none(), "{:?}", back.terminal.error());
        assert_eq!(fs::read(h.join("Downloads/setup.dmg")).unwrap(), b"x");
    }

    #[test]
    fn existing_target_is_never_overwritten() {
        let (_d, roots) = setup();
        let h = &roots.home;
        let to = h.join("Documents/a.txt");
        fs::write(h.join("Downloads/a.txt"), b"new").unwrap();
        fs::write(&to, b"old").unwrap();
        let out = run(&[Action::Move { from: h.join("Downloads/a.txt"), to: to.clone() }], &roots);
        assert!(out.terminal.error().is_some());
        assert_eq!(fs::read(&to).unwrap(), b"old");
    }

    #[test]
    fn copy_never_overwrites_an_existing_file() {
        let (_d, roots) = setup();
        let h = &roots.home;
        let to = h.join("Documents/a.txt");
        fs::write(h.join("Downloads/a.txt"), b"new").unwrap();
        fs::write(&to, b"old").unwrap();
        let out = run(&[Action::Copy { from: h.join("Downloads/a.txt"), to: to.clone() }], &roots);
        assert!(out.terminal.error().is_some());
        assert_eq!(fs::read(&to).unwrap(), b"old");
    }

    #[test]
    fn moving_a_folder_never_overwrites_an_existing_one() {
        let (_d, roots) = setup();
        let h = &roots.home;
        fs::create_dir_all(h.join("Downloads/Project/sub")).unwrap();
        fs::write(h.join("Downloads/Project/sub/a.txt"), b"new").unwrap();
        let from = h.join("Downloads/Project");
        let to = h.join("Documents/Project");
        let out = run(&[Action::Move { from: from.clone(), to: to.clone() }], &roots);
        assert!(out.terminal.error().is_none(), "{:?}", out.terminal.error());
        assert_eq!(fs::read(to.join("sub/a.txt")).unwrap(), b"new");
        assert!(!from.exists());

        fs::create_dir_all(h.join("Downloads/Other")).unwrap();
        fs::create_dir_all(h.join("Documents/Other")).unwrap();
        fs::write(h.join("Downloads/Other/b.txt"), b"old").unwrap();
        fs::write(h.join("Documents/Other/b.txt"), b"keep").unwrap();
        let out = run(&[Action::Move { from: h.join("Downloads/Other"), to: h.join("Documents/Other") }], &roots);
        assert!(out.terminal.error().is_some());
        assert_eq!(fs::read(h.join("Documents/Other/b.txt")).unwrap(), b"keep");
    }

    #[test]
    fn move_tool_fallback_moves_without_clobbering() {
        let (_d, roots) = setup();
        let h = &roots.home;
        let from = h.join("Downloads/move-me.txt");
        let to = h.join("Documents/move-me.txt");
        fs::write(&from, b"contents").unwrap();
        mv_no_clobber(&from, &to).unwrap();
        assert!(!from.exists());
        assert_eq!(fs::read(&to).unwrap(), b"contents");

        // The fallback still refuses to overwrite an existing destination.
        fs::write(&from, b"new").unwrap();
        let err = mv_no_clobber(&from, &to).unwrap_err();
        assert!(matches!(err, PublishError::Clean(message) if message.contains("Stopped")));
        assert_eq!(fs::read(&to).unwrap(), b"contents");
        assert!(from.exists());
    }

    #[test]
    fn cross_volume_directory_fallback_moves_without_clobbering() {
        // The EXDEV branch of move_path drops its claimed folder and uses
        // this helper for the directory, so it must preserve contents and
        // leave an existing destination alone.
        let (_d, roots) = setup();
        let h = &roots.home;
        let from = h.join("Downloads/folder");
        let to = h.join("Documents/folder");
        fs::create_dir(&from).unwrap();
        fs::write(from.join("a.txt"), b"a").unwrap();
        mv_no_clobber(&from, &to).unwrap();
        assert!(!from.exists());
        assert_eq!(fs::read(to.join("a.txt")).unwrap(), b"a");

        fs::create_dir(&from).unwrap();
        fs::write(from.join("b.txt"), b"b").unwrap();
        assert!(mv_no_clobber(&from, &to).is_err());
        assert!(!to.join("b.txt").exists(), "nothing was merged into the destination");
        assert_eq!(fs::read(to.join("a.txt")).unwrap(), b"a");
        assert!(from.exists());
    }

    /// Whether names that differ only by case are different files in `dir`.
    fn case_sensitive(dir: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is a valid NUL-terminated string for the whole call.
        unsafe { libc::pathconf(path.as_ptr(), libc::_PC_CASE_SENSITIVE) == 1 }
    }

    /// A folder on a case-sensitive drive holding "Report.txt" and
    /// "report.txt" must not be moved to a drive that ignores case: `mv`
    /// would merge them and delete the original. Needs `hdiutil`.
    #[test]
    fn cross_volume_folder_move_refuses_names_that_differ_only_by_case() {
        let dir = tempfile::tempdir().unwrap();
        let dest = fsx::canonical(dir.path());
        if case_sensitive(&dest) {
            eprintln!("skipped: the temp folder's drive is case-sensitive");
            return;
        }
        let image = dest.join("cs.dmg");
        let mount = dest.join("mnt");
        fs::create_dir(&mount).unwrap();
        let made = std::process::Command::new("/usr/bin/hdiutil")
            .args(["create", "-quiet", "-size", "8m", "-fs", "Case-sensitive APFS", "-volname", "VoxiCaseTest"])
            .arg(&image)
            .status()
            .is_ok_and(|s| s.success())
            && std::process::Command::new("/usr/bin/hdiutil")
                .args(["attach", "-quiet", "-nobrowse", "-mountpoint"])
                .arg(&mount)
                .arg(&image)
                .status()
                .is_ok_and(|s| s.success());
        if !made {
            eprintln!("skipped: couldn't mount a case-sensitive disk image");
            return;
        }
        struct Detach(PathBuf);
        impl Drop for Detach {
            fn drop(&mut self) {
                let _ = std::process::Command::new("/usr/bin/hdiutil").args(["detach", "-quiet", "-force"]).arg(&self.0).status();
            }
        }
        let _detach = Detach(mount.clone());
        let from = mount.join("folder");
        fs::create_dir(&from).unwrap();
        fs::write(from.join("Report.txt"), b"one").unwrap();
        fs::write(from.join("report.txt"), b"two").unwrap();
        let to = dest.join("folder");

        let err = mv_no_clobber(&from, &to).unwrap_err();
        assert!(matches!(&err, PublishError::Clean(m) if m.contains("Rename one of them first")), "{err:?}");
        assert_eq!(fs::read(from.join("Report.txt")).unwrap(), b"one");
        assert_eq!(fs::read(from.join("report.txt")).unwrap(), b"two");
        assert!(to.symlink_metadata().is_err(), "nothing was moved");

        // Lowercasing doesn't catch every pair a drive folds together.
        fs::remove_file(from.join("report.txt")).unwrap();
        fs::write(from.join("Σ.txt"), b"sigma").unwrap();
        fs::write(from.join("ς.txt"), b"final").unwrap();
        let err = mv_no_clobber(&from, &to).unwrap_err();
        assert!(matches!(&err, PublishError::Clean(m) if m.contains("Rename one of them first")), "{err:?}");
        assert_eq!(fs::read(from.join("Σ.txt")).unwrap(), b"sigma");
        assert_eq!(fs::read(from.join("ς.txt")).unwrap(), b"final");
        assert!(to.symlink_metadata().is_err(), "nothing was moved");

        // A copy would silently drop one of them too: refuse it, keep nothing.
        let copy = dest.join("folder copy");
        let err = copy_path(&from, &copy).unwrap_err();
        assert!(matches!(&err, PublishError::Clean(m) if m.contains("Rename one of them first")), "{err:?}");
        assert!(copy.symlink_metadata().is_err());

        // Without a clash, the same move goes through.
        fs::remove_file(from.join("ς.txt")).unwrap();
        mv_no_clobber(&from, &to).unwrap();
        assert_eq!(fs::read(to.join("Report.txt")).unwrap(), b"one");
        assert!(from.symlink_metadata().is_err());
    }

    #[test]
    fn moving_and_copying_a_symlink_to_a_folder_moves_the_link() {
        let (_d, roots) = setup();
        let h = &roots.home;
        let target = h.join("Documents/target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep.txt"), b"keep").unwrap();
        let link = h.join("Downloads/link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        // A symlink to a folder must take the file path, not create_dir +
        // rename, so the link itself is moved.
        let to = h.join("Documents/link");
        let out = run(&[Action::Move { from: link.clone(), to: to.clone() }], &roots);
        assert!(out.terminal.error().is_none(), "{:?}", out.terminal.error());
        assert!(!link.exists());
        assert_eq!(fs::read_link(&to).unwrap(), target, "the link itself moved, not the folder");
        assert_eq!(fs::read(to.join("keep.txt")).unwrap(), b"keep");

        // Copy the link itself, without letting ditto follow it.
        let copy = h.join("Documents/link-copy");
        let out = run(&[Action::Copy { from: to.clone(), to: copy.clone() }], &roots);
        assert!(out.terminal.error().is_none(), "{:?}", out.terminal);
        assert_eq!(fs::read_link(&copy).unwrap(), target);
    }

    #[test]
    fn zip_unzip_round_trip() {
        let (_d, roots) = setup();
        let h = &roots.home;
        fs::create_dir(h.join("Documents/Project")).unwrap();
        fs::write(h.join("Documents/Project/readme.md"), b"hi").unwrap();
        // Force ditto to create AppleDouble entries, even on a clean fixture.
        tool(
            "/usr/bin/xattr",
            &["-w".as_ref(), "com.voxi.roundtrip".as_ref(), "metadata".as_ref(), h.join("Documents/Project/readme.md").as_os_str()],
        )
        .unwrap();
        let history = History::load(h.join("history.json"));
        assert!(plan_and_run(&roots, &history, "zip Project into Project.zip").terminal.error().is_none());
        assert!(h.join("Documents/Project.zip").exists());
        let archive = h.join("Documents/Project.zip");
        let listing = Command::new("/usr/bin/unzip").args(["-Z1"]).arg(&archive).output().unwrap();
        assert!(listing.status.success());
        assert!(String::from_utf8_lossy(&listing.stdout).contains("__MACOSX/"));
        assert!(
            inspect_archive(&archive, ArchiveLimits { entries: 2, ..ArchiveLimits::default() }, &|| false).is_err(),
            "metadata entries count toward archive-wide limits"
        );
        let extracted = plan_and_run(&roots, &history, "unzip Project.zip into Documents/out");
        assert!(extracted.terminal.error().is_none(), "{:?}", extracted.terminal.error());
        assert_eq!(fs::read(h.join("Documents/out/Project/readme.md")).unwrap(), b"hi");
        assert!(!h.join("Documents/out/__MACOSX").exists());
        assert!(!h.join("Documents/out/archive.zip").exists());
        let attr = Command::new("/usr/bin/xattr")
            .args(["-p", "com.voxi.roundtrip"])
            .arg(h.join("Documents/out/Project/readme.md"))
            .output()
            .unwrap();
        assert!(attr.status.success());
        assert_eq!(String::from_utf8_lossy(&attr.stdout).trim(), "metadata");
        assert!(!fs::read_dir(h.join("Documents")).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with(".voxi-stage")));
    }

    #[test]
    fn zip_many_round_trips_keeps_duplicate_names_and_undoes() {
        let (_d, roots) = setup();
        let h = &roots.home;
        let (a, b, album) = (h.join("Pictures/A/photo.jpg"), h.join("Desktop/B/photo.jpg"), h.join("Pictures/Album"));
        for (path, bytes) in [(&a, b"first".as_slice()), (&b, b"second"), (&album.join("inside.txt"), b"nested")] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let output = h.join("Documents/photos.zip");
        let zip = Action::ZipMany { paths: vec![a.clone(), b.clone(), album.clone()], output: output.clone() };
        let out = run(std::slice::from_ref(&zip), &roots);
        assert!(out.terminal.error().is_none(), "{:?}", out.terminal.error());
        assert_eq!(out.done, [zip]);
        let listing = Command::new("/usr/bin/unzip").args(["-Z1"]).arg(&output).output().unwrap();
        let mut names: Vec<_> =
            String::from_utf8_lossy(&listing.stdout).lines().filter(|n| !n.starts_with("__MACOSX/")).map(str::to_string).collect();
        names.sort();
        assert_eq!(names, ["Album/", "Album/inside.txt", "photo 2.jpg", "photo.jpg"]);
        let destination = h.join("Documents/out");
        let unzipped = run(&[Action::Unzip { path: output.clone(), destination: destination.clone() }], &roots);
        assert!(unzipped.terminal.error().is_none(), "{:?}", unzipped.terminal.error());
        assert_eq!(fs::read(destination.join("photo.jpg")).unwrap(), b"first");
        assert_eq!(fs::read(destination.join("photo 2.jpg")).unwrap(), b"second");
        assert_eq!(fs::read(destination.join("Album/inside.txt")).unwrap(), b"nested");
        assert!(!fs::read_dir(h.join("Documents")).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with(".voxi-stage")));
        // Undo trashes only the archive; the originals were never touched.
        assert_eq!(out.inverse.len(), 1);
        let undo = run(&[out.inverse[0].action.clone()], &roots);
        assert!(undo.terminal.error().is_none(), "{:?}", undo.terminal.error());
        assert!(!output.exists());
        assert_eq!(fs::read(&a).unwrap(), b"first");
        assert_eq!(fs::read(&b).unwrap(), b"second");
        assert_eq!(fs::read(album.join("inside.txt")).unwrap(), b"nested");
        // A link is refused rather than archived through.
        let link = h.join("Pictures/link.jpg");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let refused = run(&[Action::ZipMany { paths: vec![a.clone(), link], output: output.clone() }], &roots);
        assert!(refused.terminal.error().is_some_and(|e| e.contains("isn't a regular file")), "{:?}", refused.terminal.error());
        assert!(!output.exists());
        // A symlink nested inside a selected directory is refused too.
        let nested_link = album.join("nested-link.txt");
        std::os::unix::fs::symlink(&b, &nested_link).unwrap();
        let refused_nested = run(&[Action::ZipMany { paths: vec![a.clone(), album.clone()], output: output.clone() }], &roots);
        assert!(
            refused_nested.terminal.error().is_some_and(|e| e.contains("isn't a regular file")),
            "{:?}",
            refused_nested.terminal.error()
        );
        assert!(!output.exists());
        fs::remove_file(&nested_link).unwrap();
        // An output nested inside a selected directory is refused before staging.
        let inside_album = album.join("sub/photos.zip");
        fs::create_dir(inside_album.parent().unwrap()).unwrap();
        let refused_overlap = run(&[Action::ZipMany { paths: vec![a, album.clone()], output: inside_album.clone() }], &roots);
        assert!(
            refused_overlap.terminal.error().is_some_and(|e| e.contains("can't be saved inside")),
            "{:?}",
            refused_overlap.terminal.error()
        );
        assert!(!inside_album.exists());
    }

    #[test]
    fn zip_many_copy_fallback_preserves_exec_bit_xattrs_and_resource_fork() {
        use std::os::unix::fs::PermissionsExt;
        struct ResetFallback(bool);
        impl Drop for ResetFallback {
            fn drop(&mut self) {
                FORCE_ZIP_COPY_FALLBACK.with(|force| force.set(self.0));
            }
        }

        let (_d, roots) = setup();
        let h = &roots.home;
        let script = h.join("Desktop/run.sh");
        let dir = h.join("Desktop/Bundle");
        let nested = dir.join("note.txt");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&script, b"#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&nested, b"inside bundle").unwrap();

        let status = Command::new("/usr/bin/xattr").args(["-w", "com.voxi.roundtrip", "metadata"]).arg(&script).status().unwrap();
        assert!(status.success());
        let dir_status = Command::new("/usr/bin/xattr").args(["-w", "com.voxi.folder", "bundle-attr"]).arg(&dir).status().unwrap();
        assert!(dir_status.success());
        fs::write(script.join("..namedfork/rsrc"), b"rsrc-payload").unwrap();

        let prev = FORCE_ZIP_COPY_FALLBACK.with(|force| {
            let old = force.get();
            force.set(true);
            old
        });
        let _guard = ResetFallback(prev);

        let output = h.join("Documents/fallback.zip");
        let zipped = run(&[Action::ZipMany { paths: vec![script.clone(), dir.clone()], output: output.clone() }], &roots);
        assert!(zipped.terminal.error().is_none(), "{:?}", zipped.terminal.error());
        drop(_guard);

        let dest = h.join("Documents/out-fallback");
        let unzipped = run(&[Action::Unzip { path: output, destination: dest.clone() }], &roots);
        assert!(unzipped.terminal.error().is_none(), "{:?}", unzipped.terminal.error());

        let restored_script = dest.join("run.sh");
        let restored_dir = dest.join("Bundle");
        assert_eq!(fs::read(&restored_script).unwrap(), b"#!/bin/sh\necho ok\n");
        assert_eq!(fs::symlink_metadata(&restored_script).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read(restored_dir.join("note.txt")).unwrap(), b"inside bundle");

        let attr = Command::new("/usr/bin/xattr").args(["-p", "com.voxi.roundtrip"]).arg(&restored_script).output().unwrap();
        assert!(attr.status.success());
        assert_eq!(String::from_utf8_lossy(&attr.stdout).trim(), "metadata");
        let dir_attr = Command::new("/usr/bin/xattr").args(["-p", "com.voxi.folder"]).arg(&restored_dir).output().unwrap();
        assert!(dir_attr.status.success());
        assert_eq!(String::from_utf8_lossy(&dir_attr.stdout).trim(), "bundle-attr");
        assert_eq!(fs::read(restored_script.join("..namedfork/rsrc")).unwrap(), b"rsrc-payload");
    }

    #[test]
    fn zip_many_staging_rejects_fifo_and_directory_swap_without_blocking() {
        let (_d, roots) = setup();
        let h = &roots.home;

        // Replacing an inspected regular file with a FIFO is rejected immediately without blocking.
        let regular = h.join("Desktop/sample.txt");
        fs::write(&regular, b"hi").unwrap();
        let expected_file = fs::symlink_metadata(&regular).unwrap();
        fs::remove_file(&regular).unwrap();
        let fifo_c = c_path(&regular, "fifo").unwrap();
        // SAFETY: `fifo_c` is NUL-terminated.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let stage_dest = h.join("Documents/fifo-staged.txt");
        let fifo_err = stage_regular_file(&regular, &expected_file, &stage_dest, &|| false).unwrap_err();
        assert!(fifo_err.contains("changed before zipping"), "{fifo_err}");
        assert!(!stage_dest.exists());

        // A nested FIFO inside a selected directory refuses without archiving.
        let holder = h.join("Pictures/Holder");
        fs::create_dir(&holder).unwrap();
        let nested_fifo = holder.join("pipe");
        let nested_fifo_c = c_path(&nested_fifo, "fifo").unwrap();
        // SAFETY: `nested_fifo_c` is NUL-terminated.
        assert_eq!(unsafe { libc::mkfifo(nested_fifo_c.as_ptr(), 0o600) }, 0);
        let archive = h.join("Documents/nested-pipe.zip");
        let nested_out = run(&[Action::ZipMany { paths: vec![holder], output: archive.clone() }], &roots);
        assert!(nested_out.terminal.error().is_some_and(|e| e.contains("isn't a regular file")), "{:?}", nested_out.terminal.error());
        assert!(!archive.exists());

        // Replacing an inspected directory with a symlink is caught on O_NOFOLLOW open and never leaks outside files.
        let swap_dir = h.join("Pictures/SwapDir");
        fs::create_dir(&swap_dir).unwrap();
        fs::write(swap_dir.join("secret.txt"), b"inside").unwrap();
        let expected_dir = fs::symlink_metadata(&swap_dir).unwrap();
        let outside = h.join("Downloads/Outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("leak.txt"), b"outside").unwrap();
        fs::remove_dir_all(&swap_dir).unwrap();
        std::os::unix::fs::symlink(&outside, &swap_dir).unwrap();

        let staged_dir = h.join("Documents/staged-swap-dir");
        let swap_err = stage_directory(&swap_dir, &expected_dir, &staged_dir, &|| false).unwrap_err();
        assert!(swap_err.contains("changed before zipping"), "{swap_err}");
        assert!(!staged_dir.exists());
    }

    #[test]
    fn image_and_pdf_tools_on_sample_files() {
        let (_d, roots) = setup();
        let h = &roots.home;
        let pics = h.join("Pictures");
        // A 64x32 PNG made with sips from a generated TIFF-free source.
        tool(
            "/usr/bin/sips",
            &[
                "-s".as_ref(),
                "format".as_ref(),
                "png".as_ref(),
                "/System/Library/CoreServices/CoreTypes.bundle/Contents/Resources/GenericDocumentIcon.icns".as_ref(),
                "--out".as_ref(),
                pics.join("icon.png").as_os_str(),
            ],
        )
        .unwrap();
        let history = History::load(h.join("history.json"));

        assert!(plan_and_run(&roots, &history, "convert icon.png to jpg").terminal.error().is_none());
        assert!(pics.join("icon.jpg").exists());

        assert!(plan_and_run(&roots, &history, "resize icon.png to 16 pixels wide").terminal.error().is_none());
        let w = Command::new("/usr/bin/sips").args(["-g", "pixelWidth"]).arg(pics.join("icon.png")).output().unwrap();
        assert!(String::from_utf8_lossy(&w.stdout).contains("pixelWidth: 16"));

        assert!(plan_and_run(&roots, &history, "make a pdf from images in Pictures named icon").terminal.error().is_none());
        assert_eq!(pdf::page_count(&pics.join("icon.pdf")).unwrap(), 2);

        fs::copy(pics.join("icon.pdf"), pics.join("two.pdf")).unwrap();
        assert!(plan_and_run(&roots, &history, "merge PDFs in Pictures into all.pdf").terminal.error().is_none());
        assert_eq!(pdf::page_count(&pics.join("all.pdf")).unwrap(), 4);

        assert!(plan_and_run(&roots, &history, "extract pages 2 to 3 from all.pdf into mid.pdf").terminal.error().is_none());
        assert_eq!(pdf::page_count(&pics.join("mid.pdf")).unwrap(), 2);

        assert!(plan_and_run(&roots, &history, "split all.pdf into pages").terminal.error().is_none());
        assert_eq!(fs::read_dir(pics.join("all pages")).unwrap().count(), 4);
    }

    #[test]
    fn opening_an_allowed_root_is_allowed_but_destructive_guards_are_unchanged() {
        let (_dir, roots) = setup();
        let documents = roots.home.join("Documents");
        // A root can be opened or listed.
        assert!(guard_open(&roots, &documents).is_ok());
        // The general guard still requires a path strictly inside a root, so
        // moving, renaming or trashing the root itself stays blocked.
        assert!(guard(&roots, &[&documents]).is_err());
        assert!(guard(&roots, &[&roots.home]).is_err());
        assert!(guard_open(&roots, &roots.home).is_err());
        // Ordinary paths behave exactly as before.
        let inside = documents.join("note.txt");
        assert!(guard(&roots, &[&inside]).is_ok());
        assert!(guard_open(&roots, &inside).is_ok());
        assert!(guard_open(&roots, Path::new("/etc/passwd")).is_err());
    }

    #[test]
    fn typed_root_paths_follow_the_filesystems_case_rules() {
        let (_dir, roots) = setup();
        let documents = roots.home.join("Documents");
        fs::write(documents.join("note.txt"), b"data").unwrap();
        let lower_documents = roots.home.join("documents");
        let history = History::load(roots.home.join("history.json"));
        let choices = HashMap::new();
        let plan = |cmd| Planner::new(&roots, &choices).plan(&parse(cmd).unwrap(), &history);
        let open = plan("open ~/documents");
        let size = plan("size of ~/DOCUMENTS");
        let create = "create folder X in ~/downloads";

        if lower_documents.exists() {
            assert!(roots.is_configured_root(&lower_documents));
            assert!(matches!(open, Ok(Planned::Direct { action: Action::OpenInFinder { path, reveal: false }, .. })
                if path == lower_documents && guard_open(&roots, &path).is_ok()));
            assert!(matches!(size, Ok(Planned::Info { total: 1, title, .. }) if title == "DOCUMENTS uses 4 B"));
            let out = plan_and_run(&roots, &history, create);
            assert!(out.terminal.error().is_none(), "{:?}", out.terminal);
            assert!(roots.home.join("Downloads/X").is_dir());
        } else {
            // Even a distinct on-disk directory whose name differs only in case
            // must remain outside the configured roots.
            fs::create_dir(&lower_documents).unwrap();
            let upper_documents = roots.home.join("DOCUMENTS");
            fs::create_dir(&upper_documents).unwrap();
            fs::create_dir(roots.home.join("downloads")).unwrap();
            assert!(!roots.is_configured_root(&lower_documents));
            assert!(!roots.is_configured_root(&upper_documents));
            for cmd in ["open ~/documents", "size of ~/DOCUMENTS", create] {
                assert!(matches!(plan(cmd), Err(crate::plan::Stop::Problem(m)) if m.contains("outside the folders")), "{cmd}");
            }
            assert!(guard_open(&roots, &lower_documents).is_err());
            assert!(!roots.home.join("Downloads/X").exists());
        }
        assert!(guard(&roots, &[&lower_documents]).is_err());
    }

    #[test]
    fn configured_symlinks_can_be_opened_and_commands_can_change_their_contents() {
        let (_dir, roots) = setup();
        let external = tempfile::tempdir().unwrap();
        let downloads = roots.downloads();
        let projects = roots.home.join("Projects");
        let screenshots = roots.home.join("Screenshots");
        fs::remove_dir(&downloads).unwrap();
        for (name, link) in [("Downloads", &downloads), ("Projects", &projects), ("Screenshots", &screenshots)] {
            let target = external.path().join(name);
            fs::create_dir(&target).unwrap();
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        let roots = Roots::new(&roots.home, Some(screenshots.clone()), std::slice::from_ref(&projects));
        let history = History::load(roots.home.join("history.json"));
        let choices = HashMap::new();
        for (name, root) in [("Downloads", &downloads), ("Projects", &projects), ("Screenshots", &screenshots)] {
            let cmd = format!("open {name}");
            assert!(matches!(Planner::new(&roots, &choices).plan(&parse(&cmd).unwrap(), &history),
                Ok(Planned::Direct { action: Action::OpenInFinder { path, reveal: false }, .. })
                    if path == *root && guard_open(&roots, &path).is_ok()));
            assert!(guard(&roots, &[root]).is_err());
            let target = fsx::canonical(root);
            assert!(guard_open(&roots, &target).is_ok());
            assert!(guard(&roots, &[&target]).is_err());
            let lower = roots.home.join(name.to_lowercase());
            if lower.exists() {
                assert!(guard_open(&roots, &lower).is_ok());
            }
        }

        for (name, root) in [("Downloads", &downloads), ("Projects", &projects)] {
            let target = external.path().join(name);
            let bill = format!("{name}.pdf");
            fs::write(target.join(&bill), b"bill").unwrap();
            for cmd in [format!("list files in {name}"), format!("size of {name}")] {
                assert!(
                    matches!(Planner::new(&roots, &choices).plan(&parse(&cmd).unwrap(), &history), Ok(Planned::Info { total: 1, .. })),
                    "{cmd}"
                );
            }
            for cmd in [format!("create a folder in {name} named X"), format!("sort {name} by type")] {
                let out = plan_and_run(&roots, &history, &cmd);
                assert!(out.terminal.error().is_none(), "{cmd}: {:?}", out.terminal);
            }
            assert!(target.join("X").is_dir());
            let sorted = target.join("PDFs").join(&bill);
            assert_eq!(fs::read(&sorted).unwrap(), b"bill");
            fs::rename(sorted, target.join(&bill)).unwrap();
            let out = plan_and_run(&roots, &history, &format!("move PDFs from {name} to Desktop"));
            assert!(out.terminal.error().is_none(), "{:?}", out.terminal);
            assert_eq!(fs::read(roots.desktop().join(&bill)).unwrap(), b"bill");
            assert!(!root.join(&bill).exists());
        }

        // Changing a symlink's target through another link preserves its
        // original inode. The recorded target must still match.
        let target = external.path().join("Downloads");
        fs::rename(&target, external.path().join("Old Downloads")).unwrap();
        std::os::unix::fs::symlink(roots.desktop(), target).unwrap();
        assert!(roots.is_allowed(&downloads));
        assert!(!roots.is_configured_root(&downloads));
        assert!(guard_open(&roots, &downloads).is_err());
        assert!(matches!(Planner::new(&roots, &choices).plan(&parse("open Downloads").unwrap(), &history),
            Err(crate::plan::Stop::Problem(message))
                if message == "The folder ~/Downloads moved or was remounted. Restart Voxi or update Settings → Folders."));
    }

    #[test]
    fn a_symlink_to_a_root_outside_allowed_folders_has_no_root_exemption() {
        let (_dir, roots) = setup();
        let outside = tempfile::tempdir().unwrap();
        let private = roots.home.join("Documents/Private");
        fs::create_dir(&private).unwrap();
        let roots = roots.with_exclusions(std::slice::from_ref(&private));
        for link in [outside.path().join("docs-link"), private.join("docs-link"), roots.home.join("Documents Alias")] {
            std::os::unix::fs::symlink(roots.home.join("Documents"), &link).unwrap();
            assert!(roots.is_allowed(&link));
            assert!(!roots.is_configured_root(&link));
            assert!(guard_open(&roots, &link).is_err());
            assert!(guard(&roots, &[&link]).is_err());
        }

        let history = History::load(roots.home.join("history.json"));
        let choices = HashMap::new();
        for cmd in ["open ~/Documents/Private/docs-link", "size of ~/Documents/Private/docs-link"] {
            let result = Planner::new(&roots, &choices).plan(&parse(cmd).unwrap(), &history);
            assert!(matches!(result, Err(crate::plan::Stop::Problem(m)) if m.contains("outside the folders")), "{cmd}");
        }
    }

    #[test]
    fn case_only_rename_step_and_undo_preserve_exact_case() {
        let (_dir, roots) = setup();
        let docs = roots.home.join("Documents");
        let upper = docs.join("Report.pdf");
        fs::write(&upper, b"report").unwrap();
        let entry_names = || -> Vec<String> {
            let mut names: Vec<String> =
                fs::read_dir(&docs).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            names
        };

        let out = run(&[Action::Rename { path: upper.clone(), new_name: "report.pdf".into() }], &roots);
        assert!(out.terminal.error().is_none(), "{:?}", out.terminal);
        assert_eq!(entry_names(), vec!["report.pdf"]);
        assert_eq!(out.inverse.len(), 1);
        out.inverse[0].validate().unwrap();

        let undo = run(&[out.inverse[0].action.clone()], &roots);
        assert!(undo.terminal.error().is_none(), "{:?}", undo.terminal);
        assert_eq!(entry_names(), vec!["Report.pdf"]);
        assert_eq!(fs::read(&upper).unwrap(), b"report");
    }

    /// Files added or changed in the source while its folder is being copied
    /// to another drive are left in place, never deleted with the original.
    #[test]
    fn cross_drive_folder_move_keeps_source_changes_made_during_the_copy() {
        let (_d, roots) = setup();
        let h = &roots.home;
        let from = h.join("Downloads/proj");
        let to = h.join("Documents/proj");
        fs::create_dir_all(from.join("sub")).unwrap();
        fs::write(from.join("a.txt"), b"a").unwrap();
        fs::write(from.join("sub/b.txt"), b"b").unwrap();
        let result = mv_no_clobber_with(&from, &to, || {
            fs::write(from.join("sub/new.txt"), b"added during the move").unwrap();
            fs::write(from.join("a.txt"), b"edited during the move").unwrap();
        });
        // Some originals were removed and some kept, so neither side is whole:
        // this needs review rather than an undo that trashes the copy.
        assert!(matches!(&result, Err(PublishError::Uncertain(m)) if m.contains("changed during the move")), "{result:?}");
        assert_eq!(fs::read(to.join("a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(to.join("sub/b.txt")).unwrap(), b"b");
        assert_eq!(fs::read(from.join("a.txt")).unwrap(), b"edited during the move");
        assert_eq!(fs::read(from.join("sub/new.txt")).unwrap(), b"added during the move");
        assert!(from.join("sub/b.txt").symlink_metadata().is_err(), "unchanged files are moved");
    }

    /// Hard links (two names for one file, common in caches and backups)
    /// arrive as two entries and must not be mistaken for merged names.
    #[test]
    fn folders_with_hard_links_copy_and_move() {
        let (_d, roots) = setup();
        let h = &roots.home;
        let from = h.join("Downloads/cache");
        fs::create_dir(&from).unwrap();
        fs::write(from.join("a.txt"), b"shared").unwrap();
        fs::hard_link(from.join("a.txt"), from.join("b.txt")).unwrap();
        copy_path(&from, &h.join("Documents/cache copy")).unwrap();
        assert_eq!(fs::read(h.join("Documents/cache copy/b.txt")).unwrap(), b"shared");
        mv_no_clobber(&from, &h.join("Documents/cache")).unwrap();
        assert_eq!(fs::read(h.join("Documents/cache/a.txt")).unwrap(), b"shared");
        assert_eq!(fs::read(h.join("Documents/cache/b.txt")).unwrap(), b"shared");
        assert!(from.symlink_metadata().is_err());
    }

    /// A read-only subfolder: its file can't be removed from the source, which
    /// is reported as a permission problem, and failed copies leave no staging.
    #[test]
    fn read_only_subfolders_are_reported_and_cleaned_up() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, roots) = setup();
        let h = &roots.home;
        let from = h.join("Downloads/mods");
        let locked = from.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(from.join("a.txt"), b"a").unwrap();
        fs::write(locked.join("b.txt"), b"b").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let to = h.join("Documents/mods");
        let result = mv_no_clobber(&from, &to);
        assert!(matches!(&result, Err(PublishError::Uncertain(m)) if m.contains("no permission")), "{result:?}");
        assert_eq!(fs::read(to.join("locked/b.txt")).unwrap(), b"b");
        assert_eq!(fs::read(locked.join("b.txt")).unwrap(), b"b");

        // A copy that fails verification cleans up its read-only staging.
        let documents = h.join("Documents");
        let before: Vec<_> = fs::read_dir(&documents).unwrap().flatten().map(|e| e.file_name()).collect();
        let clash = h.join("Downloads/clash");
        fs::create_dir_all(clash.join("ro")).unwrap();
        fs::write(clash.join("ro/x.txt"), b"x").unwrap();
        fs::set_permissions(clash.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        let manifest = folder_manifest(&clash).unwrap();
        let result = fsx::staged_output(&documents.join("clash"), |out| {
            tool("/usr/bin/ditto", &[clash.as_os_str(), out.as_os_str()])?;
            verify_folder_copy("clash", &manifest, out)?;
            Err("simulated failure after copying".into())
        });
        assert!(matches!(&result, Err(PublishError::Clean(m)) if !m.contains("cleanup failed")), "{result:?}");
        let after: Vec<_> = fs::read_dir(&documents).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(after, before, "no staging folder was left behind");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(clash.join("ro"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(to.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// ExFAT (common on USB drives) has no no-replace rename and keeps extra
    /// attributes in "._name" files. Folders must move onto it and off it.
    #[test]
    fn folders_move_onto_and_off_an_exfat_drive() {
        let dir = tempfile::tempdir().unwrap();
        let base = fsx::canonical(dir.path());
        let (image, mount) = (base.join("usb.dmg"), base.join("usb"));
        fs::create_dir(&mount).unwrap();
        let made = std::process::Command::new("/usr/bin/hdiutil")
            .args(["create", "-quiet", "-size", "16m", "-fs", "ExFAT", "-volname", "VoxiUSB"])
            .arg(&image)
            .status()
            .is_ok_and(|s| s.success())
            && std::process::Command::new("/usr/bin/hdiutil")
                .args(["attach", "-quiet", "-nobrowse", "-mountpoint"])
                .arg(&mount)
                .arg(&image)
                .status()
                .is_ok_and(|s| s.success());
        if !made {
            eprintln!("skipped: couldn't mount an ExFAT disk image");
            return;
        }
        struct Detach(PathBuf);
        impl Drop for Detach {
            fn drop(&mut self) {
                let _ = std::process::Command::new("/usr/bin/hdiutil").args(["detach", "-quiet", "-force"]).arg(&self.0).status();
            }
        }
        let _detach = Detach(mount.clone());

        // Onto the drive.
        let local = base.join("local");
        fs::create_dir_all(local.join("sub")).unwrap();
        fs::write(local.join("doc.txt"), b"doc").unwrap();
        fs::write(local.join("sub/inner.txt"), b"inner").unwrap();
        let onto = mount.join("local");
        mv_no_clobber(&local, &onto).unwrap();
        assert_eq!(fs::read(onto.join("sub/inner.txt")).unwrap(), b"inner");
        assert!(local.symlink_metadata().is_err());

        // Off the drive, with a tagged file stored as "._doc.txt" there.
        let tagged = std::process::Command::new("/usr/bin/xattr")
            .args(["-w", "com.apple.metadata:_kMDItemUserTags", "Red"])
            .arg(onto.join("doc.txt"))
            .status()
            .is_ok_and(|s| s.success());
        assert!(tagged);
        assert!(onto.join("._doc.txt").symlink_metadata().is_ok(), "ExFAT keeps the tag in ._doc.txt");
        let back = base.join("back");
        mv_no_clobber(&onto, &back).unwrap();
        assert_eq!(fs::read(back.join("doc.txt")).unwrap(), b"doc");
        assert!(onto.symlink_metadata().is_err());
    }

    #[test]
    fn mv_no_clobber_returns_uncertain_when_directory_appears_at_destination() {
        let (_d, roots) = setup();
        let h = &roots.home;

        // File source: racing directory at `to` causes `/bin/mv -n` to move the file inside it.
        let from = h.join("Downloads/report.txt");
        let to = h.join("Documents/report.txt");
        fs::write(&from, b"important").unwrap();
        let result = mv_no_clobber_with(&from, &to, || {
            fs::create_dir(&to).unwrap();
            fs::write(to.join("existing.txt"), b"unrelated").unwrap();
        });
        assert!(matches!(result, Err(PublishError::Uncertain(_))), "expected Uncertain, got {result:?}");
        // Ensure published_effect turns Uncertain into StepError::Uncertain without recording an inverse.
        let action = Action::Move { from: from.clone(), to: to.clone() };
        let step_err = published_effect(
            result,
            |id| Effect::reversible(action.clone(), Action::Move { from: to.clone(), to: from.clone() }, &[id]),
            |_| unreachable!(),
        )
        .unwrap_err();
        assert!(matches!(step_err, StepError::Uncertain(_)), "{step_err:?}");

        // Directory source: racing directory at `to` moves `from` into `to/<name>`.
        let dir_from = h.join("Downloads/proj");
        let dir_to = h.join("Documents/proj");
        fs::create_dir(&dir_from).unwrap();
        fs::write(dir_from.join("a.txt"), b"a").unwrap();
        let dir_result = mv_no_clobber_with(&dir_from, &dir_to, || {
            fs::create_dir(&dir_to).unwrap();
            fs::write(dir_to.join("keep.txt"), b"keep").unwrap();
        });
        // A folder is copied and verified first, so the late folder simply
        // blocks publication: nothing is merged and the source stays.
        assert!(matches!(dir_result, Err(PublishError::Clean(_))), "expected a clean refusal for dir race, got {dir_result:?}");
        assert_eq!(fs::read(dir_from.join("a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(dir_to.join("keep.txt")).unwrap(), b"keep");
        assert!(dir_to.join("a.txt").symlink_metadata().is_err());
    }
}
