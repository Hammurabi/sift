"""Native Tantivy reader and writer built in release mode."""
from native_bm25 import BIN, Native


class Engine(Native):
    version = "0.24.2"
    notes = ("Rust Tantivy, BM25 body OR, whitespace analysis, default compressed store, "
             "numeric ID for lookup. All persistent files. Separate commit process, "
             "reader refresh and stored ID fetch included.")
    command = [BIN / "tantivy" / "build" / "release" / "suite-tantivy"]
