use crate::comparator::bytewise::BytewiseComparator;
use crate::error::{Error, Result};
use crate::iterator::traits::Cursor;
use crate::table::block::block::BlockIter;
use crate::table::format::{BlockHandle, read_block};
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

        todo!()
    }

    /// The same, backwards: `index.prev()`, open, `seek_to_last`.
    fn skip_empty_backward(&mut self) {
        todo!()
    }

    fn fail(&mut self, e: Error) {
        todo!()
    } // keep the FIRST error; data = None; data_offset = None
}

impl Cursor for TwoLevelIterator {
    fn valid(&self) -> bool {
        todo!()
    }

    fn seek_to_first(&mut self) {
        todo!()
    }

    fn seek_to_last(&mut self) {
        todo!()
    }

    fn seek(&mut self, target: &[u8]) {
        todo!()
    }

    fn next(&mut self) {
        todo!()
    }

    fn prev(&mut self) {
        todo!()
    }

    fn key(&self) -> &[u8] {
        todo!()
    }

    fn value(&self) -> &[u8] {
        todo!()
    }

    fn status(&self) -> crate::Result<()> {
        todo!()
    }
}
