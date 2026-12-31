//! Conditional and range responses from open files.

pub(crate) use tako_rs_io::file::INLINE_READ_MAX;
pub(crate) use tako_rs_io::file::OpenFile;
pub(crate) use tako_rs_io::file::Stamp;
pub(crate) use tako_rs_io::file::page_cache;
pub(crate) use tako_rs_io::file::read_whole;

pub(crate) mod conditional;
pub(crate) mod date;
pub(crate) mod etag;
pub(crate) mod range;
pub(crate) mod response;
