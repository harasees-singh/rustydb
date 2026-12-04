use crate::error::{Error, Result};
use crate::iterator::traits::Cursor;
use crate::table::block::block::BlockIter;
use crate::table::format::BlockHandle;
use crate::table::table::Table;
use std::sync::Arc;

pub struct TwoLevelIterator {
    table: Arc<Table>,
    index: BlockIter,
    data: Option<BlockIter>,
    data_offset: Option<u64>,
    status: Result<()>,
}

impl TwoLevelIterator {
    pub(crate) fn new(table: Arc<Table>) -> Self {
        TwoLevelIterator {
            table: Arc::clone(&table),
            index: table.index_iter(),
            data: None,
            data_offset: None,
            status: Ok(()),
        }
    }

    /// Opens the data block the index points at (none if the index is invalid).
    /// Does nothing if that block is already open. Callers then position `data`.
    fn set_data_block(&mut self) {
        if self.status.is_err() {
            return; // errors are sticky: `fail` already cleared `data`
        }
        if !self.index.valid() {
            self.data = None;
            self.data_offset = None;
            return;
        }

        let mut value = self.index.value();

        let handle = match BlockHandle::decode_from(&mut value) {
            Ok(h) => h,
            Err(e) => return self.fail(e),
        };

        if self.data_offset == Some(handle.offset) {
            return;
        }

        match self.table.data_iter(handle) {
            Ok(iter) => {
                self.data = Some(iter);
                self.data_offset = Some(handle.offset);
            }
            Err(e) => self.fail(e),
        }
    }

    /// After moving forward: while `data` is missing or exhausted and the index
    /// is valid, step the index, open its block, `seek_to_first`.
    fn skip_empty_forward(&mut self) {
        while self.valid() && self.index.valid() && !self.data_valid() {
            self.index.next();
            if self.index.valid() {
                self.set_data_block();
            }
            if let Some(data) = self.data.as_mut() {
                data.seek_to_first();
            }
        }
    }

    /// The same, backwards: `index.prev()`, open, `seek_to_last`.
    fn skip_empty_backward(&mut self) {
        while self.valid() && self.index.valid() && !self.data_valid() {
            self.index.prev();
            if self.index.valid() {
                self.set_data_block();
            }
            if let Some(data) = self.data.as_mut() {
                data.seek_to_last();
            }
        }
    }

    fn data_valid(&self) -> bool {
        self.data.as_ref().is_some_and(|d| d.valid())
    }

    fn fail(&mut self, e: Error) {
        if self.status.is_err() {
            return;
        }

        self.status = Err(e);
        self.data = None;
        self.data_offset = None;
    }
}

impl Cursor for TwoLevelIterator {
    fn valid(&self) -> bool {
        self.status.is_ok() && self.data_valid()
    }

    fn seek_to_first(&mut self) {
        self.index.seek_to_first();
        self.set_data_block();
        if let Some(data) = self.data.as_mut() {
            data.seek_to_first();
        }

        self.skip_empty_forward();
    }

    fn seek_to_last(&mut self) {
        self.index.seek_to_last();
        self.set_data_block();
        if let Some(data) = self.data.as_mut() {
            data.seek_to_last();
        }

        self.skip_empty_backward();
    }

    fn seek(&mut self, target: &[u8]) {
        self.index.seek(target);
        self.set_data_block();
        if let Some(data) = self.data.as_mut() {
            data.seek(target);
        }
        self.skip_empty_forward();
    }

    fn next(&mut self) {
        if let Some(data) = self.data.as_mut() {
            data.next();
        }
        self.skip_empty_forward();
    }

    fn prev(&mut self) {
        if let Some(data) = self.data.as_mut() {
            data.prev();
        }
        self.skip_empty_backward();
    }

    fn key(&self) -> &[u8] {
        self.data.as_ref().expect("key() on invalid iterator").key()
    }

    fn value(&self) -> &[u8] {
        self.data.as_ref().expect("value() on invalid iterator").value()
    }

    fn status(&self) -> Result<()> {
        self.status.clone()?;
        self.index.status()?;
        if let Some(data) = self.data.as_ref() {
            data.status()?;
        }
        Ok(())
    }
}
