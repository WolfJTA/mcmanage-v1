//! Zips a backup directory for upload to Drive. Store-only (no
//! compression): world saves are already-compact region/anvil files, so
//! deflating them again buys little size for a lot of CPU, and a
//! store-only zip lets rawzip write the archive in one streaming pass
//! with no intermediate buffering of compressed output.

use rawzip::ZipArchiveWriter;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;

/// Writes every file under `src` into a new zip at `dest`, with paths
/// inside the archive relative to `src` (so the zip's root is the
/// backup's contents, not `backup-<timestamp>/...`). `dest` must not
/// already exist — this always creates a fresh file, matching how
/// `create_file`-style callers expect to use it.
pub fn write_dir(src: &Path, dest: &Path) -> io::Result<()> {
    let file = File::create(dest)?;
    let mut archive = ZipArchiveWriter::new(BufWriter::new(file));

    let mut stack = vec![(src.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let mut entries: Vec<_> = fs::read_dir(&dir)?.collect::<Result<_, _>>()?;
        // Stable order so repeated backups of unchanged data produce
        // byte-identical zips — not required by Drive, but makes manual
        // diffing of two backups' contents possible.
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                // Non-UTF-8 file names can't be represented in this
                // archive path scheme; skip rather than fail the whole
                // backup over one oddly-named file.
                eprintln!(
                    "[mc-daemon] skipping non-UTF-8 file name in backup: {}",
                    entry.path().display()
                );
                continue;
            };
            let archive_path = format!("{prefix}{name}");
            let file_type = entry.file_type()?;

            if file_type.is_dir() {
                archive
                    .new_dir(format!("{archive_path}/"))
                    .create()
                    .map_err(to_io_error)?;
                stack.push((entry.path(), format!("{archive_path}/")));
            } else if file_type.is_file() {
                write_file(&mut archive, &entry.path(), &archive_path)?;
            }
            // Symlinks are skipped: backup::copy_dir already resolves
            // through fs::copy rather than preserving links, so none
            // should appear here in practice, and rawzip's stored-entry
            // API has no symlink mode to put them in correctly anyway.
        }
    }

    let mut buffered = archive.finish().map_err(to_io_error)?;
    buffered.flush()
}

fn write_file<W: Write>(archive: &mut ZipArchiveWriter<W>, src: &Path, archive_path: &str) -> io::Result<()> {
    let (mut entry, config) = archive
        .new_file(archive_path)
        .start()
        .map_err(to_io_error)?;
    let mut writer = config.wrap(&mut entry);

    let mut source = File::open(src)?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = source.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
    }

    let (_, descriptor) = writer.finish().map_err(to_io_error)?;
    entry.finish(descriptor).map_err(to_io_error)?;
    Ok(())
}

fn to_io_error(e: rawzip::Error) -> io::Error {
    io::Error::new(io::ErrorKind::Other, format!("zip error: {e}"))
}