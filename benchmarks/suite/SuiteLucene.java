// One durable writer per TSV append. The reader stays open until stdin closes.
import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.io.PrintWriter;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Set;
import java.util.StringJoiner;

import org.apache.lucene.analysis.core.WhitespaceAnalyzer;
import org.apache.lucene.codecs.lucene912.Lucene912Codec;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.StoredField;
import org.apache.lucene.document.StringField;
import org.apache.lucene.document.TextField;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.Term;
import org.apache.lucene.search.BooleanClause;
import org.apache.lucene.search.BooleanQuery;
import org.apache.lucene.search.IndexSearcher;
import org.apache.lucene.search.TermQuery;
import org.apache.lucene.search.similarities.BM25Similarity;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FSDirectory;

public final class SuiteLucene {
    private static final Set<String> ID_ONLY = Set.of("id");

    private static void write(Directory dir, Path source) throws Exception {
        try (var analyzer = new WhitespaceAnalyzer(2048);
             var writer = new IndexWriter(dir, new IndexWriterConfig(analyzer)
                 .setOpenMode(IndexWriterConfig.OpenMode.CREATE_OR_APPEND)
                 .setSimilarity(new BM25Similarity())
                 .setCodec(new Lucene912Codec(Lucene912Codec.Mode.BEST_COMPRESSION))
                 .setCommitOnClose(false))) {
            long expected = writer.getDocStats().numDocs + 1L;
            if (source != null) {
                try (var lines = Files.newBufferedReader(source, StandardCharsets.UTF_8)) {
                    String line;
                    while ((line = lines.readLine()) != null) {
                        String[] fields = line.split("\t", -1);
                        if (fields.length != 4 || !fields[0].equals(Long.toString(expected++))) {
                            throw new IllegalArgumentException("Noncontiguous or invalid TSV row");
                        }
                        var doc = new Document();
                        doc.add(new StringField("id", fields[0], Field.Store.YES));
                        doc.add(new StoredField("url", fields[1]));
                        doc.add(new StoredField("title", fields[2]));
                        doc.add(new TextField("body", fields[3], Field.Store.YES));
                        writer.addDocument(doc);
                    }
                }
            }
            writer.commit();
        }
    }

    private static IndexSearcher searcher(DirectoryReader reader) {
        var s = new IndexSearcher(reader);
        s.setSimilarity(new BM25Similarity());
        s.setQueryCache(null);
        return s;
    }

    private static String query(IndexSearcher s, String[] args) throws Exception {
        var query = new BooleanQuery.Builder();
        for (int i = 2; i < args.length; ++i) {
            query.add(new TermQuery(new Term("body", args[i])), BooleanClause.Occur.SHOULD);
        }
        var hits = s.search(query.build(), Integer.parseInt(args[1])).scoreDocs;
        var fields = s.storedFields();
        var ids = new StringJoiner(" ");
        for (var hit : hits) ids.add(fields.document(hit.doc, ID_ONLY).get("id"));
        return ids.toString();
    }

    private static String get(IndexSearcher s, String id) throws Exception {
        var hits = s.search(new TermQuery(new Term("id", id)), 1).scoreDocs;
        if (hits.length == 0) return "";
        Document d = s.storedFields().document(hits[0].doc);
        return String.join("\t", d.get("url"), d.get("title"), d.get("body"));
    }

    private static void serve(Directory dir) throws Exception {
        if (!DirectoryReader.indexExists(dir)) write(dir, null);
        DirectoryReader reader = DirectoryReader.open(dir);
        try (var in = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
             var out = new PrintWriter(System.out, true, StandardCharsets.UTF_8)) {
            var s = searcher(reader);
            out.println("READY");
            String line;
            while ((line = in.readLine()) != null) {
                String[] args = line.split("\t", -1);
                switch (args[0]) {
                    case "COUNT" -> out.println(reader.numDocs());
                    case "QUERY" -> out.println(query(s, args));
                    case "GET" -> out.println(get(s, args[1]));
                    case "REFRESH" -> {
                        var next = DirectoryReader.openIfChanged(reader);
                        if (next != null) {
                            reader.close();
                            reader = next;
                            s = searcher(reader);
                        }
                        out.println("READY");
                    }
                    default -> throw new IllegalArgumentException("Unknown command");
                }
            }
        } finally {
            reader.close();
        }
    }

    public static void main(String[] args) throws Exception {
        try (var dir = FSDirectory.open(Path.of(args[0]))) {
            switch (args[1]) {
                case "read" -> serve(dir);
                case "write" -> write(dir, Path.of(args[2]));
                default -> throw new IllegalArgumentException("Expected read or write");
            }
        }
    }
}
