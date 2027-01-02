//! Tar unpacking.
//!
//! Deliberately does not use [`tar::Archive::unpack`]. That helper applies its
//! own idea of what is safe; we apply ours, through [`SafeExtractor`], so there
//! is exactly one policy to audit and to test.

use super::safe::SafeExtractor;
use crate::error::{ArchiveError, UnsafeEntry};
use std::cell::Cell;
use std::io::Read;
use tar::EntryType;

/// The most a tar may say about one entry ahead of the entry itself: long
/// names, long link names and PAX records.
///
/// The crate reads those whole into memory before it yields the entry they
/// describe, so no limit of [`SafeExtractor`]'s sees them: 2 GiB of a name
/// compresses to two megabytes. Real ones are a path and a few times.
const MAX_METADATA_BYTES: u64 = 1 << 20;

/// A reader that fails once `allowance`, while there is one, is used up.
struct Metered<'a, R> {
  inner: R,
  allowance: &'a Cell<Option<u64>>,
}

impl<R: Read> Read for Metered<'_, R> {
  fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
    let Some(left) = self.allowance.get() else {
      return self.inner.read(buffer);
    };
    if left == 0 && !buffer.is_empty() {
      return Err(std::io::Error::other(format!(
        "the records describing one entry are larger than {MAX_METADATA_BYTES} bytes"
      )));
    }
    let take = buffer
      .len()
      .min(usize::try_from(left).unwrap_or(usize::MAX));
    let n = self.inner.read(&mut buffer[..take])?;
    self.allowance.set(Some(left - n as u64));
    Ok(n)
  }
}

pub fn extract<R: Read>(reader: R, extractor: &mut SafeExtractor) -> Result<(), ArchiveError> {
  let allowance = Cell::new(None);
  let mut archive = tar::Archive::new(Metered {
    inner: reader,
    allowance: &allowance,
  });
  let mut entries = archive
    .entries()
    .map_err(|e| ArchiveError::Corrupt(format!("cannot read tar entries: {e}")))?;

  loop {
    // Between two entries the crate reads headers and metadata only, since
    // what is left of an entry is read to its end below.
    allowance.set(Some(MAX_METADATA_BYTES));
    let next = entries.next();
    allowance.set(None);
    let Some(entry) = next else { break };
    let mut entry =
      entry.map_err(|e| ArchiveError::Corrupt(format!("cannot read tar entry: {e}")))?;

    let raw = entry.path_bytes().into_owned();
    let name = String::from_utf8(raw).map_err(|_| ArchiveError::Unsafe {
      name: "<non-utf8>".into(),
      reason: UnsafeEntry::MalformedPath,
    })?;

    // A sparse file in the PAX format is an ordinary entry whose records say
    // that its data is a map of the holes and the pieces between them. Taken
    // for a file, it would be written as that, under a name GNU tar made up.
    if is_pax_sparse(&mut entry)? {
      return Err(extractor.reject(&name, UnsafeEntry::SpecialFile));
    }

    match entry.header().entry_type() {
      EntryType::Directory => extractor.directory(&name)?,
      EntryType::Regular | EntryType::Continuous => {
        let mode = entry.header().mode().ok();
        extractor.file(&name, mode, &mut entry)?;
      }
      // A symlink is the classic archive escape: plant `link -> /home/u`,
      // then write `link/.ssh/authorized_keys` in a later entry.
      EntryType::Symlink => return Err(extractor.reject(&name, UnsafeEntry::Symlink)),
      // A hard link is allowed only when it names an entry this archive
      // already wrote, and is then materialised as a copy. See
      // `SafeExtractor::hard_link`.
      EntryType::Link => {
        let link = entry
          .link_name()
          .ok()
          .flatten()
          .map(|p| p.to_string_lossy().into_owned());
        match link {
          Some(target) => {
            let mode = entry.header().mode().ok();
            extractor.hard_link(&name, &target, mode)?;
          }
          None => return Err(extractor.reject(&name, UnsafeEntry::HardLink)),
        }
      }
      EntryType::Char | EntryType::Block | EntryType::Fifo => {
        return Err(extractor.reject(&name, UnsafeEntry::SpecialFile));
      }
      // Sparse files would have to be expanded by hand; no plugin ships one.
      EntryType::GNUSparse => {
        return Err(extractor.reject(&name, UnsafeEntry::SpecialFile));
      }
      // Metadata records consumed by the tar crate itself.
      EntryType::XGlobalHeader | EntryType::XHeader => {}
      EntryType::GNULongName | EntryType::GNULongLink => {}
      _ => return Err(extractor.reject(&name, UnsafeEntry::SpecialFile)),
    }

    std::io::copy(&mut entry, &mut std::io::sink())
      .map_err(|e| ArchiveError::Corrupt(format!("cannot read tar entry: {e}")))?;
  }
  Ok(())
}

fn is_pax_sparse<R: Read>(entry: &mut tar::Entry<'_, R>) -> Result<bool, ArchiveError> {
  let corrupt = |e| ArchiveError::Corrupt(format!("cannot read tar records: {e}"));
  // Asked of an extension header itself, the crate would read its data.
  if !matches!(
    entry.header().entry_type(),
    EntryType::Regular | EntryType::Continuous
  ) {
    return Ok(false);
  }
  let Some(records) = entry.pax_extensions().map_err(corrupt)? else {
    return Ok(false);
  };
  for record in records {
    if record
      .map_err(corrupt)?
      .key_bytes()
      .starts_with(b"GNU.sparse.")
    {
      return Ok(true);
    }
  }
  Ok(false)
}
