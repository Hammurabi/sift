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
import org.apache.lucene.index.TieredMergePolicy;
import org.apache.lucene.search.BooleanClause;
import org.apache.lucene.search.BooleanQuery;
import org.apache.lucene.search.IndexSearcher;
import org.apache.lucene.search.ScoreDoc;
import org.apache.lucene.search.TermQuery;
import org.apache.lucene.search.similarities.BM25Similarity;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FSDirectory;

public final class SuiteLucene {
    private static final Set<String> ID_ONLY = Set.of("id");

    private static void write(Directory dir, Path source) throws Exception {
        write(dir, source, null);
    }

    private record Trial(boolean extraFields, boolean speed) {}

    private static void write(Directory dir, Path source, Trial trial) throws Exception {
        try (var analyzer = new WhitespaceAnalyzer(2048)) {
            var config = new IndexWriterConfig(analyzer)
                 .setOpenMode(IndexWriterConfig.OpenMode.CREATE_OR_APPEND)
                 .setSimilarity(new BM25Similarity())
                 .setCodec(new Lucene912Codec(Lucene912Codec.Mode.BEST_COMPRESSION))
                 .setCommitOnClose(false);
            if (trial != null) {
                var merge = new TieredMergePolicy();
                merge.setNoCFSRatio(0.0);
                config.setMergePolicy(merge).setUseCompoundFile(false);
                if (trial.speed()) config.setCodec(new Lucene912Codec(Lucene912Codec.Mode.BEST_SPEED));
            }
            append(dir, source, config, trial);
        }
    }

    private static void append(Directory dir, Path source, IndexWriterConfig config, Trial trial)
            throws Exception {
        try (var writer = new IndexWriter(dir, config)) {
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
                        if (trial != null && trial.extraFields()) {
                            doc.add(new TextField("url", fields[1], Field.Store.YES));
                            doc.add(new TextField("title", fields[2], Field.Store.YES));
                        } else {
                            doc.add(new StoredField("url", fields[1]));
                            doc.add(new StoredField("title", fields[2]));
                        }
                        doc.add(new TextField("body", fields[3], Field.Store.YES));
                        writer.addDocument(doc);
                    }
                }
            }
            if (trial != null) writer.forceMerge(1);
            writer.commit();
        }
    }

    private static IndexSearcher searcher(DirectoryReader reader) {
        var s = new IndexSearcher(reader);
        s.setSimilarity(new BM25Similarity());
        s.setQueryCache(null);
        return s;
    }

    private static ScoreDoc[] ranked(IndexSearcher s, String[] args) throws Exception {
        var query = new BooleanQuery.Builder();
        for (int i = 2; i < args.length; ++i) {
            query.add(new TermQuery(new Term("body", args[i])), BooleanClause.Occur.SHOULD);
        }
        return s.search(query.build(), Integer.parseInt(args[1])).scoreDocs;
    }

    private static String query(IndexSearcher s, String[] args) throws Exception {
        var hits = ranked(s, args);
        var fields = s.storedFields();
        var ids = new StringJoiner(" ");
        for (var hit : hits) ids.add(fields.document(hit.doc, ID_ONLY).get("id"));
        return ids.toString();
    }

    // Diagnostic only. Merges can reorder document IDs. Rebuild a dense external
    // ID map from the reopened snapshot and verify every stored field against TSV.
    private static void diagnostic(Directory dir, String[] args) throws Exception {
        if (dir.listAll().length != 0) throw new IllegalArgumentException("Need an empty directory");
        var source = Path.of(args[2]);
        if (!Set.of("fields", "body").contains(args[3]) || !Set.of("best", "speed").contains(args[4])) {
            throw new IllegalArgumentException("Expected body/fields and best/speed");
        }
        var trial = new Trial(args[3].equals("fields"), args[4].equals("speed"));
        write(dir, source, trial);
        long bytes = 0;
        for (String file : dir.listAll()) bytes += dir.fileLength(file);
        try (var reader = DirectoryReader.open(dir);
             var in = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8))) {
            var s = searcher(reader);
            var lines = Files.readAllLines(source, StandardCharsets.UTF_8);
            if (reader.leaves().size() != 1 || reader.maxDoc() != lines.size()
                    || reader.numDocs() != lines.size()) throw new IllegalStateException("Bad snapshot");
            int[] map = new int[reader.maxDoc()];
            boolean[] seen = new boolean[map.length];
            var fields = s.storedFields();
            for (int i = 0; i < map.length; ++i) {
                var d = fields.document(i);
                int id = Integer.parseInt(d.get("id"));
                String row = String.join("\t", d.get("id"), d.get("url"), d.get("title"), d.get("body"));
                if (seen[id-1] || !row.equals(lines.get(id-1))) throw new IllegalStateException("Bad fields");
                seen[id-1] = true;
                map[i] = id;
            }
            var first = lines.get(0).split("\t", -1);
            if (reader.docFreq(new Term("url", first[1])) != (trial.extraFields() ? 1 : 0)
                    || reader.docFreq(new Term("title", first[2].split(" ")[0]))
                        != (trial.extraFields() ? map.length : 0)) {
                throw new IllegalStateException("Wrong field configuration");
            }
            System.out.println("SIZE\t" + bytes + "\t" + map.length + "\t" + (4L * map.length));
            String line;
            while ((line = in.readLine()) != null) {
                String[] q = line.split("\t", -1);
                String stored = query(s, q);
                var mapped = new StringJoiner(" ");
                for (var hit : ranked(s, q)) mapped.add(Integer.toString(map[hit.doc]));
                if (!stored.equals(mapped.toString())) throw new IllegalStateException("ID mismatch");
                System.out.println("HITS\t" + reader.docFreq(new Term("body", q[2])) + "\t" + stored);
            }
        }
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
                case "diagnostic" -> diagnostic(dir, args);
                default -> throw new IllegalArgumentException("Expected read, write or diagnostic");
            }
        }
    }
}
