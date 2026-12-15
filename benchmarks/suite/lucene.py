"""Lucene 9.12.3 on JDK 21."""
from native_bm25 import BIN, Native


class Engine(Native):
    version = "9.12.3"
    segment_suffixes = (".si",)
    stored_suffixes = (".fdt", ".fdx", ".fdm")
    opaque_suffixes = (".cfs", ".cfe", ".tmp")
    notes = ("Lucene Core, BM25 body OR, whitespace analysis, Lucene912 BEST_COMPRESSION, "
             "keyword ID for lookup. All persistent files. Separate commit process, "
             "reader refresh and stored ID fetch included. For noncompound indexes "
             "the proxy subtracts .fdt/.fdx/.fdm and includes IDs and metadata.")
    command = ["java", "-XX:ActiveProcessorCount=1", "-Xmx2g", "--add-modules=jdk.incubator.vector",
               "-cp", f"{BIN}/lucene:{BIN}/lucene/*", "SuiteLucene"]
