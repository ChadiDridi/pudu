`user-agents.yaml` is `regexes.yaml` of [uap-core](https://github.com/ua-parser/uap-core) at commit
73e7340c3ed8, Copyright 2009 Google Inc. and contributors, Apache License 2.0. It is unchanged. To
update it, copy the new file over it and run `PUDU_UAP_CORE=/path/to/uap-core cargo test agent`.

`patterns/legacy.txt` and `patterns/ecs-v1.txt` are the patterns of
[logstash-patterns-core](https://github.com/logstash-plugins/logstash-patterns-core), Apache License 2.0, each set in
one file.

`suffixes.txt` has the part of the [Public Suffix List](https://publicsuffix.org) between `BEGIN ICANN DOMAINS` and `END
ICANN DOMAINS`, without comments and sorted by bytes. Mozilla Public License 2.0. To update it, do the same with a new
list, and write its version into the first lines.

`languages.txt` has names of months and days as in the [Unicode CLDR](https://cldr.unicode.org), Unicode License v3.
What stands where is explained in `src/formats/languages.rs`.
