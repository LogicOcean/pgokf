-- SPDX-License-Identifier: AGPL-3.0-only
-- pgokf extension upgrade: 0.7.0 -> 0.8.0
--
-- Release receipt. 0.8.0 hardens the extension runtime (read-only SPI paths,
-- standby safety, tenant freshness isolation, HNSW partial index, bounded YAML
-- parsing) and every companion (Entra ID / ACA deployment, Azure OpenAI
-- embeddings, custom CA TLS + TCP keepalives, shared cursor keys, Forge
-- replay/TTL/allowlist guards, OpenSpec integration) with no catalog object or
-- data changes: this edge preserves ordinary ALTER EXTENSION UPDATE from 0.7.0.

SELECT pgokf_private.register_dump_relations();
