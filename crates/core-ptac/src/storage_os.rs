// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Anchored namespace admission. Database identities are inspected using metadata only
//! while SQLite is live: closing an independently opened main-file descriptor can drop
//! SQLite's POSIX locks. Only the separate lease and directories retain OS handles.
use crate::{
    APPLICATION_ID, Error, MAX_DATABASE_BYTES, MAX_JOURNAL_BYTES, MAX_SCRATCH_BYTES,
    MAX_SCRATCH_ENTRIES, Result, SCHEMA_VERSION, invalid,
};
use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
};

#[cfg(unix)]
use std::os::{
    fd::{AsRawFd, FromRawFd},
    unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
};

#[cfg(windows)]
use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};

#[cfg(windows)]
mod win32 {
    use super::*;
    use windows_sys::Win32::{
        Foundation::{FILETIME, HANDLE},
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, GetFileInformationByHandle, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        },
    };

    pub(super) const ERROR_LOCK_VIOLATION: i32 = 33;

    pub(super) struct WinFileInfo {
        pub identity: Identity,
        pub attributes: u32,
        pub links: u32,
    }

    pub(super) fn file_info(file: &File) -> Result<WinFileInfo> {
        let mut info = BY_HANDLE_FILE_INFORMATION {
            dwFileAttributes: 0,
            ftCreationTime: FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            },
            ftLastAccessTime: FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            },
            ftLastWriteTime: FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            },
            dwVolumeSerialNumber: 0,
            nFileSizeHigh: 0,
            nFileSizeLow: 0,
            nNumberOfLinks: 0,
            nFileIndexHigh: 0,
            nFileIndexLow: 0,
        };
        // SAFETY: `file` holds a live OS handle and `info` is a valid mutable
        // stack-allocated Win32 output struct borrowed only for this call.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let file_index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
        Ok(WinFileInfo {
            identity: Identity {
                volume_serial: info.dwVolumeSerialNumber,
                file_index,
            },
            attributes: info.dwFileAttributes,
            links: info.nNumberOfLinks,
        })
    }

    /// Open a minimal metadata-only handle (`access_mode(0)`) without following
    /// symlinks/junctions and with full sharing so live SQLite handles are never blocked.
    pub(super) fn path_info(path: &Path) -> Result<WinFileInfo> {
        let file = OpenOptions::new()
            .access_mode(0)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        file_info(&file)
    }

    /// Open a directory ancestor without following reparse points and without
    /// delete sharing, preventing directory renames or substitutions while held.
    pub(super) fn hold_directory(path: &Path) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let meta = file.metadata()?;
        let info = file_info(&file)?;
        if !meta.is_dir()
            || meta.file_type().is_symlink()
            || (info.attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        {
            return Err(invalid("attached path ancestor cannot be a reparse point"));
        }
        Ok(file)
    }

    pub(super) fn is_reparse(attributes: u32) -> bool {
        (attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }

    pub(super) fn open_no_reparse_flags() -> u32 {
        FILE_FLAG_OPEN_REPARSE_POINT
    }

    pub(super) fn read_share_flags() -> u32 {
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
    }

    /// Atomically move `source` to `target` on the same volume, failing with
    /// `AlreadyExists` if `target` exists (`MOVEFILE_REPLACE_EXISTING` omitted).
    pub(super) fn move_exclusive(source: &Path, target: &Path) -> Result<()> {
        let mut src: Vec<u16> = source.as_os_str().encode_wide().collect();
        if src.contains(&0) {
            return Err(invalid("NUL in stage path"));
        }
        src.push(0);
        let mut dst: Vec<u16> = target.as_os_str().encode_wide().collect();
        if dst.contains(&0) {
            return Err(invalid("NUL in destination path"));
        }
        dst.push(0);
        // SAFETY: `src` and `dst` are valid NUL-terminated UTF-16 buffers live
        // for the duration of the synchronous Win32 call.
        let ok = unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), MOVEFILE_WRITE_THROUGH) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(windows)]
    volume_serial: u32,
    #[cfg(windows)]
    file_index: u64,
}

impl Identity {
    #[cfg(unix)]
    pub fn of(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    pub fn of_file(file: &File) -> Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self::of(&file.metadata()?))
        }
        #[cfg(windows)]
        {
            Ok(win32::file_info(file)?.identity)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = file;
            Err(Error::Unsupported(
                "guarded PTAC filesystem identity is not qualified on this platform".into(),
            ))
        }
    }

    pub fn of_path(path: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self::of(&fs::symlink_metadata(path)?))
        }
        #[cfg(windows)]
        {
            Ok(win32::path_info(path)?.identity)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            Err(Error::Unsupported(
                "guarded PTAC filesystem identity is not qualified on this platform".into(),
            ))
        }
    }
}

#[derive(Debug)]
pub(crate) struct Parent {
    path: PathBuf,
    chain: Vec<(PathBuf, File)>,
}

impl Parent {
    pub fn open(path: &Path) -> Result<Arc<Self>> {
        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            Err(Error::Unsupported(
                "guarded PTAC filesystem access is not qualified on this platform".into(),
            ))
        }
        #[cfg(windows)]
        {
            let absolute = if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir()?.join(path)
            };
            let mut root = PathBuf::new();
            let mut has_prefix = false;
            let mut has_root = false;
            let mut normals: Vec<&std::ffi::OsStr> = Vec::new();
            for component in absolute.components() {
                match component {
                    Component::Prefix(prefix) => {
                        root.push(prefix.as_os_str());
                        has_prefix = true;
                    }
                    Component::RootDir => {
                        root.push(component.as_os_str());
                        has_root = true;
                    }
                    Component::CurDir => {}
                    Component::ParentDir => {
                        normals.pop();
                    }
                    Component::Normal(name) => normals.push(name),
                }
            }
            if !has_prefix || !has_root {
                return Err(invalid("invalid Windows native path prefix"));
            }
            let mut traversed = root.clone();
            let mut chain = Vec::with_capacity(normals.len() + 1);
            chain.push((traversed.clone(), win32::hold_directory(&traversed)?));
            for name in normals {
                traversed.push(name);
                chain.push((traversed.clone(), win32::hold_directory(&traversed)?));
            }
            Ok(Arc::new(Self {
                path: traversed,
                chain,
            }))
        }
        #[cfg(unix)]
        {
            let absolute = if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir()?.join(path)
            };
            let mut normalized = PathBuf::from("/");
            for component in absolute.components() {
                match component {
                    Component::Normal(name) => normalized.push(name),
                    Component::ParentDir => {
                        normalized.pop();
                    }
                    Component::RootDir | Component::CurDir => (),
                    Component::Prefix(_) => return Err(invalid("invalid native path prefix")),
                }
            }
            let root = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open("/")?;
            let mut chain = vec![(PathBuf::from("/"), root)];
            let mut traversed = PathBuf::from("/");
            for component in normalized.components() {
                let Component::Normal(name) = component else {
                    continue;
                };
                let name =
                    std::ffi::CString::new(name.as_bytes()).map_err(|_| invalid("NUL in path"))?;
                let descriptor = unsafe {
                    libc::openat(
                        chain.last().expect("root ancestor").1.as_raw_fd(),
                        name.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if descriptor < 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                let directory = unsafe { File::from_raw_fd(descriptor) };
                traversed.push(component.as_os_str());
                chain.push((traversed.clone(), directory));
            }
            Ok(Arc::new(Self {
                path: normalized,
                chain,
            }))
        }
    }
    pub fn check(&self) -> Result<()> {
        for (path, handle) in &self.chain {
            let metadata = fs::symlink_metadata(path)?;
            #[cfg(windows)]
            let reparse = win32::is_reparse(win32::path_info(path)?.attributes);
            #[cfg(not(windows))]
            let reparse = false;
            if !metadata.is_dir()
                || metadata.file_type().is_symlink()
                || reparse
                || Identity::of_path(path)? != Identity::of_file(handle)?
            {
                return Err(invalid("attached path ancestor was substituted"));
            }
        }
        Ok(())
    }
    pub fn sync(&self) -> Result<()> {
        self.check()?;
        #[cfg(unix)]
        self.chain
            .last()
            .ok_or_else(|| invalid("missing parent handle"))?
            .1
            .sync_all()?;
        Ok(())
    }
    pub fn lease(&self, name: &std::ffi::OsStr) -> Result<File> {
        self.check()?;
        let path = self.path.join(name);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        #[cfg(windows)]
        options.custom_flags(win32::open_no_reparse_flags());
        let file = options.open(&path)?;
        let handle_id = regular_file(&file, 4096)?;
        if Identity::of_path(&path)? != handle_id {
            return Err(invalid("writer lease was substituted"));
        }
        fs2::FileExt::try_lock_exclusive(&file).map_err(|error| {
            #[cfg(windows)]
            let locked = error.kind() == std::io::ErrorKind::WouldBlock
                || error.raw_os_error() == Some(win32::ERROR_LOCK_VIOLATION);
            #[cfg(not(windows))]
            let locked = error.kind() == std::io::ErrorKind::WouldBlock;
            if locked { Error::Locked } else { error.into() }
        })?;
        Ok(file)
    }
}

fn regular_metadata(metadata: &Metadata, maximum: u64) -> Result<()> {
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(invalid("expected regular non-symlink file"));
    }
    #[cfg(unix)]
    if metadata.nlink() != 1 {
        return Err(invalid("hard-linked PTAC file/sidecar is forbidden"));
    }
    if metadata.len() > maximum {
        return Err(crate::limit("physical file/sidecar bytes"));
    }
    Ok(())
}

fn regular_file(file: &File, maximum: u64) -> Result<Identity> {
    let metadata = file.metadata()?;
    regular_metadata(&metadata, maximum)?;
    #[cfg(unix)]
    {
        Ok(Identity::of(&metadata))
    }
    #[cfg(windows)]
    {
        let info = win32::file_info(file)?;
        if win32::is_reparse(info.attributes) {
            return Err(invalid("expected regular non-symlink file"));
        }
        if info.links != 1 {
            return Err(invalid("hard-linked PTAC file/sidecar is forbidden"));
        }
        Ok(info.identity)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Err(Error::Unsupported(
            "guarded PTAC filesystem access is not qualified on this platform".into(),
        ))
    }
}

fn regular_path(path: &Path, metadata: &Metadata, maximum: u64) -> Result<Identity> {
    regular_metadata(metadata, maximum)?;
    #[cfg(unix)]
    {
        let _ = path;
        Ok(Identity::of(metadata))
    }
    #[cfg(windows)]
    {
        let info = win32::path_info(path)?;
        if win32::is_reparse(info.attributes) {
            return Err(invalid("expected regular non-symlink file"));
        }
        if info.links != 1 {
            return Err(invalid("hard-linked PTAC file/sidecar is forbidden"));
        }
        Ok(info.identity)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(Error::Unsupported(
            "guarded PTAC filesystem access is not qualified on this platform".into(),
        ))
    }
}

#[derive(Debug)]
pub(crate) struct Location {
    pub parent: Arc<Parent>,
    pub path: PathBuf,
    pub journal: PathBuf,
    identity: Mutex<Option<Identity>>,
    journal_identity: Mutex<Option<Identity>>,
    pub readers: std::sync::atomic::AtomicUsize,
}

static ATTACHMENTS: OnceLock<Mutex<BTreeMap<PathBuf, Weak<Location>>>> = OnceLock::new();

impl Location {
    pub fn matches_path(&self, path: &Path) -> Result<bool> {
        let Some(name) = path.file_name() else {
            return Ok(false);
        };
        let parent = Parent::open(
            path.parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        let same = parent.path.join(name) == self.path;
        if same {
            self.check(false)?;
        }
        Ok(same)
    }
    pub fn attach(path: &Path, creating: bool) -> Result<Arc<Self>> {
        let name = path
            .file_name()
            .ok_or_else(|| invalid("project path needs a filename"))?;
        let parent = Parent::open(
            path.parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        let path = parent.path.join(name);
        let mut registry = ATTACHMENTS
            .get_or_init(Default::default)
            .lock()
            .map_err(|_| invalid("attachment registry poisoned"))?;
        registry.retain(|_, value| value.strong_count() != 0);
        if let Some(existing) = registry.get(&path).and_then(Weak::upgrade) {
            if creating {
                return Err(Error::Conflict);
            }
            existing.check(false)?;
            return Ok(existing);
        }
        let journal = companion(&path, "-journal");
        let location = Arc::new(Self {
            parent,
            path: path.clone(),
            journal,
            identity: Mutex::new(None),
            journal_identity: Mutex::new(None),
            readers: 0.into(),
        });
        if creating {
            if fs::symlink_metadata(&path).is_ok() {
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
            }
        } else {
            location.check(false)?;
            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            #[cfg(windows)]
            options
                .share_mode(win32::read_share_flags())
                .custom_flags(win32::open_no_reparse_flags());
            let mut file = options.open(&path)?;
            let mut header = [0u8; 100];
            file.read_exact(&mut header)?;
            if &header[..16] != b"SQLite format 3\0"
                || u16::from_be_bytes(header[16..18].try_into().unwrap()) != 4096
                || header[18] != 1
                || header[19] != 1
                || u32::from_be_bytes(header[60..64].try_into().unwrap()) != SCHEMA_VERSION
                || u32::from_be_bytes(header[68..72].try_into().unwrap()) != APPLICATION_ID
            {
                return Err(Error::Unsupported(
                    "not the current Spiling PTAC container".into(),
                ));
            }
            if Some(Identity::of_file(&file)?)
                != *location
                    .identity
                    .lock()
                    .map_err(|_| invalid("identity poisoned"))?
            {
                return Err(invalid("file substituted during preflight"));
            }
        }
        for suffix in ["-wal", "-shm"] {
            if fs::symlink_metadata(companion(&path, suffix)).is_ok() {
                return Err(Error::Unsupported("WAL/SHM sidecars are forbidden".into()));
            }
        }
        location.check_journal(true)?;
        registry.insert(path, Arc::downgrade(&location));
        Ok(location)
    }
    pub fn check(&self, missing: bool) -> Result<()> {
        self.parent.check()?;
        match fs::symlink_metadata(&self.path) {
            Ok(metadata) => {
                let actual = regular_path(&self.path, &metadata, MAX_DATABASE_BYTES)?;
                let mut identity = self
                    .identity
                    .lock()
                    .map_err(|_| invalid("identity poisoned"))?;
                if identity
                    .as_ref()
                    .is_some_and(|expected| expected != &actual)
                {
                    return Err(invalid("attached database was substituted"));
                }
                *identity = Some(actual);
                Ok(())
            }
            Err(error) if missing && error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
    pub fn check_journal(&self, missing: bool) -> Result<()> {
        self.parent.check()?;
        match fs::symlink_metadata(&self.journal) {
            Ok(metadata) => {
                let actual = regular_path(&self.journal, &metadata, MAX_JOURNAL_BYTES)?;
                let mut identity = self
                    .journal_identity
                    .lock()
                    .map_err(|_| invalid("journal identity poisoned"))?;
                if identity
                    .as_ref()
                    .is_some_and(|expected| expected != &actual)
                {
                    return Err(invalid("journal was substituted"));
                }
                *identity = Some(actual);
                Ok(())
            }
            Err(error) if missing && error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
    pub fn journal_deleted(&self) {
        if let Ok(mut identity) = self.journal_identity.lock() {
            *identity = None;
        }
    }
    pub fn journal_absent(&self) -> bool {
        self.parent.check().is_ok()
            && fs::symlink_metadata(&self.journal)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    }
    pub fn writer_lease(&self) -> Result<File> {
        let name = self
            .path
            .file_name()
            .ok_or_else(|| invalid("missing filename"))?;
        let mut lease = name.to_os_string();
        lease.push(".lock");
        self.parent.lease(&lease)
    }
    pub fn check_lease(&self, lease: &File) -> Result<()> {
        let lease_path = companion(&self.path, ".lock");
        let metadata = fs::symlink_metadata(&lease_path)?;
        let path_id = regular_path(&lease_path, &metadata, 4096)?;
        if path_id != Identity::of_file(lease)? {
            return Err(invalid("writer lease was substituted"));
        }
        Ok(())
    }
    pub fn admit_journal(&self) -> Result<()> {
        self.check_journal(true)?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        #[cfg(windows)]
        options
            .share_mode(win32::read_share_flags())
            .custom_flags(win32::open_no_reparse_flags());
        let mut file = match options.open(&self.journal) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let handle_id = regular_file(&file, MAX_JOURNAL_BYTES)?;
        let metadata = file.metadata()?;
        if Some(handle_id)
            != *self
                .journal_identity
                .lock()
                .map_err(|_| invalid("journal identity poisoned"))?
        {
            return Err(invalid("journal substituted during admission"));
        }
        if metadata.len() >= 16 {
            file.seek(SeekFrom::End(-8))?;
            let mut magic = [0u8; 8];
            file.read_exact(&mut magic)?;
            if magic == [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7] {
                return Err(invalid("super-journal transactions are forbidden"));
            }
        }
        Ok(())
    }
    pub fn absent_wal(&self) -> Result<()> {
        self.parent.check()?;
        for suffix in ["-wal", "-shm"] {
            match fs::symlink_metadata(companion(&self.path, suffix)) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
                Ok(_) => return Err(invalid("WAL/SHM sidecars are forbidden")),
            }
        }
        self.admit_journal()
    }
    pub fn main_identity(&self) -> Option<Identity> {
        self.identity.lock().ok()?.clone()
    }
}

pub(crate) fn companion(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

pub(crate) fn path_bytes(path: &Path) -> Result<Vec<u8>> {
    #[cfg(unix)]
    {
        Ok(path.as_os_str().as_bytes().to_vec())
    }
    #[cfg(not(unix))]
    {
        path.to_str()
            .map(|path| path.as_bytes().to_vec())
            .ok_or_else(|| invalid("unsupported native SQLite path encoding"))
    }
}

pub(crate) struct Stage {
    pub location: Arc<Location>,
    directory: OwnedDirectory,
    _scratch: Scratch,
}

struct OwnedDirectory {
    path: PathBuf,
    identity: Identity,
}

impl OwnedDirectory {
    fn unchanged(&self) -> bool {
        fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
            metadata.is_dir()
                && Identity::of_path(&self.path).is_ok_and(|actual| actual == self.identity)
        })
    }
}

impl Drop for OwnedDirectory {
    fn drop(&mut self) {
        if self.unchanged() {
            let _ = fs::remove_dir(&self.path);
        }
    }
}

impl Stage {
    pub fn new(parent: &Arc<Parent>) -> Result<Self> {
        parent.check()?;
        let directory = parent
            .path
            .join(format!(".spiling-stage-{}", uuid::Uuid::new_v4()));
        let scratch = Scratch::reserve(parent, &directory)?;
        fs::create_dir(&directory)?;
        let identity = Identity::of_path(&directory)?;
        let directory = OwnedDirectory {
            path: directory,
            identity,
        };
        let location = Location::attach(&directory.path.join("project.spil"), true)?;
        Ok(Self {
            location,
            directory,
            _scratch: scratch,
        })
    }
    pub fn seal(&self) -> Result<()> {
        self.location.check(false)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        #[cfg(windows)]
        options.custom_flags(win32::open_no_reparse_flags());
        let file = options.open(&self.location.path)?;
        file.sync_all()?;
        #[cfg(target_os = "macos")]
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        drop(file);
        if fs::symlink_metadata(&self.location.journal).is_ok() {
            return Err(invalid("closed staging database retained a journal"));
        }
        self.location.parent.sync()
    }
    pub fn publish(&self, target: &Path, parent: &Parent) -> Result<()> {
        self.location.check(false)?;
        parent.check()?;
        #[cfg(unix)]
        {
            let source = std::ffi::CString::new(
                self.location
                    .path
                    .file_name()
                    .ok_or_else(|| invalid("missing stage filename"))?
                    .as_bytes(),
            )
            .map_err(|_| invalid("NUL in stage path"))?;
            let destination = std::ffi::CString::new(
                target
                    .file_name()
                    .ok_or_else(|| invalid("missing destination filename"))?
                    .as_bytes(),
            )
            .map_err(|_| invalid("NUL in destination path"))?;
            let source_fd = self.location.parent.chain.last().unwrap().1.as_raw_fd();
            let destination_fd = parent.chain.last().unwrap().1.as_raw_fd();
            #[cfg(target_os = "linux")]
            let result = unsafe {
                libc::renameat2(
                    source_fd,
                    source.as_ptr(),
                    destination_fd,
                    destination.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            };
            #[cfg(target_os = "macos")]
            let result = unsafe {
                libc::renameatx_np(
                    source_fd,
                    source.as_ptr(),
                    destination_fd,
                    destination.as_ptr(),
                    libc::RENAME_EXCL,
                )
            };
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            return Err(Error::Unsupported(
                "atomic exclusive publication is unsupported".into(),
            ));
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if result < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        }
        #[cfg(windows)]
        {
            let destination_name = target
                .file_name()
                .ok_or_else(|| invalid("missing destination filename"))?;
            let destination = parent.path.join(destination_name);
            win32::move_exclusive(&self.location.path, &destination)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, parent);
            Err(Error::Unsupported(
                "atomic PTAC publication is unsupported".into(),
            ))
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if self.directory.unchanged() {
            if let Ok(identity) = self.location.journal_identity.lock()
                && let Some(identity) = identity.as_ref()
                && Identity::of_path(&self.location.journal).is_ok_and(|actual| actual == *identity)
            {
                let _ = fs::remove_file(&self.location.journal);
            }
            if let Some(identity) = self.location.main_identity()
                && Identity::of_path(&self.location.path).is_ok_and(|actual| actual == identity)
            {
                let _ = fs::remove_file(&self.location.path);
            }
        }
    }
}

pub(crate) struct Spool {
    pub file: File,
    path: PathBuf,
    identity: Identity,
    parent: Arc<Parent>,
    scratch: Scratch,
}

impl Spool {
    pub fn new(parent: &Arc<Parent>) -> Result<Self> {
        parent.check()?;
        let path = parent
            .path
            .join(format!(".spiling-chunks-{}", uuid::Uuid::new_v4()));
        let scratch = Scratch::reserve(parent, &path)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(windows)]
        options
            .share_mode(win32::read_share_flags())
            .custom_flags(win32::open_no_reparse_flags());
        let file = options.open(&path)?;
        let identity = Identity::of_file(&file)?;
        Ok(Self {
            file,
            path,
            identity,
            parent: parent.clone(),
            scratch,
        })
    }
    pub fn append(&mut self, bytes: &[u8]) -> Result<()> {
        self.scratch.charge(bytes.len())?;
        self.file.write_all(bytes)?;
        Ok(())
    }
}

static SCRATCH: OnceLock<Mutex<BTreeMap<PathBuf, (PathBuf, u64)>>> = OnceLock::new();

pub(crate) fn scratch_usage(parent: &Parent) -> Result<(u64, u64)> {
    let active = SCRATCH
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| invalid("scratch registry poisoned"))?;
    Ok(active
        .values()
        .filter(|(owner, _)| *owner == parent.path)
        .fold((0, 0), |(bytes, count), (_, size)| {
            (bytes + size, count + 1)
        }))
}

struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn reserve(parent: &Parent, path: &Path) -> Result<Self> {
        let group = if parent
            .path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".spiling-stage-"))
        {
            parent
                .path
                .parent()
                .ok_or_else(|| invalid("scratch parent"))?
                .to_path_buf()
        } else {
            parent.path.clone()
        };
        let mut active = SCRATCH
            .get_or_init(Default::default)
            .lock()
            .map_err(|_| invalid("scratch registry poisoned"))?;
        for (index, entry) in fs::read_dir(&group)?.enumerate() {
            if index >= 4096 {
                return Err(crate::limit("scratch directory admission entries"));
            }
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if (name.starts_with(".spiling-stage-") || name.starts_with(".spiling-chunks-"))
                && !active.contains_key(&entry.path())
            {
                return Err(crate::limit(
                    "unowned scratch entry; inspect interrupted work before saving",
                ));
            }
        }
        if active.values().filter(|(owner, _)| *owner == group).count() as u64
            >= MAX_SCRATCH_ENTRIES
        {
            return Err(crate::limit("aggregate owned scratch entries"));
        }
        active.insert(path.to_path_buf(), (group, 0));
        Ok(Self {
            path: path.to_path_buf(),
        })
    }
    fn charge(&mut self, bytes: usize) -> Result<()> {
        let mut active = SCRATCH
            .get_or_init(Default::default)
            .lock()
            .map_err(|_| invalid("scratch registry poisoned"))?;
        let group = &active
            .get(&self.path)
            .ok_or_else(|| invalid("missing scratch owner"))?
            .0;
        let total = active
            .values()
            .filter(|(owner, _)| owner == group)
            .try_fold(bytes as u64, |total, (_, size)| total.checked_add(*size))
            .ok_or_else(|| crate::limit("scratch byte arithmetic"))?;
        if total > MAX_SCRATCH_BYTES {
            return Err(crate::limit("aggregate scratch bytes"));
        }
        active
            .get_mut(&self.path)
            .ok_or_else(|| invalid("missing scratch owner"))?
            .1 += bytes as u64;
        Ok(())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Ok(mut active) = SCRATCH.get_or_init(Default::default).lock() {
            active.remove(&self.path);
        }
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        if self.parent.check().is_ok()
            && Identity::of_path(&self.path).is_ok_and(|actual| actual == self.identity)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}
