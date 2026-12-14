//! SIFT's embedded search library. All durable state belongs to a Store.
mod bootstrap;
mod cache;
mod cci;
pub mod crawl;
pub mod explore;
pub mod ingest;
mod passage;
pub mod query;
pub mod ranking;
pub mod runtime;
pub mod server;
pub mod store;
pub mod vector;
mod packed;
mod matcher;
mod lexicon;
mod posting;
mod tokenize;
