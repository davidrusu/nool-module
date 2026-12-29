//! What a page can read: the files it was given, by name, and nothing else.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime, Duration};
use typst::syntax::{FileId, Source, VirtualRoot};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, World};

use crate::{FONTS, LIBRARY};

/// Names what is in a file: the same key, the same bytes.
pub type Key = [u8; 32];
/// Files by name; nothing, for one that is still on its way.
pub type Files = BTreeMap<String, Option<(Key, Bytes)>>;
/// Which files were read, as they were.
pub(crate) type Read = BTreeMap<String, Option<Option<Key>>>;

pub(crate) fn key(files: &Files, name: &str) -> Option<Option<Key>> {
    files.get(name).map(|f| f.as_ref().map(|f| f.0))
}

/// The world as a part of a page sees it: no packages, no clock.
pub(crate) struct Here {
    files: Arc<Files>,
    read: Mutex<Read>,
}

impl Here {
    pub fn new(files: &Arc<Files>) -> Self {
        Here { files: files.clone(), read: Mutex::default() }
    }

    pub fn read(&self) -> Read {
        self.read.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

fn no_packages() -> FileError {
    FileError::Other(Some("packages cannot be loaded in Nool: use what Typst itself has, for plots its shapes".into()))
}

impl World for Here {
    fn library(&self) -> &LazyHash<Library> {
        &LIBRARY
    }
    fn book(&self) -> &LazyHash<FontBook> {
        &FONTS.0
    }
    fn main(&self) -> FileId {
        unreachable!("only `typst::compile` asks")
    }
    fn source(&self, id: FileId) -> FileResult<Source> {
        Err(if id.root() == &VirtualRoot::Project { FileError::AccessDenied } else { no_packages() })
    }
    fn file(&self, id: FileId) -> FileResult<Bytes> {
        if id.root() != &VirtualRoot::Project {
            return Err(no_packages());
        }
        let name = id.vpath().get_without_slash();
        self.read.lock().unwrap_or_else(|p| p.into_inner()).insert(name.into(), key(&self.files, name));
        match self.files.get(name) {
            Some(Some((_, bytes))) => Ok(bytes.clone()),
            Some(None) => Err(FileError::Other(Some("the file is still on its way".into()))),
            None => Err(FileError::NotFound(name.into())),
        }
    }
    fn font(&self, index: usize) -> Option<Font> {
        FONTS.1.get(index).cloned()
    }
    fn today(&self, _: Option<Duration>) -> Option<Datetime> {
        None
    }
}
