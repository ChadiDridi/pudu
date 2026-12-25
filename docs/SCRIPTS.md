# Scripts

Pudu has an interpreter for a subset of Painless. It walks the script for every document, where
Elasticsearch compiles it to machine code: fine for updates, ingest pipelines and an occasional
search, slow for scoring many millions of documents.

What works: `def` and typed variables, `if`, `for`, `for ... in`, `while`, `do`, `try`/`catch`,
`throw`, functions, lambdas and method references, `?:`, `?.`, `?[]`, list and map literals,
regular expressions, `String`, `List`, `Map`, `Math`,
`StringBuilder`, `Collections`, streams, and the usual parts of `java.time`.

What does not: your own classes, arrays with more than one dimension, digests (`md5()`, `sha1()`),
`Debug.explain`, and languages other than Painless. Integers have 64 bits while they are calculated
with, also `int`: a hash function that relies on overflow needs `(int)` around each step. Unknown methods are errors that name the method.

A script can take 5 million steps and build 64 MB. It sees only what its place hands to it.

| Where | What it gets |
| --- | --- |
| `_update`, `_bulk` updates, `_update_by_query`, `_reindex` | `ctx._source`, `ctx.op`, `ctx._id`, `ctx._index`, `params` |
| `script` processor, `if` of any processor | `ctx`, `params` |

Scripts stored with `PUT _scripts/{id}` can be used by their id everywhere.
