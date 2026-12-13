//! An exact save whose unchanged ranges borrow the rollback copy. The writer's chunks
//! are arbitrary byte ranges; neither chunk boundaries nor lengths need match the copy.

use std::borrow::Cow;
use std::ops::Range;

pub struct ExactSave<'a> {
    base: &'a [u8],
    written: usize,
    // Non-overlapping changes in stream order; adjacent writes share one allocation.
    changes: Vec<(usize, Vec<u8>)>,
}

impl<'a> ExactSave<'a> {
    pub(super) fn new(base: &'a [u8]) -> Self {
        Self {
            base,
            written: 0,
            changes: Vec::new(),
        }
    }

    pub(super) fn append(&mut self, chunk: &[u8]) {
        let start = self.written;
        self.written += chunk.len();
        if self.base.get(start..self.written) == Some(chunk) {
            return;
        }
        if let Some((at, bytes)) = self.changes.last_mut()
            && *at + bytes.len() == start
        {
            bytes.extend_from_slice(chunk);
        } else {
            self.changes.push((start, chunk.to_vec()));
        }
    }

    /// Read a header or block. Only a range straddling changes needs assembly.
    pub fn get(&self, range: Range<usize>) -> Option<Cow<'_, [u8]>> {
        let Range { mut start, end } = range;
        if start > end || end > self.written {
            return None;
        }
        if start == end {
            return Some(Cow::Borrowed(&[]));
        }
        let i = self
            .changes
            .partition_point(|(at, data)| at + data.len() <= start);
        let mut buf = Vec::new();
        for (at, data) in &self.changes[i..] {
            if *at >= end {
                break;
            }
            if *at <= start && end <= at + data.len() && buf.is_empty() {
                return Some(Cow::Borrowed(&data[start - at..end - at]));
            }
            if start < *at {
                buf.extend_from_slice(self.base.get(start..*at)?);
                start = *at;
            }
            let stop = end.min(at + data.len());
            buf.extend_from_slice(&data[start - at..stop - at]);
            start = stop;
        }
        if buf.is_empty() {
            return self.base.get(start..end).map(Cow::Borrowed);
        }
        if start < end {
            buf.extend_from_slice(self.base.get(start..end)?);
        }
        Some(Cow::Owned(buf))
    }
}

impl<'a> From<&'a [u8]> for ExactSave<'a> {
    fn from(base: &'a [u8]) -> Self {
        Self {
            base,
            written: base.len(),
            changes: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_ranges_match_contiguous_bytes_for_every_chunk_size() {
        let base = b"abcdefghijklmnopqrstuvwx";
        for after in [
            base.as_slice(),
            b"12cdefgHiJKlmnopqrX",
            b"abcdefghXjklmnopqrstuvwx-and-more",
            b"",
        ] {
            for size in 1..=after.len() + 1 {
                let mut save = ExactSave::new(base);
                for chunk in after.chunks(size) {
                    save.append(chunk);
                }
                for i in 0..=after.len() {
                    for j in i..=after.len() + 1 {
                        assert_eq!(save.get(i..j).as_deref(), after.get(i..j));
                    }
                }
            }
        }
    }
}
