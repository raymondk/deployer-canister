//! The bundle, unpacked into memory, as the project's file system.
//!
//! A canister has no disk. The bundle arrives as one argument, is unpacked
//! here, and everything `icp-project` reads or writes during the deploy — the
//! manifest, the wasm modules, the build output, the directories a sync plugin
//! is given — goes through this [`FileSystem`].

use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use icp_project::files::{FileSystem, FsError, Scratch};

/// Where the bundle is unpacked.
pub const ROOT: &str = "/bundle";

/// The most a bundle may unpack to.
const MAX_UNPACKED_BYTES: u64 = 1 << 30;

#[derive(Debug)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

fn error(message: impl Into<String>) -> FsError {
    FsError::new(Error(message.into()))
}

#[derive(Clone)]
enum Entry {
    Dir,
    File(Arc<Vec<u8>>),
}

#[derive(Default)]
pub struct MemFs {
    entries: Mutex<BTreeMap<Utf8PathBuf, Entry>>,
    scratch: Mutex<u64>,
}

/// Resolves `.` and `..` without looking at the file system, which holds no
/// links for them to mean anything else.
fn normalize(path: &Utf8Path) -> Utf8PathBuf {
    let mut out = Utf8PathBuf::from("/");
    for component in path.components() {
        match component {
            Utf8Component::Normal(name) => out.push(name),
            Utf8Component::ParentDir => {
                out.pop();
            }
            Utf8Component::RootDir | Utf8Component::CurDir | Utf8Component::Prefix(_) => {}
        }
    }
    out
}

impl MemFs {
    /// Unpacks a `.icp` bundle (a gzip-compressed tarball) under [`ROOT`].
    ///
    /// Only regular files and directories are taken. A bundle built by
    /// `icp project bundle` holds nothing else, and a link is exactly what an
    /// untrusted project must not be able to reach through.
    pub fn unpack(bundle: &[u8]) -> Result<Self, Error> {
        let fs = Self::default();
        let root = Utf8PathBuf::from(ROOT);
        {
            let mut entries = fs.entries.lock().unwrap();
            entries.insert(Utf8PathBuf::from("/"), Entry::Dir);
            entries.insert(root.clone(), Entry::Dir);

            let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bundle));
            let mut unpacked = 0u64;
            let read = |e: std::io::Error| Error(format!("failed to read the bundle: {e}"));
            for item in archive.entries().map_err(read)? {
                let mut item = item.map_err(read)?;
                let raw = item.path().map_err(read)?.into_owned();
                let relative = Utf8PathBuf::try_from(raw)
                    .map_err(|e| Error(format!("the bundle holds a path that is not UTF-8: {e}")))?;
                let mut path = root.clone();
                for component in relative.components() {
                    match component {
                        Utf8Component::Normal(name) => path.push(name),
                        Utf8Component::CurDir => {}
                        _ => {
                            return Err(Error(format!(
                                "the bundle holds '{relative}', which does not stay inside it"
                            )));
                        }
                    }
                }
                let kind = item.header().entry_type();
                if kind.is_dir() {
                    Self::insert_dirs(&mut entries, &path)?;
                } else if kind.is_file() {
                    unpacked = unpacked.saturating_add(item.size());
                    if unpacked > MAX_UNPACKED_BYTES {
                        return Err(Error(format!(
                            "the bundle unpacks to more than {MAX_UNPACKED_BYTES} bytes"
                        )));
                    }
                    let mut contents = Vec::with_capacity(item.size() as usize);
                    item.read_to_end(&mut contents).map_err(read)?;
                    if let Some(parent) = path.parent() {
                        Self::insert_dirs(&mut entries, parent)?;
                    }
                    if matches!(entries.get(&path), Some(Entry::Dir)) {
                        return Err(Error(format!("the bundle holds '{relative}' twice")));
                    }
                    entries.insert(path, Entry::File(Arc::new(contents)));
                } else if kind.is_pax_global_extensions() || kind.is_pax_local_extensions() {
                    // Metadata about other entries; nothing to unpack.
                } else {
                    return Err(Error(format!(
                        "the bundle holds '{relative}', which is neither a regular file nor a \
                         directory"
                    )));
                }
            }
        }
        Ok(fs)
    }

    fn insert_dirs(
        entries: &mut BTreeMap<Utf8PathBuf, Entry>,
        path: &Utf8Path,
    ) -> Result<(), Error> {
        let mut ancestors: Vec<&Utf8Path> = path.ancestors().collect();
        ancestors.reverse();
        for dir in ancestors {
            match entries.get(dir) {
                Some(Entry::Dir) => {}
                Some(Entry::File(_)) => {
                    return Err(Error(format!("'{dir}' is a file, not a directory")));
                }
                None => {
                    entries.insert(dir.to_owned(), Entry::Dir);
                }
            }
        }
        Ok(())
    }

    fn get(&self, path: &Utf8Path) -> Option<Entry> {
        self.entries.lock().unwrap().get(&normalize(path)).cloned()
    }

    fn file(&self, path: &Utf8Path) -> Result<Arc<Vec<u8>>, FsError> {
        match self.get(path) {
            Some(Entry::File(contents)) => Ok(contents),
            Some(Entry::Dir) => Err(error(format!("'{path}' is a directory, not a file"))),
            None => Err(error(format!("'{path}' does not exist"))),
        }
    }

    fn put(&self, path: &Utf8Path, contents: Arc<Vec<u8>>) -> Result<(), FsError> {
        let path = normalize(path);
        let mut entries = self.entries.lock().unwrap();
        match path.parent().map(|parent| entries.get(parent)) {
            Some(Some(Entry::Dir)) => {}
            _ => return Err(error(format!("the directory to hold '{path}' does not exist"))),
        }
        if matches!(entries.get(&path), Some(Entry::Dir)) {
            return Err(error(format!("'{path}' is a directory, not a file")));
        }
        entries.insert(path, Entry::File(contents));
        Ok(())
    }
}

struct ScratchDir(Utf8PathBuf);

impl Scratch for ScratchDir {
    fn path(&self) -> &Utf8Path {
        &self.0
    }
}

#[async_trait]
impl FileSystem for MemFs {
    async fn read(&self, path: &Utf8Path) -> Result<Vec<u8>, FsError> {
        Ok(self.file(path)?.as_ref().clone())
    }

    async fn read_to_string(&self, path: &Utf8Path) -> Result<String, FsError> {
        String::from_utf8(self.file(path)?.as_ref().clone())
            .map_err(|_| error(format!("'{path}' is not UTF-8 text")))
    }

    async fn write(&self, path: &Utf8Path, contents: &[u8]) -> Result<(), FsError> {
        self.put(path, Arc::new(contents.to_vec()))
    }

    async fn create_dir_all(&self, path: &Utf8Path) -> Result<(), FsError> {
        let mut entries = self.entries.lock().unwrap();
        Self::insert_dirs(&mut entries, &normalize(path)).map_err(FsError::new)
    }

    async fn copy(&self, from: &Utf8Path, to: &Utf8Path) -> Result<(), FsError> {
        let contents = self.file(from)?;
        self.put(to, contents)
    }

    async fn exists(&self, path: &Utf8Path) -> bool {
        self.get(path).is_some()
    }

    async fn is_file(&self, path: &Utf8Path) -> bool {
        matches!(self.get(path), Some(Entry::File(_)))
    }

    async fn is_dir(&self, path: &Utf8Path) -> bool {
        matches!(self.get(path), Some(Entry::Dir))
    }

    async fn read_dir(&self, path: &Utf8Path) -> Result<Vec<Utf8PathBuf>, FsError> {
        let dir = normalize(path);
        let entries = self.entries.lock().unwrap();
        match entries.get(&dir) {
            Some(Entry::Dir) => {}
            Some(Entry::File(_)) => return Err(error(format!("'{path}' is not a directory"))),
            None => return Err(error(format!("'{path}' does not exist"))),
        }
        Ok(entries
            .range(dir.clone()..)
            .skip(1)
            .take_while(|(child, _)| child.starts_with(&dir))
            .filter(|(child, _)| child.parent() == Some(dir.as_path()))
            .map(|(child, _)| path.join(child.file_name().expect("a child has a name")))
            .collect())
    }

    async fn canonicalize(&self, path: &Utf8Path) -> Option<Utf8PathBuf> {
        let path = normalize(path);
        self.entries.lock().unwrap().contains_key(&path).then_some(path)
    }

    async fn scratch_dir(&self) -> Result<Box<dyn Scratch>, FsError> {
        let number = {
            let mut scratch = self.scratch.lock().unwrap();
            *scratch += 1;
            *scratch
        };
        let path = Utf8PathBuf::from(format!("/scratch/{number}"));
        self.create_dir_all(&path).await?;
        Ok(Box::new(ScratchDir(path)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context, Poll, Waker};

    fn now<F: Future>(future: F) -> F::Output {
        let mut future = Box::pin(future);
        match future.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("the in-memory file system never waits"),
        }
    }

    fn bundle(build: impl FnOnce(&mut tar::Builder<flate2::write::GzEncoder<Vec<u8>>>)) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        build(&mut tar);
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn file(tar: &mut tar::Builder<flate2::write::GzEncoder<Vec<u8>>>, path: &str, data: &[u8]) {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, path, data).unwrap();
    }

    #[test]
    fn unpacks_files_and_the_directories_that_hold_them() {
        let fs = MemFs::unpack(&bundle(|tar| {
            file(tar, "icp.yaml", b"canisters: []");
            file(tar, "a/b/one.txt", b"1");
            file(tar, "a/two.txt", b"2");
        }))
        .unwrap();
        let root = Utf8Path::new(ROOT);
        assert_eq!(now(fs.read_to_string(&root.join("icp.yaml"))).unwrap(), "canisters: []");
        assert!(now(fs.is_dir(&root.join("a/b"))));
        assert_eq!(
            now(fs.read_dir(&root.join("a"))).unwrap(),
            vec![root.join("a/b"), root.join("a/two.txt")]
        );
        assert_eq!(
            now(fs.canonicalize(&root.join("a/b/../two.txt"))),
            Some(root.join("a/two.txt"))
        );
        now(fs.copy(&root.join("a/two.txt"), &root.join("a/b/three.txt"))).unwrap();
        assert_eq!(now(fs.read(&root.join("a/b/three.txt"))).unwrap(), b"2");
    }

    #[test]
    fn refuses_links() {
        let result = MemFs::unpack(&bundle(|tar| {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            tar.append_link(&mut header, "link", "/etc/passwd").unwrap();
        }));
        assert!(result.is_err_and(|e| e.0.contains("neither a regular file")));
    }

    #[test]
    fn unpacks_the_example_bundle() {
        let bytes = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../assets/hello.icp")).unwrap();
        let fs = MemFs::unpack(&bytes).unwrap();
        assert!(now(fs.is_file(&Utf8Path::new(ROOT).join("icp.yaml"))));
    }
}
