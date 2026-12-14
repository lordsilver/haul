//! Unpacking an archive that came in parts, once every part is downloaded:
//! RAR volumes, 7-Zip and zip archives, a zip split by zip itself into
//! `.zNN` pieces, any of them cut into numbered pieces by a file splitter
//! (`name.7z.001`), and pieces of a file that is no archive at all
//! (`video.mkv.001`), joined into it. What an archive is comes from its
//! first bytes; which parts make it, from their names (see
//! [`crate::parts`]).
//!
//! Everything is unpacked into a hidden folder next to the first part and
//! only then moved beside it, each top-level entry under a name nothing has
//! yet (`Example (1)`), so a failed or interrupted run leaves nothing half
//! written among the user's files and never overwrites one.

use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    parts::{Form, PartName},
    paths,
};

mod rar;
mod spanned;

/// The hidden folder an archive is unpacked in, next to its first part.
const STAGING: &str = ".haul-extract-";

/// How much of an archive is read, and of a file written, at once.
const READ_BUFFER: usize = 1 << 20;

/// One downloaded part: where it is, and the name it has on its host, which
/// RAR volumes are found by even when the file on disk got another
/// (`name.part2 (1).rar`) or went to another host's folder.
#[derive(Debug, Clone)]
pub struct Part {
    pub path: PathBuf,
    pub name: String,
}

/// How far an extraction is, in bytes of unpacked files.
#[derive(Debug, Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
}

impl Progress {
    /// Between 0 and 1; 0 until the size is known.
    pub fn fraction(&self) -> f32 {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return 0.0;
        }
        (self.done.load(Ordering::Relaxed) as f64 / total as f64).min(1.0) as f32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Rar,
    SevenZip,
    Zip,
    /// A zip split by zip itself, which starts with a mark of its own.
    SpannedZip,
}

/// Why an archive could not be unpacked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// It is encrypted, and no password fits; `tried` says whether there
    /// was any to try.
    Password {
        tried: bool,
    },
    Other(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Password { tried: false } => f.write_str("the archive needs a password"),
            Failure::Password { tried: true } => f.write_str("none of the passwords fits"),
            Failure::Other(why) => f.write_str(why),
        }
    }
}

impl From<String> for Failure {
    fn from(why: String) -> Self {
        Failure::Other(why)
    }
}

impl From<&str> for Failure {
    fn from(why: &str) -> Self {
        Failure::Other(why.to_string())
    }
}

/// What an extraction put beside the parts, and the password that opened
/// the archive, when it took one.
#[derive(Debug)]
pub struct Extracted {
    pub placed: Vec<PathBuf>,
    pub password: Option<String>,
}

/// Unpacks the archive whose parts are `parts`, in part order, beside the
/// first one: as it is, and when it is encrypted with each of `passwords`
/// in turn until one fits. Every try unpacks into a hidden folder of its
/// own, so only the one that succeeds is moved out.
pub fn extract(
    parts: &[Part],
    passwords: &[String],
    progress: &Progress,
) -> Result<Extracted, Failure> {
    let first = parts.first().ok_or("no parts")?;
    let dest = first
        .path
        .parent()
        .ok_or("the first part has no folder")?
        .to_path_buf();
    let name = PartName::parse(&first.name);
    let kind = match kind_of(&first.path)? {
        Some(kind) => kind,
        // Pieces of a file that is no archive: the file, joined again.
        None if name.as_ref().is_some_and(|n| n.form == Form::Pieces) => {
            let name = name.expect("checked above");
            return join(parts, &dest, &name.archive, progress).map(|file| Extracted {
                placed: vec![file],
                password: None,
            });
        }
        None => return Err("not a RAR, 7-Zip or zip archive".into()),
    };
    // Left behind by a run Haul did not get to finish.
    clear_staging(&dest);
    let staging = Staging(dest.join(format!(
        "{STAGING}{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    )));
    let candidates = std::iter::once(None).chain(passwords.iter().map(|p| Some(p.as_str())));
    for (n, password) in candidates.enumerate() {
        let out = staging.0.join(format!("out{n}"));
        std::fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
        progress.done.store(0, Ordering::Relaxed);
        progress.total.store(0, Ordering::Relaxed);
        let run = match kind {
            Kind::Rar => rar::rar(parts, &staging.0, &out, password, progress),
            Kind::SevenZip => seven_zip(Joined::open(parts)?, &out, password, progress),
            Kind::Zip => zip(Joined::open(parts)?, &out, password, progress),
            Kind::SpannedZip => zip(spanned::unspan(parts)?, &out, password, progress),
        };
        match run {
            Ok(()) => {
                return Ok(Extracted {
                    placed: place(&out, &dest)?,
                    password: password.map(String::from),
                });
            }
            Err(Failure::Password { .. }) => {
                let _ = std::fs::remove_dir_all(&out);
            }
            Err(other) => return Err(other),
        }
    }
    Err(Failure::Password {
        tried: !passwords.is_empty(),
    })
}

/// Removes a staging path whether it is a directory or a file (as `join`
/// creates).
fn remove_staging(path: &Path) {
    if path.is_dir() {
        let _ = std::fs::remove_dir_all(path);
    } else {
        let _ = std::fs::remove_file(path);
    }
}

/// Takes away hidden extraction folders or files a run that did not finish
/// left in `dir`. Only one extraction runs at a time, so none of them is in
/// use.
fn clear_staging(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().starts_with(STAGING) {
            remove_staging(&e.path());
        }
    }
}

/// The hidden folder or file, taken away however the extraction ends.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        remove_staging(&self.0);
    }
}

/// What the first part's first bytes say it is; `None` for no archive.
fn kind_of(path: &Path) -> Result<Option<Kind>, String> {
    let mut head = [0u8; 8];
    let n = File::open(path)
        .and_then(|mut f| f.read(&mut head))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let head = &head[..n];
    Ok(if head.starts_with(b"Rar!\x1a\x07") {
        Some(Kind::Rar)
    } else if head.starts_with(&[0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c]) {
        Some(Kind::SevenZip)
    } else if head.starts_with(b"PK\x07\x08") {
        Some(Kind::SpannedZip)
    } else if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
        Some(Kind::Zip)
    } else {
        None
    })
}

/// Writes the pieces one after the other into `name` beside them, under a
/// name nothing has yet, by way of a hidden file so a failure leaves none.
fn join(parts: &[Part], dest: &Path, name: &str, progress: &Progress) -> Result<PathBuf, Failure> {
    let mut from = Joined::open(parts)?;
    progress.total.store(from.len(), Ordering::Relaxed);
    room_for(dest, from.len())?;
    clear_staging(dest);
    let staging = Staging(dest.join(format!(
        "{STAGING}{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    )));
    let to = File::create(&staging.0).map_err(|e| format!("{}: {e}", staging.0.display()))?;
    let mut to = BufWriter::with_capacity(READ_BUFFER, to);
    io::copy(&mut Counted(&mut from, &progress.done), &mut to)
        .and_then(|_| to.flush())
        .map_err(|e| format!("joining the pieces: {e}"))?;
    drop(to);
    let target = paths::unused_name(dest, &paths::safe(name));
    std::fs::rename(&staging.0, &target).map_err(|e| format!("{}: {e}", target.display()))?;
    Ok(target)
}

/// `name` from an archive as a path inside the folder it unpacks to, or
/// `None` when it would lead out of it (`..`, a root or a drive) or uses a
/// name unsafe on Windows (reserved device names, NTFS ADS `:`, control/BiDi
/// characters, illegal characters, or trailing dots/spaces).
fn enclosed(name: &str) -> Option<PathBuf> {
    use std::path::Component;

    let mut rel = PathBuf::new();
    for c in Path::new(&name.replace('\\', "/")).components() {
        match c {
            Component::Normal(part) => {
                let s = part.to_str()?;
                if s.is_empty()
                    || s.ends_with([' ', '.'])
                    || paths::is_reserved_name(s)
                    || s.chars().any(|ch| {
                        matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*')
                            || ch.is_control()
                            || paths::is_bidi(ch)
                    })
                {
                    return None;
                }
                rel.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!rel.as_os_str().is_empty()).then_some(rel)
}

/// A 7-Zip archive, opened with `password` when it has one. An encrypted
/// one turns a wrong password into garbage that fails to decode, so with a
/// password any failure to read it counts as that password not fitting.
fn seven_zip(
    joined: Joined,
    out: &Path,
    password: Option<&str>,
    progress: &Progress,
) -> Result<(), Failure> {
    use sevenz_rust2::Error;

    let key = password.map_or_else(sevenz_rust2::Password::empty, sevenz_rust2::Password::from);
    let failure = |e: Error| match e {
        Error::PasswordRequired | Error::MaybeBadPassword(_) => Failure::Password { tried: true },
        Error::ChecksumVerificationFailed if password.is_some() => {
            Failure::Password { tried: true }
        }
        e => Failure::Other(e.to_string()),
    };
    let mut joined = BufReader::with_capacity(READ_BUFFER, joined);
    let archive = match sevenz_rust2::Archive::read(&mut joined, &key) {
        Ok(archive) => archive,
        // Its headers are encrypted, and this password does not open them.
        // Keep real I/O errors from looking like a wrong password.
        Err(e @ Error::Io(_, _)) => return Err(failure(e)),
        Err(_) if password.is_some() => return Err(Failure::Password { tried: true }),
        Err(e) => return Err(failure(e)),
    };
    let total = archive
        .files
        .iter()
        .try_fold(0u64, |acc, f| acc.checked_add(f.size()))
        .ok_or("the archive reports a size larger than u64")?;
    progress.total.store(total, Ordering::Relaxed);
    room_for(out, total)?;
    joined.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let mut reader = sevenz_rust2::ArchiveReader::new(joined, key).map_err(failure)?;
    reader
        .for_each_entries(|entry, data| {
            // A name that would lead out of the folder is left out, as a
            // zip's is, and the rest unpacks.
            let Some(rel) = enclosed(entry.name()) else {
                tracing::warn!("left out of the 7-Zip archive: {}", entry.name());
                io::copy(data, &mut io::sink())?;
                return Ok(true);
            };
            let mut counted = Counted(data, &progress.done);
            sevenz_rust2::default_entry_extract_fn(entry, &mut counted, &out.join(rel))
        })
        .map_err(failure)
}

/// A zip, its encrypted entries (ZipCrypto or AES) opened with `password`.
/// ZipCrypto checks a password against one byte only, so an entry that
/// then fails its checksum counts as the password not fitting too.
fn zip(
    joined: Joined,
    out: &Path,
    password: Option<&str>,
    progress: &Progress,
) -> Result<(), Failure> {
    // Not through a BufReader: the zip reader seeks often, and each seek
    // throws a buffer away (measured: sixteen times slower on 2 GB).
    let mut archive = zip::ZipArchive::new(joined).map_err(|e| e.to_string())?;
    let total = (0..archive.len())
        .filter_map(|i| archive.by_index_raw(i).ok().map(|f| f.size()))
        .try_fold(0u64, u64::checked_add)
        .ok_or("the archive reports a size larger than u64")?;
    progress.total.store(total, Ordering::Relaxed);
    room_for(out, total)?;
    let mut buf = vec![0u8; 64 * 1024];
    for i in 0..archive.len() {
        let encrypted = archive.by_index_raw(i).is_ok_and(|f| f.encrypted());
        let file = match (encrypted, password) {
            (false, _) => archive.by_index(i),
            (true, None) => return Err(Failure::Password { tried: false }),
            (true, Some(p)) => archive.by_index_decrypt(i, p.as_bytes()),
        };
        let mut file = match file {
            Ok(file) => file,
            Err(zip::result::ZipError::InvalidPassword) => {
                return Err(Failure::Password { tried: true });
            }
            Err(e) => return Err(e.to_string().into()),
        };
        // A name that would lead out of the folder or is unsafe on Windows is left out.
        let Some(rel) = file
            .enclosed_name()
            .and_then(|p| p.to_str().and_then(enclosed))
        else {
            tracing::warn!(
                "left out of the zip: {}",
                String::from_utf8_lossy(file.name_raw())
            );
            continue;
        };
        let target = out.join(&rel);
        if file.is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| format!("{}: {e}", target.display()))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let to = File::create(&target).map_err(|e| format!("{}: {e}", target.display()))?;
        let mut to = BufWriter::with_capacity(READ_BUFFER, to);
        // Keep read/decryption errors separate from destination write/flush
        // errors so disk-full / permission errors on encrypted zips are not
        // misreported as a wrong password.
        let mut src = Counted(&mut file, &progress.done);
        loop {
            let n = match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    return Err(if encrypted {
                        Failure::Password { tried: true }
                    } else {
                        format!("{}: {e}", rel.display()).into()
                    });
                }
            };
            to.write_all(&buf[..n])
                .map_err(|e| format!("{}: {e}", rel.display()))?;
        }
        to.flush().map_err(|e| format!("{}: {e}", rel.display()))?;
    }
    Ok(())
}

/// Fails before anything is written when the disk `dir` is on clearly lacks
/// room for the `need` bytes an archive unpacks to: it would only fill the
/// disk and fail there. Where free space cannot be read, it goes ahead.
fn room_for(dir: &Path, need: u64) -> Result<(), Failure> {
    // The folder may not be made yet: its disk is its nearest folder's.
    let Some(free) = dir.ancestors().find(|d| d.is_dir()).and_then(free_space) else {
        return Ok(());
    };
    if free >= need {
        return Ok(());
    }
    let gb = |n: u64| n as f64 / 1e9;
    Err(format!(
        "needs {:.1} GB, {:.1} GB free on the disk of {}",
        gb(need),
        gb(free),
        dir.display()
    )
    .into())
}

/// The bytes free to this user on the disk `dir` is on.
#[cfg(unix)]
fn free_space(dir: &Path) -> Option<u64> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let path = CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: a plain C struct, filled by the call; zeroes are its empty value.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is a valid C string and `stat` lives through the call.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    // `u64` on Linux, narrower on other systems.
    #[allow(clippy::useless_conversion)]
    let free = u64::from(stat.f_bavail).saturating_mul(u64::from(stat.f_frsize));
    Some(free)
}

/// The bytes free to this user on the disk `dir` is on.
#[cfg(windows)]
fn free_space(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: `wide` is a NUL-terminated path; the other two outputs may be null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

#[cfg(not(any(unix, windows)))]
fn free_space(_dir: &Path) -> Option<u64> {
    None
}

/// Moves what was unpacked from the hidden folder beside the parts.
fn place(out: &Path, dest: &Path) -> Result<Vec<PathBuf>, String> {
    let mut placed = Vec::new();
    for e in std::fs::read_dir(out).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        let raw = e.file_name().to_string_lossy().into_owned();
        // Never place a top-level entry under our own staging prefix, or the
        // next extraction's `clear_staging` would delete it.
        let name = if raw.starts_with(STAGING) {
            format!("_{raw}")
        } else {
            raw
        };
        let target = paths::unused_name(dest, &name);
        std::fs::rename(e.path(), &target).map_err(|e| format!("{}: {e}", target.display()))?;
        placed.push(target);
    }
    placed.sort();
    Ok(placed)
}

/// Counts the bytes read through it.
struct Counted<'a, R: ?Sized>(&'a mut R, &'a AtomicU64);

impl<R: Read + ?Sized> Read for Counted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

enum Piece {
    /// A file, and where in it the last read left off, so a read that
    /// follows on asks the system for no seek.
    File(File, u64),
    Bytes(Vec<u8>),
}

/// The parts read one after the other as one file, wherever each is: what
/// pieces a file splitter cut are, and a whole archive is one piece of.
/// Bytes of Haul's own can follow them (see [`spanned`]).
struct Joined {
    pieces: Vec<(Piece, u64)>,
    len: u64,
    pos: u64,
}

impl Joined {
    fn open(parts: &[Part]) -> Result<Self, String> {
        let mut pieces = Vec::with_capacity(parts.len());
        for p in parts {
            let f = File::open(&p.path).map_err(|e| format!("{}: {e}", p.path.display()))?;
            let len = f.metadata().map_err(|e| e.to_string())?.len();
            pieces.push((Piece::File(f, 0), len));
        }
        let len = pieces.iter().map(|(_, l)| l).sum();
        Ok(Self {
            pieces,
            len,
            pos: 0,
        })
    }

    fn len(&self) -> u64 {
        self.len
    }

    /// Where piece `n` (a split zip's disk) starts in the whole.
    fn disk_start(&self, n: u64) -> Option<u64> {
        let n = usize::try_from(n).ok()?;
        (n < self.pieces.len()).then(|| self.pieces[..n].iter().map(|(_, l)| l).sum())
    }

    /// Adds `bytes` after everything else.
    fn append(&mut self, bytes: Vec<u8>) {
        let len = bytes.len() as u64;
        self.pieces.push((Piece::Bytes(bytes), len));
        self.len += len;
    }
}

impl Read for Joined {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut start = 0;
        for (piece, len) in &mut self.pieces {
            if self.pos < start + *len {
                let within = self.pos - start;
                let room = (*len - within).min(buf.len() as u64) as usize;
                let n = match piece {
                    Piece::File(f, at) => {
                        if *at != within {
                            f.seek(SeekFrom::Start(within))?;
                        }
                        let n = f.read(&mut buf[..room])?;
                        *at = within + n as u64;
                        n
                    }
                    Piece::Bytes(b) => {
                        let within = within as usize;
                        buf[..room].copy_from_slice(&b[within..within + room]);
                        room
                    }
                };
                self.pos += n as u64;
                return Ok(n);
            }
            start += *len;
        }
        Ok(0)
    }
}

impl Seek for Joined {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos =
            pos.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "before the start"))?;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/archives")
            .join(name)
    }

    /// Copies fixtures into `dir`, each under the name given.
    fn parts_in(dir: &Path, names: &[(&str, &str)]) -> Vec<Part> {
        names
            .iter()
            .map(|(from, to)| {
                let path = dir.join(to);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::copy(fixture(from), &path).unwrap();
                Part {
                    path,
                    name: from.to_string(),
                }
            })
            .collect()
    }

    /// A 7-Zip entry named `../outside.txt` is written nowhere outside the
    /// folder it unpacks into; the rest of the archive is.
    #[test]
    fn a_7z_entry_cannot_leave_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let parts = parts_in(dir.path(), &[("ESC.7z", "dl/sub/ESC.7z")]);
        let progress = Progress::default();
        let out = extract(&parts, &[], &progress).unwrap();
        let sub = dir.path().join("dl/sub");
        assert!(sub.join("inside.txt").exists(), "{:?}", out.placed);
        for place in [sub.join("outside.txt"), dir.path().join("dl/outside.txt")] {
            assert!(!place.exists(), "{} was written", place.display());
        }
    }

    /// An archive that clearly does not fit fails before anything is
    /// written, saying how much it needs; one that fits goes ahead.
    #[test]
    fn an_archive_without_room_fails_first() {
        let dir = tempfile::tempdir().unwrap();
        let not_yet = dir.path().join("not/made/yet");
        assert!(room_for(&not_yet, 1).is_ok());
        let Err(Failure::Other(why)) = room_for(&not_yet, u64::MAX) else {
            panic!("room for everything");
        };
        assert!(why.contains("needs") && why.contains("free"), "{why}");
    }

    /// The files every fixture holds: `Example/video.bin` (60000 bytes)
    /// and `Example/sub/readme.txt`.
    fn assert_example(dir: &Path) {
        assert_eq!(
            std::fs::metadata(dir.join("video.bin")).unwrap().len(),
            60000
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("sub/readme.txt")).unwrap(),
            "hello from haul\n"
        );
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn unpacks_rar_volumes_where_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let names = ["R5.part1.rar", "R5.part2.rar", "R5.part3.rar"];
        let parts = parts_in(dir.path(), &names.map(|n| (n, n)));
        let progress = Progress::default();
        let placed = extract(&parts, &[], &progress).unwrap().placed;
        assert_eq!(placed, [dir.path().join("Example")]);
        assert_example(&dir.path().join("Example"));
        assert_eq!(progress.fraction(), 1.0);
        let mut left = names.map(String::from).to_vec();
        left.push("Example".into());
        left.sort();
        assert_eq!(names_in(dir.path()), left, "no hidden folder stays");
    }

    #[test]
    fn rar_volumes_apart_or_renamed_are_gathered() {
        let dir = tempfile::tempdir().unwrap();
        let parts = parts_in(
            dir.path(),
            &[
                ("R5.part1.rar", "a/R5.part1.rar"),
                ("R5.part2.rar", "b/R5.part2 (1).rar"),
                ("R5.part3.rar", "a/R5.part3.rar"),
            ],
        );
        // Something by the same name is there already, and stays.
        std::fs::create_dir_all(dir.path().join("a/Example")).unwrap();
        let placed = extract(&parts, &[], &Progress::default()).unwrap().placed;
        assert_eq!(placed, [dir.path().join("a/Example (1)")]);
        assert_example(&dir.path().join("a/Example (1)"));
        assert_eq!(
            names_in(&dir.path().join("a/Example")),
            Vec::<String>::new()
        );
    }

    #[test]
    fn unpacks_pieces_of_a_7z_and_a_zip() {
        for set in [
            ["S.7z.001", "S.7z.002", "S.7z.003"],
            ["Z.zip.001", "Z.zip.002", "Z.zip.003"],
        ] {
            let dir = tempfile::tempdir().unwrap();
            // Wherever the pieces went.
            let parts = parts_in(
                dir.path(),
                &[
                    (set[0], set[0]),
                    (set[1], &format!("x/{}", set[1])),
                    (set[2], set[2]),
                ],
            );
            let progress = Progress::default();
            extract(&parts, &[], &progress).unwrap();
            assert_example(&dir.path().join("Example"));
            assert_eq!(progress.fraction(), 1.0, "{set:?}");
        }
    }

    /// `zip -s 64k` of `Example/sub/readme.txt`, `Example/video.bin` (70000
    /// bytes counting 0 to 250 over and over) and `Example/zlast.txt`, which
    /// begins in the second piece; `Z64` is the same made with `-fz`, so
    /// its directory has Zip64 fields.
    #[test]
    fn unpacks_a_zip_split_into_z01_pieces() {
        for name in ["ZS", "Z64"] {
            let dir = tempfile::tempdir().unwrap();
            let (z01, zip) = (format!("{name}.z01"), format!("{name}.zip"));
            // In different folders, as two hosts' would be.
            let parts = parts_in(
                dir.path(),
                &[(&z01, &format!("a/{z01}")), (&zip, &format!("b/{zip}"))],
            );
            let progress = Progress::default();
            extract(&parts, &[], &progress).unwrap();
            let folder = dir.path().join("a/Example");
            let video = std::fs::read(folder.join("video.bin")).unwrap();
            assert_eq!(video.len(), 70000, "{name}");
            assert!(video.iter().enumerate().all(|(i, &b)| b == (i % 251) as u8));
            assert_eq!(
                std::fs::read_to_string(folder.join("sub/readme.txt")).unwrap(),
                "hello from haul\n"
            );
            assert_eq!(
                std::fs::read_to_string(folder.join("zlast.txt")).unwrap(),
                "after the split\n"
            );
            assert_eq!(progress.fraction(), 1.0, "{name}");
        }
    }

    #[test]
    fn joins_pieces_of_a_file_that_is_no_archive() {
        let dir = tempfile::tempdir().unwrap();
        let whole: Vec<u8> = (0..30000u32).map(|i| (i * 7 % 256) as u8).collect();
        let parts: Vec<Part> = whole
            .chunks(12000)
            .enumerate()
            .map(|(i, chunk)| {
                let name = format!("video.mkv.{:03}", i + 1);
                let path = dir.path().join(&name);
                std::fs::write(&path, chunk).unwrap();
                Part { path, name }
            })
            .collect();
        std::fs::write(dir.path().join("video.mkv"), "another").unwrap();
        let progress = Progress::default();
        let placed = extract(&parts, &[], &progress).unwrap().placed;
        assert_eq!(placed, [dir.path().join("video (1).mkv")]);
        assert_eq!(std::fs::read(&placed[0]).unwrap(), whole);
        assert_eq!(progress.fraction(), 1.0);
        assert!(!names_in(dir.path()).iter().any(|n| n.starts_with(STAGING)));
    }

    #[test]
    fn says_why_it_cannot() {
        let dir = tempfile::tempdir().unwrap();
        let parts = parts_in(dir.path(), &[("E.rar", "E.rar")]);
        assert_eq!(
            extract(&parts, &[], &Progress::default()).unwrap_err(),
            Failure::Password { tried: false }
        );

        let parts = parts_in(
            dir.path(),
            &[
                ("R5.part1.rar", "R5.part1.rar"),
                ("R5.part2.rar", "R5.part2.rar"),
            ],
        );
        assert_eq!(
            extract(&parts, &[], &Progress::default())
                .unwrap_err()
                .to_string(),
            "a part is missing"
        );

        // A split zip without its last piece has no directory to read.
        let parts = parts_in(dir.path(), &[("ZS.z01", "ZS.z01")]);
        assert!(extract(&parts, &[], &Progress::default()).is_err());

        let junk = dir.path().join("J.part1.rar");
        std::fs::write(&junk, b"not an archive").unwrap();
        let err = extract(
            &[Part {
                path: junk,
                name: "J.part1.rar".into(),
            }],
            &[],
            &Progress::default(),
        );
        assert_eq!(
            err.unwrap_err().to_string(),
            "not a RAR, 7-Zip or zip archive"
        );
        assert!(
            !names_in(dir.path()).iter().any(|n| n.starts_with(STAGING)),
            "no hidden folder stays"
        );
    }

    /// `Secret/note.txt` and `Secret/data.bin` (20000 bytes counting 0 to
    /// 252 over and over), with the password `open sesame`: RAR with its
    /// files encrypted, 7-Zip with its headers encrypted and without,
    /// ZipCrypto and AES zips. `E.rar` has its headers encrypted, with the
    /// password `Secret`.
    #[test]
    fn opens_an_encrypted_archive_with_the_password_that_fits() {
        let passwords = ["wrong".to_string(), "open sesame".to_string()];
        for name in ["PR.rar", "PH.7z", "PD.7z", "PZ.zip", "PA.zip"] {
            let dir = tempfile::tempdir().unwrap();
            let parts = parts_in(dir.path(), &[(name, name)]);
            let progress = Progress::default();
            let done =
                extract(&parts, &passwords, &progress).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(done.password.as_deref(), Some("open sesame"), "{name}");
            let secret = dir.path().join("Secret");
            assert_eq!(
                std::fs::read_to_string(secret.join("note.txt")).unwrap(),
                "secret stuff\n",
                "{name}"
            );
            let data = std::fs::read(secret.join("data.bin")).unwrap();
            assert!(
                data.len() == 20000 && data.iter().enumerate().all(|(i, &b)| b == (i % 253) as u8),
                "{name}"
            );
            assert_eq!(progress.fraction(), 1.0, "{name}");
            assert_eq!(
                names_in(dir.path()),
                [name, "Secret"],
                "{name}: only what fit"
            );

            // Without the right one, it says which: none given, none fits.
            let parts = parts_in(dir.path(), &[(name, name)]);
            assert_eq!(
                extract(&parts, &[], &Progress::default()).unwrap_err(),
                Failure::Password { tried: false },
                "{name}"
            );
            assert_eq!(
                extract(&parts, &passwords[..1], &Progress::default()).unwrap_err(),
                Failure::Password { tried: true },
                "{name}"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let parts = parts_in(dir.path(), &[("E.rar", "E.rar")]);
        let done = extract(&parts, &["Secret".into()], &Progress::default()).unwrap();
        assert_eq!(done.placed, [dir.path().join("note.txt")]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("note.txt")).unwrap(),
            "secret stuff\n"
        );
    }

    #[test]
    fn unpacks_rar_volumes_renamed_to_dat_or_bin() {
        let dir = tempfile::tempdir().unwrap();
        let parts = parts_in(
            dir.path(),
            &[
                ("R5.part1.rar", "R5.part1.dat"),
                ("R5.part2.rar", "R5.part2.bin"),
                ("R5.part3.rar", "R5.part3.rar"),
            ],
        );
        let progress = Progress::default();
        extract(&parts, &[], &progress).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("Example/sub/readme.txt")).unwrap(),
            "hello from haul\n"
        );
        assert_eq!(progress.fraction(), 1.0);
    }

    #[test]
    fn staging_cleans_up_files_as_well_as_folders() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(format!("{STAGING}file"));
        std::fs::write(&file, b"partial").unwrap();
        drop(Staging(file.clone()));
        assert!(!file.exists(), "a dropped staging file is removed");

        let leftover_file = dir.path().join(format!("{STAGING}leftover-file"));
        let leftover_dir = dir.path().join(format!("{STAGING}leftover-dir"));
        std::fs::write(&leftover_file, b"partial").unwrap();
        std::fs::create_dir_all(&leftover_dir).unwrap();
        clear_staging(dir.path());
        assert!(!leftover_file.exists());
        assert!(!leftover_dir.exists());
    }

    #[test]
    fn enclosed_rejects_windows_unsafe_names() {
        assert_eq!(
            enclosed("Example/sub/readme.txt"),
            Some(PathBuf::from("Example/sub/readme.txt"))
        );
        for bad in [
            "../outside.txt",
            "/abs/file.txt",
            "CON",
            "sub/nul.txt",
            "COM\u{00B9}.bin",
            "file.txt:evil",
            "dir./file.txt",
            "trailing ",
            "bad\u{202e}txt.exe",
            "bad\u{007f}name",
        ] {
            assert_eq!(enclosed(bad), None, "should reject {bad:?}");
        }
    }

    #[test]
    fn place_avoids_staging_prefix_collision() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let dest = dir.path().join("dest");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(out.join(format!("{STAGING}note.txt")), b"keep").unwrap();
        let placed = place(&out, &dest).unwrap();
        assert_eq!(placed.len(), 1);
        clear_staging(&dest);
        assert!(placed[0].exists(), "placed file survived clear_staging");
    }

    #[test]
    fn spanned_zip_rejects_oversized_directory_without_oom() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("bad.zip");
        // Minimal crafted EOCD claiming a 4 GiB central directory inside a 26-byte file.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"PK\x07\x08");
        bytes.extend_from_slice(b"PK\x05\x06");
        bytes.extend_from_slice(&0u16.to_le_bytes()); // disk
        bytes.extend_from_slice(&0u16.to_le_bytes()); // start disk
        bytes.extend_from_slice(&1u16.to_le_bytes()); // entries on disk
        bytes.extend_from_slice(&1u16.to_le_bytes()); // total entries
        bytes.extend_from_slice(&0xffff_ffffu32.to_le_bytes()); // huge dir size
        bytes.extend_from_slice(&0u32.to_le_bytes()); // offset
        bytes.extend_from_slice(&0u16.to_le_bytes()); // comment len
        std::fs::write(&p, &bytes).unwrap();
        let part = Part {
            path: p,
            name: "bad.zip".into(),
        };
        assert!(spanned::unspan(&[part]).is_err());
    }
}
