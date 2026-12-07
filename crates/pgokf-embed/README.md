# pgokf-embed

The reference **embedding-generation companion** for [`pgokf`](../extension).

`pgokf` ships semantic search - `pgokf.concept_search_semantic(real[])`,
`pgokf.concept_search_hybrid(...)`, and the `pgokf.concept_embedding` store - but
it deliberately **never computes an embedding and never performs network I/O**.
Vectors are streamed in from outside through the compare-and-set setter
`pgokf.set_concept_embedding_cas(...)`. `pgokf-embed` is
that outside half: the reference embedder that pairs with the shipped search.

It is a small, standalone async binary that:

1. connects to PostgreSQL as a `pgokf_writer`-capable role;
2. finds every concept in `pgokf.concepts` whose `pgokf.concept_embedding` row
   is **missing or stale** - no row, a legacy row without provenance, a source
   hash behind the concept's current `file_hash`, or a dimension/model/contract
   the durable embedding policy no longer matches (optionally scoped to one
   `--bundle`) - reading the concept's current `file_hash` with it;
3. builds a bounded input text per concept - `title + description + body_text`,
   truncated to `--max-chars` on a UTF-8 boundary;
4. calls a configurable **OpenAI-compatible** embeddings endpoint
   (`POST {endpoint}/v1/embeddings` with `{"model": ..., "input": [...]}`,
   `Authorization: Bearer <key>`), in batches of `--batch-size`;
5. streams each returned vector back with `pgokf.set_concept_embedding_cas`,
   passing the polled `file_hash` as the expected value plus the provenance
   (the BLAKE3 hash of the exact input bytes, the model name, and the render
   contract identity `pgokf-embed/v1/max-chars:<n>`). A compare-and-set
   refusal - the concept changed while inference ran - is retryable: the
   concept is logged, skipped, and re-polled on the next pass.

## Where credentials live

The embeddings endpoint URL, model name, and API key are supplied on the CLI or
through the environment, and are **never hard-coded and never written to
PostgreSQL**. The database itself never learns the endpoint or the key - it only
ever receives finished vectors through `pgokf.set_concept_embedding_cas`. The
PostgreSQL connection string authenticates a login role that is a member of
`pgokf_writer` (the tier the setter requires); reading the embedding policy and
the concept projections additionally needs `pgokf_reader`.

## Any OpenAI-compatible endpoint

The `/v1/embeddings` protocol is shared by OpenAI and by every drop-in
compatible server, so the same binary works against:

- **OpenAI** - `--endpoint https://api.openai.com --model text-embedding-3-small
  --api-key sk-...`;
- a **local** [`text-embeddings-inference`](https://github.com/huggingface/text-embeddings-inference)
  or [`llama.cpp`](https://github.com/ggml-org/llama.cpp) server -
  `--endpoint http://127.0.0.1:8080 --model <model>` (no key needed);
- a **mock** server that returns a deterministic vector per input, used in the
  end-to-end test below.

The embedding **dimension** must match the catalog's durable `embedding_dim`
configuration key: `pgokf-embed` reads it from `pgokf.get_config()` by default,
or you can pin it with `--dim`. The setter rejects any vector of the wrong
length, so a mismatch fails loudly.

## Usage

```
pgokf-embed \
  --database-url "postgresql://okf_embed@localhost/app" \
  --endpoint https://api.openai.com \
  --model text-embedding-3-small \
  --api-key "$OPENAI_API_KEY" \
  --bundle 1 \          # optional: only this bundle
  --batch-size 32 \     # concepts per HTTP request
  --max-chars 8000      # per-concept input bound
```

Every flag has an environment-variable equivalent:

| Flag | Env | Meaning |
| --- | --- | --- |
| `--database-url` | `OKF_PG_URL` | PostgreSQL URL for a `pgokf_writer` role (required) |
| `--endpoint` | `OKF_EMBED_ENDPOINT` | Base URL of the embeddings server, or full Azure OpenAI / Microsoft Foundry embeddings URL (required) |
| `--model` | `OKF_EMBED_MODEL` | Model name sent in the request body (required) |
| `--auth` | `OKF_EMBED_AUTH` | Authentication mode: `auto` (default), `none`, `api-key`, or `azure-managed-identity` |
| `--api-key` | `OKF_EMBED_API_KEY` | Bearer / API key (optional for local servers or Managed Identity) |
| `--azure-client-id` | `OKF_EMBED_AZURE_CLIENT_ID` | Optional Azure User-Assigned Managed Identity client ID for Microsoft Foundry |
| `--bundle` | `OKF_EMBED_BUNDLE` | Restrict to one bundle id |
| `--dim` | `OKF_EMBED_DIM` | Override the target dimension (default: `embedding_dim`) |
| `--dimensions` | `OKF_EMBED_DIMENSIONS` | Matryoshka `dimensions` override sent in embedding requests (e.g. `1536` for `text-embedding-3-large`) |
| `--batch-size` | `OKF_EMBED_BATCH` | Concepts per HTTP request (default 32) |
| `--max-chars` | `OKF_EMBED_MAX_CHARS` | Per-concept input character bound (default 8000) |
| `--tenant` | `OKF_TENANT` | Apply a `pgokf.tenant` scope for the session (required once the catalog's `require_tenant` policy is on; run one daemon per tenant then) |
| `--tls` | `OKF_PG_TLS` | Require a TLS-encrypted link to PostgreSQL (default off) |
| `--listen` | `OKF_EMBED_LISTEN_CHANNEL` | Event-driven mode: stay idle on PostgreSQL `LISTEN <channel>` and reconcile only when catalog updates commit (zero polling cadence) |
| `--watch` | `OKF_WATCH` | Run as a polling daemon: re-check for concepts without a vector every `--interval` seconds (default off; mutually exclusive with `--listen`) |
| `--interval` | `OKF_WATCH_INTERVAL` | Seconds between watch passes, minimum 1 (default 60) |

### Daemon mode

`--watch` turns the one-shot run into a service: after the initial pass it
polls the catalog every `--interval` seconds and embeds whatever
`register_bundle` / `refresh_bundle` / `register_bundle_content` added or
changed since (a refresh deletes the re-staged concepts' embedding rows in its
own transaction, so the next pass re-embeds them), so new content is searchable
semantically within one interval
with no operator action. Each pass opens its own connection, a failed pass is
logged and retried on the next interval (a database or endpoint restart never
kills the daemon), passes with nothing to do are silent, and SIGINT or SIGTERM
(`docker stop`) ends it cleanly. The shipped compose stack runs it this way.

### PostgreSQL transport (TLS)

The database link is plaintext (`NoTls`) by default - fine for a local socket or
trusted network. To encrypt it, pass `--tls` (env `OKF_PG_TLS=true`) or put
`sslmode=require` in the connection string; either negotiates a `rustls` TLS
session that verifies the server certificate against the platform trust store.
`sslmode=disable`/`prefer` (or an omitted `sslmode`) keep the plaintext default.
This is independent of the TLS used to reach the embeddings endpoint (always
HTTPS when the endpoint URL is `https://`).

After a run, `pgokf.concept_embedding` is populated and
`pgokf.concept_search_semantic(query_embedding)` returns ranked hits (compute the
query vector with the same endpoint/model to keep the space consistent).

## Testing against a mock endpoint

Because the space only has to be internally consistent for an end-to-end test,
you can point `pgokf-embed` at a tiny mock that answers `POST /v1/embeddings`
with a **deterministic** vector per input (for example a fixed-dimension hash of
the text). Run the mock, set the catalog's `embedding_dim` to the mock's
dimension, run `pgokf-embed` against it, and confirm `pgokf.concept_embedding`
fills up and `pgokf.concept_search_semantic` then returns hits. The client is
structured so this mock end-to-end is straightforward: only the base URL, model,
and (optional) key change.
