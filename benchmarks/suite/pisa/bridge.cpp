// Standalone benchmark bridge built against the official PISA C++ library.
// A TSV ordinal is the external ID. PISA starts its ordinals at zero.
#include <cstdint>
#include <iostream>
#include <limits>
#include <memory>
#include <optional>
#include <sstream>
#include <stdexcept>
#include <string>
#include <utility>
#include <vector>

#include <spdlog/spdlog.h>
#include <tbb/global_control.h>

#include "index_types.hpp"
#include "compress.hpp"
#include "forward_index_builder.hpp"
#include "invert.hpp"
#include "query.hpp"
#include "term_map.hpp"
#include "wand_data.hpp"
#include "cursor/block_max_scored_cursor.hpp"
#include "query/algorithm/block_max_wand_query.hpp"

namespace {
using namespace pisa;
constexpr char codec[] = "block_simdbp";
ScorerParams const bm25{"bm25"};

void build() {
    // Run PISA's own batch operations synchronously. Its parallel parser
    // normally expects a reader thread plus at least one TBB worker.
    Forward_Index_Builder builder;
    TextAnalyzer analyzer(std::make_unique<WhitespaceTokenizer>());
    std::string const forward = "forward";
    std::vector<Document_Record> rows;
    std::int32_t count = 0;
    std::ptrdiff_t batch = 0;
    auto flush = [&] {
        if (rows.empty()) {
            return;
        }
        Document_Id first(count - static_cast<std::int32_t>(rows.size()));
        builder.run({batch++, std::move(rows), first, forward}, analyzer);
        rows.clear();
    };
    for (std::string line; std::getline(std::cin, line);) {
        std::istringstream in(line);
        std::string id, url, title, body;
        if (!std::getline(in, id, '\t') || !std::getline(in, url, '\t')
            || !std::getline(in, title, '\t') || !std::getline(in, body)
            || count == std::numeric_limits<std::int32_t>::max()
            || id != std::to_string(count + 1) || body.empty() || body.find('\t') != std::string::npos) {
            throw std::runtime_error("malformed TSV or noncontiguous document ID");
        }
        rows.emplace_back(std::move(id), std::move(body), std::string{});
        ++count;
        if (rows.size() == 16384) {
            flush();
        }
    }
    if (!std::cin.eof() || !count) {
        throw std::runtime_error("empty or incomplete TSV");
    }
    flush();
    builder.merge(forward, count, batch);
    builder.remove_batches(forward, batch);

    invert::InvertParams params;
    params.batch_size = 16384;
    params.num_threads = 1;
    invert::invert_forward_index(forward, "raw", params);
    create_wand_data("scores", "raw", FixedBlock(128), bm25, false, false, std::nullopt, {});
    compress("raw", std::nullopt, codec, "postings", bm25, std::nullopt, false, false);
}

void serve() {
    BlockInvertedIndex const index(
        MemorySource::mapped_file(std::string{"postings"}), get_block_codec(codec)
    );
    wand_data<wand_data_raw> const metadata(MemorySource::mapped_file(std::string{"scores"}));
    LexiconMap const lexicon("forward.termlex");
    if (!index.num_docs() || index.size() != lexicon.size()) {
        throw std::runtime_error("inconsistent PISA index");
    }
    auto scorer = scorer::from_params(bm25, metadata);
    std::cout << "ready " << index.num_docs() << std::endl;
    for (std::string line; std::getline(std::cin, line);) {
        std::istringstream in(line);
        unsigned k = 0;
        if (!(in >> k) || !k || k > 100) {
            throw std::runtime_error("invalid depth");
        }
        std::vector<TermId> terms;
        for (std::string word; in >> word;) {
            if (auto id = lexicon.find(word)) {
                terms.push_back(*id);
            }
        }
        Query const query(std::nullopt, terms);
        topk_queue results(k);
        block_max_wand_query search(results);
        search(make_block_max_scored_cursors(index, metadata, *scorer, query), index.num_docs());
        results.finalize();
        for (auto const& hit : results.topk()) {
            std::cout << hit.second + 1 << ' ';
        }
        std::cout << std::endl;
    }
}
}  // namespace

int main(int argc, char** argv) try {
    std::ios::sync_with_stdio(false);
    std::cin.tie(nullptr);
    spdlog::set_level(spdlog::level::off);
    tbb::global_control limit(tbb::global_control::max_allowed_parallelism, 1);
    std::string mode = argc == 2 ? argv[1] : "";
    if (mode == "build") {
        build();
    } else if (mode == "serve") {
        serve();
    } else {
        throw std::runtime_error("expected build or serve");
    }
    return 0;
} catch (std::exception const& error) {
    std::cerr << "PISA benchmark failed: " << error.what() << '\n';
    return 1;
}
