//! Config composition: the search path Hydra looks for configs in, where the text of a
//! config comes from, and the resolution of defaults-list entries to config files.

mod defaults;
mod search_path;
mod source;
#[cfg(test)]
pub(crate) mod test_support;

pub use defaults::{Resolution, ResolvedDefault, resolve_default};
pub use search_path::{
    ConfigFile, ConfigLocation, ConfigSearchPath, ResolvedSearchPath, SearchPathRoot,
    hydra_searchpath,
};
pub use source::{ConfigDocument, NoOpenDocuments, OpenDocuments};
