//! Packs an app into one `.omni` file, and checks and unpacks it again.
//!
//! A bundle is a plain tar archive (format 1) or a Zstandard-compressed tar
//! archive (format 2):
//!
//! ```text
//! hello_world-0.1.0.omni
//! ├── omnirt-bundle.json   the index: the format version, and every file's size and BLAKE3 hash
//! ├── app.toml
//! └── hello.wasm           the entry named in app.toml
//! ```
//!
//! The index always comes first, and the files follow in order of their paths. Every tar
//! header is written the same way (mode 0644, owner 0, time 0), so packing the same app
//! twice gives the same bytes for a given format and encoder. The bundle's
//! [`Digest`] hashes the canonical format 1 index, regardless of packaging.
//!
//! [`Bundle::read`] checks everything before anything is used: the index comes first, it
//! lists exactly the files present, every hash matches, and every path stays inside the
//! bundle.
//!
//! The full format is in `docs/application-format.md`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use omnirt_manifest::{Manifest, ManifestError};
use serde::{Deserialize, Serialize};

/// The default format, also used for the canonical digest index.
pub const FORMAT_VERSION: u32 = 1;
/// The name of the index, the first file in every bundle.
pub const INDEX_PATH: &str = "omnirt-bundle.json";
/// The name of the manifest inside a bundle.
pub const MANIFEST_PATH: &str = "app.toml";
/// The most bytes of files a bundle may hold.
pub const MAX_BUNDLE_BYTES: u64 = 64 * 1024 * 1024;
// Separate allowance for the index, tar headers, padding, and end blocks.
const MAX_TAR_BYTES: u64 = MAX_BUNDLE_BYTES + 8 * 1024 * 1024;
const MAX_INDEX_BYTES: u64 = 4 * 1024 * 1024;
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
const ZSTD_LEVEL: i32 = 3;
const ZSTD_WINDOW_LOG: u32 = 23;

/// How the tar archive is stored on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum BundleFormat {
    /// Format 1, a plain tar archive.
    Tar = FORMAT_VERSION,
    /// Format 2, a tar archive inside one Zstandard frame.
    Zstd = 2,
}

impl fmt::Display for BundleFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", *self as u32)
    }
}

impl std::str::FromStr for BundleFormat {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "1" => Ok(Self::Tar),
            "2" => Ok(Self::Zstd),
            _ => Err("choose 1 (tar) or 2 (Zstandard)"),
        }
    }
}

/// Why a bundle couldn't be made, read or unpacked.
#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    /// A file couldn't be read or written.
    #[error("{path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// What went wrong.
        source: io::Error,
    },
    /// The bundle is damaged, or breaks one of the format's rules.
    #[error("not a valid bundle: {0}")]
    Invalid(String),
    /// A file's contents don't match the hash in the index.
    #[error("`{0}` doesn't match its hash in the index: the bundle is corrupted or was changed")]
    HashMismatch(String),
    /// `app.toml` is invalid.
    #[error("{0}")]
    Manifest(#[from] ManifestError),
    /// The entry named in `app.toml` is missing.
    #[error("app.toml names `{0}` as the entry, but it's not in the app")]
    NoEntry(String),
}

fn invalid(message: impl fmt::Display) -> BundleError {
    BundleError::Invalid(message.to_string())
}

/// The BLAKE3 hash that identifies a bundle's contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Digest(blake3::Hash);

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "blake3:{}", self.0.to_hex())
    }
}

/// The index stored as the first file of every bundle.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    format: u32,
    files: Vec<IndexEntry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexEntry {
    path: String,
    size: u64,
    blake3: String,
}

/// A checked app: its manifest and every file, held in memory.
#[derive(Clone, Debug)]
pub struct Bundle {
    manifest: Manifest,
    files: BTreeMap<String, Vec<u8>>,
    format: BundleFormat,
}

impl Bundle {
    /// Collects an app from its folder: `app.toml` and the entry it names. Nothing else
    /// is packed, so source code and other build output stay out.
    pub fn from_dir(dir: impl AsRef<Path>) -> Result<Self, BundleError> {
        let dir = dir.as_ref();
        let read =
            |path: PathBuf| fs::read(&path).map_err(|source| BundleError::Io { path, source });

        let manifest_bytes = read(dir.join(MANIFEST_PATH))?;
        let manifest = Manifest::from_slice(&manifest_bytes)?;
        if !dir.join(&manifest.entry).is_file() {
            return Err(BundleError::NoEntry(manifest.entry));
        }
        let entry_bytes = read(dir.join(&manifest.entry))?;

        Self::from_files(BTreeMap::from([
            (MANIFEST_PATH.to_owned(), manifest_bytes),
            (manifest.entry, entry_bytes),
        ]))
    }

    /// Makes a bundle from files already in memory, keyed by their path in the bundle.
    pub fn from_files(files: BTreeMap<String, Vec<u8>>) -> Result<Self, BundleError> {
        for path in files.keys() {
            check_path(path)?;
        }
        let total: u64 = files.values().map(|data| data.len() as u64).sum();
        if total > MAX_BUNDLE_BYTES {
            return Err(invalid(format!(
                "it holds {total} bytes of files; the most is {MAX_BUNDLE_BYTES}"
            )));
        }
        let manifest_bytes = files
            .get(MANIFEST_PATH)
            .ok_or_else(|| invalid("there is no app.toml"))?;
        let manifest = Manifest::from_slice(manifest_bytes)?;
        if !files.contains_key(&manifest.entry) {
            return Err(BundleError::NoEntry(manifest.entry));
        }
        Ok(Self {
            manifest,
            files,
            format: BundleFormat::Tar,
        })
    }

    /// The app's manifest.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The app's WebAssembly module.
    pub fn wasm(&self) -> &[u8] {
        // `from_files` checked that the entry is there.
        self.files
            .get(&self.manifest.entry)
            .map_or(&[], Vec::as_slice)
    }

    /// Every file, keyed by its path in the bundle.
    pub fn files(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.files
    }

    /// The file name a bundle of this app should have, e.g. `hello_world-0.1.0.omni`.
    pub fn file_name(&self) -> String {
        format!("{}-{}.omni", self.manifest.name, self.manifest.version)
    }

    /// The detected archive format, or format 1 for an app assembled in memory.
    pub fn format(&self) -> BundleFormat {
        self.format
    }

    fn index_bytes(&self, format: BundleFormat) -> Vec<u8> {
        let index = Index {
            format: format as u32,
            files: self
                .files
                .iter()
                .map(|(path, data)| IndexEntry {
                    path: path.clone(),
                    size: data.len() as u64,
                    blake3: blake3::hash(data).to_hex().to_string(),
                })
                .collect(),
        };
        // Turning these plain structs into JSON can't fail.
        serde_json::to_vec(&index).unwrap_or_default()
    }

    /// The hash that identifies this bundle's contents.
    pub fn digest(&self) -> Digest {
        Digest(blake3::hash(&self.index_bytes(BundleFormat::Tar)))
    }

    /// The bundle as format 1 bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        let _ = self.write_tar(&mut bytes, &self.index_bytes(BundleFormat::Tar));
        bytes
    }

    fn write_tar(&self, output: impl Write, index: &[u8]) -> io::Result<()> {
        let mut builder = tar::Builder::new(output);
        append(&mut builder, INDEX_PATH, index)?;
        for (path, data) in &self.files {
            append(&mut builder, path, data)?;
        }
        builder.finish()
    }

    /// Writes a format 1 bundle to `path`.
    pub fn write_to_path(&self, path: impl AsRef<Path>) -> Result<(), BundleError> {
        self.write_to_path_with_format(path, BundleFormat::Tar)
    }

    /// Writes the bundle using the requested archive format.
    pub fn write_to_path_with_format(
        &self,
        path: impl AsRef<Path>,
        format: BundleFormat,
    ) -> Result<(), BundleError> {
        let path = path.as_ref();
        let index = self.index_bytes(format);
        if format == BundleFormat::Zstd {
            check_index_size(index.len() as u64)?;
            let entry_bytes = |len: usize| 512 + (len as u64).div_ceil(512) * 512;
            let tar_bytes = 1024
                + entry_bytes(index.len())
                + self
                    .files
                    .values()
                    .map(|data| entry_bytes(data.len()))
                    .sum::<u64>();
            if tar_bytes > MAX_TAR_BYTES {
                return Err(invalid("the unpacked tar archive exceeds its size limit"));
            }
        }
        let write = || -> io::Result<()> {
            let mut out = BufWriter::new(fs::File::create(path)?);
            match format {
                BundleFormat::Tar => self.write_tar(&mut out, &index)?,
                BundleFormat::Zstd => {
                    let mut encoder = zstd::stream::write::Encoder::new(&mut out, ZSTD_LEVEL)?;
                    encoder.window_log(ZSTD_WINDOW_LOG)?;
                    encoder.include_checksum(true)?;
                    encoder.include_contentsize(false)?;
                    self.write_tar(&mut encoder, &index)?;
                    encoder.finish()?;
                }
            }
            out.flush()
        };
        write().map_err(|source| BundleError::Io {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Reads and checks a bundle.
    pub fn read(mut input: impl Read) -> Result<Self, BundleError> {
        let mut magic = [0; 4];
        input.read_exact(&mut magic).map_err(invalid)?;
        let input = magic.as_slice().chain(input);
        if magic == ZSTD_MAGIC {
            Self::read_zstd(input, MAX_TAR_BYTES)
        } else {
            Self::read_tar(input, BundleFormat::Tar)
        }
    }

    fn read_zstd(input: impl Read, limit: u64) -> Result<Self, BundleError> {
        let mut decoder = zstd::stream::read::Decoder::new(input)
            .map_err(invalid)?
            .single_frame();
        decoder.window_log_max(ZSTD_WINDOW_LOG).map_err(invalid)?;
        let mut limited = (&mut decoder).take(limit + 1);
        let result = Self::read_tar(&mut limited, BundleFormat::Zstd).and_then(|bundle| {
            // Tar iteration stops at the first zero block. Check the rest so
            // the decoder validates the frame checksum and counts its trailer.
            let mut buffer = [0; 4096];
            let mut zeros = 0;
            loop {
                let n = limited.read(&mut buffer).map_err(invalid)?;
                if n == 0 {
                    break;
                }
                if buffer[..n].iter().any(|&byte| byte != 0) {
                    return Err(invalid("unexpected data after the tar archive"));
                }
                zeros += n;
            }
            if zeros < 512 {
                return Err(invalid("missing tar end blocks"));
            }
            Ok(bundle)
        });
        if limited.limit() == 0 {
            return Err(invalid("the unpacked tar archive exceeds its size limit"));
        }
        let bundle = result?;
        if !decoder.finish().fill_buf().map_err(invalid)?.is_empty() {
            return Err(invalid("unexpected data after the Zstandard frame"));
        }
        Ok(bundle)
    }

    fn read_tar(input: impl Read, format: BundleFormat) -> Result<Self, BundleError> {
        let mut archive = tar::Archive::new(input);
        // Format 2 uses regular ustar entries. Inspect headers directly so
        // extension entries cannot be consumed before the size checks below.
        let mut entries = archive
            .entries()
            .map_err(invalid)?
            .raw(format == BundleFormat::Zstd);

        let mut first = entries
            .next()
            .ok_or_else(|| invalid("the archive is empty"))?
            .map_err(invalid)?;
        if entry_path(&first)? != INDEX_PATH {
            return Err(invalid(format!("the first file must be {INDEX_PATH}")));
        }
        if format == BundleFormat::Zstd {
            check_index_size(first.size())?;
        }
        let index: Index = serde_json::from_slice(&read_entry(&mut first)?)
            .map_err(|e| invalid(format!("{INDEX_PATH} can't be read: {e}")))?;
        if index.format != format as u32 {
            return Err(invalid(format!(
                "the archive encoding expects format {format}, but the index says {}",
                index.format
            )));
        }
        let mut expected: BTreeMap<String, IndexEntry> = index
            .files
            .into_iter()
            .map(|entry| (entry.path.clone(), entry))
            .collect();

        let mut files = BTreeMap::new();
        let mut remaining = MAX_BUNDLE_BYTES;
        for entry in entries {
            let mut entry = entry.map_err(invalid)?;
            let path = entry_path(&entry)?;
            // Removing it means a second copy of the same path is refused too.
            let listed = expected.remove(&path).ok_or_else(|| {
                invalid(format!(
                    "`{path}` is not listed in the index, or appears twice"
                ))
            })?;
            if entry.size() != listed.size {
                return Err(BundleError::HashMismatch(path));
            }
            remaining = remaining.checked_sub(listed.size).ok_or_else(|| {
                invalid(format!("files exceed the {MAX_BUNDLE_BYTES} byte limit"))
            })?;
            let data = read_entry(&mut entry)?;
            if data.len() as u64 != listed.size
                || blake3::hash(&data).to_hex().as_str() != listed.blake3
            {
                return Err(BundleError::HashMismatch(path));
            }
            files.insert(path, data);
        }
        if let Some(path) = expected.keys().next() {
            return Err(invalid(format!(
                "`{path}` is listed in the index but missing"
            )));
        }
        // Checks the paths, the total size and the manifest.
        let mut bundle = Self::from_files(files)?;
        bundle.format = format;
        Ok(bundle)
    }

    /// Reads and checks the bundle at `path`.
    pub fn read_path(path: impl AsRef<Path>) -> Result<Self, BundleError> {
        let path = path.as_ref();
        let file = fs::File::open(path).map_err(|source| BundleError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::read(io::BufReader::new(file))
    }

    /// Unpacks every file into `dir`, which is created if needed. Existing files are never
    /// overwritten: unpacking fails instead.
    pub fn extract_to(&self, dir: impl AsRef<Path>) -> Result<(), BundleError> {
        for (path, data) in &self.files {
            // `check_path` has ruled out absolute paths and `..`, so this stays in `dir`.
            let target = dir.as_ref().join(path);
            let io = |source| BundleError::Io {
                path: target.clone(),
                source,
            };
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(io)?;
            }
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .and_then(|mut file| file.write_all(data))
                .map_err(io)?;
        }
        Ok(())
    }
}

fn check_index_size(size: u64) -> Result<(), BundleError> {
    if size > MAX_INDEX_BYTES {
        return Err(invalid(format!(
            "the index exceeds its {MAX_INDEX_BYTES} byte limit"
        )));
    }
    Ok(())
}

/// Paths in a bundle must stay inside it: relative, `/` between folders, no empty, `.`
/// or `..` parts, no `\` or `:`, and at most 255 bytes.
fn check_path(path: &str) -> Result<(), BundleError> {
    let bad = path.is_empty()
        || path.len() > 255
        || path == INDEX_PATH
        || path.starts_with('/')
        || path.contains(['\\', ':', '\0'])
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..");
    if bad {
        Err(invalid(format!("the path `{path}` is not allowed")))
    } else {
        Ok(())
    }
}

/// The path of a tar entry. Only regular files are allowed: no links or folders.
fn entry_path<R: Read>(entry: &tar::Entry<'_, R>) -> Result<String, BundleError> {
    let raw = entry.path_bytes();
    let path = String::from_utf8_lossy(&raw).into_owned();
    if entry.header().entry_type() != tar::EntryType::Regular {
        return Err(invalid(format!("`{path}` is not a regular file")));
    }
    Ok(path)
}

/// Reads one entry, refusing anything too big before reading it.
fn read_entry<R: Read>(entry: &mut tar::Entry<'_, R>) -> Result<Vec<u8>, BundleError> {
    let size = entry.size();
    if size > MAX_BUNDLE_BYTES {
        return Err(invalid(format!("a file is {size} bytes, which is too big")));
    }
    let mut data = Vec::new();
    entry.read_to_end(&mut data).map_err(invalid)?;
    Ok(data)
}

/// Appends a file with a header that doesn't depend on who packed it, or when.
fn append<W: Write>(builder: &mut tar::Builder<W>, path: &str, data: &[u8]) -> io::Result<()> {
    let mut header = tar::Header::new_ustar();
    header.set_path(path)?;
    header.set_size(data.len() as u64);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_cksum();
    builder.append(&header, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "manifest_version = 1\n[app]\nname = \"hello_world\"\nversion = \"0.1.0\"\n[execution]\nentry = \"hello.wasm\"\n";
    /// The smallest valid module. Its contents don't matter to bundles.
    const WASM: &[u8] = b"\0asm\x01\0\0\0";

    fn bundle() -> Bundle {
        Bundle::from_files(BTreeMap::from([
            (MANIFEST_PATH.to_owned(), MANIFEST.as_bytes().to_vec()),
            ("hello.wasm".to_owned(), WASM.to_vec()),
        ]))
        .unwrap()
    }

    /// Builds a tar by hand, to make archives that `Bundle::to_bytes` never would.
    fn raw_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, data) in entries {
            let mut header = tar::Header::new_ustar();
            // Set the name directly, so paths `set_path` would refuse can be tested.
            header.as_old_mut().name[..path.len()].copy_from_slice(path.as_bytes());
            header.set_size(data.len() as u64);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            builder.append(&header, *data).unwrap();
        }
        builder.into_inner().unwrap()
    }

    #[test]
    fn packs_the_same_bytes_every_time_and_reads_them_back() {
        let original = bundle();
        assert_eq!(original.to_bytes(), bundle().to_bytes());
        assert_eq!(original.file_name(), "hello_world-0.1.0.omni");

        let read = Bundle::read(original.to_bytes().as_slice()).unwrap();
        assert_eq!(read.files(), original.files());
        assert_eq!(read.digest(), original.digest());

        let dir = tempfile::tempdir().unwrap();
        read.extract_to(dir.path()).unwrap();
        assert_eq!(
            Bundle::from_dir(dir.path()).unwrap().digest(),
            original.digest()
        );
        assert!(read.extract_to(dir.path()).is_err(), "never overwrites");
    }

    #[test]
    fn both_formats_keep_the_format_one_digest() {
        let original = bundle();
        // The original format 1 serializer writes these exact fields in this order.
        let legacy_index = format!(
            r#"{{"format":1,"files":[{{"path":"app.toml","size":{},"blake3":"{}"}},{{"path":"hello.wasm","size":{},"blake3":"{}"}}]}}"#,
            MANIFEST.len(),
            blake3::hash(MANIFEST.as_bytes()).to_hex(),
            WASM.len(),
            blake3::hash(WASM).to_hex()
        );
        let legacy = raw_tar(&[
            (INDEX_PATH, legacy_index.as_bytes()),
            (MANIFEST_PATH, MANIFEST.as_bytes()),
            ("hello.wasm", WASM),
        ]);
        let digest = Digest(blake3::hash(legacy_index.as_bytes()));
        let plain = Bundle::read(legacy.as_slice()).unwrap();
        assert_eq!(plain.format(), BundleFormat::Tar);
        assert_eq!(plain.digest(), digest);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.omni");
        original
            .write_to_path_with_format(&path, BundleFormat::Zstd)
            .unwrap();
        let compressed = fs::read(&path).unwrap();
        original
            .write_to_path_with_format(&path, BundleFormat::Zstd)
            .unwrap();
        assert_eq!(compressed, fs::read(&path).unwrap());
        assert!(compressed.len() < original.to_bytes().len());
        let decoded = Bundle::read_path(path).unwrap();
        assert_eq!(decoded.format(), BundleFormat::Zstd);
        assert_eq!(decoded.files(), plain.files());
        assert_eq!(decoded.digest(), digest);
    }

    #[test]
    fn compression_level_does_not_affect_the_digest() {
        let original = bundle();
        let mut tar = Vec::new();
        original
            .write_tar(&mut tar, &original.index_bytes(BundleFormat::Zstd))
            .unwrap();
        for level in [1, 5] {
            let compressed = zstd::stream::encode_all(tar.as_slice(), level).unwrap();
            assert_eq!(
                Bundle::read(compressed.as_slice()).unwrap().digest(),
                original.digest()
            );
        }
    }

    #[test]
    fn stops_at_the_decoded_tar_limit() {
        let original = bundle();
        let mut tar = Vec::new();
        original
            .write_tar(&mut tar, &original.index_bytes(BundleFormat::Zstd))
            .unwrap();
        let compressed = zstd::stream::encode_all(tar.as_slice(), ZSTD_LEVEL).unwrap();
        assert!(Bundle::read_zstd(compressed.as_slice(), tar.len() as u64).is_ok());
        for limit in [512, tar.len() as u64 - 512] {
            let err = Bundle::read_zstd(compressed.as_slice(), limit).unwrap_err();
            assert!(err.to_string().contains("exceeds its size limit"), "{err}");
        }
    }

    #[test]
    fn checks_the_frame_end_and_archive_format() {
        let original = bundle();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.omni");
        original
            .write_to_path_with_format(&path, BundleFormat::Zstd)
            .unwrap();
        let mut bytes = fs::read(path).unwrap();
        assert!(Bundle::read(&bytes[..bytes.len() - 1]).is_err());
        bytes.push(0);
        assert!(Bundle::read(bytes.as_slice()).is_err());

        let compressed_v1 =
            zstd::stream::encode_all(original.to_bytes().as_slice(), ZSTD_LEVEL).unwrap();
        let err = Bundle::read(compressed_v1.as_slice()).unwrap_err();
        assert!(err.to_string().contains("index says 1"), "{err}");
    }

    #[test]
    fn refuses_files_that_are_not_in_the_index() {
        let bytes = bundle().to_bytes();
        let index = Bundle::read(bytes.as_slice())
            .unwrap()
            .index_bytes(BundleFormat::Tar);
        let smuggled = raw_tar(&[
            (INDEX_PATH, index.as_slice()),
            (MANIFEST_PATH, MANIFEST.as_bytes()),
            ("hello.wasm", WASM),
            ("extra.wasm", b"surprise"),
        ]);
        let err = Bundle::read(smuggled.as_slice()).unwrap_err();
        assert!(err.to_string().contains("extra.wasm"), "{err}");
    }

    #[test]
    fn refuses_paths_that_leave_the_bundle() {
        for path in ["../evil.wasm", "/etc/passwd", "a/../../evil", "a\\b"] {
            let mut files = bundle().files().clone();
            files.insert(path.to_owned(), b"x".to_vec());
            assert!(Bundle::from_files(files).is_err(), "{path}");
        }
    }
}
