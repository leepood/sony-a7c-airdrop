//! Streaming DVZip-stored CPIO archive builder for AirDrop `/Upload`.
//! Supports both local files (CLI) and streaming from an arbitrary `Read` source (daemon IPC).
//! Zero zlib compression overhead and constant ~64 KiB RAM footprint.

use anyhow::{ensure, Context, Result};
use owly_airdrop::proto::archive::{
    compress::DVZIP_PIECE,
    cpio::{odc_header, odc_trailer, Entry, MODE_DIR, MODE_FILE},
    extract::collision_name,
};
pub use owly_airdrop::proto::archive::cpio::ODC_MAX_SIZE;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

const STORED: u32 = 0x8000_0000;
const CHUNK_HEADER: usize = 4;

#[derive(Clone, Debug)]
pub struct StreamEntry {
    pub name: String,
    pub size: u64,
}

pub struct FileItem {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
}

pub fn build_items(paths: &[PathBuf]) -> Result<Vec<FileItem>> {
    let mut items: Vec<FileItem> = Vec::with_capacity(paths.len());
    for path in paths {
        let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
        ensure!(meta.is_file(), "not a regular file: {}", path.display());
        ensure!(
            meta.len() <= ODC_MAX_SIZE,
            "file exceeds 8 GiB CPIO odc limit ({} B): {}",
            meta.len(),
            path.display()
        );
        let base = path
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| format!("invalid filename: {}", path.display()))?
            .to_string();
        let mut name = base.clone();
        let mut n = 1;
        while items.iter().any(|i| i.name == name) {
            n += 1;
            name = collision_name(&base, n);
        }
        items.push(FileItem {
            path: path.clone(),
            name,
            size: meta.len(),
        });
    }
    Ok(items)
}

pub fn deduplicate_entries(raw: Vec<(String, u64)>) -> Vec<StreamEntry> {
    let mut entries: Vec<StreamEntry> = Vec::with_capacity(raw.len());
    for (base, size) in raw {
        let mut name = base.clone();
        let mut n = 1;
        while entries.iter().any(|e| e.name == name) {
            n += 1;
            name = collision_name(&base, n);
        }
        entries.push(StreamEntry { name, size });
    }
    entries
}

fn cpio_header(name: &str, mode: u32, size: u64, ino: usize, mtime: u64) -> Vec<u8> {
    odc_header(&Entry {
        name: name.into(),
        mode,
        size,
        nlink: 1 + u32::from(mode & MODE_DIR != 0),
        ino: ino as u32 + 1,
        uid: 501,
        gid: 20,
        mtime,
    })
}

fn root_entry() -> Vec<u8> {
    cpio_header(".", MODE_DIR | 0o755, 0, 0, 0)
}

fn file_entry_header(name: &str, size: u64, idx: usize, mtime: u64) -> Vec<u8> {
    let rel = format!("./{name}");
    cpio_header(&rel, MODE_FILE | 0o644, size, idx + 1, mtime)
}

pub fn total_length_entries(entries: &[StreamEntry]) -> Result<u64> {
    let mut plain = (root_entry().len() + odc_trailer().len()) as u64;
    for (idx, e) in entries.iter().enumerate() {
        ensure!(
            e.size <= ODC_MAX_SIZE,
            "file '{}' exceeds 8 GiB CPIO odc limit ({} B)",
            e.name,
            e.size
        );
        let hdr_len = file_entry_header(&e.name, e.size, idx, 0).len() as u64;
        plain = plain
            .checked_add(hdr_len)
            .and_then(|v| v.checked_add(e.size))
            .context("archive total size overflow")?;
    }
    let chunks = plain.div_ceil(DVZIP_PIECE as u64);
    let overhead = chunks
        .checked_mul(CHUNK_HEADER as u64)
        .context("archive chunk header size overflow")?;
    plain
        .checked_add(overhead)
        .context("archive wire size overflow")
}

struct DvZipWriter<'a> {
    buf: Vec<u8>,
    pos: usize,
    emit: &'a mut dyn FnMut(&[u8], usize) -> Result<()>,
}

impl<'a> DvZipWriter<'a> {
    fn new(emit: &'a mut dyn FnMut(&[u8], usize) -> Result<()>) -> Self {
        Self {
            buf: vec![0u8; CHUNK_HEADER + DVZIP_PIECE],
            pos: CHUNK_HEADER,
            emit,
        }
    }

    fn flush(&mut self, done: usize) -> Result<()> {
        let len = self.pos - CHUNK_HEADER;
        if len == 0 {
            return Ok(());
        }
        self.buf[..CHUNK_HEADER].copy_from_slice(&(len as u32 | STORED).to_be_bytes());
        (self.emit)(&self.buf[..self.pos], done)?;
        self.pos = CHUNK_HEADER;
        Ok(())
    }

    fn feed(&mut self, src: &mut dyn Read, done: usize) -> Result<u64> {
        let mut total = 0u64;
        loop {
            let n = match src.read(&mut self.buf[self.pos..]) {
                Ok(0) => return Ok(total),
                Ok(n) => n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err.into()),
            };
            self.pos += n;
            total += n as u64;
            if self.pos == self.buf.len() {
                self.flush(done)?;
            }
        }
    }
}

pub fn stream_write(
    items: &[FileItem],
    mut emit: impl FnMut(&[u8], usize) -> Result<()>,
) -> Result<()> {
    let mut w = DvZipWriter::new(&mut emit);
    w.feed(&mut root_entry().as_slice(), 0)?;
    for (idx, item) in items.iter().enumerate() {
        let file = fs::File::open(&item.path)
            .with_context(|| format!("open {}", Path::new(&item.path).display()))?;
        let meta = file.metadata()?;
        ensure!(
            meta.len() == item.size,
            "file size changed before transfer: {} (expected {}, got {})",
            item.path.display(),
            item.size,
            meta.len()
        );
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let hdr = file_entry_header(&item.name, item.size, idx, mtime);
        w.feed(&mut hdr.as_slice(), idx)?;
        let copied = w.feed(&mut file.take(item.size), idx)?;
        ensure!(
            copied == item.size,
            "file size changed during transfer: {} (copied {copied} of {})",
            item.path.display(),
            item.size
        );
    }
    w.feed(&mut odc_trailer().as_slice(), items.len())?;
    w.flush(items.len())?;
    Ok(())
}

/// Stream archive directly from a sequential byte reader (e.g., Unix socket fed by Fsys_Read).
pub fn stream_write_from_reader(
    entries: &[StreamEntry],
    reader: &mut dyn Read,
    mut emit: impl FnMut(&[u8], usize) -> Result<()>,
) -> Result<()> {
    let mut w = DvZipWriter::new(&mut emit);
    w.feed(&mut root_entry().as_slice(), 0)?;
    for (idx, e) in entries.iter().enumerate() {
        let hdr = file_entry_header(&e.name, e.size, idx, 0);
        w.feed(&mut hdr.as_slice(), idx)?;
        let mut exact = reader.take(e.size);
        let copied = w.feed(&mut exact, idx)?;
        ensure!(
            copied == e.size,
            "short stream for {}: got {copied} of {} bytes",
            e.name,
            e.size
        );
    }
    w.feed(&mut odc_trailer().as_slice(), entries.len())?;
    w.flush(entries.len())?;
    Ok(())
}
