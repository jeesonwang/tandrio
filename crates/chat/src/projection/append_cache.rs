use std::io::{self, Read, Seek, SeekFrom, Write};

use sha2::{Digest, Sha256};

#[cfg(test)]
thread_local! {
    pub(super) static SOURCE_RECHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// A miss proves the ID was absent from a verified file. Possible hits
// still run the ordinary exact historical parser and duplicate recovery.
pub(super) struct AppendValidation {
    pub(super) file: Option<ValidatedBytes>,
    ids: [u64; 1024],
    _hold: protocol::ContentReservation,
}

impl AppendValidation {
    pub(super) fn try_new(
        reserve: impl FnOnce(usize) -> Result<protocol::ContentReservation, protocol::BudgetExceeded>,
    ) -> Option<Box<Self>> {
        let hold = reserve(std::mem::size_of::<Self>()).ok()?;
        Some(Box::new(Self {
            file: None,
            ids: [0; 1024],
            _hold: hold,
        }))
    }

    pub(super) fn contains_possible(&self, id: &str) -> bool {
        id_bits(id)
            .into_iter()
            .all(|bit| (self.ids[bit / 64] & (1 << (bit % 64))) != 0)
    }

    pub(super) fn insert(&mut self, id: &str) {
        for bit in id_bits(id) {
            self.ids[bit / 64] |= 1 << (bit % 64);
        }
    }

    pub(super) fn reset(&mut self) {
        self.file = None;
        self.ids.fill(0);
    }

    pub(super) fn reserved_bytes(&self) -> usize {
        self._hold.bytes()
    }

    pub(super) fn release_can_fund_current_bytes(&self, bytes: usize) -> bool {
        self._hold.release_can_fund_current_bytes(bytes)
    }
}

fn id_bits(id: &str) -> [usize; 4] {
    let hash = Sha256::digest(id.as_bytes());
    std::array::from_fn(|i| u16::from_le_bytes([hash[i * 2], hash[i * 2 + 1]]) as usize)
}

#[derive(Clone, Copy)]
pub(super) struct ValidatedBytes {
    digest: [u8; 32],
    pub(super) len: u64,
    pub(super) schema_version: u32,
}

impl ValidatedBytes {
    pub(super) fn matches(self, actual: Self) -> bool {
        self.len == actual.len && self.digest == actual.digest
    }

    pub(super) fn matches_file(self, file: &mut std::fs::File) -> io::Result<bool> {
        if file.metadata()?.len() != self.len {
            return Ok(false);
        }
        #[cfg(test)]
        SOURCE_RECHECKS.with(|checks| checks.set(checks.get() + 1));
        let mut hash = ValidationWriter::new(io::sink(), true);
        io::copy(
            &mut (&mut *file).take(self.len.saturating_add(1)),
            &mut hash,
        )?;
        file.seek(SeekFrom::Start(0))?;
        Ok(hash
            .validated(self.schema_version)
            .is_some_and(|actual| self.matches(actual)))
    }
}

pub(super) struct ValidationWriter<W> {
    output: W,
    hash: Option<Sha256>,
    len: u64,
}

impl<W> ValidationWriter<W> {
    pub(super) fn new(output: W, track: bool) -> Self {
        Self {
            output,
            hash: track.then(Sha256::new),
            len: 0,
        }
    }

    pub(super) fn observe(&mut self, bytes: &[u8]) {
        if let Some(hash) = self.hash.as_mut() {
            hash.update(bytes);
            self.len = self.len.saturating_add(bytes.len() as u64);
        }
    }

    pub(super) fn with_output<T>(self, output: T) -> ValidationWriter<T> {
        ValidationWriter {
            output,
            hash: self.hash,
            len: self.len,
        }
    }

    pub(super) fn validated(&self, schema_version: u32) -> Option<ValidatedBytes> {
        self.hash.as_ref().map(|hash| ValidatedBytes {
            digest: hash.clone().finalize().into(),
            len: self.len,
            schema_version,
        })
    }

    pub(super) fn untracked_output(&mut self) -> &mut W {
        debug_assert!(self.hash.is_none());
        &mut self.output
    }
}

impl<W: Write> Write for ValidationWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.output.write(bytes)?;
        self.observe(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}
