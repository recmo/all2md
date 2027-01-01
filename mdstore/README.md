# mdstore

`mdstore` is a Git-backed Markdown daemon for validated search and editing over MCP. Documents, root `config.yaml`, and directory `schema.md` files are canonical; templates define document structure, relationships, link syntax, and change rules. Embedding sidecars are disposable and must be ignored by Git. Build with `nix develop .#mdstore --command cargo build --manifest-path mdstore/Cargo.toml`, then run `mdstore --root /path/to/repository serve`. Configure retrieval, Git synchronization, and the listen address in `config.yaml`; deploy behind trusted network access controls.

MCP exposes `read`, `search`, and `edit`. Reads return a snapshot commit and numbered hashline anchors. Edits use those anchors; atomic moves additionally require `expected_commit`. Edits address original paths, then moves apply simultaneously, supporting chains, swaps, and explicitly vacated destinations. The server preserves document identity while rewriting Markdown/wiki links and rebasing relative assets, leaving labels, fragments, provenance, URLs, and code examples intact. Ambiguous rewrites, collisions, and invalid final schemas reject the batch. Successful edits, moves, backlinks, and deletions publish in one Git commit with retry receipts. See the MCP tool schemas for request details and the [task template](examples/tasks/v1/schema.md) for schema examples.

## Indexing and search

Set `MDSTORE_LITELLM_BASE_URL` to a trusted internal HTTP gateway including
`/v1` (default `http://127.0.0.1:4000/v1`). mdstore calls the gateway directly
for document indexing, query embeddings and reranking. No worker is required.

The background indexer uses `local/qwen3-embedding-0.6b` and stores 1024-dimensional
vectors in ignored `.mdstore` sidecars. It rebuilds incompatible sidecars and retries
failed pages. Text beyond the first 2048 tokens of each input is truncated.
Only queries receive the retrieval instruction.

MCP `search` combines BM25F keyword matches, vector similarity and links.
Titles, headings, paths, metadata and body text are normalized separately, with
the strongest weight on titles. Set
`"rerank": true` to additionally score the fused candidates with
`local/qwen3-reranker-0.6b`. This slower pass can change which excerpts appear
in the results. The Rust `Store::search` method retains its reranking behavior.

Both modes merge overlapping source lines and use maximal marginal relevance
to favor distinct passages. The strongest match stays first. Similar passages
and repeated hits from one page receive a penalty without a hard page limit.

Each provider request contains up to 128 inputs and has its own
`provider.request_timeout_seconds`
timeout (default 30 seconds). Search reports degraded results if inference fails.

## Audio workers and file resources

Declare derived outputs in root `config.yaml` under `derivations`; see the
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
