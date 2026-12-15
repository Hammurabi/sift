// Compare BM25 top-10 retrieval with a single shared reader. Lucene Core 9.12.3.
// Python supplies the exact corpus and expressions. Only ASCII terms,
// A AND B and A OR B are accepted. Query construction is in the timer.
import java.io.BufferedReader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.Locale;

import org.apache.lucene.analysis.standard.StandardAnalyzer;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.StoredField;
import org.apache.lucene.document.TextField;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.Term;
import org.apache.lucene.search.BooleanClause;
import org.apache.lucene.search.BooleanQuery;
import org.apache.lucene.search.IndexSearcher;
import org.apache.lucene.search.Query;
import org.apache.lucene.search.ScoreDoc;
import org.apache.lucene.search.TermQuery;
import org.apache.lucene.search.similarities.BM25Similarity;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FSDirectory;
import org.apache.lucene.util.Version;

public final class LuceneBench {
    private static void build(Directory dir, Path input) throws Exception {
        try (var analyzer = new StandardAnalyzer();
             var lines = Files.newBufferedReader(input, StandardCharsets.UTF_8);
             var writer = new IndexWriter(dir, new IndexWriterConfig(analyzer)
                     .setSimilarity(new BM25Similarity())
                     .setOpenMode(IndexWriterConfig.OpenMode.CREATE))) {
            int id = 0;
            String line;
            while ((line = lines.readLine()) != null) {
                var document = new Document();
                document.add(new TextField("body", line, Field.Store.NO));
                // The merge may reorder internal doc IDs. The source ID is
                // read only for the correctness check outside the timed loop.
                document.add(new StoredField("source", ++id));
                writer.addDocument(document);
            }
            writer.forceMerge(1);
            writer.commit();
            System.out.printf(Locale.ROOT,
                "{\"documents\":%d,\"lucene\":\"%s\"}%n", id, Version.LATEST);
        }
    }

    private static Query term(String token) {
        return new TermQuery(new Term("body", token));
    }

    private static Query expression(String text) {
        int split = text.indexOf(' ');
        if (split < 0) return term(text);
        int next = text.indexOf(' ', split + 1);
        BooleanClause.Occur occur = switch (text.substring(split + 1, next)) {
            case "AND" -> BooleanClause.Occur.MUST;
            case "OR" -> BooleanClause.Occur.SHOULD;
            default -> throw new IllegalArgumentException("Invalid expression " + text);
        };
        return new BooleanQuery.Builder()
            .add(term(text.substring(0, split)), occur)
            .add(term(text.substring(next + 1)), occur).build();
    }

    private static double percentile(long[] ns, int percentile) {
        return ns[(ns.length * percentile + 99) / 100 - 1] / 1000.0;
    }

    private static void run(Directory dir, int warm, int timed, String[] queries) throws Exception {
        try (DirectoryReader reader = DirectoryReader.open(dir)) {
            var searcher = new IndexSearcher(reader);
            searcher.setSimilarity(new BM25Similarity());
            searcher.setQueryCache(null);
            long[] times = new long[timed];
            long hits = 0;
            for (int i = 0; i < warm; ++i) {
                if (searcher.search(expression(queries[i % queries.length]), 10).scoreDocs.length != 10)
                    throw new IllegalStateException("query has fewer than ten matches");
            }
            long start = System.nanoTime();
            for (int i = 0; i < timed; ++i) {
                long t = System.nanoTime();
                ScoreDoc[] top = searcher.search(expression(queries[i % queries.length]), 10).scoreDocs;
                times[i] = System.nanoTime() - t;
                hits += top.length;
            }
            long elapsed = System.nanoTime() - start;
            Arrays.sort(times);
            ScoreDoc[] first = searcher.search(expression(queries[0]), 10).scoreDocs;
            int[] ids = new int[first.length];
            var stored = reader.storedFields();
            for (int i = 0; i < first.length; ++i) {
                ids[i] = stored.document(first[i].doc).getField("source").numericValue().intValue();
            }
            System.out.printf(Locale.ROOT,
                "{\"queries_per_second\":%.4f,\"p50_us\":%.3f,\"p95_us\":%.3f,\"p99_us\":%.3f,"
                + "\"results_returned\":%d,\"documents\":%d,\"first_ids\":%s}%n",
                1.0e9 * timed / elapsed, percentile(times, 50), percentile(times, 95),
                percentile(times, 99), hits, reader.numDocs(), Arrays.toString(ids));
        }
    }

    public static void main(String[] args) throws Exception {
        try (Directory dir = FSDirectory.open(Path.of(args[1]))) {
            switch (args[0]) {
                case "build" -> build(dir, Path.of(args[2]));
                case "run" -> run(dir, Integer.parseInt(args[2]), Integer.parseInt(args[3]),
                                  Arrays.copyOfRange(args, 4, args.length));
                default -> throw new IllegalArgumentException("use build or run");
            }
        }
    }
}
