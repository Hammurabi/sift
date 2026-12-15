//! Local TSV writer and persistent search process for the benchmark suite.
use std::env;
use std::error::Error;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, Occur, Query, TermQuery};
use tantivy::schema::{Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions,
                      Value, INDEXED, STORED};
use tantivy::tokenizer::WhitespaceTokenizer;
use tantivy::{Index, ReloadPolicy, Searcher, TantivyDocument, Term};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

struct Fields {
    id: Field,
    url: Field,
    title: Field,
    body: Field,
}

fn open(root: &Path) -> Result<(Index, Fields)> {
    let mut schema = Schema::builder();
    let options = TextOptions::default().set_stored().set_indexing_options(
        TextFieldIndexing::default().set_tokenizer("suite_whitespace")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions)
    );
    let fields = Fields {
        id: schema.add_u64_field("id", INDEXED | STORED),
        url: schema.add_text_field("url", STORED),
        title: schema.add_text_field("title", STORED),
        body: schema.add_text_field("body", options),
    };
    let index = if root.join("meta.json").exists() {
        Index::open_in_dir(root)?
    } else {
        Index::create_in_dir(root, schema.build())?
    };
    index.tokenizers().register("suite_whitespace", WhitespaceTokenizer::default());
    Ok((index, fields))
}

fn ingest(index: &Index, fields: &Fields, input: &Path) -> Result<()> {
    let mut writer = index.writer_with_num_threads::<TantivyDocument>(1, 128_000_000)?;
    let mut expected = index.reader()?.searcher().num_docs() + 1;
    for line in BufReader::new(File::open(input)?).lines() {
        let line = line?;
        let mut cols = line.split('\t');
        let id = cols.next().ok_or("Missing ID")?.parse::<u64>()?;
        let mut doc = TantivyDocument::default();
        doc.add_u64(fields.id, id);
        doc.add_text(fields.url, cols.next().ok_or("Missing URL")?);
        doc.add_text(fields.title, cols.next().ok_or("Missing title")?);
        doc.add_text(fields.body, cols.next().ok_or("Missing body")?);
        if cols.next().is_some() || id != expected {
            return Err("Noncontiguous or invalid TSV row".into());
        }
        writer.add_document(doc)?;
        expected += 1;
    }
    writer.commit()?;
    writer.wait_merging_threads()?;
    Ok(())
}

fn query(searcher: &Searcher, f: &Fields, args: &[&str]) -> Result<String> {
    let limit = args[1].parse::<usize>()?;
    let clauses = args[2..].iter().map(|word| {
        let term = Term::from_field_text(f.body, word);
        let query = TermQuery::new(term, IndexRecordOption::WithFreqs);
        (Occur::Should, Box::new(query) as Box<dyn Query>)
    }).collect();
    let query = BooleanQuery::new(clauses);
    let top = searcher.search(&query, &TopDocs::with_limit(limit))?;
    let mut ids = Vec::with_capacity(top.len());
    for (_, addr) in top {
        let doc: TantivyDocument = searcher.doc(addr)?;
        let id = doc.get_first(f.id).and_then(|v| v.as_u64()).ok_or("Invalid ID")?;
        ids.push(id.to_string());
    }
    Ok(ids.join(" "))
}

fn get(searcher: &Searcher, f: &Fields, id: u64) -> Result<String> {
    let query = TermQuery::new(Term::from_field_u64(f.id, id), IndexRecordOption::Basic);
    let top = searcher.search(&query, &TopDocs::with_limit(1))?;
    let Some((_, addr)) = top.into_iter().next() else { return Ok(String::new()) };
    let doc: TantivyDocument = searcher.doc(addr)?;
    let mut result = Vec::new();
    for field in [f.url, f.title, f.body] {
        let text = doc.get_first(field).and_then(|v| v.as_str()).ok_or("Missing stored text")?;
        result.push(text);
    }
    Ok(result.join("\t"))
}

fn serve(index: &Index, fields: &Fields) -> Result<()> {
    let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into()?;
    let mut searcher = reader.searcher();
    let mut out = io::stdout().lock();
    writeln!(out, "READY")?;
    out.flush()?;
    for line in io::stdin().lock().lines() {
        let line = line?;
        let args: Vec<_> = line.split('\t').collect();
        match args[0] {
            "QUERY" => writeln!(out, "{}", query(&searcher, fields, &args)?)?,
            "GET" => writeln!(out, "{}", get(&searcher, fields, args[1].parse()?)?)?,
            "COUNT" => writeln!(out, "{}", searcher.num_docs())?,
            "REFRESH" => {
                reader.reload()?;
                searcher = reader.searcher();
                writeln!(out, "READY")?;
            }
            _ => return Err("Unknown command".into()),
        }
        out.flush()?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().collect();
    let (index, fields) = open(Path::new(&args[1]))?;
    match args[2].as_str() {
        "write" => ingest(&index, &fields, Path::new(&args[3])),
        "read" => serve(&index, &fields),
        _ => Err("Expected read or write".into()),
    }
}
