#!/usr/bin/env python3
"""Takes texts apart with all kinds of analyzers, in Elasticsearch and in Pudu, and compares every token.

    diff_analyze.py http://127.0.0.1:19420 http://127.0.0.1:19430 [only names with this]

With CACHE=file, what Elasticsearch says is kept there. With WORDS=folder, the stemmers are also compared
over the lists of words in it (`en.txt`, one word a line). With GOLDEN=file, some of the requests and what
Elasticsearch says about them are written into a file, which `tests/texts.rs` reads.
"""
import json
import os
import pickle
import random
import sys
from collections import Counter
from concurrent.futures import ThreadPoolExecutor

from compare import call, close

es, pudu = sys.argv[1:3]
only = sys.argv[3] if len(sys.argv) > 3 else ""

TEXTS = [
    "The quick Brown-Fox jumped over the lazy dog's bone, isn't it?",
    "Wi-Fi 802.11n XL500 PowerShot2000 re-using O'Neil's 3.14 1,000.5 foo_bar __x__ a.b.c. U.S.A.",
    "Café naïve ÅNGSTRÖM straße Œuvre ﬁne ½ x² ① İstanbul ıI",
    "l'avion d'une qu'il aujourd'hui L’été c'est",
    "東京都に行く カタカナ ｶﾀｶﾅ ﾊﾞ ひらがな 한국어 텍스트 漢字abc 漢 字",
    "Привет мир! Ёлка ёж и не быстрые собаки",
    "٣٤٥ ०१२ مرحبا بالعالم שלום עולם ภาษาไทย ελληνικά ΟΔΟΣ",
    "mail john.doe@example.com http://www.example.com/a/b?c=d&e#f 192.168.0.1 /usr/local/lib/x.txt",
    "👍 👩‍👩‍👧 emoji🙂text 🇫🇷🇩🇪 a\u0301 e\u0301te\u0301 zero\u200bwidth soft\u00adhyphen",
    "  leading and   trailing  \t tabs\nnew lines\r\n ",
    "<p>Some <b>bold</b> &amp; &eacute;t&eacute; &#233; <script>var x = 1 < 2;</script><!-- no --> a&nbsp;b &unknown; 1 < 2</p>",
    "one two three one two three four",
    "running runs ran easily fairly universities organization's connected connection",
    "a|5 b|2.5 c|x d",
    "x" * 300 + " end",
    "",
    " ",
    "...",
]
FEW = TEXTS[:3] + TEXTS[7:8] + TEXTS[11:13]

cases = []


def case(name, body, texts=TEXTS):
    cases.extend((f"{name} of {t[:20]!r}", {**body, "text": t}) for t in texts)


def tokenizer(d, texts=TEXTS):
    case(f"tokenizer {json.dumps(d)}", {"tokenizer": d}, texts)


def filters(l, texts=TEXTS, by="whitespace"):
    case(f"{by} filter {json.dumps(l)}", {"tokenizer": by, "filter": l if isinstance(l, list) else [l]}, texts)


def chars(d, texts=TEXTS):
    case(f"char_filter {json.dumps(d)}", {"tokenizer": "standard", "char_filter": [d]}, texts)
    case(f"char_filter whole {json.dumps(d)}", {"tokenizer": "keyword", "char_filter": [d]}, texts)


# Tokenizers.
for t in ("standard", "letter", "lowercase", "whitespace", "keyword", "ngram", "edge_ngram", "pattern", "path_hierarchy", "simple_pattern", "simple_pattern_split", "PathHierarchy", "edgeNGram", "nGram"):
    tokenizer(t)
for d in (
    [{"type": t, "max_token_length": n} for t in ("standard", "whitespace") for n in (1, 3, 5, 1000)]
    + [{"type": "keyword", "buffer_size": 3}]
    + [{"type": "ngram", "min_gram": a, "max_gram": b} for a, b in ((1, 1), (1, 2), (2, 3), (3, 3), (2, 1), (0, 1), (1, 3))]
    + [{"type": "ngram", "min_gram": 2, "max_gram": 3, "token_chars": c} for c in (["letter"], ["letter", "digit"], ["digit", "punctuation", "symbol"], ["whitespace"], ["nope"], [], "letter")]
    + [{"type": "ngram", "min_gram": 2, "max_gram": 2, "token_chars": ["letter", "custom"], "custom_token_chars": "-_"}, {"type": "ngram", "token_chars": ["custom"]}]
    + [{"type": "edge_ngram", "min_gram": a, "max_gram": b} for a, b in ((1, 1), (1, 10), (2, 5), (3, 2))]
    + [{"type": "edge_ngram", "min_gram": 1, "max_gram": 4, "token_chars": c} for c in (["letter"], ["letter", "digit"], ["punctuation"])]
    + [{"type": "pattern", "pattern": p, **x} for p in (",", "\\s+", "([a-z]+)", "\\W+", "(o)(n)?", "'((?:\\\\'|[^'])*)'", "x*", "[") for x in ({}, {"group": 0}, {"group": 1}, {"group": 5})]
    + [{"type": "pattern", "pattern": "[A-Z]+", "flags": f} for f in ("CASE_INSENSITIVE", "CASE_INSENSITIVE|COMMENTS", "NOPE", "")]
    + [{"type": "simple_pattern", "pattern": p} for p in ("[0-9]{3}", "[a-z]+", "a|b|on", "", "[", "o.e", "@", "<1-100>", "~(ab)", "a&b", "\\d+", "#")]
    + [{"type": "simple_pattern_split", "pattern": p} for p in ("[ ]+", "o", "_|-", "", "[^a-z]+", " ")]
    + [{"type": "char_group", "tokenize_on_chars": c} for c in (["whitespace"], ["whitespace", "-", "\\n"], ["letter"], ["digit", "punctuation"], ["symbol"], ["ab"], [], ["\\u002e"], ["cjk"])]
    + [{"type": "char_group"}, {"type": "char_group", "tokenize_on_chars": ["whitespace"], "max_token_length": 4}]
    + [{"type": "path_hierarchy", **x} for x in ({"delimiter": "."}, {"delimiter": "-", "replacement": "/"}, {"skip": 1}, {"skip": 2}, {"reverse": True}, {"reverse": True, "skip": 1}, {"reverse": True, "delimiter": ".", "skip": 1}, {"delimiter": "ab"}, {"delimiter": ""}, {"replacement": "xx"})]
    + [{"type": "nope"}, {}, {"min_gram": 1}, {"type": "standard", "nope": 1}, {"type": "standard", "max_token_length": "x"}, {"type": "standard", "max_token_length": 0}, {"type": "standard", "max_token_length": 99999999}]
):
    tokenizer(d)
tokenizer({"type": "path_hierarchy"}, ["/a/b/c", "a/b/c/", "//a", "a", "/", "a//b", "a/b c/d"])
tokenizer({"type": "path_hierarchy", "reverse": True}, ["/a/b/c", "a/b/c/", "//a", "a", "/", "a//b", "a/b c/d"])
tokenizer({"type": "path_hierarchy", "skip": 1}, ["/a/b/c", "a/b/c/", "//a", "a", "/", "a//b", "a/b c/d"])
tokenizer({"type": "path_hierarchy", "reverse": True, "skip": 1}, ["/a/b/c", "a/b/c/", "//a", "a", "/", "a//b", "a/b c/d"])

# Character filters.
chars("html_strip")
chars("html_strip", ["<a href='x>y'>link</a>", "a<br>b<br/>c", "<p>one</p><p>two</p>", "x &lt;b&gt; y", "&#x41;&#66;&copy &copy;", "<style>p{}</style>q", "<![CDATA[ a < b ]]>", "<?xml version='1.0'?>x", "<!DOCTYPE html>x", "a < b > c", "<b", "<b>", "&", "&;", "&#;", "&#99999999;", "&#xD83D;&#xDE00;", "<SCRIPT>x</SCRIPT>y", "a<!--b", "<textarea>x</textarea>", "<span title=\"&quot;\">y</span>", "&Eacute;&hearts;&nbsp;", "a</b>c", "<li>a<li>b", "I&apos;m", "&AMP;&LT;"])
for d in (
    {"type": "html_strip", "escaped_tags": ["b"]},
    {"type": "mapping", "mappings": ["٣ => 3", "٤ => 4", ":) => happy", "ph=>f"]},
    {"type": "mapping", "mappings": ["a => b", "ab => x", "abc => yz", "o =>"]},
    {"type": "mapping", "mappings": ["\\u0041 => A1", "qu => q", "the => \\u0020"]},
    {"type": "mapping", "mappings": ["a"]},
    {"type": "mapping", "mappings": []},
    {"type": "mapping", "mappings": ["a => b", "a => c"]},
    {"type": "mapping"},
    {"type": "mapping", "mappings": ["#a => b", "\\#a => b"]},
    {"type": "pattern_replace", "pattern": "(\\d+)-(?=\\d)", "replacement": "$1_"},
    {"type": "pattern_replace", "pattern": "(?<=\\p{Lower})(?=\\p{Upper})", "replacement": " "},
    {"type": "pattern_replace", "pattern": "o", "replacement": ""},
    {"type": "pattern_replace", "pattern": "o"},
    {"type": "pattern_replace", "pattern": "[A-Z]", "replacement": "xx", "flags": "CASE_INSENSITIVE"},
    {"type": "pattern_replace", "pattern": "(", "replacement": ""},
    {"type": "pattern_replace", "pattern": "a", "replacement": "$1"},
    {"type": "pattern_replace"},
    {"type": "nope"},
    {"mappings": ["a => b"]},
):
    chars(d)
case("two char filters", {"tokenizer": "standard", "char_filter": ["html_strip", {"type": "mapping", "mappings": ["& => and"]}]})
case("nope", {"tokenizer": "standard", "char_filter": ["nope"]}, FEW)

# Filters without parameters, by name.
NAMED = """apostrophe asciifolding cjk_width cjk_bigram classic common_grams decimal_digit delimited_payload dictionary_decompounder edge_ngram elision fingerprint flatten_graph
hyphenation_decompounder keep_types keep keyword_marker keyword_repeat kstem length limit lowercase min_hash multiplexer ngram pattern_capture pattern_replace porter_stem predicate_token_filter
remove_duplicates reverse shingle snowball stemmer stemmer_override stop synonym synonym_graph trim truncate unique uppercase word_delimiter word_delimiter_graph condition hunspell nope standard
arabic_normalization arabic_stem bengali_normalization brazilian_stem czech_stem dutch_stem french_stem german_normalization german_stem hindi_normalization indic_normalization
persian_normalization persian_stem russian_stem scandinavian_folding scandinavian_normalization serbian_normalization sorani_normalization edgeNGram nGram""".split()
for f in NAMED:
    filters(f)
    filters({"type": f})
    filters(f, FEW, "standard")
for f in ("shingle", "word_delimiter_graph", "stop", "unique", "fingerprint", "edge_ngram", "cjk_bigram"):
    filters(["lowercase", f], TEXTS, "standard")

WDG = [{k: v} for k in ("generate_word_parts", "generate_number_parts", "split_on_case_change", "split_on_numerics", "stem_english_possessive") for v in (False,)] + [{k: True} for k in ("catenate_words", "catenate_numbers", "catenate_all", "preserve_original")] + [
    {"catenate_all": True, "preserve_original": True}, {"catenate_words": True, "catenate_numbers": True, "preserve_original": True}, {"catenate_all": True, "generate_word_parts": False, "generate_number_parts": False},
    {"protected_words": ["Wi-Fi", "XL500"]}, {"type_table": ["- => ALPHA", "_ => DIGIT"]}, {"type_table": [". => NOPE"]}, {"type_table": ["$ => DIGIT", "% => DIGIT", ". => DIGIT", "\\\\u002C => DIGIT"]}]
WD_TEXTS = TEXTS + ["super-duper-xl500-42-AutoCoder", "a--b", "-a-", "O'Neil's", "500-42", "j2se", "PowerShot PowerShot2000 x", "Wi-Fi's 2-3", "a b-c d-e-f g"]
for x in WDG:
    filters({"type": "word_delimiter_graph", **x}, WD_TEXTS)
    filters({"type": "word_delimiter", **x}, WD_TEXTS)
filters({"type": "word_delimiter_graph", "adjust_offsets": False}, WD_TEXTS)
filters({"type": "word_delimiter_graph", "ignore_keywords": True}, WD_TEXTS)
filters([{"type": "word_delimiter_graph", "catenate_all": True}, "flatten_graph"], WD_TEXTS)
filters([{"type": "keyword_marker", "keywords": ["Wi-Fi"]}, {"type": "word_delimiter_graph", "ignore_keywords": True}], WD_TEXTS)
filters(["word_delimiter_graph", "lowercase", "stop"], WD_TEXTS)
filters(["stop", "word_delimiter_graph"], WD_TEXTS)
filters(["word_delimiter_graph"], WD_TEXTS, "standard")
filters(["word_delimiter"], WD_TEXTS, "keyword")
filters([{"type": "word_delimiter_graph", "catenate_all": True, "preserve_original": True}], WD_TEXTS, "keyword")

SYNONYM_TEXTS = ["i-pod is great", "ipod or i pod", "the united states of america", "usa today", "a b c d e", "fast car", "quick automobile", "United States", "dns", "domain name system", "x y", "", "sea biscuit sea biscit", "foo", "one two three", "wifi network", "a a b", "united states united", "b c d"]
SYNONYMS = [["i-pod, i pod => ipod"], ["ipod, i-pod, i pod"], ["usa, united states, united states of america"], ["usa => united states"], ["united states => usa"], ["fast, quick", "car, automobile"], ["dns, domain name system"], ["domain name system => dns"], ["a => b", "b => c"], ["a b => x", "b c => y"],
            ["a b c => x", "a b => y", "a => z"], ["foo => foo bar, baz"], ["foo => foo bar", "foo => baz"], ["sea biscuit, sea biscit => seabiscuit"], ["one two => 1 2 3 4"], ["one two three => 1"], ["one, 1", "two, 2", "one two, 12"], ["x"], ["x =>"], ["=> x"], ["a => b => c"], ["a, , b"], ["# comment", "a,b"],
            ["a\\,b, c"], [""], [], ["wifi, wi fi, wireless network"], ["a a => aa"], ["united states => us"], ["A, B"], ["s(100000001,1,'abstain',v,1,0).", "s(100000001,2,'refrain',v,1,0)."], ["foo => foo"], ["foo, foo"]]
for l in SYNONYMS:
    for k in ("synonym", "synonym_graph"):
        filters({"type": k, "synonyms": l}, SYNONYM_TEXTS)
        filters({"type": k, "synonyms": l, "expand": False}, SYNONYM_TEXTS)
        filters(["lowercase", {"type": k, "synonyms": l}], SYNONYM_TEXTS, "standard")
        filters(["lowercase", {"type": "stop", "stopwords": ["of", "a"]}, {"type": k, "synonyms": l, "lenient": True}], SYNONYM_TEXTS, "standard")
        filters(["lowercase", {"type": "stop", "stopwords": ["of", "a"]}, {"type": k, "synonyms": l}], SYNONYM_TEXTS[:4], "standard")
    filters([{"type": "synonym_graph", "synonyms": l}, "flatten_graph"], SYNONYM_TEXTS)
    filters(["porter_stem", {"type": "synonym_graph", "synonyms": l}], SYNONYM_TEXTS)
for x in ({"format": "wordnet", "synonyms": ["s(100000001,1,'abstain',v,1,0).", "s(100000001,2,'refrain',v,1,0).", "s(100000001,3,'desist from',v,1,0).", "s(2,1,'foo''s',v,1,0)."]}, {"format": "wordnet", "synonyms": ["x"]}, {"format": "nope", "synonyms": ["a,b"]}, {"synonyms": "a,b"}, {"synonyms": ["a,b"], "updateable": True}, {"synonyms": ["a,b"], "tokenizer": "whitespace"}, {"synonyms": ["a,b"], "ignore_case": True}):
    for k in ("synonym", "synonym_graph"):
        filters({"type": k, **x}, ["abstain now", "refrain", "desist from it", "foo's", "a", "b"])
for before in ("common_grams", "edge_ngram", "ngram", "fingerprint", "keyword_repeat", "shingle", "word_delimiter", "word_delimiter_graph", "multiplexer", "cjk_bigram", "synonym", "asciifolding", "stemmer", "unique", "reverse", "trim", "elision", "length", "limit", "truncate", "keep_types", "pattern_capture", "delimited_payload", "dictionary_decompounder", "stop", "flatten_graph", "remove_duplicates", "decimal_digit"):
    p = {"common_grams": {"common_words": ["a"]}, "synonym": {"synonyms": ["b,c"]}, "keep_types": {"types": ["<ALPHANUM>"]}, "pattern_capture": {"patterns": ["b"]}, "dictionary_decompounder": {"word_list": ["b"]}, "multiplexer": {"filters": ["lowercase"]}}.get(before, {})
    filters([{"type": before, **p}, {"type": "synonym", "synonyms": ["foo,bar", "one two => x"]}], ["foo", "bar one two"])
    filters([{"type": before, **p}, {"type": "synonym_graph", "synonyms": ["foo,bar", "one two => x"]}], ["foo", "bar one two"])

# Filters with parameters.
for d in (
    {"type": "asciifolding", "preserve_original": True}, {"type": "asciifolding", "preserve_original": "x"},
    *[{"type": "lowercase", "language": l} for l in ("greek", "irish", "turkish", "nope")],
    *[{"type": "stop", "stopwords": s} for s in ("_english_", "_none_", "_french_", "_nope_", ["the", "one"], ["_english_", "quick"], ["_none_"], "the,quick", ["The"], [])],
    {"type": "stop", "stopwords": ["the"], "ignore_case": True}, {"type": "stop", "remove_trailing": False}, {"type": "stop", "stopwords": ["end", "four", "system"], "remove_trailing": False}, {"type": "stop", "stopwords_path": "x.txt"},
    {"type": "keep", "keep_words": ["one", "The"]}, {"type": "keep", "keep_words": ["ONE", "the"], "keep_words_case": True}, {"type": "keep", "keep_words": []},
    {"type": "keep_types", "types": ["word"]}, {"type": "keep_types", "types": ["word"], "mode": "exclude"}, {"type": "keep_types", "types": ["<NUM>"], "mode": "x"}, {"type": "keep_types", "types": []},
    {"type": "elision", "articles": ["l", "d"]}, {"type": "elision", "articles": ["L"], "articles_case": True}, {"type": "elision", "articles": ["L"]},
    *[{"type": "length", **x} for x in ({"min": 3}, {"max": 3}, {"min": 3, "max": 5}, {"min": 5, "max": 3}, {"min": -1})],
    *[{"type": "limit", **x} for x in ({"max_token_count": 3}, {"max_token_count": 0}, {"max_token_count": 3, "consume_all_tokens": True})],
    *[{"type": "truncate", **x} for x in ({"length": 3}, {"length": 0}, {"length": -1})],
    {"type": "unique", "only_on_same_position": True},
    *[{"type": "fingerprint", **x} for x in ({"separator": "+"}, {"max_output_size": 10}, {"separator": ""}, {"separator": "ab"})],
    *[{"type": "edge_ngram", **x} for x in ({"min_gram": 1, "max_gram": 5}, {"min_gram": 2, "max_gram": 2}, {"min_gram": 1, "max_gram": 3, "preserve_original": True}, {"min_gram": 2, "max_gram": 3, "side": "back"}, {"min_gram": 3, "max_gram": 2}, {"side": "x"}, {"min_gram": 0, "max_gram": 2})],
    *[{"type": "ngram", **x} for x in ({"min_gram": 1, "max_gram": 2}, {"min_gram": 2, "max_gram": 3}, {"min_gram": 3, "max_gram": 4, "preserve_original": True}, {"min_gram": 1, "max_gram": 5}, {"min_gram": 3, "max_gram": 2})],
    *[{"type": "shingle", **x} for x in ({"min_shingle_size": 2, "max_shingle_size": 3}, {"output_unigrams": False}, {"output_unigrams": False, "output_unigrams_if_no_shingles": True}, {"token_separator": ""}, {"token_separator": "+", "min_shingle_size": 3, "max_shingle_size": 3}, {"min_shingle_size": 1}, {"min_shingle_size": 3, "max_shingle_size": 2}, {"max_shingle_size": 6}, {"max_shingle_size": 5})],
    *[{"type": "cjk_bigram", **x} for x in ({"output_unigrams": True}, {"ignored_scripts": ["hiragana"]}, {"ignored_scripts": ["han", "hangul", "katakana", "hiragana"]}, {"ignored_scripts": ["nope"]})],
    *[{"type": "common_grams", **x} for x in ({"common_words": ["the", "over", "it"]}, {"common_words": ["THE"], "ignore_case": True}, {"common_words": ["the", "one", "two"], "query_mode": True}, {"common_words": "_english_"}, {"common_words": []})],
    *[{"type": "delimited_payload", **x} for x in ({"delimiter": "-"}, {"encoding": "int"}, {"encoding": "identity"}, {"encoding": "float"}, {"encoding": "x"}, {"delimiter": "ab"})],
    *[{"type": "dictionary_decompounder", "word_list": ["Donau", "dampf", "schiff", "bone", "power", "shot", "one", "run", "ning", "over"], **x} for x in ({}, {"only_longest_match": True}, {"min_subword_size": 4}, {"max_subword_size": 3}, {"min_word_size": 8})],
    *[{"type": "pattern_capture", **x} for x in ({"patterns": ["(\\d+)", "([a-z]+)"]}, {"patterns": ["(\\d+)"], "preserve_original": False}, {"patterns": ["(\\p{Ll}+|\\p{Lu}\\p{Ll}+|\\p{Lu}+)", "(\\d+)"]}, {"patterns": ["([^@]+)", "(\\p{L}+)", "@(.+)"]}, {"patterns": "(o)(n)"}, {"patterns": ["x"]}, {"patterns": ["("]}, {"patterns": []})],
    *[{"type": "pattern_replace", **x} for x in ({"pattern": "o", "replacement": "0"}, {"pattern": "o"}, {"pattern": "(o)(.)", "replacement": "$2$1"}, {"pattern": "o", "replacement": "0", "all": False}, {"pattern": "[A-Z]", "replacement": "", "flags": "CASE_INSENSITIVE"}, {"pattern": "(", "replacement": ""})],
    *[{"type": "multiplexer", **x} for x in ({"filters": ["lowercase", "uppercase"]}, {"filters": ["lowercase, porter_stem", "asciifolding"]}, {"filters": ["lowercase"], "preserve_original": False}, {"filters": ["nope"]}, {"filters": []}, {"filters": ["shingle", "lowercase"]}, {"filters": ["edge_ngram"]})],
    {"type": "nope"}, {}, {"stopwords": []}, {"type": "min_hash", "hash_count": 2}, {"type": "condition", "filter": ["lowercase"], "script": {"source": "true"}},
):
    filters(d)
    if d.get("type") in ("stop", "shingle", "cjk_bigram", "common_grams", "keep_types", "length", "limit", "fingerprint"):
        filters(["lowercase", d], TEXTS, "standard")
filters({"type": "dictionary_decompounder", "word_list": ["donau", "dampf", "schiff", "fahrt", "schifffahrt", "ampf"]}, ["Donaudampfschifffahrt", "donaudampfschiff", "dampf"])
filters(["lowercase", {"type": "dictionary_decompounder", "word_list": ["donau", "dampf", "schiff", "fahrt", "schifffahrt", "ampf"]}], ["Donaudampfschifffahrt", "donaudampfschiff", "dampf"])
filters(["lowercase", {"type": "dictionary_decompounder", "word_list": ["donau", "dampf", "schiff", "fahrt", "schifffahrt", "ampf"], "only_longest_match": True}], ["Donaudampfschifffahrt", "donaudampfschiff", "dampf"])
filters([{"type": "stop", "stopwords": ["two"]}, "shingle"])
filters([{"type": "stop", "stopwords": ["two"]}, {"type": "shingle", "filler_token": "-", "max_shingle_size": 3}])
filters([{"type": "stop", "stopwords": ["one", "The"]}, "stop", "unique"])
filters(["keyword_repeat", "porter_stem", "remove_duplicates"])
filters(["keyword_repeat", "porter_stem", {"type": "unique", "only_on_same_position": True}])
filters([{"type": "keyword_marker", "keywords": ["running", "runs"]}, "porter_stem"])
filters([{"type": "keyword_marker", "keywords": ["RUNNING"], "ignore_case": True}, "porter_stem"])
filters([{"type": "keyword_marker", "keywords_pattern": "r.*"}, "porter_stem"])
filters([{"type": "keyword_marker", "keywords_pattern": "r.*", "keywords": ["x"]}, "porter_stem"], FEW)
filters([{"type": "stemmer_override", "rules": ["running, runs => run", "easily => EASY"]}, "porter_stem"])
for r in (["running"], ["a => b => c"], ["=> b"], ["a =>"], [], ["a,b => c,d"], ["a => b", "a => c"]):
    filters([{"type": "stemmer_override", "rules": r}, "porter_stem"], ["a b running"])
filters(["synonym", "lowercase"], FEW)
filters(["edge_ngram", "shingle"], FEW)
filters(["shingle", "edge_ngram", "lowercase", "unique"], FEW)
filters([{"type": "synonym", "synonyms": ["one two => x"]}, "shingle"], TEXTS[11:12])
filters([{"type": "synonym_graph", "synonyms": ["one, 1 1 1"]}, "shingle"], TEXTS[11:12])

# Languages.
LANGUAGES = "arabic armenian basque bengali brazilian bulgarian catalan cjk czech danish dutch english estonian finnish french galician german greek hindi hungarian indonesian irish italian latvian lithuanian norwegian persian portuguese romanian russian serbian sorani spanish swedish thai turkish chinese".split()
SPOKEN = {
    "arabic": "الكتاب والمكتبات العربية في المدينة كتابها يكتبون", "armenian": "Հայաստանի մարդիկ և գրքերը", "basque": "etxeak eta mendiak euskaraz irakurtzen", "bengali": "বাংলাদেশের মানুষেরা এবং বইগুলি", "brazilian": "os livros rapidamente correndo às organizações brasileiras não", "bulgarian": "книгите и градовете на българите са",
    "catalan": "l'avió dels llibres catalans són ràpidament", "czech": "knihy českých spisovatelů jsou v knihovnách", "danish": "bøgerne og husene løber hurtigt på æblerne", "dutch": "de boeken en huizen lopende lichamelijke mogelijkheid", "english": "the books' organizations are running quickly John's", "estonian": "raamatud ja majad jooksevad kiiresti",
    "finnish": "kirjat ja talot juoksevat nopeasti taloissamme", "french": "l'avion des écoles rapidement qu'elles étaient chevaux", "galician": "os libros galegos correndo rapidamente é", "german": "die Häuser und Bücher größere Straßen laufen möglichkeiten", "greek": "τα βιβλία και οι άνθρωποι της Ελλάδας ΤΡΕΧΟΥΝ", "hindi": "किताबें और लोगों के घरों में है",
    "hungarian": "a könyvek és a házakban gyorsan futnak", "indonesian": "buku-buku dan membaca perpustakaan berlari dengan cepat", "irish": "na leabhair agus an tAthair b'fhéidir n-athair", "italian": "dell'aereo i libri velocemente correndo all'università", "latvian": "grāmatas un mājas ātri skrien", "lithuanian": "knygos ir namai greitai bėga",
    "norwegian": "bøkene og husene løper raskt på mulighetene", "persian": "کتاب‌های فارسی و خانه‌ها می‌روند", "portuguese": "os livros rapidamente correndo às organizações são", "romanian": "cărţile şi casele aleargă repede oraşului", "russian": "книги и дома быстро бегущих людей в библиотеках", "serbian": "књиге и куће брзо трче knjige kuće", "sorani": "کتێبەکان و ماڵەکان لە شارەکە",
    "spanish": "los libros rápidamente corriendo organizaciones están niños", "swedish": "böckerna och husen springer snabbt möjligheterna", "turkish": "kitaplar ve evler Türkiye'nin İstanbul'da hızlı koşuyor IŞIK", "cjk": "東京都 カタカナ 한국어 the ひらがな", "thai": "ภาษาไทย", "chinese": "我是中国人 the book",
}
for l in LANGUAGES:
    case(f"analyzer {l}", {"analyzer": l}, [SPOKEN[l], *TEXTS])
for a in ("standard", "simple", "whitespace", "stop", "keyword", "pattern", "fingerprint", "snowball", "default", "nope", "", "html_strip", "standard_html_strip"):
    case(f"analyzer {a}", {"analyzer": a})
STEMMERS = """arabic armenian basque bengali brazilian bulgarian catalan czech danish dutch dutch_kp kp english light_english lovins minimal_english porter porter2 possessive_english plural_english estonian finnish light_finnish french light_french minimal_french
galician minimal_galician german german2 light_german minimal_german greek hindi hungarian light_hungarian indonesian irish italian light_italian latvian lithuanian norwegian light_norwegian minimal_norwegian light_nynorsk minimal_nynorsk persian portuguese light_portuguese
minimal_portuguese portuguese_rslp romanian russian light_russian serbian sorani spanish light_spanish spanish_plural swedish light_swedish turkish nope kstem kstem english_kstem""".split()
for s in STEMMERS:
    for k in ("language", "name"):
        filters(["lowercase", {"type": "stemmer", k: s}], [*SPOKEN.values(), *FEW] if k == "language" else FEW)
SNOWBALL = "Arabic Armenian Basque Catalan Danish Dutch English Estonian Finnish French German German2 Hungarian Irish Italian Kp Lithuanian Lovins Norwegian Porter Portuguese Romanian Russian Serbian Spanish Swedish Turkish english nope".split()
for s in SNOWBALL:
    filters(["lowercase", {"type": "snowball", "language": s}], [*SPOKEN.values(), *FEW])
for l in LANGUAGES:
    filters(["lowercase", {"type": "stop", "stopwords": f"_{l}_"}], [*SPOKEN.values()], "standard")
for x in "arabic_normalization bengali_normalization german_normalization hindi_normalization indic_normalization persian_normalization scandinavian_folding scandinavian_normalization serbian_normalization sorani_normalization".split():
    filters(x, [*SPOKEN.values()], "standard")

# What else a request can say.
T = "The two Foxes"
for name, b in {
    "nothing": {}, "only text": {"text": T}, "texts": {"text": [T, "a b", "", "c"]}, "texts standard": {"tokenizer": "standard", "text": [T, "a b", "", "c"]}, "text number": {"text": 5}, "text list number": {"text": ["a", 5]}, "text empty list": {"text": []}, "text null": {"text": None}, "unknown": {"text": T, "nope": 1},
    "analyzer and tokenizer": {"text": T, "analyzer": "standard", "tokenizer": "standard"}, "analyzer and filter": {"text": T, "analyzer": "standard", "filter": ["lowercase"]}, "only filter": {"text": T, "filter": ["lowercase"]}, "only char filter": {"text": T, "char_filter": ["html_strip"]}, "both filters": {"text": T, "filter": ["lowercase"], "char_filter": ["html_strip"]},
    "filter string": {"text": T, "tokenizer": "standard", "filter": "lowercase"}, "filter object": {"text": T, "tokenizer": "standard", "filter": {"type": "lowercase"}}, "filter number": {"text": T, "tokenizer": "standard", "filter": [5]}, "empty filter": {"text": T, "filter": []}, "field": {"text": T, "field": "f"}, "normalizer": {"text": T, "normalizer": "lowercase"},
    "analyzer number": {"text": T, "analyzer": 5}, "tokenizer number": {"text": T, "tokenizer": 5}, "tokenizer null": {"text": T, "tokenizer": None}, "explain": {"text": T, "analyzer": "english", "explain": True}, "explain x": {"text": T, "explain": "x"}, "explain chain": {"text": "The <b>two</b> Foxes", "tokenizer": "standard", "char_filter": ["html_strip"], "filter": ["lowercase", {"type": "stop"}, "porter_stem"], "explain": True},
    "explain repeat": {"text": T, "tokenizer": "standard", "filter": ["keyword_repeat", "porter_stem"], "explain": True}, "explain attributes": {"text": T, "tokenizer": "standard", "filter": ["porter_stem"], "explain": True, "attributes": ["keyword"]}, "explain bytes": {"text": T, "tokenizer": "standard", "explain": True, "attributes": ["bytes"]}, "attributes": {"text": T, "attributes": ["keyword"]},
    "explain two": {"text": [T, "a b"], "tokenizer": "standard", "filter": ["lowercase"], "explain": True}, "explain mapping": {"text": "a:)b", "tokenizer": "keyword", "char_filter": [{"type": "mapping", "mappings": [":) => _"]}], "explain": True}, "explain whitespace": {"text": T, "analyzer": "whitespace", "explain": True}, "explain standard": {"text": T, "explain": True},
    "many": {"text": "a " * 10001, "analyzer": "whitespace"}, "just enough": {"text": "a " * 10000, "analyzer": "whitespace"}, "many ngrams": {"text": "abcdefghij" * 600, "tokenizer": "ngram"}, "stop kind": {"text": T, "tokenizer": "standard", "filter": [{"type": "stop", "stopwords": 5}]},
}.items():
    cases.append((f"request {name}", b))

if d := os.environ.get("WORDS"):
    # Each list with the stemmers that could be meant for it, 5,000 words at once.
    MEANT = {"ar": ["arabic"], "el": ["greek"], "en": ["english", "light_english", "minimal_english", "porter", "porter2", "possessive_english", "plural_english"], "es": ["spanish", "light_spanish", "spanish_plural"], "fi": ["finnish", "light_finnish"], "fr": ["french", "light_french", "minimal_french"],
             "ger": ["german", "german2", "light_german", "minimal_german"], "it": ["italian", "light_italian"], "no": ["norwegian", "light_norwegian", "minimal_norwegian", "light_nynorsk", "minimal_nynorsk", "danish", "swedish", "light_swedish"],
             "pt": ["portuguese", "light_portuguese", "minimal_portuguese", "portuguese_rslp", "brazilian", "galician", "minimal_galician", "catalan"], "ro": ["romanian"], "ru": ["russian", "light_russian", "bulgarian", "serbian"]}
    ALL = ["hungarian", "light_hungarian", "turkish", "estonian", "latvian", "lithuanian", "irish", "basque", "dutch", "indonesian", "czech"]
    for l, names in MEANT.items():
        words = [w.strip() for w in open(f"{d}/{l}.txt") if w.strip()]
        for s in names + (ALL if l in ("en", "fi", "ger") else []):
            step = 5000
            for i in range(0, len(words), step):
                cases.append((f"words {l} {s} of {i}", {"tokenizer": "whitespace", "filter": ["lowercase", {"type": "stemmer", "language": s}], "text": " ".join(words[i:i + step])}))
        for s, f in {"french_stem": "fr", "german_stem": "ger", "german_normalization": "ger", "brazilian_stem": "pt", "dutch_stem": "ger", "russian_stem": "ru", "scandinavian_folding": "no", "asciifolding": "ro", "arabic_normalization": "ar", "serbian_normalization": "ru", "word_delimiter_graph": "en", "czech_stem": "fi"}.items():
            if f == l:
                for i in range(0, len(words), 4000):
                    cases.append((f"words {l} {s} of {i}", {"tokenizer": "whitespace", "filter": [s], "text": " ".join(words[i:i + 4000])}))

cases = [c for c in cases if only in c[0]]
file = os.environ.get("CACHE")
cache = pickle.load(open(file, "rb")) if file and os.path.exists(file) else {}

# What is refused on purpose: these need files or scripts of the server, or have not been written.
MISSING = {"kstem", "min_hash", "thai", "condition", "predicate_token_filter", "hunspell", "hyphenation_decompounder", "dutch_kp", "kp", "lovins", "Kp", "Lovins", "_path", "light_finnish"}


def ask(c):
    name, b = c
    k = json.dumps(b, sort_keys=True)
    if k not in cache:
        cache[k] = call(es, "GET", "/_analyze", b)
    return name, b, cache[k], call(pudu, "GET", "/_analyze", b)


# Where Elasticsearch only says that something is wrong with a pattern or that settings are missing, or
# where the place in the body is a part of the message, Pudu may say it in its own words.
OWN = ("Analysis settings required", "Unclosed ", "unexpected end-of-string", "Dangling meta", "[1:", "Unknown token type", "Unknown char class")


def differ(a, b):
    if a[0] == 500 and b[0] == 400:
        return None
    if (a[0], b[0]) == (400, 200) and a[1]["error"]["type"] == "number_format_exception":
        return None  # Pudu has no use for payloads, and does not read them.
    if a[0] != b[0]:
        return f"status {a[0]} and {b[0]}: {json.dumps(b[1] if b[0] != 200 else a[1])[:400]}"
    if a[0] != 200:
        x, y = a[1]["error"], b[1]["error"]
        if x["reason"].startswith(OWN) or "must be at least" in y["reason"] or x["type"] == y["type"] and y["reason"].startswith(x["reason"]):
            return None
        return close({"type": x["type"], "reason": x["reason"]}, {"type": y["type"], "reason": y["reason"]}, 0)
    if isinstance(a[1], dict) and "tokens" in a[1]:
        x, y = a[1]["tokens"], b[1].get("tokens")
        if y is None or len(x) != len(y):
            show = lambda l: " ".join(f"{t['token']}@{t['position']}" for t in l or [])[:200]
            return f"{len(x)} and {len(y or [])} tokens: {show(x)}  <>  {show(y)}"
        bad = [(p, q) for p, q in zip(x, y) if p != q]
        if bad:
            return f"{len(bad)} tokens: {json.dumps(bad[0][0], ensure_ascii=False)} and {json.dumps(bad[0][1], ensure_ascii=False)}"
        return None
    return close(a[1], b[1], 0)


sys.stdout.reconfigure(errors="backslashreplace")
kinds, bad, known, same = Counter(), 0, 0, []
with ThreadPoolExecutor(10) as pool:
    for name, b, x, y in pool.map(ask, cases):
        d = differ(x, y)
        if not d:
            same.append((name, b, x))
            continue
        said = json.dumps(y[1])
        if y[0] == 400 and ("is not supported" in said or "this server reads no files" in said) and any(m in json.dumps(b) for m in MISSING):
            known += 1
            continue
        bad += 1
        kind = name.split(" of ")[0]
        kinds[kind] += 1
        if kinds[kind] <= int(os.environ.get("SHOW", 2)):
            print(f"DIFFERENT {name}: {d}")
if golden := os.environ.get("GOLDEN"):
    pick, had, l = random.Random(5), Counter(), []
    for name, b, x in pick.sample(same, len(same)):
        kind = " ".join(name.split()[:2])
        if had[kind] >= 4 or len(json.dumps([b, x])) > 1500 or x[0] == 500 or x[0] == 400 and x[1]["error"]["reason"].startswith(OWN):
            continue
        had[kind] += 1
        said = [x[1]["error"]["type"], x[1]["error"]["reason"]] if x[0] != 200 else [[t["token"], t["start_offset"], t["end_offset"], t["type"], t["position"], t.get("positionLength", 1)] for t in x[1]["tokens"]] if "tokens" in x[1] else x[1]
        l.append(json.dumps([b, x[0], said], ensure_ascii=False, separators=(",", ":")))
    with open(golden, "w") as f:
        f.write("[\n" + ",\n".join(l) + "\n]\n")
    print(len(l), "written to", golden)
if file:
    pickle.dump(cache, open(file, "wb"))
print(f"{len(cases)} requests compared, {bad} different ({len(kinds)} kinds), {known} refused on purpose")
sys.exit(bad > 0)
