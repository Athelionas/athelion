//! Maps the torrent's contiguous byte range onto its files on disk.
//!
//! All methods block; call them from `spawn_blocking`.

use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use rustix::fs::{AtFlags, CWD, FallocateFlags, FileType, Mode, OFlags, fallocate, linkat, mkdirat, openat, renameat, statat, unlinkat};
use rustix::io::Errno;

use crate::metainfo::{FileEntry, Metainfo};
use crate::resume::Stamp;

/// Files kept open per torrent, so that not every block opens one.
const MAX_OPEN_FILES: usize = 32;

/// The directory in which files that are not to be downloaded are kept
/// out of sight; see [`aside_path`].
pub const ASIDE_DIR: &str = ".athelion-skipped";

/// Where a file that is not to be downloaded is kept until it is wanted:
/// under [`ASIDE_DIR`] in the torrent's own directory, or beside the file
/// for a torrent of one file. Such a file still holds the ends of the
/// pieces it shares with its neighbours, so it cannot simply be left out.
/// What moves or deletes a torrent's data has to look in both places.
pub fn aside_path(relative: &Path) -> PathBuf {
    let mut parts = relative.components();
    match (parts.next(), parts.as_path()) {
        (Some(top), rest) if !rest.as_os_str().is_empty() => Path::new(top.as_os_str()).join(ASIDE_DIR).join(rest),
        _ => Path::new(ASIDE_DIR).join(relative),
    }
}

/// What was found on disk when the storage was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Presence {
    /// No file held any data.
    Fresh,
    /// Every file existed at exactly its expected length.
    Intact,
    /// Some data existed, but files were missing or shorter than expected.
    Modified,
}

/// The files of one torrent below a root directory, addressed by offset into the torrent's data.
#[derive(Debug)]
pub(crate) struct Storage {
    root: PathBuf,
    files: Vec<FileEntry>,
    open: Mutex<Handles>,
    /// Whether room is set apart for the files that are wanted.
    reserve: bool,
}

/// Open files by index, with whether each is writable, oldest first.
#[derive(Debug, Default)]
struct Handles {
    files: HashMap<usize, (Arc<File>, bool)>,
    order: VecDeque<usize>,
    /// The files that are kept aside, by index; see [`aside_path`].
    aside: Vec<bool>,
}

/// How [`Entry::open`] opens a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Open {
    /// For reading; the file must be there.
    Read,
    /// For reading and writing; the file must be there.
    Write,
    /// For reading and writing; the file is made if it is missing.
    WriteOrCreate,
    /// For reading and writing a file that is made now; one that is
    /// there already is an error.
    CreateNew,
}

/// A place below a root directory, held by its directory and not by its
/// path: every directory on the way was opened in turn without following
/// symbolic links, and what is done through an `Entry` is done in that
/// last directory itself. A link put in the way afterwards leads nowhere,
/// which a path checked first and used later cannot promise.
#[derive(Debug)]
pub struct Entry {
    dir: OwnedFd,
    name: OsString,
    path: PathBuf,
}

/// What an `Entry` names, as far as the callers need it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Found {
    /// Its length in bytes.
    pub len: u64,
    /// When it was last written to: seconds and nanoseconds since 1970.
    pub modified: (i64, u32),
    /// Whether it is a directory.
    pub is_dir: bool,
}

/// Sets the room for a file of `length` bytes apart on the disk. A file
/// system that cannot do that is used as it is.
fn set_apart(place: &Entry, length: u64) -> io::Result<()> {
    match fallocate(place.open(Open::Write)?, FallocateFlags::empty(), 0, length) {
        Ok(()) | Err(Errno::OPNOTSUPP | Errno::NOSYS | Errno::INVAL) => Ok(()),
        Err(error) => Err(io::Error::new(io::Error::from(error).kind(), format!("no room could be set apart for {}: {error}", place.path().display()))),
    }
}

fn link_error(path: &Path) -> io::Error {
    let message = format!("{} is a symbolic link, which is not followed", path.display());
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Opens the directory `name` in `dir` without following a link.
fn step(dir: &OwnedFd, name: &OsStr, path: &Path, create: bool) -> io::Result<OwnedFd> {
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(dir, name, flags, Mode::empty()) {
        Ok(next) => Ok(next),
        Err(Errno::NOENT) if create => {
            match mkdirat(dir, name, Mode::from_raw_mode(0o777)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
            step(dir, name, path, false)
        }
        // With these flags a link is "not a directory".
        Err(Errno::NOTDIR | Errno::LOOP) if is_link(dir, name) => Err(link_error(path)),
        Err(error) => Err(error.into()),
    }
}

fn is_link(dir: &OwnedFd, name: &OsStr) -> bool {
    statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|found| FileType::from_raw_mode(found.st_mode) == FileType::Symlink)
}

fn names(relative: &Path) -> io::Result<Vec<&OsStr>> {
    let name = |part| match part {
        Component::Normal(name) => Ok(name),
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "unsafe path in torrent")),
    };
    relative.components().map(name).collect()
}

/// Joins a path from a torrent onto `root`, refusing symbolic links below
/// `root`: a link there could lead reads, writes and deletions elsewhere.
/// With `create`, missing directories are made on the way; without, what
/// is missing is not looked into further. `root` itself may be a link.
/// The path returned was free of links when it was looked at; to act on
/// it without that proviso, use an [`Entry`].
pub fn resolve(root: &Path, relative: &Path, create: bool) -> io::Result<PathBuf> {
    let names = names(relative)?;
    let mut path = root.to_owned();
    let mut dir = match openat(CWD, root, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()) {
        Ok(dir) => dir,
        Err(Errno::NOENT) if !create => return Ok(root.join(relative)),
        Err(error) => return Err(error.into()),
    };
    for (at, name) in names.iter().enumerate() {
        path.push(name);
        if at + 1 == names.len() && is_link(&dir, name) {
            return Err(link_error(&path));
        }
        dir = match step(&dir, name, &path, create && at + 1 < names.len()) {
            Ok(next) => next,
            // A file at the end, or nothing from here on.
            Err(error) if error.kind() == io::ErrorKind::NotADirectory && at + 1 == names.len() => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        };
    }
    Ok(root.join(relative))
}

impl Entry {
    /// Finds the place `relative` names below `root`, refusing symbolic
    /// links on the way (`root` itself may be one). With `create`, missing
    /// directories are made; without, a missing one is `NotFound`. What
    /// the last name stands for is not looked at here.
    pub fn find(root: &Path, relative: &Path, create: bool) -> io::Result<Entry> {
        let names = names(relative)?;
        let Some((last, directories)) = names.split_last() else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "an empty path"));
        };
        if create {
            std::fs::create_dir_all(root)?;
        }
        let mut dir = openat(CWD, root, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
        let mut path = root.to_owned();
        for name in directories {
            path.push(name);
            dir = step(&dir, name, &path, create)?;
        }
        path.push(last);
        Ok(Entry { dir, name: (*last).to_owned(), path })
    }

    /// The path this entry was found by, for messages.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Another name in the same directory.
    pub fn sibling(&self, name: OsString) -> io::Result<Entry> {
        if names(Path::new(&name))?.len() != 1 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a single name"));
        }
        Ok(Entry { dir: self.dir.try_clone()?, path: self.path.with_file_name(&name), name })
    }

    /// Opens the file as `how` says.
    pub fn open(&self, how: Open) -> io::Result<File> {
        let mut flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | if how == Open::Read { OFlags::RDONLY } else { OFlags::RDWR };
        flags.set(OFlags::CREATE, matches!(how, Open::WriteOrCreate | Open::CreateNew));
        flags.set(OFlags::EXCL, how == Open::CreateNew);
        match openat(&self.dir, &self.name, flags, Mode::from_raw_mode(0o666)) {
            Ok(file) => Ok(File::from(file)),
            Err(Errno::LOOP) => Err(link_error(&self.path)),
            Err(error) => Err(error.into()),
        }
    }

    /// What is there, or `None` for nothing; a symbolic link is an error.
    pub fn found(&self) -> io::Result<Option<Found>> {
        let found = match statat(&self.dir, &self.name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(found) => found,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let kind = FileType::from_raw_mode(found.st_mode);
        if kind == FileType::Symlink {
            return Err(link_error(&self.path));
        }
        Ok(Some(Found { len: found.st_size as u64, modified: (found.st_mtime as i64, found.st_mtime_nsec as u32), is_dir: kind == FileType::Directory }))
    }

    /// Deletes the file (or the symbolic link, never what it points to).
    pub fn remove_file(&self) -> io::Result<()> {
        Ok(unlinkat(&self.dir, &self.name, AtFlags::empty())?)
    }

    /// Deletes the directory if it is empty.
    pub fn remove_dir(&self) -> io::Result<()> {
        Ok(unlinkat(&self.dir, &self.name, AtFlags::REMOVEDIR)?)
    }

    /// Gives what is here the name `to`, replacing what is there.
    pub fn rename(&self, to: &Entry) -> io::Result<()> {
        Ok(renameat(&self.dir, &self.name, &to.dir, &to.name)?)
    }

    /// Gives what is here a second name, `to`; fails if that exists.
    pub fn link(&self, to: &Entry) -> io::Result<()> {
        Ok(linkat(&self.dir, &self.name, &to.dir, &to.name, AtFlags::empty())?)
    }
}

/// Removes the directories above `relative` that are empty, up to the
/// root; one that holds anything is left, and so are those above it.
fn remove_empty_above(root: &Path, relative: &Path) {
    for directory in relative.ancestors().skip(1).filter(|path| !path.as_os_str().is_empty()) {
        match Entry::find(root, directory, false).and_then(|place| place.remove_dir()) {
            Ok(()) => {}
            Err(_) => break,
        }
    }
}

impl Storage {
    /// Creates the directory tree and every file at its final size (sparse),
    /// and reports what was there before. Padding files are not stored. A
    /// file that is longer than expected is somebody else's and is left
    /// alone, which fails the torrent.
    ///
    /// The files numbered in `unwanted` are made out of sight (see
    /// [`aside_path`]) unless they are in their place already, and a file
    /// found out of sight that is wanted now is put in its place.
    #[cfg(test)]
    pub fn open(root: &Path, meta: &Metainfo, unwanted: &[usize]) -> io::Result<(Self, Presence)> {
        Self::open_with(root, meta, unwanted, false)
    }

    /// As [`Storage::open`]. With `reserve`, the room for every file that
    /// is wanted is set apart on the disk at once, so that a disk too
    /// small says so now and not when it is full; a file system that
    /// cannot do that is used as without it.
    pub fn open_with(root: &Path, meta: &Metainfo, unwanted: &[usize], reserve: bool) -> io::Result<(Self, Presence)> {
        std::fs::create_dir_all(root)?;
        let (mut any_data, mut all_exact) = (false, true);
        // A torrent that uses the name itself keeps everything in place:
        // two of its files could otherwise come to lie on one another.
        let named = |entry: &FileEntry| entry.path.components().any(|part| part.as_os_str() == ASIDE_DIR);
        let may_set_aside = !meta.files.iter().any(named);
        let mut aside = vec![false; meta.files.len()];
        for (index, entry) in meta.files.iter().enumerate().filter(|(_, entry)| !entry.padding) {
            let mut place = Entry::find(root, &entry.path, true)?;
            if may_set_aside && place.found()?.is_none() {
                let hidden = aside_path(&entry.path);
                if unwanted.contains(&index) {
                    place = Entry::find(root, &hidden, true)?;
                    aside[index] = true;
                } else if let Ok(kept) = Entry::find(root, &hidden, false)
                    && kept.found()?.is_some_and(|found| !found.is_dir)
                {
                    kept.rename(&place)?;
                    remove_empty_above(root, &hidden);
                }
            }
            let found = place.found()?;
            // (Said here, and not left to the opening of the file: the
            // size of a directory depends on the file system.)
            if found.as_ref().is_some_and(|found| found.is_dir) {
                let message = format!("a directory lies where a file belongs, at {}", place.path().display());
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, message));
            }
            let before = found.map(|found| found.len);
            if before.is_some_and(|len| len > entry.length) {
                let message = format!("a larger file already exists at {}", place.path().display());
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, message));
            }
            any_data |= before.is_some_and(|len| len > 0);
            all_exact &= before == Some(entry.length);
            if before != Some(entry.length) {
                place.open(Open::WriteOrCreate)?.set_len(entry.length)?;
            }
            if reserve && entry.length > 0 && !unwanted.contains(&index) {
                set_apart(&place, entry.length)?;
            }
        }
        let presence = match (all_exact, any_data) {
            (true, _) => Presence::Intact,
            (false, true) => Presence::Modified,
            (false, false) => Presence::Fresh,
        };
        let open = Mutex::new(Handles { aside, ..Handles::default() });
        Ok((Storage { root: root.to_owned(), files: meta.files.clone(), open, reserve }, presence))
    }

    /// Puts a file that was kept out of sight in its place, because it is
    /// wanted now. Without effect for any other file.
    pub fn bring_out(&self, index: usize) -> io::Result<()> {
        // Held throughout, so that nothing opens the file by the name it
        // is just losing; what has it open already keeps it.
        let mut open = self.open.lock().expect("file handle lock");
        if !open.aside.get(index).copied().unwrap_or(false) {
            return Ok(());
        }
        let hidden = aside_path(&self.files[index].path);
        let place = Entry::find(&self.root, &self.files[index].path, true)?;
        if place.found()?.is_some() {
            let message = format!("{} is in the way", place.path().display());
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, message));
        }
        Entry::find(&self.root, &hidden, false)?.rename(&place)?;
        open.aside[index] = false;
        remove_empty_above(&self.root, &hidden);
        // Wanted now, it has its room like the files wanted from the start.
        if self.reserve && self.files[index].length > 0 {
            set_apart(&place, self.files[index].length)?;
        }
        Ok(())
    }

    /// Where the file numbered `index` is now, below the root.
    fn relative(&self, index: usize, aside: &[bool]) -> PathBuf {
        match aside.get(index) {
            Some(true) => aside_path(&self.files[index].path),
            _ => self.files[index].path.clone(),
        }
    }

    /// The length and modification time of every stored file, to tell
    /// later whether one was changed.
    pub fn stamps(&self) -> io::Result<Vec<Stamp>> {
        let aside = self.open.lock().expect("file handle lock").aside.clone();
        let stored = self.files.iter().enumerate().filter(|(_, entry)| !entry.padding);
        stored
            .map(|(index, _)| {
                let Some(found) = Entry::find(&self.root, &self.relative(index, &aside), false)?.found()? else {
                    return Err(io::ErrorKind::NotFound.into());
                };
                Ok((found.len, found.modified.0, found.modified.1))
            })
            .collect()
    }

    /// Writes `data` at `offset` of the torrent's data, across file boundaries where needed. Fails with
    /// `UnexpectedEof` if the range reaches beyond the torrent.
    pub fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        for (index, file_offset, range) in self.segments(offset, data.len())? {
            // Padding is not stored; it is zero by definition.
            if !self.files[index].padding {
                self.handle(index, true)?.write_all_at(&data[range], file_offset)?;
            }
        }
        Ok(())
    }

    /// Fills `buf` from `offset` of the torrent's data, across file boundaries where needed; padding files read as
    /// zeros. Fails with `UnexpectedEof` if the range reaches beyond the torrent.
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        for (index, file_offset, range) in self.segments(offset, buf.len())? {
            if self.files[index].padding {
                buf[range].fill(0);
            } else {
                self.handle(index, false)?.read_exact_at(&mut buf[range], file_offset)?;
            }
        }
        Ok(())
    }

    /// The parts of `offset..offset + len` by file: the file's index, the
    /// offset within it and the matching range of the caller's buffer.
    fn segments(&self, offset: u64, len: usize) -> io::Result<Vec<(usize, u64, Range<usize>)>> {
        let end = offset + len as u64;
        let first = self.files.partition_point(|f| f.offset + f.length <= offset);
        let mut segments = Vec::new();
        let mut done = 0usize;
        for (index, entry) in self.files.iter().enumerate().skip(first) {
            if entry.offset >= end {
                break;
            }
            let start = offset.max(entry.offset);
            let stop = end.min(entry.offset + entry.length);
            if start == stop {
                continue;
            }
            let n = (stop - start) as usize;
            segments.push((index, start - entry.offset, done..done + n));
            done += n;
        }
        if done != len {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "range exceeds the torrent"));
        }
        Ok(segments)
    }

    /// An open handle for a file, from the cache where possible. Files are
    /// opened for writing only when needed, so that seeding works from
    /// read-only media.
    fn handle(&self, index: usize, write: bool) -> io::Result<Arc<File>> {
        let mut open = self.open.lock().expect("file handle lock");
        if let Some((file, writable)) = open.files.get(&index)
            && (*writable || !write)
        {
            return Ok(file.clone());
        }
        let file = Arc::new(Entry::find(&self.root, &self.relative(index, &open.aside), false)?.open(if write { Open::Write } else { Open::Read })?);
        if open.files.insert(index, (file.clone(), write)).is_none() {
            open.order.push_back(index);
            if open.order.len() > MAX_OPEN_FILES
                && let Some(oldest) = open.order.pop_front()
            {
                open.files.remove(&oldest);
            }
        }
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(lengths: &[u64]) -> Metainfo {
        let mut offset = 0;
        let files = lengths
            .iter()
            .enumerate()
            .map(|(i, &length)| {
                let entry = FileEntry { path: format!("t/f{i}").into(), length, offset, padding: false, origin: None };
                offset += length;
                entry
            })
            .collect();
        Metainfo {
            info_hash: [0; 20],
            name: "t".into(),
            piece_length: 16,
            pieces: crate::metainfo::Pieces::V1(Vec::new()),
            hashes: crate::InfoHashes::v1([0; 20]),
            twin: None,
            files,
            total_length: offset,
            trackers: Vec::new(),
            web_seeds: Vec::new(),
            private: false,
            comment: None,
            info: Vec::new().into(),
            created_by: None,
            creation_date: None,
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("athelion-storage-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_file_that_is_not_wanted_is_kept_out_of_sight_until_it_is() {
        let dir = temp_dir("aside");
        let layout = meta(&[10, 5, 20]);
        assert_eq!(aside_path(Path::new("t/sub/f")), Path::new("t/.athelion-skipped/sub/f"));
        assert_eq!(aside_path(Path::new("single")), Path::new(".athelion-skipped/single"));

        // The second file is not wanted: it is not in its place, and the
        // data it shares with its neighbours is read and written all the same.
        let (storage, presence) = Storage::open(&dir, &layout, &[1]).unwrap();
        assert_eq!(presence, Presence::Fresh);
        let data: Vec<u8> = (0..35).collect();
        storage.write(0, &data).unwrap();
        assert!(!dir.join("t/f1").exists());
        assert_eq!(std::fs::read(dir.join("t/.athelion-skipped/f1")).unwrap(), &data[10..15]);
        let mut buf = [0u8; 35];
        storage.read(0, &mut buf).unwrap();
        assert_eq!(buf[..], data[..]);
        let stamps = storage.stamps().unwrap();

        // Opened again the same way, everything is as it was left.
        drop(storage);
        let (storage, presence) = Storage::open(&dir, &layout, &[1]).unwrap();
        assert_eq!((presence, storage.stamps().unwrap()), (Presence::Intact, stamps.clone()));

        // Wanted while it runs: the file goes to its place with what it
        // holds, the hidden directory goes, and nothing else changed.
        storage.bring_out(0).unwrap();
        storage.bring_out(1).unwrap();
        assert_eq!(std::fs::read(dir.join("t/f1")).unwrap(), &data[10..15]);
        assert!(!dir.join("t/.athelion-skipped").exists());
        storage.read(0, &mut buf).unwrap();
        assert_eq!((&buf[..], storage.stamps().unwrap()), (&data[..], stamps.clone()));
        storage.write(12, &[99]).unwrap();
        assert_eq!(std::fs::read(dir.join("t/f1")).unwrap()[2], 99);

        // Not wanted again, it stays where it is; and a file that is
        // wanted when the torrent starts is brought out then.
        drop(storage);
        let (_, presence) = Storage::open(&dir, &layout, &[1, 2]).unwrap();
        assert_eq!(presence, Presence::Intact);
        assert!(dir.join("t/f1").exists() && dir.join("t/f2").exists() && !dir.join("t/.athelion-skipped").exists());
        std::fs::remove_dir_all(&dir).unwrap();
        let (storage, _) = Storage::open(&dir, &layout, &[2]).unwrap();
        storage.write(0, &data).unwrap();
        drop(storage);
        assert!(!dir.join("t/f2").exists());
        let (storage, presence) = Storage::open(&dir, &layout, &[]).unwrap();
        assert_eq!(presence, Presence::Intact);
        assert_eq!(std::fs::read(dir.join("t/f2")).unwrap(), &data[15..]);
        assert!(!dir.join("t/.athelion-skipped").exists());
        storage.read(0, &mut buf).unwrap();
        assert_eq!(buf[..], data[..]);

        // A torrent that uses the directory's name itself keeps all in place.
        let mut odd = meta(&[10, 5]);
        odd.files[1].path = "t/.athelion-skipped/f0".into();
        let other = temp_dir("aside-odd");
        Storage::open(&other, &odd, &[0]).unwrap();
        assert!(other.join("t/f0").exists());
        for dir in [dir, other] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn reads_and_writes_across_file_boundaries() {
        let dir = temp_dir("span");
        let (storage, presence) = Storage::open(&dir, &meta(&[10, 0, 5, 20]), &[]).unwrap();
        assert_eq!(presence, Presence::Fresh);

        let data: Vec<u8> = (0..35).collect();
        storage.write(0, &data).unwrap();
        assert_eq!(std::fs::read(dir.join("t/f0")).unwrap(), &data[..10]);
        assert_eq!(std::fs::read(dir.join("t/f1")).unwrap(), b"");
        assert_eq!(std::fs::read(dir.join("t/f2")).unwrap(), &data[10..15]);
        assert_eq!(std::fs::read(dir.join("t/f3")).unwrap(), &data[15..]);

        let mut buf = [0u8; 12];
        storage.read(7, &mut buf).unwrap();
        assert_eq!(buf, data[7..19]);

        assert!(storage.read(30, &mut buf).is_err(), "read past the end");
        assert_eq!(Storage::open(&dir, &meta(&[10, 0, 5, 20]), &[]).unwrap().1, Presence::Intact);
        std::fs::remove_file(dir.join("t/f2")).unwrap();
        assert_eq!(Storage::open(&dir, &meta(&[10, 0, 5, 20]), &[]).unwrap().1, Presence::Modified);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sets_room_apart_for_the_files_that_are_wanted() {
        use std::os::unix::fs::MetadataExt;
        let dir = temp_dir("reserve");
        let layout = meta(&[300_000, 300_000]);
        Storage::open_with(&dir, &layout, &[1], true).unwrap();
        let blocks = |index: usize, aside: bool| {
            let path = if aside { aside_path(&layout.files[index].path) } else { layout.files[index].path.clone() };
            std::fs::metadata(dir.join(path)).unwrap().blocks() * 512
        };
        // Where the file system can do it, the wanted file has its room
        // and the other has none; elsewhere neither has.
        let (wanted, other) = (blocks(0, false), blocks(1, true));
        assert!(wanted >= 300_000 || wanted == other, "{wanted} {other}");
        assert!(other < 300_000);
        // Asking again changes nothing.
        let (storage, presence) = Storage::open_with(&dir, &layout, &[1], true).unwrap();
        assert_eq!(presence, Presence::Intact);
        // A file that is wanted later has its room when it is brought out.
        storage.bring_out(1).unwrap();
        let later = blocks(1, false);
        assert!(later >= 300_000 || later == wanted, "{later} {wanted}");
        // Without the setting it has none.
        let plain = temp_dir("reserve-not");
        let (storage, _) = Storage::open_with(&plain, &layout, &[1], false).unwrap();
        storage.bring_out(1).unwrap();
        assert!(std::fs::metadata(plain.join(&layout.files[1].path)).unwrap().blocks() * 512 < 300_000);
        std::fs::remove_dir_all(plain).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn padding_is_not_stored_and_reads_as_zero() {
        let dir = temp_dir("padding");
        let mut meta = meta(&[10, 6, 16]);
        meta.files[1].padding = true;
        let (storage, _) = Storage::open(&dir, &meta, &[]).unwrap();
        storage.write(0, &[7u8; 32]).unwrap();
        assert!(!dir.join("t/f1").exists());
        let mut buf = [1u8; 32];
        storage.read(0, &mut buf).unwrap();
        assert_eq!(buf[..10], [7; 10]);
        assert_eq!(buf[10..16], [0; 6]);
        assert_eq!(buf[16..], [7; 16]);
        assert_eq!(Storage::open(&dir, &meta, &[]).unwrap().1, Presence::Intact);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_link_put_in_the_way_after_the_check_leads_nowhere() {
        let dir = temp_dir("swap");
        let outside = temp_dir("swap-outside");
        std::fs::create_dir_all(dir.join("t")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("f"), b"theirs").unwrap();

        // The place is found; then the directory is moved aside and a
        // link to somewhere else takes its name.
        let place = Entry::find(&dir, Path::new("t/f"), false).unwrap();
        std::fs::rename(dir.join("t"), dir.join("moved")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("t")).unwrap();

        // What is done through the place is done in the directory found.
        assert_eq!(place.found().unwrap(), None);
        place.open(Open::WriteOrCreate).unwrap().write_all_at(b"ours", 0).unwrap();
        assert_eq!(std::fs::read(dir.join("moved/f")).unwrap(), b"ours");
        assert_eq!(std::fs::read(outside.join("f")).unwrap(), b"theirs", "untouched behind the link");
        place.remove_file().unwrap();
        assert!(outside.join("f").exists() && !dir.join("moved/f").exists());
        // Looked for again, the link is seen and refused.
        assert!(Entry::find(&dir, Path::new("t/f"), false).unwrap_err().to_string().contains("symbolic link"));

        // A link in the place of the file itself is not opened, and
        // deleting it deletes the link.
        std::os::unix::fs::symlink(outside.join("f"), dir.join("moved/f")).unwrap();
        let place = Entry::find(&dir, Path::new("moved/f"), false).unwrap();
        assert!(place.open(Open::Read).unwrap_err().to_string().contains("symbolic link"));
        assert!(place.found().is_err());
        place.remove_file().unwrap();
        assert!(outside.join("f").exists());
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn refuses_symbolic_links_and_larger_files() {
        let dir = temp_dir("links");
        let outside = temp_dir("links-outside");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // A directory of the torrent that is a link to somewhere else.
        std::os::unix::fs::symlink(&outside, dir.join("t")).unwrap();
        let error = Storage::open(&dir, &meta(&[10]), &[]).unwrap_err();
        assert!(error.to_string().contains("symbolic link"), "{error}");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "nothing was created behind the link");
        std::fs::remove_file(dir.join("t")).unwrap();

        // A file of the torrent that is a link.
        std::fs::create_dir(dir.join("t")).unwrap();
        std::fs::write(outside.join("target"), b"precious").unwrap();
        std::os::unix::fs::symlink(outside.join("target"), dir.join("t/f0")).unwrap();
        assert!(Storage::open(&dir, &meta(&[4]), &[]).is_err());
        assert_eq!(std::fs::read(outside.join("target")).unwrap(), b"precious");
        std::fs::remove_file(dir.join("t/f0")).unwrap();

        // A link that appears after the torrent was opened.
        let (storage, _) = Storage::open(&dir, &meta(&[4]), &[]).unwrap();
        std::fs::remove_file(dir.join("t/f0")).unwrap();
        std::os::unix::fs::symlink(outside.join("target"), dir.join("t/f0")).unwrap();
        assert!(storage.write(0, b"oops").is_err());
        assert_eq!(std::fs::read(outside.join("target")).unwrap(), b"precious");
        std::fs::remove_file(dir.join("t/f0")).unwrap();

        // A longer file at the same path belongs to somebody else.
        std::fs::write(dir.join("t/f0"), b"longer than four bytes").unwrap();
        let error = Storage::open(&dir, &meta(&[4]), &[]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(dir.join("t/f0")).unwrap(), b"longer than four bytes");

        assert!(resolve(&dir, Path::new("../escape"), false).is_err());
        for dir in [dir, outside] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn keeps_a_bounded_number_of_files_open() {
        let dir = temp_dir("handles");
        let lengths = vec![4u64; MAX_OPEN_FILES + 8];
        let (storage, _) = Storage::open(&dir, &meta(&lengths), &[]).unwrap();
        let data: Vec<u8> = (0..lengths.len() as u32 * 4).map(|n| n as u8).collect();
        storage.write(0, &data).unwrap();
        assert_eq!(storage.open.lock().unwrap().files.len(), MAX_OPEN_FILES);
        // Files read first are opened read-only and reopened for writing.
        let (storage, _) = Storage::open(&dir, &meta(&lengths), &[]).unwrap();
        let mut buf = vec![0u8; data.len()];
        storage.read(0, &mut buf).unwrap();
        assert_eq!(buf, data);
        storage.write(4, b"abcd").unwrap();
        storage.read(0, &mut buf).unwrap();
        assert_eq!(buf[..12], [&data[..4], b"abcd", &data[8..12]].concat());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
