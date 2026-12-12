use save_relay_3ds::sync::{FileInfo, SaveArchive};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;

pub struct MemArchive(RefCell<BTreeMap<String, Vec<u8>>>);

impl MemArchive {
    pub fn new(files: BTreeMap<String, Vec<u8>>) -> MemArchive {
        MemArchive(RefCell::new(files))
    }
    pub fn files(&self) -> BTreeMap<String, Vec<u8>> {
        self.0.borrow().clone()
    }
}

impl SaveArchive for MemArchive {
    fn list_files(&self) -> io::Result<Vec<FileInfo>> {
        Ok(self
            .0
            .borrow()
            .iter()
            .map(|(p, d)| FileInfo {
                path: p.clone(),
                size: d.len() as u64,
            })
            .collect())
    }
    fn read_file(&self, rel: &str) -> io::Result<Vec<u8>> {
        Ok(self.0.borrow()[rel].clone())
    }
    fn write_file(&self, rel: &str, data: &[u8]) -> io::Result<()> {
        self.0.borrow_mut().insert(rel.into(), data.to_vec());
        Ok(())
    }
    fn delete_file(&self, rel: &str) -> io::Result<()> {
        self.0.borrow_mut().remove(rel);
        Ok(())
    }
    fn commit(&self) -> io::Result<()> {
        Ok(())
    }
}
