//! A `GameSource` for public Dropbox shared links (#808).

use crate::error::{Error, Result};
use crate::gamefiles::{GameSource, RangeAnswer};
use crate::http::Transport;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Reads game files from public Dropbox shared links, one link per file path.
#[allow(dead_code)]
pub struct LinkSource {
    links: BTreeMap<String, String>,
    transport: Arc<dyn Transport>,
}

impl LinkSource {
    /// A source over `links` (file path to shared link), sending through `transport`.
    pub fn new(links: BTreeMap<String, String>, transport: Arc<dyn Transport>) -> LinkSource {
        LinkSource { links, transport }
    }
}

impl GameSource for LinkSource {
    fn service(&self) -> &'static str {
        "dropbox-link"
    }

    fn read_bounded(&self, _path: &str, _max: usize) -> Result<Vec<u8>> {
        Err(Error::Server("not built".into()))
    }

    fn fetch(&self, _path: &str, _start: u64, _len: u64) -> Result<RangeAnswer> {
        Err(Error::Server("not built".into()))
    }
}
