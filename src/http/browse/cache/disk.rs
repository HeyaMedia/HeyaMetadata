//! A single writer owns this directory. The index tracks bytes, not a
//! target number of images. Evict before writing, including the temp file.
use lru::LruCache;
use std::{
    fs::{self, File},
    io::{self, Write},
    path::PathBuf,
    time::{Duration, SystemTime},
};

const TTL: Duration = Duration::from_secs(30 * 86400);

struct Entry {
    bytes: u64,
    saved: SystemTime,
}

pub(super) struct Disk {
    dir: PathBuf,
    _lock: File,
    files: LruCache<String, Entry>,
    used: u64,
    limit: u64,
}

fn entry(path: &std::path::Path) -> io::Result<Entry> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::other("expected regular cache file"));
    }
    Ok(Entry {
        bytes: meta.len(),
        saved: meta.modified()?,
    })
}

fn unlink(path: &std::path::Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

impl Disk {
    pub(super) fn usage(&self) -> (usize, u64, u64) {
        (self.files.len(), self.used, self.limit)
    }

    pub(super) fn open(dir: PathBuf, limit: u64) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let lock = File::create(dir.join(".lock"))?;
        lock.try_lock().map_err(io::Error::from)?;
        let mut files = Vec::new();
        for row in fs::read_dir(&dir)? {
            let row = row?;
            let name = row.file_name();
            let Some(name) = name.to_str() else { continue };
            if !row.file_type()?.is_file() {
                continue;
            }
            if let Some(key) = name.strip_suffix(".part")
                && super::valid(key)
            {
                unlink(&row.path())?;
                continue;
            }
            let Some(key) = name.strip_suffix(".webp").filter(|k| super::valid(k)) else {
                continue;
            };
            let info = entry(&row.path())?;
            if info.bytes == 0
                || info.bytes > super::MAX_OUTPUT
                || info.saved.elapsed().unwrap_or_default() > TTL
            {
                unlink(&row.path())?;
            } else {
                files.push((key.to_owned(), info));
            }
        }
        // Approximate recency by write time across restarts. A disk hit
        // changes only memory, avoiding a filesystem write on every read.
        files.sort_by_key(|(_, e)| e.saved);
        let mut disk = Self {
            dir,
            _lock: lock,
            files: LruCache::unbounded(),
            used: 0,
            limit,
        };
        for (key, e) in files {
            disk.used += e.bytes;
            disk.files.put(key, e);
        }
        disk.make_room(0)?;
        Ok(disk)
    }

    fn remove(&mut self, key: &str) -> io::Result<()> {
        unlink(&self.dir.join(format!("{key}.webp")))?;
        if let Some(old) = self.files.pop(key) {
            self.used -= old.bytes;
        }
        Ok(())
    }

    fn make_room(&mut self, n: u64) -> io::Result<()> {
        if n > self.limit {
            return Err(io::Error::other("image exceeds cache capacity"));
        }
        while self.used > self.limit - n {
            let key = self.files.peek_lru().expect("nonempty cache").0.clone();
            self.remove(&key)?;
        }
        Ok(())
    }

    pub(super) fn read(&mut self, key: &str) -> Option<Vec<u8>> {
        let info = self.files.get(key)?;
        let path = self.dir.join(format!("{key}.webp"));
        if info.saved.elapsed().unwrap_or_default() <= TTL
            && entry(&path).is_ok_and(|e| e.bytes == info.bytes)
            && let Ok(data) = fs::read(path)
            && data.starts_with(b"RIFF")
            && data.get(8..12) == Some(b"WEBP")
        {
            return Some(data);
        }
        let _ = self.remove(key);
        None
    }

    pub(super) fn write(&mut self, key: &str, data: &[u8]) -> io::Result<()> {
        let bytes = data.len() as u64;
        if bytes > super::MAX_OUTPUT || bytes > self.limit {
            return Err(io::Error::other("image exceeds cache capacity"));
        }
        if self.files.contains(key) {
            self.remove(key)?;
        }
        self.make_room(bytes)?;
        let tmp = self.dir.join(format!("{key}.part"));
        let target = self.dir.join(format!("{key}.webp"));
        let mut file = File::create_new(&tmp)?;
        if let Err(err) = file.write_all(data).and_then(|_| fs::rename(&tmp, target)) {
            let _ = unlink(&tmp);
            return Err(err);
        }
        self.used += bytes;
        self.files.put(
            key.to_owned(),
            Entry {
                bytes,
                saved: SystemTime::now(),
            },
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_lru_recovers_after_restart_and_expires_old_entries() {
        let dir = std::env::temp_dir().join(format!("heya-previews-{}", uuid::Uuid::new_v4()));
        let payload = b"RIFF1234WEBPdata";
        let cap = 2 * payload.len() as u64;
        let [a, b, c] = ["a", "b", "c"].map(|v| v.repeat(64));
        let mut disk = Disk::open(dir.clone(), cap).unwrap();
        assert!(Disk::open(dir.clone(), cap).is_err());
        disk.write(&a, payload).unwrap();
        disk.write(&b, payload).unwrap();
        assert!(disk.read(&a).is_some());
        disk.write(&c, payload).unwrap();
        assert_eq!(disk.used, cap);
        assert!(disk.read(&b).is_none());
        assert!(disk.write(&b, &[0; 100]).is_err());
        assert!(disk.read(&a).is_some());
        drop(disk);
        let tmp = dir.join(format!("{b}.part"));
        fs::write(&tmp, b"interrupted").unwrap();
        File::options()
            .write(true)
            .open(dir.join(format!("{a}.webp")))
            .unwrap()
            .set_modified(SystemTime::now() - TTL - Duration::from_secs(60))
            .unwrap();
        let mut disk = Disk::open(dir.clone(), cap).unwrap();
        assert_eq!(disk.used, cap / 2);
        assert!(!tmp.exists());
        assert!(disk.read(&a).is_none());
        assert_eq!(disk.read(&c).unwrap(), payload);
        drop(disk);
        fs::remove_dir_all(dir).unwrap();
    }
}
