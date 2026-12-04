use crate::env::WritableFile;

pub struct PosixWritableFile;

impl WritableFile for PosixWritableFile {
    fn append(&mut self, data: &[u8]) -> crate::Result<()> {
        todo!()
    }

    fn flush(&mut self) -> crate::Result<()> {
        todo!()
    }

    fn sync(&mut self) -> crate::Result<()> {
        todo!()
    }

    fn close(self: Box<Self>) -> crate::Result<()> {
        todo!()
    }
}