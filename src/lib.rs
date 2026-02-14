#![feature(stmt_expr_attributes, write_all_vectored)]

use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, IoSlice, Seek, SeekFrom, Write},
    mem,
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use ahash::AHashMap;

use memmap2::Mmap;

use parking_lot::RwLock;

use uuid::Uuid;

use zerocopy::{
    FromBytes, Immutable, IntoBytes, KnownLayout,
    little_endian::{U32, U64},
};

pub struct MmapBytes {
    mmap: Arc<Mmap>,

    start: u32,

    len: u32,
}

impl Deref for MmapBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        let start: usize = self
            //
            .start
            //
            .try_into()
            //
            .expect("start should fit in usize");

        let len: usize = self
            //
            .len
            //
            .try_into()
            //
            .expect("len should fit in usize");

        &self.mmap[start..start + len]
    }
}

impl AsRef<[u8]> for MmapBytes {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("database is locked by another process")]
    WouldBlock(#[source] fs::TryLockError),

    #[error("value is too large")]
    ValueTooLarge,

    #[error(transparent)]
    Io(#[from] io::Error),
}

pub type Result<T> = ::std::result::Result<T, Error>;

#[derive(Debug, FromBytes, IntoBytes, KnownLayout, Immutable)]
#[repr(C)]
struct HintEntry {
    timestamp: U64,

    key: Uuid,

    value_len: U32,

    data_offset: U32,
}

#[derive(Debug, FromBytes, IntoBytes, KnownLayout, Immutable)]
#[repr(C)]
struct DataEntry {
    crc: U32,

    timestamp: U64,

    key: Uuid,

    value_len: U32,
}

struct ActiveFile {
    file_id: u32,

    file: File,

    mmap: Arc<Mmap>,

    write_offset: u32,
}

#[derive(Clone, Copy)]
struct KeyDirectoryEntry {
    file_id: u32,

    len: u32,

    start: u32,
}

pub struct Options {
    pub max_file_size: u32,
}

#[rustfmt::skip]
pub struct Bitcask {
    _lock_file      : File,

    directory_path  : PathBuf,

    options         : Options,

    active_file     : RwLock<ActiveFile>,

    immutable_files : RwLock<AHashMap<u32, Arc<Mmap>>>,

    key_directory   : RwLock<AHashMap<Uuid, KeyDirectoryEntry>>,
}

pub fn open<P>(directory_path: P, options: Options) -> Result<Bitcask>
where
    P: Into<PathBuf>,
{
    Bitcask::_open(directory_path.into(), options)
}

pub fn try_open<P>(directory_path: P, options: Options) -> Result<Bitcask>
where
    P: Into<PathBuf>,
{
    Bitcask::_try_open(directory_path.into(), options)
}

impl Bitcask {
    fn create_dir_all(directory_path: &Path) -> Result<()> {
        fs::create_dir_all(directory_path).map_err(Error::Io)
    }

    fn open_lock_file(directory_path: &Path) -> Result<File> {
        OpenOptions::new()
            //
            .read(true)
            //
            .write(true)
            //
            .create(true)
            //
            .truncate(false)
            //
            .open(directory_path.join("LOCK"))
            //
            .map_err(Error::Io)
    }

    fn _open(directory_path: PathBuf, options: Options) -> Result<Self> {
        Self::create_dir_all(&directory_path)?;

        let lock_file = Self::open_lock_file(&directory_path)?;

        lock_file.lock().map_err(Error::Io)?;

        Self::open_locked(directory_path, lock_file, options)
    }

    fn _try_open(directory_path: PathBuf, options: Options) -> Result<Self> {
        Self::create_dir_all(&directory_path)?;

        let lock_file = Self::open_lock_file(&directory_path)?;

        lock_file.try_lock().map_err(Error::WouldBlock)?;

        Self::open_locked(directory_path, lock_file, options)
    }

    fn hash_data_entry(
        //
        timestamp: U64,
        //
        key: Uuid,
        //
        value_len: U32,
        //
        value: &[u8],
    ) -> u32 {
        let mut hasher = crc32fast::Hasher::new();

        hasher.update(timestamp.as_bytes());

        hasher.update(key.as_bytes());

        hasher.update(value_len.as_bytes());

        hasher.update(value);

        hasher.finalize()
    }

    fn data_file_path(directory_path: &Path, file_id: u32) -> PathBuf {
        directory_path.join(format!("{file_id:06}.data"))
    }

    fn hint_file_path(directory_path: &Path, file_id: u32) -> PathBuf {
        directory_path.join(format!("{file_id:06}.hint"))
    }

    fn scan_hint_file(
        //
        mut file_slice: &[u8],
        //
        file_id: u32,
        //
        key_directory: &mut AHashMap<Uuid, KeyDirectoryEntry>,
    ) -> Result<()> {
        while file_slice.len() >= size_of::<HintEntry>() {
            let Ok((hint_entry, remaining)) = HintEntry::ref_from_prefix(file_slice) else {
                break;
            };

            file_slice = remaining;

            let HintEntry {
                timestamp: _,

                key,

                value_len,

                data_offset,
            } = hint_entry;

            if value_len.get() == 0 {
                key_directory.remove(key.as_ref());
            } else {
                let key_directory_entry = KeyDirectoryEntry {
                    file_id,

                    len: value_len.get(),

                    start: data_offset.get(),
                };

                key_directory.insert(*key, key_directory_entry);
            }
        }

        Ok(())
    }

    fn scan_data_file(
        //
        file_slice: &[u8],
        //
        file_id: u32,
        //
        key_directory: &mut AHashMap<Uuid, KeyDirectoryEntry>,
    ) -> Result<usize> {
        let mut offset = 0;

        loop {
            let file_slice = &file_slice[offset..];

            if file_slice.len() < size_of::<DataEntry>() {
                break;
            }

            let Ok((data_entry, remaining)) = DataEntry::ref_from_prefix(file_slice) else {
                break;
            };

            let DataEntry {
                crc,

                timestamp,

                key,

                value_len,
            } = data_entry;

            if timestamp.get() == 0 {
                break;
            }

            let value_len_usize: usize = value_len
                //
                .get()
                //
                .try_into()
                //
                .expect("value_len should fit in usize");

            if remaining.len() < value_len_usize {
                break;
            }

            let value_bytes = &remaining[..value_len_usize];

            let stored_crc = crc.get();

            let actual_crc = Self::hash_data_entry(
                //
                *timestamp,
                //
                *key,
                //
                *value_len,
                //
                value_bytes,
            );

            if stored_crc != actual_crc {
                break;
            }

            if value_len.get() == 0 {
                key_directory.remove(key.as_ref());
            } else {
                let offset_u32: u32 = offset
                    //
                    .try_into()
                    //
                    .expect("offset should fit in u32");

                let key_directory_entry = KeyDirectoryEntry {
                    file_id,

                    len: value_len.get(),

                    start: offset_u32,
                };

                key_directory.insert(*key, key_directory_entry);
            }

            offset += size_of::<DataEntry>() + value_bytes.len();
        }

        Ok(offset)
    }

    fn open_locked(directory_path: PathBuf, lock_file: File, options: Options) -> Result<Self> {
        let mut file_ids = Vec::default();

        let read_dir = fs::read_dir(&directory_path).map_err(Error::Io)?;

        for entry in read_dir {
            let entry = entry.map_err(Error::Io)?;

            let path = entry.path();

            #[rustfmt::skip]
            if let Some(extension) = path.extension()
                //
                && extension == OsStr::new("data")
                //
                && let Some(stem) = path.file_stem()
                //
                && let Some(stem_str) = stem.to_str()
                //
                && let Ok(file_id) = stem_str.parse::<u32>()
            {
                file_ids.push(file_id);
            }
        }

        file_ids.sort_unstable();

        let active_file_id = file_ids.pop().unwrap_or(0);

        let immutable_file_ids = file_ids;

        let mut key_directory = AHashMap::default();

        let mut immutable_files = AHashMap::with_capacity(immutable_file_ids.len());

        for file_id in immutable_file_ids {
            let data_file_path = Self::data_file_path(&directory_path, file_id);

            let hint_file_path = Self::hint_file_path(&directory_path, file_id);

            fn mmap_immutable_file(path: &Path) -> Result<Mmap> {
                let file = File::open(path).map_err(Error::Io)?;

                let mmap = unsafe { Mmap::map(&file) }.map_err(Error::Io)?;

                Ok(mmap)
            }

            let mmap = mmap_immutable_file(&data_file_path)?;

            if hint_file_path.exists() {
                let mmap = mmap_immutable_file(&hint_file_path)?;

                Self::scan_hint_file(&mmap, file_id, &mut key_directory)?;
            } else {
                Self::scan_data_file(&mmap, file_id, &mut key_directory)?;
            }

            immutable_files.insert(file_id, mmap.into());
        }

        let immutable_files = immutable_files;

        let active_file_data_path = Self::data_file_path(&directory_path, active_file_id);

        let active_file = OpenOptions::new()
            //
            .read(true)
            //
            .write(true)
            //
            .create(true)
            //
            .truncate(false)
            //
            .open(active_file_data_path)
            //
            .map_err(Error::Io)?;

        let active_file_len = active_file
            //
            .metadata()
            //
            .map_err(Error::Io)?
            //
            .len();

        let max_file_size_u64: u64 = options
            //
            .max_file_size
            //
            .try_into()
            //
            .expect("max_file_size should fit in u64");

        if active_file_len < max_file_size_u64 {
            active_file
                //
                .set_len(max_file_size_u64)
                //
                .map_err(Error::Io)?;
        }

        let active_file_mmap = unsafe { Mmap::map(&active_file) }.map_err(Error::Io)?;

        let active_file_write_offset = if active_file_len > 0 {
            let active_file_len_usize: usize = active_file_len
                //
                .try_into()
                //
                .expect("active_file_len should fit in usize");

            let active_file_slice = &active_file_mmap[..active_file_len_usize];

            Self::scan_data_file(active_file_slice, active_file_id, &mut key_directory)?
        } else {
            0
        };

        let key_directory = key_directory;

        let active_file_write_offset_u32: u32 = active_file_write_offset
            //
            .try_into()
            //
            .expect("active_file_write_offset should fit in u32");

        let mut active_file = active_file;

        active_file
            //
            .seek(SeekFrom::Start(active_file_write_offset_u32.into()))
            //
            .map_err(Error::Io)?;

        let active_file = ActiveFile {
            file_id: active_file_id,

            file: active_file,

            mmap: active_file_mmap.into(),

            write_offset: active_file_write_offset_u32,
        };

        Ok(Self {
            _lock_file: lock_file,

            directory_path,

            options,

            key_directory: key_directory.into(),

            immutable_files: immutable_files.into(),

            active_file: active_file.into(),
        })
    }

    pub fn put(&self, key: Uuid, value: &[u8]) -> Result<()> {
        let header_len_u32: u32 = size_of::<DataEntry>()
            //
            .try_into()
            //
            .map_err(|_| Error::ValueTooLarge)?;

        let value_len_u32: u32 = value
            //
            .len()
            //
            .try_into()
            //
            .map_err(|_| Error::ValueTooLarge)?;

        let entry_len = header_len_u32
            //
            .checked_add(value_len_u32)
            //
            .ok_or(Error::ValueTooLarge)?;

        if entry_len > self.options.max_file_size {
            return Err(Error::ValueTooLarge);
        }

        let current_timestamp = SystemTime::now()
            //
            .duration_since(UNIX_EPOCH)
            //
            .expect("UNIX_EPOCH should be in the past")
            //
            .as_secs();

        let current_timestamp_u64_le = U64::new(current_timestamp);

        let value_len_u32_le = U32::new(value_len_u32);

        let crc = Self::hash_data_entry(
            //
            current_timestamp_u64_le,
            //
            key,
            //
            value_len_u32_le,
            //
            value,
        );

        let data_entry = DataEntry {
            crc: U32::new(crc),

            timestamp: current_timestamp_u64_le,

            key,

            value_len: value_len_u32_le,
        };

        let mut active_file = self.active_file.write();

        let write_offset_u32: u32 = active_file
            //
            .write_offset
            //
            .try_into()
            //
            .expect("write_offset should fit in u32");

        let need_to_rotate = write_offset_u32
            //
            .checked_add(entry_len)
            //
            .map(|sum| sum > self.options.max_file_size)
            //
            .unwrap_or(true);

        if need_to_rotate {
            let old_active_file_id = active_file.file_id;

            let new_active_file_id = old_active_file_id
                //
                .checked_add(1)
                //
                .expect("file id should not overflow");

            let new_active_file_path = Self::data_file_path(
                //
                &self.directory_path,
                //
                new_active_file_id,
            );

            let new_active_file = OpenOptions::new()
                //
                .read(true)
                //
                .write(true)
                //
                .create_new(true)
                //
                .open(&new_active_file_path)
                //
                .map_err(Error::Io)?;

            let max_file_size_u64: u64 = self.options.max_file_size.into();

            new_active_file
                //
                .set_len(max_file_size_u64)
                //
                .map_err(Error::Io)?;

            let new_active_file_mmap = unsafe { Mmap::map(&new_active_file) }.map_err(Error::Io)?;

            active_file.file_id = new_active_file_id;

            let old_active_file = mem::replace(&mut active_file.file, new_active_file);

            active_file.write_offset = 0;

            active_file.mmap = new_active_file_mmap.into();

            let old_active_file_mmap = unsafe { Mmap::map(&old_active_file) }.map_err(Error::Io)?;

            old_active_file.sync_data().map_err(Error::Io)?;

            self
                //
                .immutable_files
                //
                .write()
                //
                .insert(old_active_file_id, old_active_file_mmap.into());
        }

        active_file
            //
            .file
            //
            .write_all_vectored(&mut [IoSlice::new(data_entry.as_bytes()), IoSlice::new(value)])
            //
            .map_err(Error::Io)?;

        let file_id = active_file.file_id;

        let offset = active_file.write_offset;

        active_file.write_offset += entry_len;

        drop(active_file);

        let key_directory_entry = KeyDirectoryEntry {
            file_id,

            len: value_len_u32,

            start: offset,
        };

        self
            //
            .key_directory
            //
            .write()
            //
            .insert(key, key_directory_entry);

        Ok(())
    }

    pub fn get(&self, key: Uuid) -> Option<MmapBytes> {
        self
            //
            .key_directory
            //
            .read()
            //
            .get(&key)
            //
            .copied()
            //
            .and_then(|entry| {
                self.immutable_files
                    //
                    .read()
                    //
                    .get(&entry.file_id)
                    //
                    .cloned()
                    //
                    .or_else(|| {
                        let active_file = self.active_file.read();

                        if entry.file_id == active_file.file_id {
                            Some(active_file.mmap.clone())
                        } else {
                            None
                        }
                    })
                    //
                    .map(|mmap| {
                        let size_of_data_entry_u32: u32 = size_of::<DataEntry>()
                            //
                            .try_into()
                            //
                            .expect("size_of::<DataEntry> should fit in u32");

                        MmapBytes {
                            mmap,

                            start: entry.start + size_of_data_entry_u32,

                            len: entry.len,
                        }
                    })
            })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use uuid::Uuid;

    #[test]
    fn basic() {
        let directory = tempdir().unwrap();

        let database = crate::open(
            //
            &directory.as_ref(),
            //
            crate::Options {
                max_file_size: 1024,
            },
        )
        //
        .unwrap();

        let id = Uuid::now_v7();

        database.put(id, b"Hello, World!").unwrap();

        let value = database.get(id).unwrap();

        assert_eq!(str::from_utf8(&value).unwrap(), "Hello, World!");
    }

    #[test]
    fn rotate() {
        let directory = tempdir().unwrap();

        let value_bytes = b"Hello, World!";

        let database = crate::open(
            //
            directory.as_ref(),
            //
            crate::Options {
                max_file_size: 48,
            },
        )
        //
        .unwrap();

        let id1 = Uuid::now_v7();

        let id2 = Uuid::now_v7();

        database.put(id1, value_bytes).unwrap();

        database.put(id2, value_bytes).unwrap();

        assert!(fs::exists(directory.as_ref().join("000000.data")).unwrap());

        assert!(fs::exists(directory.as_ref().join("000001.data")).unwrap());

        let value1 = database.get(id1).unwrap();

        let value2 = database.get(id1).unwrap();

        assert_eq!(str::from_utf8(&value1).unwrap(), "Hello, World!");

        assert_eq!(str::from_utf8(&value2).unwrap(), "Hello, World!");
    }
}
