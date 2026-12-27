//! codenav as a library. The graph and its file format (`graph`, with the types it
//! stores) are always built, also for WebAssembly; the `indexer` feature adds everything
//! that builds graphs from sources and serves them.

pub mod communities;
pub mod graph;
pub mod lang;
pub mod packages;

#[cfg(feature = "indexer")]
mod arguments;
#[cfg(feature = "indexer")]
pub mod cycles;
#[cfg(feature = "indexer")]
pub mod diff_impact;
#[cfg(feature = "indexer")]
pub mod embeddings;
#[cfg(feature = "indexer")]
pub mod explore;
#[cfg(feature = "indexer")]
pub mod extract;
#[cfg(feature = "indexer")]
mod git;
#[cfg(feature = "indexer")]
mod go_names;
#[cfg(feature = "indexer")]
mod import_uses;
#[cfg(feature = "indexer")]
pub mod indexer;
#[cfg(feature = "indexer")]
pub mod insights;
#[cfg(feature = "indexer")]
mod js_modules;
#[cfg(feature = "indexer")]
mod js_scopes;
#[cfg(feature = "indexer")]
mod js_values;
#[cfg(feature = "indexer")]
pub mod live;
#[cfg(feature = "indexer")]
pub mod mcp;
#[cfg(feature = "indexer")]
pub mod members;
#[cfg(feature = "indexer")]
pub mod output;
#[cfg(feature = "indexer")]
mod python_scopes;
#[cfg(feature = "indexer")]
mod python_values;
#[cfg(feature = "indexer")]
pub mod query;
#[cfg(feature = "indexer")]
pub mod resolve;
#[cfg(feature = "indexer")]
mod rust_macros;
#[cfg(feature = "indexer")]
mod rust_names;
#[cfg(all(test, feature = "indexer"))]
mod test_git;
#[cfg(feature = "indexer")]
pub mod tests_for;
#[cfg(feature = "indexer")]
pub mod usages;
#[cfg(feature = "indexer")]
pub mod uses;
#[cfg(feature = "indexer")]
pub mod vcs;
