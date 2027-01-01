# Text analysis

An analyzer decides which words are found in a text: where it is cut, what happens to capital letters and accents,
which words are left out, and which count as the same. Names, parameters, results and scores are those of
Elasticsearch, so its [documentation](https://www.elastic.co/guide/en/elasticsearch/reference/8.17/analysis.html)
applies. Here is what to know beyond it.

```sh
curl -XPUT localhost:9200/tickets -H 'Content-Type: application/json' -d '{
  "settings": {"analysis": {
    "filter": {"same": {"type": "synonym_graph", "synonyms": ["db, database", "k8s => kubernetes"]}},
    "analyzer": {"asked": {"tokenizer": "standard", "filter": ["lowercase", "same", "porter_stem"]}}
  }},
  "mappings": {"properties": {
    "title": {"type": "text", "analyzer": "english", "search_analyzer": "asked"},
    "customer": {"type": "search_as_you_type"}
  }}
}'
curl localhost:9200/tickets/_analyze -H 'Content-Type: application/json' \
  -d '{"field": "title", "text": "Restarting the databases"}'
```

`_analyze` shows what becomes of a text, also with `explain`. Without an `analyzer`, a field has the one with the
name `default` in the settings, or else `standard`, which cuts texts between words as Unicode says and makes the
letters small.

## What there is

| | |
| --- | --- |
| Analyzers | `standard`, `simple`, `stop`, `whitespace`, `keyword`, `pattern`, `fingerprint`, `snowball`, `custom`, and for languages: `arabic`, `armenian`, `basque`, `bengali`, `brazilian`, `bulgarian`, `catalan`, `chinese`, `cjk`, `czech`, `danish`, `dutch`, `english`, `estonian`, `finnish`, `french`, `galician`, `german`, `greek`, `hindi`, `hungarian`, `indonesian`, `irish`, `italian`, `latvian`, `lithuanian`, `norwegian`, `persian`, `portuguese`, `romanian`, `russian`, `serbian`, `sorani`, `spanish`, `swedish`, `turkish` |
| Tokenizers | `standard`, `letter`, `lowercase`, `whitespace`, `keyword`, `pattern`, `simple_pattern`, `simple_pattern_split`, `char_group`, `path_hierarchy`, `ngram`, `edge_ngram` |
| Character filters | `html_strip`, `mapping`, `pattern_replace` |
| Filters for letters | `lowercase` (also Greek, Irish and Turkish), `uppercase`, `asciifolding`, `decimal_digit`, `cjk_width`, `apostrophe`, `elision`, `trim`, `truncate`, `reverse`, `pattern_replace`, and `arabic_`, `bengali_`, `german_`, `hindi_`, `indic_`, `persian_`, `scandinavian_`, `serbian_` and `sorani_normalization`, `scandinavian_folding` |
| Filters that choose | `stop`, `keep`, `keep_types`, `length`, `limit`, `unique`, `remove_duplicates`, `fingerprint` |
| Filters that make more | `synonym`, `synonym_graph`, `word_delimiter`, `word_delimiter_graph`, `flatten_graph`, `shingle`, `ngram`, `edge_ngram`, `cjk_bigram`, `common_grams`, `multiplexer`, `pattern_capture`, `dictionary_decompounder`, `keyword_repeat`, `delimited_payload` (what it cuts off is not kept) |
| Stemmers | `stemmer` and `snowball` for the languages above, their light and minimal ones too, `porter_stem`, `stemmer_override`, `keyword_marker` |
| Normalizers | `lowercase` and `custom`, for `keyword` fields |
| Similarities | `BM25` with `k1`, `b` and `discount_overlaps`, and `boolean` |
| In mappings | `analyzer`, `search_analyzer`, `search_quote_analyzer`, `normalizer`, `similarity`, `norms`, `index_options`, `index_prefixes`, `index_phrases`, `position_increment_gap`, `fielddata` with `fielddata_frequency_filter` |

`term_vector` and `eager_global_ordinals` are kept and shown. In Elasticsearch they make some things faster. Here they
store nothing, and searches answer the same with and without them. What `term_vector` says decides what
[`_termvectors`](#the-words-of-a-document) shows.

An analyzer that cannot be made is an error when the index or the template is stored, not later when a document
comes.

## Synonyms that change

What an index has on disk was cut with its analyzers, so these stay as they are. But searches may have a list of synonyms
that changes while the index is used. Since version 0.24:

```sh
curl -XPUT localhost:9200/_synonyms/products -H 'Content-Type: application/json' -d '{
  "synonyms_set": [
    {"id": "db", "synonyms": "db, database"},
    {"id": "k8s", "synonyms": "k8s => kubernetes"}
  ]}'
curl -XPUT localhost:9200/shop -H 'Content-Type: application/json' -d '{
  "settings": {"analysis": {
    "filter": {"same": {"type": "synonym_graph", "synonyms_set": "products", "updateable": true}},
    "analyzer": {"asked": {"tokenizer": "standard", "filter": ["lowercase", "same"]}}
  }},
  "mappings": {"properties": {"name": {"type": "text", "search_analyzer": "asked"}}}
}'
curl -XPUT localhost:9200/_synonyms/products/phone -H 'Content-Type: application/json' -d '{"synonyms": "phone, mobile"}'
```

The next search knows the new rule, in all indices that use the set and on all nodes. The answer comes when that is done.

| | |
| --- | --- |
| `PUT _synonyms/{set}` | puts a list in the place of the old one. A rule without an `id` gets one |
| `GET _synonyms/{set}`, `GET _synonyms` | its rules, in the order of their ids; all sets and how many rules they have. `from` and `size` turn the pages |
| `PUT`, `GET`, `DELETE _synonyms/{set}/{id}` | one rule |
| `DELETE _synonyms/{set}` | refused as long as an index uses it |

- An analyzer with such a filter can only be a `search_analyzer` or `search_quote_analyzer`, or be named in a query. As the
  `analyzer` of a field it is an error.
- If an index is made before its set, it has no synonyms until the set is there.
- A rule that the analyzer can make nothing of, for example because its words are stop words, is left out. With
  `"lenient": false` in the filter it is an error: a new index is refused, and one that is there goes on with the rules
  it had. The answer then counts it in `_shards.failed`, and the reason is in the log.
- A set can have 100,000 rules and 16 MB, and the same goes for each file below.
- The sets are in [snapshots](SNAPSHOTS.md) with the global state. An index that is restored without them still has the
  rules from that time.
- Who changes sets needs [`manage_search_synonyms`](SECURITY.md#roles), which `manage` contains.

## Words in files

Long lists can also be files on the server, one word or rule per line, in UTF-8. Lines that begin with `#` are left out. Since
whoever may make an index can read these files in this way, they have to be in a folder that is only for them, and
`pudu.toml` has to name it:

```toml
[analysis]
files = "/etc/pudu/words"
```

```json
{"type": "stop", "stopwords_path": "stop/products.txt"}
```

This is for `articles_path`, `common_words_path`, `keep_words_path`, `keywords_path`, `mappings_path`, `protected_words_path`,
`rules_path`, `stem_exclusion_path`, `stopwords_path`, `synonyms_path`, `type_table_path` and `word_list_path`. Paths are those in
the folder. Anything outside of it is refused, also through links.

- The files are read when an index is made, and the index keeps what was in them. So it can still be opened when they are gone,
  on another node or from a snapshot, and its words do not change when they do.
- Files of `synonym` and `synonym_graph` filters with `"updateable": true` are read again with
  `POST shop/_reload_search_analyzers`. Searches then use them, as with sets.
- Of several nodes, the one that gets the request reads the files and tells the others. For a file that a request names, it
  has to have it. For those of templates, all nodes should have the same files. If one is missing there when an index is made, the
  words that were read before are used.
- `_analyze` reads them every time.

## Other analyzers for an index that is there

An index that is [closed](INDICES.md#change-what-cannot-be-changed) takes other analyzers, filters and similarities. Documents that are
there already keep the words they have, until they are written again.

## What there is not

These are errors, never silently something else:

- Files, as long as `pudu.toml` names no [folder for them](#words-in-files).
- The filters `hunspell` and `hyphenation_decompounder`, which need dictionaries with a format of their own.
- The filters `condition` and `predicate_token_filter`, which need a script, and `kstem` and `min_hash`. The
  tokenizers `classic`, `uax_url_email` and `thai`. The stemmers `light_english` and `dutch_kp`.
- The similarities `DFR`, `DFI`, `IB`, `LMDirichlet`, `LMJelinekMercer` and `scripted`.
- Plugins, such as `icu_analyzer`, `kuromoji`, `nori`, `smartcn` and `phonetic`.

## Asking where words are

`span_term`, `span_near`, `span_or`, `span_not`, `span_first`, `span_containing`, `span_within`, `span_multi` and
`field_masking_span`, and `intervals` with all of its rules and filters, find words by their places in a text. Which
stretches of a text they find, and how much those count, is as in Lucene. An `analyzer` that does not exist is an
error in `intervals`.

The words of patterns count: a query can look for 4,096 words in all, and one that needs more is refused with
`too_many_clauses`.

## Asking with other documents

`more_like_this` looks for documents with the words that say most about others, and `terms` can take its values from
a document:

```json
{"more_like_this": {"fields": ["title"], "like": [{"_index": "tickets", "_id": "7"}, "slow login"], "min_term_freq": 1}}
{"terms": {"user": {"index": "teams", "id": "support", "path": "members.name"}}}
```

These documents are read once for each request, before it is asked, and with the permissions of whoever asks. For
`more_like_this`, a document that is not there, or that they may not see, has no words. For `terms`, it has no
values, but an index that is not there or may not be read is an error. One request can name 1,024 documents and
paths, take 65,536 values from each, and 32 MB in all.

This works in everything that searches: `_search`, `_msearch`, `_count`, `_async_search`, `_delete_by_query`,
`_update_by_query`, `_reindex`, and the `filter` of SQL and ES|QL. It is an error in what is stored and asked later
without a user: the filters of aliases and roles, and the queries of alerts if there are users.

## The words of a document

`_termvectors` shows which words a document has in the index, where they are, and how common they are. That helps to see
why a search finds a document or not. Since version 0.22:

```sh
curl 'localhost:9200/tickets/_termvectors/7?fields=title&term_statistics=true'
```

```json
"term_vectors": {
  "title": {
    "field_statistics": {"sum_doc_freq": 5, "doc_count": 2, "sum_ttf": 6},
    "terms": {
      "login": {"doc_freq": 2, "ttf": 3, "term_freq": 1, "tokens": [{"position": 1, "start_offset": 5, "end_offset": 10}]},
      "slow": {"doc_freq": 1, "ttf": 1, "term_freq": 1, "tokens": [{"position": 0, "start_offset": 0, "end_offset": 4}]}
    }
  }
}
```

- `term_freq` is how often the word is in the document, `doc_freq` how many documents have it, and `ttf` how often it is in
  all of them. For a field, `doc_count` is the number of documents with a value, and the other two are the sums over all
  words.
- `fields` names the fields, also as patterns (`title*`). Without it, those with a `term_vector` in the mapping are shown,
  and of a document that is in no index, all. It can be texts, `keyword`, `match_only_text` and `search_as_you_type`.
- `offsets`, `positions` and `field_statistics` can be turned off, `term_statistics` turned on.
- `"doc": {...}` in place of the id shows the words of a document that is in no index, cut as this index would do it, and
  `per_field_analyzer` cuts them in another way.
- `filter` chooses the words that say most about the document: those that are often in it, but rare elsewhere. They come with a
  `score`. `max_num_terms` (25), `min_term_freq`, `max_term_freq`, `min_doc_freq`, `max_doc_freq`, `min_word_length` and
  `max_word_length` say which.

`_mtermvectors` does this for many documents, with `docs`, or with `ids` and `parameters`:

```sh
curl localhost:9200/tickets/_mtermvectors -H 'Content-Type: application/json' -d '{
  "ids": ["7", "8"], "parameters": {"fields": ["title"], "filter": {"max_num_terms": 5}}}'
```

The words are not stored, but cut again from the document, which is usually done in less than a millisecond. The first
request for `field_statistics` reads the list of all words in the index: 0.3 seconds for 200,000 texts of 40 words. After
changes only the lists of what is new are read.
The statistics are about the whole index, on however many nodes it is. Who may see
[only some documents](SECURITY.md#some-documents-only) gets none.

## Counting words of a text

`"fielddata": true` lets a `text` be sorted, aggregated and read in scripts by its words. There is no column for
that. It is put together from the index for each request, takes 4 bytes for every word of a document while the
request runs, and is refused above 100 million words in one part of an index. A `keyword` field next to the text is
nearly always the better idea.

## Limits

A text with a word of any length is taken, and those longer than 255 characters are cut into parts as
in Elasticsearch, unless the analyzer says something else. A word of more than 32,766 bytes, which can come from the
`keyword` tokenizer, is refused with its document. `_analyze` stops with an error at 10,000 words
(`index.analyze.max_token_count`). A list of synonyms is made into words once, when an index is opened or the list changes,
and kept in memory. Indices with the same analysis settings and lists share this: 10,000 rules of three entries take about 20 MB,
however many indices use them, and a change reaches 100 such indices in 0.2 seconds. In a rule, each entry stands for
each other one, so a single rule can have about 3,000 of them, and all rules together 10 million pairs.

## Indices from before 0.10

Until version 0.9, every text was cut in one way, and `analyzer` did nothing. What such an index has on disk
was made like that, so it stays as it was: found, counted and highlighted the way it did before, new documents
included. Spans, `intervals` and `more_like_this` are errors there. (Only `exists` now counts 1 for every document, as in Elasticsearch.) Indices that are made from now on, by templates and rollover too, follow all of the above. To
change an old one, copy it into a new one with `_reindex`.

Two things to look at when that happens:

- A mapping that names an analyzer, which nothing came of so far, now gets it. If a template that is already stored
  has analysis settings that cannot be used, a new index is made without them, so that no documents are
  lost, and the reason is in the log of the server.
- Words are now cut as Elasticsearch does it. `disk_full` was two words and is one, `10.0.0.1` were four and is
  one, `/api/v1` still is `api` and `v1`. Search for `10.0.*` to find the start of an address.

## Where the answers differ

[diff_analyze.py](../bench/diff_analyze.py) cuts texts in 24,293 ways in Pudu and in Elasticsearch 8.17.4 and compares
the words, places and errors. [diff_text.py](../bench/diff_text.py) asks an index with 24 kinds of text fields about
15,000 queries, other ones for every seed, and compares which documents are found, their scores to six
digits, and what is highlighted. Of the first, 468 are refused as said above and 136 differ. Of the second about 70
do, half of them because Elasticsearch fails. The reasons are in the scripts. Those that matter most:

| | Elasticsearch | Pudu |
| --- | --- | --- |
| `/api/v1/users` in `query_string` | an error, because a pattern begins with `/` and has no end | the words |
| `html_strip` with a tag that never ends (`<b`), or a number that is no letter (`&#99999999;`) | drops the first, keeps the second | the other way round |
| `truncate` and tokenizers that cut inside an emoji | leave half a letter | leave whole ones |
| Patterns that take too long | run on until a limit on the stack ends them | an error after 200,000 steps back |
| Two words that are both similar to the same one (`fox~ fix~`) | count by chance, differently after a restart | the first one counts |
| Highlighting what `index_prefixes` or the parts of `search_as_you_type` found | nothing, or an error | highlighted |
| Highlighting starts and similar words (`fo*`, `fox~`) | looks for them once more in the text | those the query found |
| Highlighting a phrase in a `match_only_text` | each of its words, wherever it is | the phrase |
| Highlighting two rules of `any_of` in `intervals` that find the same words together | the words of one of them, which one changes with every start | those of the first one |
| Highlighting `more_like_this` | chooses words again from the statistics of the one document that is shown, often none | the words that were looked for |
| `more_like_this` with a text for a field that is not there, or inside `bool` when it has no words | an error | finds nothing |
| Pieces around a sentence that begins with a symbol, quotation mark or `-` | cut before the last full stop | cut after it |
| `max_analyzed_offset` | the query has to match the part before it | the words before it |
| Highlighting with `type: plain` | cuts pieces its own way | the same as `unified` |
| Highlighting of runtime fields, `no_match_size` with a `constant_keyword` or `flattened` | works | nothing is shown |
| `rare_terms` on a text with `fielddata` | counts some words wrongly | counts them |
| `_field_caps` with `include_empty_fields=false` | leaves them out | shows them |

[Sets of synonyms](#synonyms-that-change) are compared by [diff_synonyms.py](../bench/diff_synonyms.py), which changes them at
random. After 1,500 changes, 9,000 texts were cut into the same words, and 9,000 searches had the same hits and scores. What
differs is known:

| Synonyms | Elasticsearch | Pudu |
| --- | --- | --- |
| A `synonym_graph` before another filter with synonyms | rules of the second one with words that the first one knows are an error, or left out with `lenient` | the rules of both count |
| `"lenient": false`, and a new index whose set has a rule that does not work | the index is made and cannot be used | it is refused |
| Rules in a set | 10,000 | 100,000 |
| Files | in the folder of the configuration | in the folder `analysis.files` |
| `reloaded_analyzers` in the answers | not those that have the filter within a `multiplexer` | all |

The [words of documents](#the-words-of-a-document) are compared by [diff_vectors.py](../bench/diff_vectors.py), with other
fields and documents for every seed. In 16,500 requests none differed, but these things are left out of them:

| `_termvectors` | Elasticsearch | Pudu |
| --- | --- | --- |
| Places in a text with several values, if one of them ends with stop words or has no words, and there is no `term_vector` | not where they are in the index, later words move to the front | where they are in the index |
| Words in no document, with `filter` | the score of some other word | left out, unless `min_doc_freq` is 0 |
| Texts of `nested` objects | not if there is a `term_vector`, or if the document is in no index | always shown |
| `null_value`, and a `keyword` longer than `ignore_above` | the second | the first, as in the index |
| `flattened` fields | with statistics that make no sense | not shown |
| `payloads` | shown | never, there are none in the index |
| Statistics | of the shard where the document is | of the whole index |
| `ids` in `_mtermvectors` | answered in any order | in the order they were asked |
| `per_field_analyzer` without `fields`, and some other requests | an internal error | an answer |

Scores depend on how many documents there are where a document is, so they differ between an index with one shard
and one with several, in both. `search_type` is accepted and makes no difference.
