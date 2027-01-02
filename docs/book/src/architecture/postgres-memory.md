# PostgreSQL memory backend

The PostgreSQL backend (`--features memory-postgres`) is an opt-in shared store for
multi-instance deployments. It stores entries in `memories` (schema and table are
configured under `[storage.postgres.<alias>]`). Keyword-only full-text search is
the default and requires no extra database extension.

## Enabling vector and hybrid recall

Vector recall is opt-in and uses pgvector. Add a live embedding provider and set
both the memory and PostgreSQL dimensions to the embedder's dimensions:

```toml
[memory]
backend = "postgres.default"
embedding_provider = "openai"
embedding_model = "text-embedding-3-small"
embedding_dimensions = 1536
search_mode = "hybrid"        # bm25 | embedding | hybrid
vector_weight = 0.7
keyword_weight = 0.3

[storage.postgres.default]
db_url = "postgres://user:password@db.example.com:5432/zeroclaw"
schema = "public"
table = "memories"
vector_enabled = true
vector_dimensions = 1536
```

`memory.embedding_dimensions` comes from the resolved embedder (including an
embedding route override) and is canonical. `vector_dimensions` is the schema
guard: it must match `memory.embedding_dimensions` when `vector_enabled = true`,
otherwise configuration validation fails. At runtime the backend also checks the
actual PostgreSQL column type with `pg_attribute`/`format_type` and verifies that
it is `vector(N)` with the expected `N`.

When `vector_enabled = true`, initialization idempotently installs the `vector`
extension, adds a nullable `embedding vector(N)` column, and creates the
`memory_meta` identity table. DDL failures are not swallowed: the backend
re-inspects the column and falls back to keyword-only when the column or extension
is unavailable.

## Behavior matrix

| Configuration / database state | Result |
| --- | --- |
| `vector_enabled = false` (default) | Schema is unchanged; keyword-only recall, no extension or embedding calls. |
| `vector_enabled = true`, `search_mode = bm25` | Vectors may be stored when a live embedder and column exist, but recall ignores them and uses FTS only. |
| `vector_enabled = true`, no effective embedding provider | Warning; keyword-only recall; `store` still persists rows. |
| `vector_enabled = true`, `vector` extension unavailable or no `CREATE EXTENSION` privilege | Warning; keyword-only recall. |
| `embedding` column missing, not `vector(N)`, or `N` differs from the embedder | Warning with actual/expected dimensions; keyword-only recall without failing `store` or keyword `recall`. |
| `search_mode = embedding` with a ready vector path | Cosine-only recall; embedding or vector SQL errors propagate to the caller. |
| `search_mode = hybrid` with a ready vector path | Keyword and cosine candidates are merged through `hybrid_merge` with configured weights; a failed embedding or vector stage logs a warning and returns keyword results. |

Empty and bare `*` queries return recent entries without calling the embedding
provider. Session, agent, category, and time filters are applied to both keyword
and vector stages; PostgreSQL keeps strict session scoping.

## Store, reindex, and model changes

`store` embeds only the entry `content` (query prefixes apply only to recall
queries) before taking the database lock. If embedding fails, the row is still
stored and its `embedding` becomes `NULL`, clearing any vector from older content.
If the database role cannot write the `embedding` column, content is saved only
when the table's vectors can be marked stale; recall then stays keyword-only
until `reindex()` can rebuild them. If neither clearing the old vector nor
marking the table stale succeeds for a row that may still hold one, `store`
returns an error and rolls back instead of attaching an old vector to new
content. `search_mode = bm25` ignores vectors even when vectors are stored.

Embedding identity (`provider/model/dimensions`) is recorded in `memory_meta`,
scoped to the configured memory table so multiple tables in one schema keep
independent identities. Vector writes and identity changes are serialized through
a table-scoped guard in PostgreSQL, and recall skips the vector stage if the
stored identity does not match the handle. When the identity changes at startup or
after `refresh_embedder()`, existing vectors are cleared and a warning asks the
operator to run:

```sh
zeroclaw memory reindex
```

When vector recall is disabled and later re-enabled, startup marks existing vectors
stale without touching the `embedding` column while disabled; the next vector
startup clears them and requires a reindex. Reindex backfills rows with
`embedding IS NULL`, returns the number filled, and uses a conditional update
(`id`, unchanged `content`, and still `NULL`) so a concurrent `store` wins. It
does not rebuild FTS GIN indexes or run a blocking `REINDEX TABLE`; use
`REINDEX ... CONCURRENTLY` as a separate maintenance step if needed. Changing `N`
of an existing `vector(N)` column is not automatic: migrate the column offline
(drop and re-add it with the new dimension, clearing old vectors), update
`vector_dimensions`, then run `zeroclaw memory reindex`.

## Cost, limits, and security

- Every `store` and semantic/hybrid `recall` calls the embedding provider. There is
  no embedding cache or batching in this version.
- Recall uses an exact cosine scan over scoped rows. HNSW/IVFFlat ANN indexes are a
  follow-up; there is no automatic index tuning.
- Enabling `vector_enabled = true` sends memory content to the configured embedding
  provider. This is a new external data flow, so it stays off by default and should
  only be enabled explicitly. `db_url` remains a secret; vectors and memory content
  are not logged.
- Vector retrieval runs only on the shared plane (`recall` / `recall_for_agents`).
  Principal-scoped (`*_for_principal`) operations stay fail-closed.
- Rollback: `memory.search_mode = "bm25"` only stops vector retrieval; `store`
  can still call the embedder for writes. To stop sending new writes to the
  embedder, set `storage.postgres.<alias>.vector_enabled = false` and reopen the
  backend with that configuration. The column and extension may remain without
  affecting keyword recall; stored memory rows are preserved.
