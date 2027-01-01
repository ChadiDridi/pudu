# Security

As long as `pudu.toml` names no user, directory or login server, everybody who can connect may do
everything, and Pudu only listens on the machine it runs on. With at least one of them, everybody has to
say who they are.

## The first user

```sh
pudu hash-password        # asks for a password, prints its hash
```

```toml
[[auth.users]]
name = "admin"
password_hash = "pbkdf2-sha256$..."
role = "admin"            # or roles = ["read", "team-a"]
```

Users in `pudu.toml` can only be changed there. In a cluster, the file has to say the same on all nodes.
More users, roles and API keys are made on the page *Manage* of the web interface, or with the API of
Elasticsearch, and are known on all nodes at once. Passwords and keys are only kept as hashes.

Turn on HTTPS (`[tls]`) when others than this machine connect, or passwords can be read on the way.

## Roles

These are always there: `admin` (or `superuser`), `read` (or `viewer`), `write` (only add, change and
delete documents), `monitoring_user`, `ingest_admin` and `enrich_user`. Others are made like this:

```sh
curl -u admin -XPUT localhost:9200/_security/role/team-a -H 'Content-Type: application/json' -d '{
  "cluster": ["monitor"],
  "indices": [{
    "names": ["logs-*"],
    "privileges": ["read", "view_index_metadata"],
    "query": {"term": {"team": "a"}}
  }]
}'
curl -u admin -XPUT localhost:9200/_security/user/ann -H 'Content-Type: application/json' \
  -d '{"password": "...", "roles": ["team-a"]}'
```

| On indices | |
| --- | --- |
| `read` | search, count, read documents |
| `read_cross_cluster` | the same for requests that come [from another cluster](REMOTE.md#who-may-do-it), together with `read` |
| `create_doc` | add new documents, never replace one |
| `create`, `index`, `write` | also replace; also update; also delete |
| `delete` | delete documents |
| `auto_configure`, `create_index`, `delete_index` | create an index by writing to it; also with settings; delete it |
| `view_index_metadata`, `monitor` | see mappings, settings and aliases; see sizes and numbers |
| `maintenance`, `manage`, `manage_ilm` | refresh and merge; change settings, mappings and aliases, [close and block](INDICES.md); lifecycle |
| `all` | everything |

| On the cluster | |
| --- | --- |
| `monitor`, `manage` | see the state; change settings, templates, pipelines, policies, scripts and repositories |
| `manage_index_templates`, `manage_pipeline`, `manage_ilm`, `manage_slm` | each of these alone, and `read_pipeline`, `read_ilm`, `read_slm` to only see them |
| `create_snapshot`, `monitor_snapshot` | make snapshots; see them |
| `manage_search_synonyms` | see and change [sets of synonyms](ANALYSIS.md#synonyms-that-change) |
| `manage_enrich`, `monitor_enrich` | make and execute [enrich policies](ENRICH.md#who-may-do-it); see them and use them in ES\|QL |
| `manage_watcher`, `monitor_watcher` | change alert rules; see them |
| `manage_dashboards` | change dashboards. Everybody who is logged in sees them, but only the data they may see |
| `manage_security` | users, roles and all API keys. Who has this can give themselves everything else |
| `read_security` | see users, roles and all API keys (not their secrets) |
| `manage_own_api_key`, `manage_api_key` | make keys for oneself; end those of others |

Names of indices can contain `*`, and are also those of aliases and data streams: who may read an alias
may read what is behind it. A request for a pattern such as `*` is about what somebody may see of it. A
request that names something else is refused. What enrich policies copied (`.enrich-*`) is only open to roles that
name it.

`remote_indices` in a role is about the indices of [other clusters](REMOTE.md#who-may-do-it).

**What this means for you:**

- Who may change alert rules (`manage_watcher`) can read everything with them, because rules see all
  documents. Who may change pipelines or templates can change what others write.
- Who may update documents (`write`, `index`) but not read them is not told why an update failed. They can
  still learn something: a script can change a document only if it contains a certain word, and the answer
  says whether it did. Give programs that only send data `create_doc`.
- Who may make an index, or ask `_analyze`, can read the files in the folder `analysis.files`, if there is one. It is only for
  [lists of words](ANALYSIS.md#words-in-files).
- Restoring snapshots needs `all`. Snapshots contain neither users nor roles nor keys: keep a copy
  of `pudu.toml`, and make others again after a disaster.

### Some documents only

With a `query`, those who have the role only see documents that match it: in searches, counts,
aggregations, highlights, scripts, single documents and copies. If one of their roles shows all documents
of an index, they see all. The query is about the fields as they were stored. A runtime field of the same name,
in a request or in the mapping, does not change that.

To keep this so, a few things are refused for them: updating documents (the old one would show) and `knn` within
`nested`. `significant_terms` and `significant_text` compare with the documents they may see, not with all of them.
[`_termvectors`](ANALYSIS.md#the-words-of-a-document) refuses `term_statistics` and `filter`, and leaves out the
statistics of fields, and [`profile`](SEARCH.md#where-does-the-time-go) leaves out the whole index. How many documents
an index has can still be seen with `monitor`, the names of fields with `view_index_metadata` or `read`, and scores
depend a little on how frequent words are in all documents.

Aliases can have a `filter` as well. That is for convenience: who may read the index itself is not held
back by it.

### Some fields only

With `field_security`, those who have the role only see some of the fields. Since version 0.20:

```sh
curl -u admin -XPUT localhost:9200/_security/role/support -H 'Content-Type: application/json' -d '{
  "indices": [{
    "names": ["customers"],
    "privileges": ["read", "view_index_metadata"],
    "field_security": {"grant": ["*"], "except": ["iban", "notes.*"]}
  }]
}'
```

The other fields are not there for them: not in documents, searches, aggregations, highlights, scripts, suggestions, ES|QL,
SQL and copies, and not in mappings. A search for them finds nothing, as for a name that was never used.

- `grant` names what they see, `except` what they do not see of that. Without `grant`, it is about all fields.
- `*` stands for any characters, also dots. Without it, a name is only about that field: for what is in an object, write
  `address.*`. An exception is also about everything below it.
- Sub-fields such as `title.raw` are seen with their field, unless they are an exception themselves.
- An alias to a hidden field is hidden. A `flattened` field in which something is hidden is shown without that, but cannot be
  searched, because everything in it is found by its name as well.
- What comes from `copy_to`, or from a script that ran when the document was written, is a field like any other. Hide the copy too.
- Names that begin with `_` are always seen. `_ignored` has the names of fields with values that did not fit, also of hidden ones.
- If a `nested` field is hidden, [`profile`](SEARCH.md#where-does-the-time-go) leaves out the index: its numbers would tell how
  many objects there are.

If somebody has several roles for an index, they see what any of them shows: **documents and fields add up on their own**, as in
Elasticsearch. One role that shows all fields of some documents, and one that shows some fields of all documents, together
show everything. An API key shows what both the key and its maker may see.

Those who do not see all fields cannot update documents or use `_update_by_query`, since the rest would be lost without a word, and
cannot execute enrich policies about the index. They can replace whole documents if they have the right to write, and then
what was hidden is gone. Who has `manage` can make a copy of a field with another name in the mapping, so do not give them that. Sizes
that `monitor` shows are those of the whole index, and an error can say that a value does not fit a hidden field when they write one.

Searches take as long as without it, but each document that is shown has to be read and written again: 1,000 of 400 bytes take
10 ms instead of 4.

For [other clusters](REMOTE.md#who-may-do-it), `field_security` works in `remote_indices` and in the key that this cluster has
there. Clusters before 0.20 refuse the first.

## API keys

For programs. A key may do what its maker could do when it was made, or less:

```sh
curl -u ann -XPOST localhost:9200/_security/api_key -H 'Content-Type: application/json' -d '{
  "name": "filebeat on web-1", "expiration": "90d",
  "role_descriptors": {"ship": {"indices": [{"names": ["logs-*"], "privileges": ["create_doc", "auto_configure"]}]}}
}'
```

The answer has the key in two forms, and it is the only time that it is shown: `encoded` for the header
`Authorization: ApiKey ...`, and `id` and `api_key`, which Beats and Logstash want as `api_key: "id:api_key"`. A
key ends when it expires, when it is ended (`DELETE /_security/api_key`), or when its owner in
Pudu is deleted. It does not work while its owner is disabled.

**A key keeps the rights that its maker had when it was made**, as in Elasticsearch. If you take a role from
somebody, end their keys too: `DELETE /_security/api_key` with `{"username": "ann"}`.

## LDAP and Active Directory

```toml
[auth.ldap]
url = "ldaps://ldap.example.org"        # or ldap:// with starttls = true
user_dn = "uid={0},ou=people,dc=example,dc=org"
roles = { "cn=ops,ou=groups,dc=example,dc=org" = ["admin"], "cn=dev,ou=groups,dc=example,dc=org" = ["team-a"] }
default_roles = []                      # for everybody who is in there
```

Without `user_dn`, Pudu looks for the user first:

```toml
bind_dn = "cn=pudu,ou=services,dc=example,dc=org"
bind_password = "..."
user_base = "ou=people,dc=example,dc=org"
user_filter = "(uid={0})"               # Active Directory: (sAMAccountName={0})
```

Groups are those in the attribute `memberOf` of the user (`group_attribute`). If the server does not have it,
say where groups are: `group_base`, and `group_filter` where `{0}` is the entry of the user and `{1}` their
name. The full name of a group counts, not only its first part. Passwords are asked about again after
`cache_minutes` (5). Passwords are never sent without encryption, unless `allow_plain` is set.

A user of the same name in Pudu comes first, also when they are disabled.

## Single sign-on

With any server that speaks OpenID Connect, such as Keycloak, Authentik, Entra ID, Okta or Google:

```toml
[auth.oidc]
issuer = "https://login.example.org/realms/main"
client_id = "pudu"
client_secret = "..."
redirect_url = "https://logs.example.org/_security/oidc/callback"   # tell the login server too
title = "Example login"                 # the text of the button
name_claim = "preferred_username"
groups_claim = "groups"
roles = { ops = ["admin"], dev = ["team-a"] }
```

Programs can send a token of that server as `Authorization: Bearer ...`. It has to be made for `client_id`, or
for one of `audiences`. SAML and Kerberos are not supported.

`ca` in both sections names a certificate of your own authority.

## Sessions

The web interface keeps a cookie that scripts cannot read and other sites cannot use. It ends after
`auth.session_hours` (12), and at once when the password changes or the user is disabled or deleted. For
those from LDAP or a login server, Pudu cannot know that they were locked out there: they stay until
the session ends. *Log out* deletes the cookie; a copy of it would be good until the end.

Passwords are slow to check on purpose, only a few are checked at once, and a wrong one is
answered late. There is no lock after a number of attempts, because anybody could use that to lock others out.

## Who did what

```toml
[auth.audit]
path = "audit.log"                      # in the data directory
max_mb = 100
files = 5
events = ["failed", "denied", "login", "security"]   # also "changes" and "all"
```

One JSON object for each line, with the fields that Elasticsearch uses: who, from where, what, and
whether it was allowed. Passwords, queries and documents are not in it. Behind a proxy, both its address and what it
says about the client (`X-Forwarded-For`) are there. In a cluster, each node writes down what came to it. A file input
in a pipeline can bring the log into an index.

## Between nodes

Nodes prove to each other with `cluster.secret` that they belong together, and tell each other who a request is
from. Whoever knows the secret may do everything. Update all nodes before you make the first role with this
version: older ones only know `admin`, `write` and `read`.
