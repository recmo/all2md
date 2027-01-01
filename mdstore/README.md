# mdstore

`mdstore` is a Git-backed Markdown daemon for validated search and editing over MCP. Documents, root `config.yaml`, and directory `schema.md` files are canonical; templates define document structure, relationships, link syntax, and change rules. Embedding sidecars are disposable and must be ignored by Git. Build with `nix develop .#mdstore --command cargo build --manifest-path mdstore/Cargo.toml`, then run `mdstore --root /path/to/repository serve`. Configure retrieval, Git synchronization, and the listen address in `config.yaml`; deploy behind trusted network access controls.

MCP exposes `read`, `search`, and `edit`. Reads return a snapshot commit and numbered hashline anchors. Edits use those anchors; atomic moves additionally require `expected_commit`. Edits address original paths, then moves apply simultaneously, supporting chains, swaps, and explicitly vacated destinations. The server preserves document identity while rewriting Markdown/wiki links and rebasing relative assets, leaving labels, fragments, provenance, URLs, and code examples intact. Ambiguous rewrites, collisions, and invalid final schemas reject the batch. Successful edits, moves, backlinks, and deletions publish in one Git commit with retry receipts. See the MCP tool schemas for request details and the [task template](examples/tasks/v1/schema.md) for schema examples.

## ML workers and file resources

All search inference runs through `ml-worker`: document chunks are queued automatically
at startup and after edits; query embeddings and reranking use the same pinned
local recipes on an Apple Silicon Mac using native MLX. Linux workers provide
audio recipes only. The ZeroEntropy hosted API integration has been removed. Its API-key
and endpoint settings are unsupported and rejected by configuration validation. Set the same
`MDSTORE_WORKER_TOKEN` on the daemon and worker, then run:

```sh
ml-worker --server http://mdstore:3131 --recipes text-embeddings-zembed-1-v1 text-rerank-zerank-2-v1
```

Retrieval jobs and results live under Git's private `mdstore/retrieval` directory.
They survive daemon restarts without adding generated documents or Git commits.
Validated document vectors enter the live search index as individual chunks finish.
Complete pages are saved as ignored `.mdstore` sidecars. Forced rebuilds discard
old sidecars before queuing fresh work. Changed/deleted chunk inputs and expired
worker attempts reject completion. Query/ranking requests take priority, followed
by explicitly declared jobs and then background document indexing. Interactive
jobs and cached results expire after `provider.request_timeout_seconds` (default
30). Identical requests share one pending job or completed result. Idle workers poll
every second, within the foreground wait budget. With no worker poll
or matching heartbeat in the last 60 seconds, it skips new interactive inference
and returns lexical/graph results, plus vector retrieval when a recent query
embedding is cached. Reranking is skipped unless a matching result is cached.
Each inference stage waits up to `provider.request_timeout_seconds` (default
30 seconds) before returning degraded results. The WebUI lets the daemon enforce
the search deadline; other MCP clients must allow enough time for both embedding
and reranking. Document embedding jobs remain
queued without an offline expiry and resume when workers return. Pending/failed jobs
appear in `/health`; failed retrieval jobs support the existing retry operation.

At info level, `ranked search` reports lexical matching, query embedding, vector
and graph retrieval, and reranking times. For each interactive recipe, look for
`retrieval cache hit` or `retrieval completed`. The latter splits time before
the last claim (`queue_ms`) from claim through result persistence (`worker_ms`).
Within that interval, updated workers report `inference_ms`, including text
preparation and any shared batch wait.

The default timeout is based on MacBook MLX batch-4 measurements: approximately
8 seconds to rerank 30 passages of 400 tokens, plus allowances of 5 seconds for
process startup/model loading, 15 seconds for queueing, and 2 seconds for polling
and network overhead. These are planning allowances, not measured tail-latency
guarantees. Embedding and reranking run sequentially, so a search can wait roughly
60 seconds in total. Set `provider.request_timeout_seconds` higher for longer
passages, larger candidate sets, or sustained queue contention. Large audio input
transfers retain their independent worker transport timeout.

Each document chunk is a separate embedding job. Workers request batches of jobs
of one recipe through `/worker`, choosing how many jobs to claim per recipe.
The MLX worker claims up to four embedding jobs; a reranking job already contains
its candidate passages. It groups inputs into model calls of at most four items
and 2,048 padded tokens. Longer individual inputs run
alone. Every job keeps its own lease, result, and retry state. Interactive jobs
have priority over declared derivations and background indexing.
Completed JSON results are stored separately from queue metadata; cache keys include
the pinned model revision. Models and 2,560-dimensional vectors are fixed by the
worker recipes. `chunking.max_chars` must be at most 32,768.

Declare other derived outputs in root `config.yaml` under `derivations`; see the
[ML worker](../ml-worker/README.md) for recipes, model versions, and configuration.
Set `MDSTORE_WORKER_TOKEN` on the daemon and worker to a separate worker credential.
Workers claim leased jobs through `/worker`, fetch only assigned inputs, and submit
assigned outputs. The daemon validates and commits publications, fences stale
leases, and protects generated files from ordinary edits and moves.

Repository files also have URLs at `/<path>`. GET streams content and supports
conditional/range requests for assets. PUT and DELETE require `If-Match` or
`If-None-Match: *`; text writes use the same validation and atomic commit path as
MCP edits. `Accept: application/vnd.mdstore.page+json` requests WebUI metadata.
`/health` includes job status; `/mcp/events` streams repository and job invalidations.
The trusted-network access model remains the same as the MCP listener.
