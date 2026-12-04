use crate::env::RandomAccessFile;

pub struct PosixRandomAccessFile;

impl RandomAccessFile for PosixRandomAccessFile {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> crate::Result<usize> {
        todo!()
    }
}