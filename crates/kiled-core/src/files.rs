//! Files on disk: reading text (refusing what isn't), saving so that a crash or a full disk
//! never leaves a half-written file, and listing a folder for the sidebar and Quick Open
//! (DESIGN.md §4.4).

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    time::SystemTime,
};

use crate::sys;

/// Larger files are not opened.
pub const OPEN_LIMIT: u64 = 256 * 1024 * 1024;

/// How many symlinks a path may pass through, as the kernel allows (`MAXSYMLINKS`).
const MAX_LINKS: usize = 32;

/// Bytes of a file's name kept in its temp file's, which must stay under 255.
const TEMP_NAME_PART: usize = 100;

/// How many temp names are tried before a save gives up.
const TEMP_TRIES: u32 = 16;

/// How many numbered names the Trash tries before giving up.
const TRASH_TRIES: u32 = 10_000;

/// The largest file [`disk_state`] reads to see through a ctime that moved alone. It runs on
/// the UI thread when the window comes forward: reading and hashing a file of hundreds of
/// megabytes there would stall it, so a bigger one is taken as changed and the user asked.
const REHASH_LIMIT: u64 = 16 * 1024 * 1024;

/// Why a file wasn't opened.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    /// Reading failed.
    #[error("{0}")]
    Io(#[from] io::Error),
    /// A folder, pipe, device or socket: reading one could block or never end.
    #[error("it isn't a regular file")]
    NotAFile,
    /// A NUL byte near the start, as git decides.
    #[error("it looks like a binary file")]
    Binary,
    /// Not valid UTF-8.
    #[error("it isn't UTF-8 text")]
    NotUtf8,
    /// Above [`OPEN_LIMIT`].
    #[error("it is {0} MB, more than the {limit} MB Kiled opens", limit = OPEN_LIMIT >> 20)]
    TooLarge(u64),
}

/// What a file looked like when it was last read or written, to notice changes made
/// elsewhere.
///
/// Two stamps are equal when all but [`Stamp::contents`] are: a ctime that moved means
/// *something* changed. [`disk_state`] then reads the file to tell whether it was the
/// contents.
#[derive(Clone, Copy, Debug)]
pub struct Stamp {
    /// Modification time.
    pub modified: Option<SystemTime>,
    /// Size in bytes.
    pub len: u64,
    /// The volume it is on.
    pub dev: u64,
    /// Its file number there: another file renamed over it has another.
    pub ino: u64,
    /// When its contents or metadata last changed, as seconds and nanoseconds. Unlike the
    /// modification time no program can set it back (`cp -p`, `rsync -t`, `touch -r`), so
    /// a same-length change made under the old modification time still shows.
    pub ctime: (i64, i64),
    /// A hash of the contents read or written, when known. Metadata alone moves ctime
    /// (an extended attribute macOS or Dropbox sets, a `chmod`): the contents then tell
    /// whether the file really changed.
    pub contents: Option<u64>,
}

impl PartialEq for Stamp {
    fn eq(&self, other: &Self) -> bool {
        (self.modified, self.len, self.dev, self.ino, self.ctime)
            == (other.modified, other.len, other.dev, other.ino, other.ctime)
    }
}

impl Eq for Stamp {}

impl Stamp {
    fn of(meta: &fs::Metadata) -> Self {
        Self {
            modified: meta.modified().ok(),
            len: meta.len(),
            dev: meta.dev(),
            ino: meta.ino(),
            ctime: (meta.ctime(), meta.ctime_nsec()),
            contents: None,
        }
    }

    /// This stamp, for a file holding `bytes`.
    #[must_use]
    pub fn holding(self, bytes: &[u8]) -> Self {
        Self {
            contents: Some(hash(bytes)),
            ..self
        }
    }

    /// The same file, as far as anything but its ctime and contents says.
    fn same_but_ctime(&self, other: &Self) -> bool {
        (self.modified, self.len, self.dev, self.ino)
            == (other.modified, other.len, other.dev, other.ino)
    }
}

/// A hash of `bytes`, to tell whether a file's contents changed. Not for anyone trying to
/// fool it: only to see through a ctime moved by metadata.
fn hash(bytes: &[u8]) -> u64 {
    use std::hash::{DefaultHasher, Hasher};
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

/// Whether the file at `path` is still `stamp`'s file and holds what it held then.
fn holds(path: &Path, stamp: &Stamp) -> bool {
    let Some(contents) = stamp.contents else {
        return false;
    };
    // As in `load_file`: something else swapped in meanwhile must not block the open.
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    let same = file
        .metadata()
        .is_ok_and(|meta| meta.is_file() && Stamp::of(&meta).same_but_ctime(stamp));
    let mut bytes = Vec::with_capacity(usize::try_from(stamp.len).unwrap_or(0));
    same && (&file)
        .take(stamp.len.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_ok_and(|read| read as u64 == stamp.len && hash(&bytes) == contents)
}

/// The file's stamp now.
///
/// # Errors
/// If it can't be read (e.g. it was deleted).
pub fn stamp(path: &Path) -> io::Result<Stamp> {
    fs::metadata(path).map(|meta| Stamp::of(&meta))
}

/// How a file on disk compares with what was last read or written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskState {
    /// As it was.
    Unchanged,
    /// Changed by something else, or replaced; also a file found where none was known.
    Changed,
    /// Gone: deleted or moved away.
    Missing,
}

/// How `path` compares with `stamp`, its stamp when last read or written (`None`: it
/// never was). A file that can't be looked at for another reason (a folder on the way
/// made unreadable) counts as unchanged, as nothing can be said about it. A file whose
/// ctime alone moved is read, and counts as unchanged if it holds what it did; one over
/// 16 MB isn't read (this runs on the UI thread) and counts as changed.
#[must_use]
pub fn disk_state(path: &Path, stamp: &Option<Stamp>) -> DiskState {
    disk_state_within(path, stamp.as_ref(), REHASH_LIMIT)
}

/// [`disk_state`], reading files of up to `limit` bytes.
fn disk_state_within(path: &Path, stamp: Option<&Stamp>, limit: u64) -> DiskState {
    match (self::stamp(path), stamp) {
        (Ok(now), Some(then)) if now == *then => DiskState::Unchanged,
        (Ok(now), Some(then))
            if now.same_but_ctime(then) && now.len <= limit && holds(path, then) =>
        {
            DiskState::Unchanged
        }
        (Ok(_), _) => DiskState::Changed,
        (Err(err), _)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            DiskState::Missing
        }
        (Err(_), _) => DiskState::Unchanged,
    }
}

/// A text file as read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Loaded {
    /// Its contents.
    pub text: String,
    /// Its stamp, from the same open file the text was read from.
    pub stamp: Stamp,
    /// Where the path led through its symlinks when read, to give [`save_file`] so that it
    /// won't write elsewhere if a link is changed meanwhile.
    pub target: PathBuf,
}

/// Reads a text file.
///
/// # Errors
/// If it can't be read, isn't a regular file, is too large, looks binary or isn't UTF-8.
pub fn load(path: &Path) -> Result<(String, Stamp), LoadError> {
    load_file(path).map(|loaded| (loaded.text, loaded.stamp))
}

/// Reads a text file, and tells where its symlinks led.
///
/// # Errors
/// As [`load`].
pub fn load_file(path: &Path) -> Result<Loaded, LoadError> {
    let target = follow_links(path)?;
    // Opening a device may do something by itself (a serial port's lines go up), so what
    // isn't a regular file is refused before it is opened; the check after opening stays,
    // for one swapped in between.
    if !fs::metadata(&target)?.is_file() {
        return Err(LoadError::NotAFile);
    }
    // Opened once, and everything is asked of that one open file, so a file swapped in
    // between can't be checked as one and read as another. Without `O_NONBLOCK` opening a
    // named pipe would wait for a writer; for a regular file it changes nothing.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&target)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(LoadError::NotAFile);
    }
    // Now known to be a regular file: reads wait for their data again rather than risk an
    // `EAGAIN` that would fail the open.
    sys::set_blocking(&file)?;
    if meta.len() > OPEN_LIMIT {
        return Err(LoadError::TooLarge(meta.len() >> 20));
    }
    // Taken before reading: a write made while reading then shows as a change later.
    let stamp = Stamp::of(&meta);
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    // A file growing while read is still cut off at the limit.
    (&file).take(OPEN_LIMIT + 1).read_to_end(&mut bytes)?;
    let len = bytes.len() as u64;
    if len > OPEN_LIMIT {
        return Err(LoadError::TooLarge(len >> 20));
    }
    if bytes.iter().take(8000).any(|&byte| byte == 0) {
        return Err(LoadError::Binary);
    }
    let stamp = stamp.holding(&bytes);
    let text = String::from_utf8(bytes).map_err(|_| LoadError::NotUtf8)?;
    Ok(Loaded {
        text,
        stamp,
        target,
    })
}

/// What a save did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    /// The new stamp, from the written file itself. `None` if it couldn't be read after
    /// the contents were safely written: the save still happened.
    pub stamp: Option<Stamp>,
    /// Where the path led through its symlinks: the file written.
    pub target: PathBuf,
    /// Something about the file that couldn't be kept, to show.
    pub warning: Option<String>,
}

/// Writes `contents` to `path` and returns its new stamp; see [`save_file`].
///
/// # Errors
/// If the file can't be written. The file on disk is then as it was.
pub fn save(path: &Path, contents: &str) -> io::Result<Stamp> {
    let saved = save_file(path, contents, None)?;
    if let Some(warning) = &saved.warning {
        log::warn!("{}: {warning}", path.display());
    }
    match saved.stamp {
        Some(stamp) => Ok(stamp),
        None => stamp(&saved.target).map(|stamp| stamp.holding(contents.as_bytes())),
    }
}

impl Saved {
    /// The stamp to keep after writing `contents`: the written file's, or failing that its
    /// path's now, knowing the contents either way, so a later metadata-only change (an
    /// extended attribute, a `chmod`) isn't taken for an edit.
    #[must_use]
    pub fn stamp_or_now(&self, contents: &str) -> Option<Stamp> {
        self.stamp.or_else(|| {
            stamp(&self.target)
                .ok()
                .map(|stamp| stamp.holding(contents.as_bytes()))
        })
    }
}

/// Writes `contents` to `path`.
///
/// The file is replaced whole: written beside it, flushed to disk, then renamed over it, so
/// a crash or a full disk never leaves it half-written. The new file gets the old one's
/// permissions, group, ACL and extended attributes, and a symlink is followed, staying a
/// symlink. Where that can't be done (a hard-linked file, one someone else owns or whose
/// group we can't give, a folder we can't write) the file is written in place, its old
/// contents kept in a recovery copy meanwhile, and put back as it was if that fails part
/// way. A file we may not write is refused.
///
/// `target`, where the path led when the file was read ([`Loaded::target`]): if its
/// symlinks now lead elsewhere the save is refused rather than writing a file never read.
///
/// # Errors
/// If the file can't be written, or its links changed. The file on disk is then as it was,
/// unless putting it back failed too: the error then names the recovery copy.
pub fn save_file(path: &Path, contents: &str, target: Option<&Path>) -> io::Result<Saved> {
    let resolved = follow_links(path)?;
    if let Some(target) = target
        && resolved != target
    {
        return Err(io::Error::other(format!(
            "it now leads to {}, not to {} where it was opened; open it again to save there",
            resolved.display(),
            target.display()
        )));
    }
    let path = resolved;
    let existing = match fs::metadata(&path) {
        Ok(meta) => Some(meta),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    if let Some(meta) = &existing {
        if !meta.is_file() {
            return Err(io::Error::other("it isn't a file"));
        }
        // Renaming over a file needs no right to write it, so that is asked first: its
        // mode, an ACL or a lock may forbid it.
        if let Err(err) = OpenOptions::new().write(true).open(&path) {
            return Err(match err.kind() {
                io::ErrorKind::PermissionDenied => io::Error::new(
                    err.kind(),
                    "it is read-only; make it writable and try again",
                ),
                _ => err,
            });
        }
    }
    let replaceable = existing.as_ref().is_none_or(|meta| meta.nlink() == 1);
    let replaced = if replaceable {
        replace(&path, contents, existing.as_ref())?
    } else {
        None
    };
    let (stamp, warning) = match replaced {
        Some(done) => done,
        None => (overwrite(&path, contents)?, None),
    };
    Ok(Saved {
        stamp: stamp.map(|stamp| stamp.holding(contents.as_bytes())),
        target: path,
        warning,
    })
}

/// Where `path` leads through its symlinks; the last may name a file not made yet.
fn follow_links(path: &Path) -> io::Result<PathBuf> {
    let mut path = path.to_owned();
    for _ in 0..MAX_LINKS {
        match fs::read_link(&path) {
            Ok(target) => {
                let dir = path.parent().unwrap_or_else(|| Path::new("/"));
                path = dir.join(target);
            }
            // Not a link, or nothing there: this is the file.
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::NotFound
                ) =>
            {
                return Ok(path);
            }
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::from_raw_os_error(libc::ELOOP))
}

/// Writes beside `path` and renames over it, returning the new stamp and a warning. `None`:
/// the new file can't be made the old one's equal (owner, group, ACL, attributes), or the
/// folder or the old file forbid it; nothing was changed.
fn replace(
    path: &Path,
    contents: &str,
    existing: Option<&fs::Metadata>,
) -> io::Result<Option<(Option<Stamp>, Option<String>)>> {
    let (temp, mut file) = match create_temp(path, |attempt| temp_name(path, attempt)) {
        Ok(made) => made,
        Err(err) if matches!(err.kind(), io::ErrorKind::PermissionDenied) => return Ok(None),
        Err(err) if err.raw_os_error() == Some(libc::EROFS) => return Ok(None),
        Err(err) => return Err(err),
    };
    let written = (|| {
        let original = existing.map(|_| File::open(path)).transpose()?;
        if let (Some(meta), Some(original)) = (existing, &original) {
            let made = file.metadata()?;
            if made.uid() != meta.uid() {
                return Ok(None);
            }
            // A new file takes its folder's group; giving it the old one's may be refused.
            if made.gid() != meta.gid()
                && std::os::unix::fs::fchown(&file, None, Some(meta.gid())).is_err()
            {
                return Ok(None);
            }
            if sys::copy_attributes(original, &file).is_err() {
                return Ok(None);
            }
            file.set_permissions(meta.permissions())?;
        }
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        match fs::rename(&temp, path) {
            Ok(()) => {}
            // Replacing deletes the old file, which an ACL may forbid where writing it isn't.
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return Ok(None),
            Err(err) => return Err(err),
        }
        // The rename is only durable once the folder is flushed too. The contents are
        // safe either way, so a folder that can't be flushed is no failure.
        if let Some(dir) = path.parent()
            && let Err(err) = File::open(dir).and_then(|dir| dir.sync_all())
        {
            log::warn!("{}: its folder wasn't flushed: {err}", path.display());
        }
        // The ACL comes last: one that forbids deleting would have kept the temp file.
        let warning = original.as_ref().and_then(|original| {
            sys::copy_acl(original, &file)
                .err()
                .map(|err| format!("its access control list (ACL) wasn't kept: {err}"))
        });
        // The stamp comes from the file written, not its path, so another program writing
        // there meanwhile isn't taken for us. It is taken last, because the rename and the
        // ACL change its ctime.
        Ok(Some((
            file.metadata().ok().map(|meta| Stamp::of(&meta)),
            warning,
        )))
    })();
    if !matches!(written, Ok(Some(_))) {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// Makes a new file named `name(attempt)` beside `path`, trying another name if one is
/// taken, as one left by a crash may be.
fn create_temp(path: &Path, name: impl Fn(u32) -> String) -> io::Result<(PathBuf, File)> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut last = None;
    for attempt in 0..TEMP_TRIES {
        let temp = dir.join(name(attempt));
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => last = Some(err),
            Err(err) => return Err(err),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
}

/// A hidden name beside `path`, ours alone, and short enough whatever its name.
fn temp_name(path: &Path, attempt: u32) -> String {
    format!(".{}.kiled-{}", short_name(path), unique(attempt))
}

/// The start of `path`'s file name, cut at [`TEMP_NAME_PART`] bytes.
fn short_name(path: &Path) -> String {
    let name = path
        .file_name()
        .map_or_else(|| "file".into(), |name| name.to_string_lossy());
    let mut end = name.len().min(TEMP_NAME_PART);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_owned()
}

/// A suffix no other name made by this process, or another, shares.
fn unique(attempt: u32) -> String {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{count}-{attempt}", std::process::id())
}

/// Writes over the file itself, keeping all about it but its contents: without truncating
/// it first, flushed to disk, and with the old contents put back if that fails part way.
fn overwrite(path: &Path, contents: &str) -> io::Result<Option<Stamp>> {
    overwrite_with(path, contents, &std::env::temp_dir(), write_from_start)
}

/// [`overwrite`], writing with `write` and keeping the recovery copy in `recovery_dir`.
fn overwrite_with(
    path: &Path,
    contents: &str,
    recovery_dir: &Path,
    write: impl Fn(&File, &[u8]) -> io::Result<()>,
) -> io::Result<Option<Stamp>> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let mut old = Vec::new();
    file.read_to_end(&mut old)?;
    // Writing in place isn't atomic: a crash part way, or a failed restore, would lose the
    // old contents, so a copy is kept first, and the save refused if it can't be.
    let recovery = if old.is_empty() {
        None
    } else {
        Some(keep_recovery_copy(path, &old, recovery_dir).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!(
                    "a copy of its contents couldn't be kept in {} first: {err}",
                    recovery_dir.display()
                ),
            )
        })?)
    };
    let written = write(&file, contents.as_bytes());
    let result = match written {
        Ok(()) => Ok(file.metadata().ok().map(|meta| Stamp::of(&meta))),
        Err(err) => match write(&file, &old) {
            Ok(()) => Err(err),
            Err(restore) => {
                let kept = recovery.as_ref().map_or_else(String::new, |copy| {
                    format!("; its old contents are kept in {}", copy.display())
                });
                // The copy is the only whole one left now: it stays.
                return Err(io::Error::new(
                    err.kind(),
                    format!("{err}, and putting it back as it was failed too ({restore}){kept}"),
                ));
            }
        },
    };
    if let Some(copy) = &recovery {
        let _ = fs::remove_file(copy);
    }
    result
}

/// Writes `bytes`, the old contents of `path`, to a new private file in `dir`.
fn keep_recovery_copy(path: &Path, bytes: &[u8], dir: &Path) -> io::Result<PathBuf> {
    let copy = dir.join(format!("kiled-recovery-{}-{}", short_name(path), unique(0)));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&copy)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    if let Err(err) = written {
        let _ = fs::remove_file(&copy);
        return Err(err);
    }
    Ok(copy)
}

fn write_from_start(file: &File, bytes: &[u8]) -> io::Result<()> {
    file.write_all_at(bytes, 0)?;
    file.set_len(bytes.len() as u64)?;
    file.sync_all()
}

/// One entry of a folder, for the sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// File name.
    pub name: String,
    /// Full path.
    pub path: PathBuf,
    /// A folder (or a link to one).
    pub is_dir: bool,
}

/// Never shown: git's own folder and Finder's litter.
fn hidden(name: &str) -> bool {
    matches!(name, ".git" | ".DS_Store")
}

/// The folder's entries: folders first, then files, each by name ignoring case.
///
/// # Errors
/// If the folder can't be read.
pub fn list_dir(dir: &Path) -> io::Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if hidden(&name) {
                return None;
            }
            let path = entry.path();
            let is_dir = fs::metadata(&path).is_ok_and(|meta| meta.is_dir());
            Some(Entry { name, path, is_dir })
        })
        .collect();
    entries.sort_by_cached_key(|entry| (!entry.is_dir, entry.name.to_lowercase()));
    Ok(entries)
}

/// Every file under `root` that `.gitignore` doesn't exclude, relative to it, sorted; at most
/// `limit` of them.
pub fn list_project(root: &Path, limit: usize) -> Vec<PathBuf> {
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .filter_entry(|entry| !hidden(&entry.file_name().to_string_lossy()))
        .build();
    let mut files: Vec<PathBuf> = walker
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.path().strip_prefix(root).ok().map(Path::to_path_buf))
        .take(limit)
        .collect();
    files.sort();
    files
}

/// Checks a name for a new or renamed entry, as typed. A name is used as given: leading
/// and trailing whitespace is kept, and only a wholly blank name is refused for it.
///
/// # Errors
/// A short reason to show, if the name is empty or all whitespace, contains `/` or a NUL
/// byte, is `.` or `..`, or is longer than 255 bytes.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("Enter a name".to_owned());
    }
    if name.contains('/') {
        return Err("Names can't contain /".to_owned());
    }
    if name.contains('\0') {
        return Err("Names can't contain NUL bytes".to_owned());
    }
    if matches!(name, "." | "..") {
        return Err("Choose a name other than . or ..".to_owned());
    }
    if name.len() > 255 {
        return Err("Names must be 255 bytes or fewer".to_owned());
    }
    Ok(())
}

fn checked_name(name: &str) -> io::Result<()> {
    validate_name(name).map_err(|reason| io::Error::new(io::ErrorKind::InvalidInput, reason))
}

fn already_exists(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{name} already exists; choose another name"),
    )
}

/// Creates a new empty file `name` in `dir`, never overwriting anything there.
///
/// # Errors
/// If the name isn't valid, an entry of that name already exists, or the file can't be
/// created.
pub fn create_file(dir: &Path, name: &str) -> io::Result<PathBuf> {
    checked_name(name)?;
    let path = dir.join(name);
    match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(_file) => Ok(path),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(already_exists(name)),
        Err(err) => Err(err),
    }
}

/// Creates a new folder `name` in `dir`, never overwriting anything there.
///
/// # Errors
/// If the name isn't valid, an entry of that name already exists, or the folder can't be
/// created.
pub fn create_dir(dir: &Path, name: &str) -> io::Result<PathBuf> {
    checked_name(name)?;
    let path = dir.join(name);
    match fs::create_dir(&path) {
        Ok(()) => Ok(path),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(already_exists(name)),
        Err(err) => Err(err),
    }
}

/// Renames `from` to `name` in its own folder, never overwriting another entry. Changing
/// only the case of the name is allowed, as macOS folders are usually case-insensitive.
///
/// # Errors
/// If the name isn't valid, `from` isn't there, another entry of that name already exists,
/// or the rename can't be done.
pub fn rename_entry(from: &Path, name: &str) -> io::Result<PathBuf> {
    checked_name(name)?;
    let Some(parent) = from.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it doesn't have a folder",
        ));
    };
    let to = parent.join(name);
    if to == from {
        return Ok(from.to_owned());
    }
    // Links are entries like any other here: renaming one renames the link.
    let source = fs::symlink_metadata(from)?;
    match fs::symlink_metadata(&to) {
        // The same entry under another case of its name, on a case-insensitive volume. A
        // hard link to the same file is another entry: renaming onto it would do nothing.
        Ok(existing)
            if existing.ino() == source.ino()
                && existing.dev() == source.dev()
                && (source.nlink() == 1 || same_but_case(from, name)) =>
        {
            fs::rename(from, &to)?;
        }
        Ok(_) => return Err(already_exists(name)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            rename_new(from, &to).map_err(|err| match err.kind() {
                io::ErrorKind::AlreadyExists => already_exists(name),
                _ => err,
            })?;
        }
        Err(err) => return Err(err),
    }
    Ok(to)
}

/// Whether `name` is `from`'s name but for its case.
fn same_but_case(from: &Path, name: &str) -> bool {
    from.file_name()
        .and_then(|old| old.to_str())
        .is_some_and(|old| old.to_lowercase() == name.to_lowercase())
}

/// Renames `from` to `to` if nothing is there, in one step so that an entry made there
/// meanwhile is never replaced: `AlreadyExists` then. A volume that can't do that in one
/// step gets a check, then the rename.
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    match sys::rename_excl(from, to) {
        Err(err) if matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL)) => {
            if fs::symlink_metadata(to).is_ok() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            fs::rename(from, to)
        }
        result => result,
    }
}

/// Moves `path` into Finder's Trash (`~/.Trash`), so it can be put back from there. On a
/// name clash it is renamed as Finder does: `a.txt` becomes `a 2.txt`, then `a 3.txt`.
///
/// # Errors
/// If `$HOME` isn't set, the Trash can't be made, or the entry can't be moved. An entry on
/// another volume can't be renamed into `~/.Trash` there, and that error is left to show.
pub fn move_to_trash(path: &Path) -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("$HOME isn't set"))?;
    move_to_trash_in(path, &PathBuf::from(home).join(".Trash"))
}

/// [`move_to_trash`] into `trash_dir`, which is made first if need be.
fn move_to_trash_in(path: &Path, trash_dir: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "it doesn't have a name"))?;
    fs::create_dir_all(trash_dir)?;
    let stem = Path::new(name).file_stem().map_or_else(
        || name.to_string_lossy().into_owned(),
        |stem| stem.to_string_lossy().into_owned(),
    );
    let extension = Path::new(name)
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned());
    for n in 1..=TRASH_TRIES {
        let dest = if n == 1 {
            trash_dir.join(name)
        } else {
            trash_dir.join(extension.as_ref().map_or_else(
                || format!("{stem} {n}"),
                |extension| format!("{stem} {n}.{extension}"),
            ))
        };
        // A rename won't cross volumes (`EXDEV`): an entry on another volume belongs in
        // that volume's own trash, which is out of scope, so the error is passed on as it
        // is. A name taken, even meanwhile, is never replaced: the next is tried.
        match rename_new(path, &dest) {
            Ok(()) => return Ok(dest),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "the Trash holds too many entries of that name",
    ))
}

/// The home folder, `$HOME`, if set.
#[must_use]
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// `path` with the home folder written as `~`, for showing.
#[must_use]
pub fn abbreviate_home(path: &Path) -> String {
    abbreviate_home_in(path, home().as_deref())
}

fn abbreviate_home_in(path: &Path, home: Option<&Path>) -> String {
    // A home of `/` would turn every path into `~/…`, which reads as something else.
    match home
        .filter(|home| *home != Path::new("/"))
        .and_then(|home| path.strip_prefix(home).ok())
    {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// A typed path with a leading `~` (alone or before `/`) as the home folder. `~user` and
/// paths without a home folder are left as typed.
#[must_use]
pub fn expand_home(text: &str) -> PathBuf {
    expand_home_in(text, home().as_deref())
}

fn expand_home_in(text: &str, home: Option<&Path>) -> PathBuf {
    match (home, text.strip_prefix('~')) {
        (Some(home), Some(rest)) if rest.is_empty() || rest.starts_with('/') => {
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(text),
    }
}

/// The name to show for `path`: its last part, or the whole path for one without (`/`).
#[must_use]
pub fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kiled-files-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn load_should_refuse_binary_and_non_utf8_files() {
        let dir = scratch("load");
        fs::write(dir.join("bin"), b"ab\0cd").unwrap();
        fs::write(dir.join("latin1"), b"caf\xe9").unwrap();
        assert!(matches!(load(&dir.join("bin")), Err(LoadError::Binary)));
        assert!(matches!(load(&dir.join("latin1")), Err(LoadError::NotUtf8)));
    }

    #[test]
    fn set_blocking_should_clear_the_nonblocking_flag_load_opens_with() {
        let dir = scratch("blocking");
        let path = dir.join("a");
        fs::write(&path, "x").unwrap();
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();
        let before = sys::is_nonblocking(&file).unwrap();
        sys::set_blocking(&file).unwrap();
        assert_eq!((before, sys::is_nonblocking(&file).unwrap()), (true, false));
    }

    #[test]
    fn load_should_refuse_a_fifo() {
        let dir = scratch("fifo");
        let fifo = dir.join("pipe");
        sys::mkfifo(&fifo).unwrap();
        // Opening it without O_NONBLOCK would wait here for a writer that never comes.
        assert!(matches!(load(&fifo), Err(LoadError::NotAFile)));
        assert!(matches!(load(&dir), Err(LoadError::NotAFile)));
    }

    #[test]
    fn load_should_refuse_what_isnt_a_file_without_opening_it() {
        let dir = scratch("unopenable");
        let locked = dir.join("locked");
        fs::create_dir(&locked).unwrap();
        // A folder that can't be opened: refused for what it is, not for the open failing.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let result = load(&locked);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(result, Err(LoadError::NotAFile)));
    }

    #[test]
    fn load_file_should_stamp_the_file_read_and_tell_where_links_lead() {
        let dir = scratch("load-file");
        let target = dir.join("target.rs");
        let link = dir.join("link.rs");
        fs::write(&target, "text").unwrap();
        symlink("target.rs", &link).unwrap();
        let loaded = load_file(&link).unwrap();
        assert_eq!(
            loaded,
            Loaded {
                text: "text".to_owned(),
                stamp: stamp(&target).unwrap(),
                target,
            }
        );
    }

    #[test]
    fn stamp_should_differ_after_same_length_write_with_preserved_mtime() {
        let dir = scratch("stamp");
        let path = dir.join("a.rs");
        fs::write(&path, "aaa").unwrap();
        let before = stamp(&path).unwrap();
        // ctime has a nanosecond clock, but a coarse one on some volumes.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, "bbb").unwrap();
        // As `cp -p` or `touch -r` would: the old modification time put back.
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(before.modified.unwrap())
            .unwrap();
        let after = stamp(&path).unwrap();
        assert_eq!(
            (after.modified, after.len, after == before),
            (before.modified, before.len, false)
        );
    }

    #[test]
    fn disk_state_should_read_a_file_whose_ctime_alone_moved() {
        let dir = scratch("ctime-only");
        let path = dir.join("a.rs");
        fs::write(&path, "aaa").unwrap();
        let first = load_file(&path).unwrap().stamp;
        let loaded = Some(first);
        let modified = first.modified.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // Metadata alone, as LaunchServices' `com.apple.lastuseddate#PS` or a `chmod`.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let metadata_only = (stamp(&path).unwrap() == first, disk_state(&path, &loaded));
        std::thread::sleep(std::time::Duration::from_millis(20));
        // Same length, old modification time put back: still a change.
        fs::write(&path, "bbb").unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        // A stamp that never knew the contents can't tell.
        let unknown = Some(Stamp {
            contents: None,
            ..first
        });
        assert_eq!(
            (
                metadata_only,
                disk_state(&path, &loaded),
                disk_state(&path, &unknown)
            ),
            (
                (false, DiskState::Unchanged),
                DiskState::Changed,
                DiskState::Changed
            )
        );
    }

    #[test]
    fn disk_state_should_not_read_a_big_file_whose_ctime_alone_moved() {
        let dir = scratch("ctime-big");
        let path = dir.join("a.rs");
        fs::write(&path, "aaaa").unwrap();
        let loaded = Some(load_file(&path).unwrap().stamp);
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            (
                disk_state_within(&path, loaded.as_ref(), 4),
                disk_state_within(&path, loaded.as_ref(), 3)
            ),
            (DiskState::Unchanged, DiskState::Changed)
        );
    }

    #[test]
    fn a_saves_fallback_stamp_should_know_the_contents() {
        let dir = scratch("saved-fallback");
        let path = dir.join("a.rs");
        fs::write(&path, "aaa").unwrap();
        // The written file's own stamp couldn't be had: the path's is taken instead.
        let saved = Saved {
            stamp: None,
            target: path.clone(),
            warning: None,
        };
        let kept = saved.stamp_or_now("aaa");
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(disk_state(&path, &kept), DiskState::Unchanged);
    }

    #[test]
    fn disk_state_should_see_through_metadata_set_after_a_save() {
        let dir = scratch("ctime-after-save");
        let path = dir.join("a.rs");
        let saved = Some(save(&path, "aaa").unwrap());
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(disk_state(&path, &saved), DiskState::Unchanged);
    }

    #[test]
    fn save_should_return_the_stamp_the_file_then_has() {
        let dir = scratch("save-stamp");
        let path = dir.join("a.rs");
        let created = save(&path, "new").unwrap();
        assert_eq!(created, stamp(&path).unwrap());
        // Replacing renames, which changes ctime: the stamp must come after that.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let replaced = save(&path, "newer").unwrap();
        assert_eq!(
            (replaced, disk_state(&path, &Some(replaced))),
            (stamp(&path).unwrap(), DiskState::Unchanged)
        );
    }

    #[test]
    fn save_file_should_refuse_when_a_link_now_leads_elsewhere() {
        let dir = scratch("relinked");
        let link = dir.join("link.rs");
        fs::write(dir.join("a.rs"), "a").unwrap();
        fs::write(dir.join("b.rs"), "b").unwrap();
        symlink("a.rs", &link).unwrap();
        let target = load_file(&link).unwrap().target;
        fs::remove_file(&link).unwrap();
        symlink("b.rs", &link).unwrap();
        let err = save_file(&link, "new", Some(&target)).unwrap_err();
        assert_eq!(
            (
                err.to_string().contains("open it again"),
                fs::read_to_string(dir.join("a.rs")).unwrap(),
                fs::read_to_string(dir.join("b.rs")).unwrap()
            ),
            (true, "a".to_owned(), "b".to_owned())
        );
        let saved = save_file(&link, "new", Some(&dir.join("b.rs"))).unwrap();
        assert_eq!(
            (
                saved.target,
                saved.warning,
                fs::read_to_string(dir.join("b.rs")).unwrap()
            ),
            (dir.join("b.rs"), None, "new".to_owned())
        );
    }

    #[test]
    fn create_temp_should_try_another_name_when_one_is_taken() {
        let dir = scratch("temp-taken");
        let path = dir.join("a.rs");
        fs::write(dir.join(".taken"), "left by a crash").unwrap();
        let name = |attempt: u32| {
            if attempt == 0 {
                ".taken".to_owned()
            } else {
                format!(".free-{attempt}")
            }
        };
        let (temp, _file) = create_temp(&path, name).unwrap();
        assert_eq!(
            (temp, fs::read_to_string(dir.join(".taken")).unwrap()),
            (dir.join(".free-1"), "left by a crash".to_owned())
        );
    }

    /// Writes half of what it is given, then fails, for the first `failures` calls.
    fn failing_writer(failures: usize) -> impl Fn(&File, &[u8]) -> io::Result<()> {
        let calls = std::cell::Cell::new(0);
        move |file, bytes| {
            calls.set(calls.get() + 1);
            if calls.get() <= failures {
                file.write_all_at(&bytes[..bytes.len() / 2], 0)?;
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            write_from_start(file, bytes)
        }
    }

    #[test]
    fn overwrite_should_put_back_the_old_contents_and_drop_the_recovery_copy() {
        let dir = scratch("overwrite-restored");
        let recovery = dir.join("recovery");
        fs::create_dir_all(&recovery).unwrap();
        let path = dir.join("a.rs");
        fs::write(&path, "old contents").unwrap();
        let err =
            overwrite_with(&path, "brand new text", &recovery, failing_writer(1)).unwrap_err();
        assert_eq!(
            (
                err.raw_os_error(),
                fs::read_to_string(&path).unwrap(),
                fs::read_dir(&recovery).unwrap().count()
            ),
            (Some(libc::ENOSPC), "old contents".to_owned(), 0)
        );
    }

    #[test]
    fn overwrite_should_name_the_recovery_copy_when_putting_back_fails() {
        let dir = scratch("overwrite-lost");
        let recovery = dir.join("recovery");
        fs::create_dir_all(&recovery).unwrap();
        let path = dir.join("a.rs");
        fs::write(&path, "old contents").unwrap();
        let err = overwrite_with(&path, "brand new text", &recovery, failing_writer(2))
            .unwrap_err()
            .to_string();
        let copies: Vec<PathBuf> = fs::read_dir(&recovery)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(copies.len(), 1);
        assert_eq!(
            (
                err.contains("failed too"),
                err.contains(&copies[0].display().to_string()),
                fs::read_to_string(&copies[0]).unwrap(),
                fs::metadata(&copies[0]).unwrap().permissions().mode() & 0o777
            ),
            (true, true, "old contents".to_owned(), 0o600)
        );
    }

    #[test]
    fn overwrite_should_leave_no_recovery_copy_after_success() {
        let dir = scratch("overwrite-ok");
        let recovery = dir.join("recovery");
        fs::create_dir_all(&recovery).unwrap();
        let path = dir.join("a.rs");
        fs::write(&path, "old").unwrap();
        let stamped = overwrite_with(&path, "new", &recovery, write_from_start).unwrap();
        assert_eq!(
            (
                stamped,
                fs::read_to_string(&path).unwrap(),
                fs::read_dir(&recovery).unwrap().count()
            ),
            (Some(stamp(&path).unwrap()), "new".to_owned(), 0)
        );
    }

    #[test]
    fn rename_excl_should_not_replace_an_empty_folder() {
        let dir = scratch("rename-excl");
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::create_dir_all(dir.join("b")).unwrap();
        fs::write(dir.join("a/kept"), "").unwrap();
        // A plain rename would replace the empty `b`.
        let err = sys::rename_excl(&dir.join("a"), &dir.join("b")).unwrap_err();
        assert_eq!(
            (err.kind(), dir.join("a/kept").exists()),
            (io::ErrorKind::AlreadyExists, true)
        );
    }

    #[test]
    fn rename_entry_should_rename_a_dangling_symlink() {
        let dir = scratch("rename-dangling");
        let from = dir.join("link");
        symlink("gone", &from).unwrap();
        let to = rename_entry(&from, "renamed").unwrap();
        assert_eq!(
            (
                fs::read_link(&to).unwrap(),
                fs::symlink_metadata(&from).is_err()
            ),
            (PathBuf::from("gone"), true)
        );
    }

    #[test]
    fn move_to_trash_in_should_not_replace_an_empty_folder() {
        let dir = scratch("trash-folder");
        let trash = dir.join("trash");
        fs::create_dir_all(trash.join("src")).unwrap();
        fs::create_dir_all(dir.join("source/src")).unwrap();
        fs::write(dir.join("source/src/kept"), "").unwrap();
        let dest = move_to_trash_in(&dir.join("source/src"), &trash).unwrap();
        assert_eq!(
            (
                dest.clone(),
                dest.join("kept").exists(),
                trash.join("src").is_dir()
            ),
            (trash.join("src 2"), true, true)
        );
    }

    #[test]
    fn disk_state_should_tell_unchanged_changed_and_missing() {
        let dir = scratch("disk-state");
        let path = dir.join("a.rs");
        let saved = Some(save(&path, "aaa").unwrap());
        let unchanged = disk_state(&path, &saved);
        let unknown = disk_state(&path, &None);
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, "bbb").unwrap();
        let changed = disk_state(&path, &saved);
        fs::remove_file(&path).unwrap();
        assert_eq!(
            (unchanged, unknown, changed, disk_state(&path, &saved)),
            (
                DiskState::Unchanged,
                DiskState::Changed,
                DiskState::Changed,
                DiskState::Missing
            )
        );
    }

    #[test]
    fn home_helpers_should_abbreviate_expand_and_name() {
        let home = Some(Path::new("/Users/me"));
        assert_eq!(
            (
                abbreviate_home_in(Path::new("/Users/me"), home),
                abbreviate_home_in(Path::new("/Users/me/code/a.rs"), home),
                abbreviate_home_in(Path::new("/Users/meg/a.rs"), home),
                abbreviate_home_in(Path::new("/etc/hosts"), Some(Path::new("/"))),
                abbreviate_home_in(Path::new("/etc/hosts"), None),
            ),
            (
                "~".to_owned(),
                "~/code/a.rs".to_owned(),
                "/Users/meg/a.rs".to_owned(),
                "/etc/hosts".to_owned(),
                "/etc/hosts".to_owned()
            )
        );
        assert_eq!(
            (
                expand_home_in("~", home),
                expand_home_in("~/code", home),
                expand_home_in("~nobody/x", home),
                expand_home_in("~/code", None),
                expand_home_in("/a/~", home),
            ),
            (
                PathBuf::from("/Users/me"),
                PathBuf::from("/Users/me/code"),
                PathBuf::from("~nobody/x"),
                PathBuf::from("~/code"),
                PathBuf::from("/a/~")
            )
        );
        assert_eq!(
            (
                display_name(Path::new("/a/b.rs")),
                display_name(Path::new("/"))
            ),
            ("b.rs".to_owned(), "/".to_owned())
        );
    }

    #[test]
    fn save_should_replace_a_plain_file_and_keep_its_permissions() {
        let dir = scratch("replace");
        let path = dir.join("a.sh");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        let before = fs::metadata(&path).unwrap().ino();
        save(&path, "new").unwrap();
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(
            (
                fs::read_to_string(&path).unwrap(),
                meta.permissions().mode() & 0o777,
                meta.ino() != before,
                fs::read_dir(&dir).unwrap().count()
            ),
            ("new".to_owned(), 0o755, true, 1)
        );
    }

    fn run(program: &str, args: &[&str], path: &Path) -> String {
        let out = std::process::Command::new(program)
            .args(args)
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{program} {args:?} failed");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[test]
    fn save_should_keep_the_group_acl_and_extended_attributes() {
        let dir = scratch("metadata");
        let path = dir.join("a.rs");
        fs::write(&path, "old").unwrap();
        // `everyone` (12) is a group every macOS user is in, and not the folder's.
        std::os::unix::fs::chown(&path, None, Some(12)).unwrap();
        run("chmod", &["+a", "staff allow read"], &path);
        run("xattr", &["-w", "user.kiled", "kept"], &path);
        let before = fs::metadata(&path).unwrap().ino();
        save(&path, "new").unwrap();
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(
            (
                fs::read_to_string(&path).unwrap(),
                meta.ino() != before,
                meta.gid(),
                run("ls", &["-le"], &path).contains("staff allow read"),
                run("xattr", &["-p", "user.kiled"], &path),
            ),
            ("new".to_owned(), true, 12, true, "kept\n".to_owned())
        );
    }

    #[test]
    fn save_should_write_in_place_a_file_that_may_not_be_deleted() {
        let dir = scratch("undeletable");
        let path = dir.join("a.rs");
        fs::write(&path, "old").unwrap();
        run("chmod", &["+a", "everyone deny delete"], &path);
        let before = fs::metadata(&path).unwrap().ino();
        let saved = save(&path, "new").map(|_| ());
        let after = (
            fs::read_to_string(&path).unwrap(),
            fs::metadata(&path).unwrap().ino() == before,
            fs::read_dir(&dir).unwrap().count(),
        );
        run("chmod", &["-N"], &path);
        assert_eq!((saved.ok(), after), (Some(()), ("new".to_owned(), true, 1)));
    }

    #[test]
    fn save_should_refuse_a_read_only_file() {
        let dir = scratch("readonly");
        let path = dir.join("a.rs");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        let err = save(&path, "new").unwrap_err();
        assert_eq!(
            (err.kind(), fs::read_to_string(&path).unwrap()),
            (io::ErrorKind::PermissionDenied, "old".to_owned())
        );
    }

    #[test]
    fn save_should_replace_the_file_a_symlink_names_and_keep_the_link() {
        let dir = scratch("symlink");
        let target = dir.join("target.toml");
        let link = dir.join("link.toml");
        fs::write(&target, "old").unwrap();
        symlink("target.toml", &link).unwrap();
        let before = fs::metadata(&target).unwrap().ino();
        save(&link, "new").unwrap();
        assert_eq!(
            (
                fs::read_to_string(&target).unwrap(),
                fs::metadata(&target).unwrap().ino() != before,
                fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                fs::read_dir(&dir).unwrap().count()
            ),
            ("new".to_owned(), true, true, 2)
        );
    }

    #[test]
    fn save_should_create_the_file_a_dangling_symlink_names() {
        let dir = scratch("dangling");
        let link = dir.join("link.toml");
        symlink("gone.toml", &link).unwrap();
        save(&link, "new").unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("gone.toml")).unwrap(),
            "new".to_owned()
        );
    }

    #[test]
    fn save_should_write_a_hard_linked_file_in_place_leaving_no_old_tail() {
        let dir = scratch("hardlink");
        let path = dir.join("a");
        fs::write(&path, "older and longer").unwrap();
        fs::hard_link(&path, dir.join("b")).unwrap();
        save(&path, "new").unwrap();
        assert_eq!(fs::read_to_string(dir.join("b")).unwrap(), "new");
    }

    #[test]
    fn save_should_cope_with_the_longest_file_names() {
        let dir = scratch("long");
        let path = dir.join(format!("{}.rs", "n".repeat(250)));
        fs::write(&path, "old").unwrap();
        save(&path, "new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
    }

    #[test]
    fn save_should_create_a_new_file() {
        let dir = scratch("create");
        save(&dir.join("new.rs"), "fn main() {}\n").unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("new.rs")).unwrap(),
            "fn main() {}\n"
        );
    }

    #[test]
    fn list_project_should_follow_gitignore_and_skip_dot_git() {
        let dir = scratch("project");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("target/debug")).unwrap();
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        fs::write(dir.join("src/main.rs"), "").unwrap();
        fs::write(dir.join("target/debug/out"), "").unwrap();
        fs::write(dir.join(".git/HEAD"), "").unwrap();
        assert_eq!(
            list_project(&dir, 100),
            vec![PathBuf::from(".gitignore"), PathBuf::from("src/main.rs")]
        );
    }

    #[test]
    fn validate_name_should_reject_illegal_names() {
        let too_long = "n".repeat(256);
        for name in ["", " ", " \t ", "a/b", "/", "a\0b", ".", "..", &too_long] {
            assert!(validate_name(name).is_err(), "{name:?}");
        }
        assert_eq!(
            validate_name("a/b"),
            Err("Names can't contain /".to_owned())
        );
        assert!(validate_name("a.rs").is_ok());
        assert!(validate_name(" a.rs ").is_ok());
        assert!(validate_name(&"n".repeat(255)).is_ok());
    }

    #[test]
    fn create_file_should_create_a_new_file_and_refuse_to_overwrite() {
        let dir = scratch("create-file");
        let path = create_file(&dir, "a.rs").unwrap();
        assert_eq!(
            (path.clone(), fs::read_to_string(&path).unwrap()),
            (dir.join("a.rs"), String::new())
        );
        fs::write(&path, "kept").unwrap();
        let err = create_file(&dir, "a.rs").unwrap_err();
        assert_eq!(
            (
                err.kind(),
                err.to_string().contains("already exists"),
                fs::read_to_string(&path).unwrap()
            ),
            (io::ErrorKind::AlreadyExists, true, "kept".to_owned())
        );
        assert_eq!(
            create_file(&dir, "a/b").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn create_dir_should_create_a_new_folder_and_refuse_an_existing_one() {
        let dir = scratch("create-dir");
        let path = create_dir(&dir, "src").unwrap();
        assert_eq!((path.clone(), path.is_dir()), (dir.join("src"), true));
        let err = create_dir(&dir, "src").unwrap_err();
        assert_eq!(
            (err.kind(), err.to_string().contains("already exists")),
            (io::ErrorKind::AlreadyExists, true)
        );
    }

    #[test]
    fn rename_entry_should_rename_a_file() {
        let dir = scratch("rename");
        let from = dir.join("a.txt");
        fs::write(&from, "kept").unwrap();
        let to = rename_entry(&from, "b.txt").unwrap();
        assert_eq!(
            (to.clone(), from.exists(), fs::read_to_string(&to).unwrap()),
            (dir.join("b.txt"), false, "kept".to_owned())
        );
        assert_eq!(rename_entry(&to, "b.txt").unwrap(), to);
        assert_eq!(
            rename_entry(&dir.join("gone.txt"), "c.txt")
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn rename_entry_should_refuse_to_overwrite_an_existing_entry() {
        let dir = scratch("rename-existing");
        let from = dir.join("a.txt");
        let other = dir.join("b.txt");
        fs::write(&from, "a").unwrap();
        fs::write(&other, "b").unwrap();
        let err = rename_entry(&from, "b.txt").unwrap_err();
        assert_eq!(
            (
                err.kind(),
                err.to_string().contains("already exists"),
                fs::read_to_string(&from).unwrap(),
                fs::read_to_string(&other).unwrap()
            ),
            (
                io::ErrorKind::AlreadyExists,
                true,
                "a".to_owned(),
                "b".to_owned()
            )
        );
    }

    #[test]
    fn rename_entry_should_refuse_a_hard_link_to_the_same_file() {
        let dir = scratch("rename-hard-link");
        let from = dir.join("a.txt");
        fs::write(&from, "kept").unwrap();
        fs::hard_link(&from, dir.join("b.txt")).unwrap();
        let err = rename_entry(&from, "b.txt").unwrap_err();
        assert_eq!(
            (err.kind(), from.exists(), dir.join("b.txt").exists()),
            (io::ErrorKind::AlreadyExists, true, true)
        );
    }

    #[test]
    fn rename_entry_should_allow_a_case_only_rename() {
        let dir = scratch("rename-case");
        let from = dir.join("a.rs");
        fs::write(&from, "kept").unwrap();
        let to = rename_entry(&from, "A.rs").unwrap();
        assert_eq!(
            (
                to.clone(),
                fs::read_to_string(&to).unwrap(),
                fs::read_dir(&dir).unwrap().count()
            ),
            (dir.join("A.rs"), "kept".to_owned(), 1)
        );
    }

    #[test]
    fn move_to_trash_in_should_move_and_number_name_clashes() {
        let dir = scratch("trash");
        let source_dir = dir.join("source");
        let trash = dir.join("trash");
        fs::create_dir_all(&source_dir).unwrap();
        let source = source_dir.join("a.txt");
        fs::write(&source, "first").unwrap();
        let first = move_to_trash_in(&source, &trash).unwrap();
        fs::write(&source, "second").unwrap();
        let second = move_to_trash_in(&source, &trash).unwrap();
        fs::write(&source, "third").unwrap();
        let third = move_to_trash_in(&source, &trash).unwrap();
        let bare = source_dir.join("b");
        fs::write(&bare, "one").unwrap();
        let bare_first = move_to_trash_in(&bare, &trash).unwrap();
        fs::write(&bare, "two").unwrap();
        let bare_second = move_to_trash_in(&bare, &trash).unwrap();
        let second_text = fs::read_to_string(&second).unwrap();
        assert_eq!(
            (
                first,
                second,
                third,
                bare_first,
                bare_second,
                source.exists(),
                second_text
            ),
            (
                trash.join("a.txt"),
                trash.join("a 2.txt"),
                trash.join("a 3.txt"),
                trash.join("b"),
                trash.join("b 2"),
                false,
                "second".to_owned()
            )
        );
    }

    #[test]
    fn list_dir_should_put_folders_first() {
        let dir = scratch("dir");
        fs::create_dir_all(dir.join("zeta")).unwrap();
        fs::write(dir.join("Alpha.rs"), "").unwrap();
        fs::write(dir.join(".DS_Store"), "").unwrap();
        let names: Vec<String> = list_dir(&dir)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, vec!["zeta", "Alpha.rs"]);
    }
}
