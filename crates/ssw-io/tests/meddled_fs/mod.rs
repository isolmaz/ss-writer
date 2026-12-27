//! A disk another program works on at the same time (included with `mod meddled_fs;`).

use std::path::Path;

use ssw_io::fs::{Attributes, DirEntry, FaultFs, FileMeta, FileSystem, FsError};

/// Runs `meddle` with the target of every replace, with the source of every file copy and with
/// the source of every rename, also of one that fails, right after the call. Every call goes to
/// `inner`, which can fail on script.
#[derive(Debug)]
pub struct MeddledFs {
    pub inner: FaultFs,
    pub meddle: fn(&Path),
}

impl FileSystem for MeddledFs {
    fn read(&self, path: &Path) -> Result<Vec<u8>, FsError> {
        self.inner.read(path)
    }
    fn read_prefix(&self, path: &Path, max: usize) -> Result<Vec<u8>, FsError> {
        self.inner.read_prefix(path, max)
    }
    fn metadata(&self, path: &Path) -> Result<FileMeta, FsError> {
        self.inner.metadata(path)
    }
    fn write_new(&self, path: &Path, data: &[u8]) -> Result<(), FsError> {
        self.inner.write_new(path, data)
    }
    fn replace_file(&self, target: &Path, replacement: &Path) -> Result<(), FsError> {
        self.inner.replace_file(target, replacement)?;
        (self.meddle)(target);
        Ok(())
    }
    fn move_replace(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        self.inner.move_replace(from, to)
    }
    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        let renamed = self.inner.rename(from, to);
        (self.meddle)(from);
        renamed
    }
    fn copy_file(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        self.inner.copy_file(from, to)?;
        (self.meddle)(from);
        Ok(())
    }
    fn delete_file(&self, path: &Path) -> Result<(), FsError> {
        self.inner.delete_file(path)
    }
    fn remove_dir(&self, path: &Path) -> Result<(), FsError> {
        self.inner.remove_dir(path)
    }
    fn create_dir(&self, path: &Path) -> Result<(), FsError> {
        self.inner.create_dir(path)
    }
    fn create_dir_all(&self, path: &Path) -> Result<(), FsError> {
        self.inner.create_dir_all(path)
    }
    fn list_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.inner.list_dir(path)
    }
    fn set_attributes(&self, path: &Path, attrs: Attributes) -> Result<(), FsError> {
        self.inner.set_attributes(path, attrs)
    }
    fn is_writable(&self, path: &Path) -> Result<bool, FsError> {
        self.inner.is_writable(path)
    }
}
