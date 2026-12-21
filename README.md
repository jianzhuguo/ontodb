# OntoDB — Ontology-Kernel Embedded Multi-Modal Semantic Database

English | **[中文](README.zh.md)**

**AI-Ready data infrastructure for the AI / Agent era — the world's first multi-modal semantic database with an OWL reasoning engine embedded in the database kernel.**

Data that machines can understand and act on: 12 data types unified in one engine, 7-step write-on-insert pipeline (build -> key -> validate -> serialize -> semantic-sync(graph+triple+score) -> WAL+MemTable+B-tree/vector/N-gram-indexes -> commit), embedded incremental reasoning 100x faster than external solutions.

---

## Why OntoDB

**The reality for most teams**: drugs in MySQL, graphs in Neo4j, vectors in Milvus, time series in InfluxDB, reasoning in Jena — one question spans 5 systems, ETL after every write, taxonomy hard-coded in application logic. **Lots of data, little knowledge.**

OntoDB solves this in one engine:

| Dimension | Traditional | OntoDB |
|-----------|------------|--------|
| **Architecture** | MySQL + Neo4j + Milvus + InfluxDB + PostGIS + Jena (6 systems) | **1 system**, 12 data types unified |
| **Semantics** | ETL after write, seconds to minutes | **Semantic-on-Insert**, 7-step atomic pipeline (build -> key -> validate -> serialize -> sync(graph+triple+score) -> WAL+MemTable+B-tree/vector/N-gram -> commit), microseconds |
| **Reasoning** | External engine, data shuffling | **OWL reasoning embedded in the database**, zero data movement |
| **Query** | SQL + Cypher + SPARQL + proprietary API (4 languages) | **OntoQL**, one syntax for relational + graph + vector + reasoning |
| **Semantic Metadata** | Metadata only describes table structure (`pg_catalog`); taxonomy lives in application code | **Ontology IS the metadata**: class inheritance / equivalence / disjointness are inferable; `subClassOf` queries auto-expand subclasses |
| **Deployment** | 6 independent systems, complex ops | **3-tier edge**, ESP32 to cloud server, unified architecture |
| **Multi-tenant** | App-layer tenant_id, easy to miss | **Namespace scoped isolation**, class-prefix routing, zero overhead |
| **Data Lifetime** | TTL fixed expiry, no value awareness | **Living Data decay**, data lives or dies based on access |
| **Reliability** | Luck and restarts | **Block-level CRC + guard canary**; corrupted data deterministically rejected; heap-corruption root cause closed |
| **Cost** | 6 systems x 6 ops x 6 licenses | **1 system**, 80%+ ops cost reduction |

**Production-verified** (a biomedical knowledge graph, 12 cores / 32GB / NVMe):

- **28M+ knowledge records** (105 entity/relation tables) + 2.45M molecular structures, 7×24 online with zero crashes
- GROUP BY over 607K rows **123ms** (90×); large-table scan **2,546 rps** (238×)
- Querying "EGFR inhibitor" **automatically hits all subclass drugs** — new subclasses need zero code

> **In one line**: other databases store data; OntoDB makes data understandable, inferable, and verifiable.

---

## Semantic Metadata vs Traditional Metadata

Traditional database metadata (PostgreSQL's `pg_catalog` / `information_schema`) only describes **table structure** — table names, column types, indexes, constraints. Taxonomy, relationship semantics, and inference rules live in application code; the database itself cannot "understand" its data.

OntoDB embeds the **Ontology** into the database kernel — it is not just a schema, but **inferable domain knowledge**.

### Point-by-point comparison (PostgreSQL as baseline)

| Dimension | PostgreSQL Metadata | OntoDB Semantic Metadata | Gap |
|-----------|-------------------|--------------------------|-----|
| **Storage location** | `pg_catalog` system tables (separate namespace) | Same database, same transaction | PG is an "archive cabinet"; OntoDB is "living knowledge" |
| **Describes** | Tables / columns / indexes / constraints / privileges | Concepts / properties / relations / inheritance / equivalence | Structure vs semantics |
| **Inheritance queries** | Table inheritance (`INHERITS`) **does not participate in query expansion** — manual UNION ALL | `subClassOf` queries **auto-expand subclasses** | PG relies on app-layer hardcoding |
| **Constraint types** | NOT NULL / UNIQUE / CHECK / FK | All of the above + **OWL: disjoint / inverseOf / transitive / equivalentClass** | PG constrains single tables; OWL governs cross-table semantics |
| **Reasoning** | None | **Reason-on-Insert** (incremental fixpoint, 50.8µs) | PG stores facts; OntoDB derives new ones |
| **Relationship semantics** | Foreign keys only guarantee referential integrity | `inverseOf` auto-symmetric, `transitive` auto-propagating | PG knows "references"; not "means" |
| **Cross-modal queries** | Needs pgvector / pgRouting extensions | **12 modalities natively unified** | PG is assembled; OntoDB is integrated |
| **Standards** | SQL only | SQL + OntoQL + **SPARQL / RDF** | Direct semantic-web ecosystem access |
| **Data quality gates** | Type checks on write | Required + type + OWL + **logical consistency** | PG blocks format errors; OntoDB blocks semantic contradictions |
| **Metadata consumers** | Optimizer, DDL, BI tools | Optimizer + **reasoner + validator + graph + AI** | Serves tools vs drives intelligence |

### A concrete example

Querying "all EGFR inhibitors":

```sql
-- PostgreSQL: you must maintain the subclass list yourself; new drugs mean code changes
SELECT * FROM drug
WHERE class IN ('EGFRInhibitor', 'FirstGenEGFR', 'SecondGenEGFR', 'ThirdGenEGFR');

-- OntoDB: the ontology declares subClassOf; the query auto-expands
SELECT * FROM kb.Drug WHERE class = 'EGFRInhibitor';
-- Gefitinib, erlotinib, osimertinib, almonertinib ... all hit, zero code changes for new subclasses
```

**Why PG cannot do this**: `pg_catalog` records "the drug table has a class column" — it does not record "EGFRInhibitor is a subclass of KinaseInhibitor." That knowledge lives in application code, not in the metadata.

### What an ontology definition contains

```sql
CREATE ONTOLOGY kb (
  CLASS kb.Compound,
  PROPERTY id         DOMAIN kb.Compound RANGE STRING,
  PROPERTY smiles     DOMAIN kb.Compound RANGE STRING,
  PROPERTY inchi_key  DOMAIN kb.Compound RANGE STRING,
  PROPERTY formula    DOMAIN kb.Compound RANGE STRING,
  PROPERTY mol_weight DOMAIN kb.Compound RANGE STRING
)
```

This is not just table creation — it is **inferable knowledge definition**: classes can `SUBCLASS OF` parents forming taxonomies, properties can declare `inverseOf` (inhibits ↔ is-inhibited) and `transitive`, classes can declare `disjointWith` (Drug vs Disease are mutually exclusive).

### Four core values

1. **Semantic query auto-expansion** — `subClassOf` reasoning: query a parent class, get all subclasses automatically; deeper taxonomies mean bigger wins
2. **Write-time data-quality gates** — once registered, every INSERT is validated for required fields / types / OWL constraints; semantic contradictions cannot enter the database
3. **Cross-modal semantic anchor** — graph, vector, document, and time series share one ontology; relationship semantics are inferable and evolvable, not hardcoded in queries
4. **Semantic-web & AI ecosystem** — SPARQL/RDF compatible; imports standard ontologies (ChEBI/HPO/GO); standard input for RAG / knowledge graphs / AI

> **In one line**: ordinary metadata answers "what does the table look like"; OntoDB's semantic metadata answers "what does the data mean, how does it relate, and what new knowledge can be derived."

---

## Vector Search vs Traditional Vector Databases

Traditional stacks treat vectors as isolated float arrays: Milvus / pgvector store embeddings and return Top-K, while business tables and knowledge graphs live in another world. After search you still join back to the business DB; metadata filters either pre-select IDs in SQL or rely on coarse scalar filtering inside the vector DB. **Vectors without knowledge.**

OntoDB embeds vector indexing **in the storage kernel**: vectors share the same database and transactions with documents, graph, and ontology. SQL predicates, graph relations, and ontology reasoning participate natively in search — not bolted on.

### Point-by-point comparison (Milvus / pgvector as baseline)

| Dimension | Milvus / pgvector | OntoDB Vector Capability | Essence of the Gap |
|-----------|-------------------|--------------------------|--------------------|
| **Architecture** | Separate vector DB + business DB, post-write ETL | **Same DB, same transactions** as documents / graph / ontology | Assembled vs integrated |
| **Binary fingerprints** | Usually float32; 1024-d takes 4KB | **1024-bit packed into 128B** (8× smaller), bit-op fast path | Generic embeddings vs specialized for chemistry / binary features |
| **Distance metrics** | L2 / IP / Cosine typical | L2 / Cosine / IP / **Tanimoto / Hamming** | Native chemical similarity & Hamming |
| **Filtered search** | Pre-select IDs in SQL then vector, or approximate scalar filter | **VECTOR SEARCH ... WHERE** pushed down in one plan | Two queries vs one fusion |
| **Knowledge reasoning** | None | Ontology walk after hit (subclass / transitive / equivalence) | Similarity ends at similarity |
| **Incremental maintenance** | Full rebuild or third-party index tools | **Incremental delta + full snapshot**; bulk vs online split | Ops scripts vs built into engine |
| **Metadata consistency** | Two systems; scalar filter depends on version | Vector nodes share `{Class}::PK` anchor with documents | Mapping-table risk vs zero mapping |

### A concrete example: molecular similarity search

```sql
-- Find molecules most similar to aspirin using a 1024-bit Morgan fingerprint
VECTOR SEARCH ON sembio.Compound (fp)
QUERY [1.0, 0.0, 1.0, ... ]   -- 0/1 bit vector
TOP 10
WHERE mol_weight < 500;        -- optional: SQL predicate pushed down
```

**Production-verified at 2.45M molecules**:

| Query molecule | Fingerprint bits | Latency | Top hits (excerpt) |
|----------------|------------------|---------|---------------------|
| Aspirin | 24 bits | **21ms** | Carbaspirin, salsalate, phenylaspirinate |
| Clopidogrel | 45 bits | **41ms** | Bisulfate salt, vicagrel (same-target analog) |
| Paclitaxel | 86 bits | **39ms** | Taxane side-chain / chloro analogs |

Full-library search in **< 50ms**; self-match distance 0; salts, stereoisomers, and same-scaffold analogs are recalled together.

### Capability list

1. **HNSW graph index** — hierarchical navigable small-world graph; `ef_search` tunable at query time
2. **Binary fingerprint specialization** — bit-packed storage and Tanimoto/Hamming bit-op fast paths; no 1024-dim float expansion
3. **Incremental persistence** — small writes as incremental deltas; bulk import automatically switches to full snapshot; restart-safe without full rebuild
4. **Self-healing structure** — stale-node prune (`COMPACT VECTOR INDEX`), tombstone filtering, duplicate-id collapse
5. **Cross-modal fusion** — vector + SQL filter + graph traversal + ontology reasoning in one query (OntoQL / hybrid API)
6. **Unified semantic anchor** — vector doc key, graph vertex, triple subject, and storage PK are the same `{Class}::PK`; zero mapping tables

### Four core values

1. **Search becomes knowledge** — a vector hit is not the end; follow ontology relations to targets, pathways, adverse events
2. **Designed for domain features** — native fingerprints, Hamming, Tanimoto; not just text embeddings
3. **No post-write migration** — vectors commit with business data in one transaction; no ETL window, no dual-write drift
4. **Production-ops ready** — incremental persistence, bulk import path, metrics, snapshot restore in one place

> **In one line**: other vector DBs tell you "which vectors look alike"; OntoDB tells you **which things** look alike — and what that means in a knowledge network.

---

## Semantic API — an interface for asking knowledge

In traditional stacks, "find similar, trace mechanism, infer attribution" means glue code across a graph DB, a vector DB, and a separate reasoner. OntoDB wraps these into **9 semantic endpoints**: all semantic decisions happen in the data layer (`__ontology__` + the reasoning kernel) — the API is thin orchestration. **Switching domains means switching the ontology definition; the kernel and API don't change.**

| Endpoint | Capability | In one line |
|----------|------------|-------------|
| `POST /api/semantic/similar` | Vector similarity search | Top-K with an **ontology type domain** — "compounds like a drug" automatically includes all subclasses, no hardcoded IN lists |
| `POST /api/semantic/trace` | Multi-hop relation chain tracing | Walk relation chains hop by hop (drug → adverse reaction → phenotype → disease → target), with optional INFER enhancement at the chain tail |
| `POST /api/semantic/infer` | Explicit rule reasoning | Run inference rules (Cax-sco/eqc, Prp-spo/eqp/inv/trp/symp + StateReach) over a fact set, streamed with pagination |
| `POST /api/semantic/expand` | Taxonomy expansion | Fan out GO/disease hierarchies along `subClassOf` — querying a parent class includes all descendants |
| `POST /api/semantic/path` | Path discovery | Graph traversal to find how two entities are connected |
| `POST /api/semantic/gap` | Reference completeness assessment | Quantify knowledge gaps: which references/fields are missing, under 100% full-audit semantics |
| `POST /api/semantic/bridge` | Cross-ontology linking | Bridge between ID spaces / ontologies (e.g. disease names ↔ MONDO/OMIM) |
| `POST /api/semantic/subgraph` | Subgraph extraction | Extract a knowledge subgraph around an entity, for visualization / RAG context |
| `POST /api/semantic/explain` | Derivation-chain traceability | Every conclusion is tagged `stated`/`inferred` with its full derivation chain (rule + premise facts) |

**Three fusion-query patterns** (production-verified; evidence in the pattern-library doc):

1. **M1 vector anchor → relation backtrace → intersection convergence** — "similar to DIACEREIN with the same mechanism", 2000 candidates converged to 1
2. **M2 anchor fan-out → functional localization → mechanism attribution** — DISULFIRAM → ALDH2 mechanism path in one chain
3. **M3 phenotype anchor → five-hop chain → verification separation** — Antley-Bixler syndrome five-hop chain, 5 VERIFIED + target attribution

**Design philosophy**: a new endpoint = a new OntoQL query composition, no executor changes; endpoints only orchestrate (~1,000 lines), all semantic logic lives in the data layer and reasoning kernel.

> **In one line**: other APIs help you query data; the OntoDB Semantic API helps you **ask knowledge** — similarity, tracing, attribution, gap-finding, provenance, one endpoint family.
>
> See [Semantic API capability matrix](docs/OntoDB语义API能力矩阵.md) · [Semantic fusion query pattern library](docs/语义融合查询模式库.md)

---

## 12 Data Types

OntoDB unifies 12 data types in a single storage engine:

| Category | Data Type | Description |
|----------|-----------|-------------|
| **Basic** | Key-Value | High-performance read/write |
| | Document | JSON/BSON, nested structures |
| | Text | Inverted index + Chinese/English tokenizer + BM25 ranking |
| | Multimedia | Metadata registry + SHA256 content hash + type/attribute search |
| **Advanced** | Structured Records | Relational data + transactional semantics |
| | Graph | Entity-relationship network + traversal |
| | Vector Index | HNSW semantic similarity search |
| | Time Series | Sensor/monitoring/log data; native TIMESTAMP/DATE types + TS_* analytics |
| | Spatial | R-Tree + GeoHash geographic data |
| | Semantic Triples | Knowledge graph SPO |
| **Real-time** | Stream | CDC change capture + continuous queries |
| | Event | Complex event processing |

All data linked via **unified semantic anchor** (`{Class}::{PrimaryKey}`), zero mapping tables.

---

## 34 Core Technologies

### Storage Engine

| # | Innovation | One-liner |
|---|-----------|-----------|
| 1 | **Unified Semantic Anchor** | `{Class}::PK` serves as storage key, graph vertex, vector doc key, and triple subject simultaneously |
| 2 | **7-Step Write Pipeline** | Single INSERT: build doc -> gen key -> constraint gate -> serialize -> graph+triple+score -> WAL+MemTable+B-tree/vector/N-gram indexes -> 3-phase commit |
| 3 | **Full-Modal Unified Storage** | LSM-Tree + key-prefix routing, 12 data types coexist in one engine |
| 4 | **Binary Row Zero-Copy Filtering** | Filter on binary data without deserialization, 60% parse time reduction |
| 5 | **3-Phase Lock Commit** | Prepare -> pre-commit -> commit, avoids write/index lock deadlock |
| 6 | **4-Layer Cache Kernel Embedding** | Block cache + query cache + semantic cache + adaptive memory, zero network overhead, shared memory |

### Reasoning Engine

| # | Innovation | One-liner |
|---|-----------|-----------|
| 7 | **Embedded Incremental Reasoning** | OWL 2 RL embedded in the database (same process as the storage engine), incremental fixpoint, 10-100x speedup |
| 8 | **Reasoning Safety** | Fact budget control, parallel thread pool, cycle detection |
| 9 | **Derivation Chain Tracing** | Every derived fact records source rule and input facts |
| 10 | **Execution-State Reasoning (ExecOnt)** | State-machine reachability closure (StateReach) + transition guards evaluated and enforced at write time; process / state / event / intent become first-class ontology citizens |

### Ontology Kernel: OWL 2 RL Reasoning Engine

OntoDB embeds the OWL 2 RL reasoning engine **inside the database** (same process as the storage engine, shared memory space), not as an external component. The write path performs constraint-gate validation and fact reification; reasoning runs on demand at query time — subclasses expand automatically, INFER can materialize closures, and every derived fact keeps its derivation chain.

```
Traditional: DB -> ETL -> external reasoning engine -> write back (minutes)
OntoDB:      Write -> gate validation + reification -> on-demand reasoning at query time (INFER / class closure, with derivation chains)
```

**Supported OWL 2 RL Rules:**

| Rule | Meaning | Example |
|------|---------|---------|
| **Subclass Propagation** | Subclass instances belong to parent class | TemperatureSensor IS_A Sensor -> query "Device" includes all |
| **Equivalent Class** | Equivalent classes include each other | Employee = Worker -> query either includes both |
| **Transitivity** | Transitive relations auto-derive | A contains B, B contains C -> A contains C |
| **Symmetry** | Symmetric relations derive both ways | A interconnected B -> B interconnected A |
| **Inverse Property** | Inverse relations auto-derive | A is parent of B -> B is child of A |
| **Sub-property** | Sub-property inherits parent | "manages" is sub-property of "knows" |
| **Equivalent Property** | Equivalent properties interchange | "father" = "dad" |

**Safety:** Budget control (max facts), parallel thread pool, cycle detection, full derivation tracing.

### Execution-State Ontology (ExecOnt): letting the world say how it runs

The first two layers capture the **static world**: the T-Box is the world's **vocabulary** (classes, properties, constraints), the A-Box is the world's **ledger** (who did what, when). But one kind of semantics sits outside that frame — **how the world runs**: which step a task is on, which of three operations came first, whether a transition should have happened. Today that lives in workflow diagrams, robot behavior trees, and application status fields — unreadable by the database, unreachable by the reasoner.

**Execution-State Ontology (ExecOnt)** makes process, state, transition, event, intent and agent first-class ontology citizens, completing the third layer — **Exec-Box, the world's behavior**:

| Layer | Governs | One-liner |
|------|---------|-----------|
| T-Box | The world's **vocabulary** | What things are, what the rules are |
| A-Box | The world's **ledger** | Who did what, when (static facts) |
| **Exec-Box** | The world's **behavior** | What is happening now, how far it got, whether it should happen, whether it was done right |

**Reasoning = rules × ledger × behavior**: on top of static reasoning (subclass / transitive / inverse / symmetric) sits execution reasoning (process ordering, state reachability, guard preconditions, compliance reconciliation).

**Six-face metamodel**: Agent face (Agent / Capability), Process face (Process / Activity / Action), State face (StateMachine / State / Transition / Guard), Event face (ExecEvent / Causality), Intent face (Goal / Intent / Constraint), Resource face (Resource / ExecutionContext).

**State reachability (StateReach)**: scans `from_state` / `to_state` transition facts to build a state adjacency graph, computes the BFS transitive closure, and derives `A reachable B` — hosted and attributed by the **same mechanism as the 7 OWL 2 RL rules**, so every derivation is inspectable. Transition guards (`guard`) are data, not code: DDL constraints (required / range / OWL restriction / disjointness / unique), same-document comparisons (`field op literal`), cross-subject preconditions (`EXISTS(Class WHERE ...)`), temporal preconditions (`BEFORE(Class WHERE ...)`, ordering on `ts`), and immediate-predecessor preconditions (`PREV(Class WHERE ...)`, the most recent earlier row must match — an intervening row breaks it) are all **rejected at the write gate**, with class references expanding over the class hierarchy so a guard on a parent also sees subclass instances.

**Boundary**: ExecOnt is the **modeling and bookkeeping layer of execution semantics** — it does not schedule or drive execution and is not a workflow engine; control loops stay in the robot / PLC. High-frequency raw sensor streams never enter the ontology reasoning path; what enters the ontology layer is **semantized, event-level facts**.

**Status**: M1–M6 implemented and accepted (`examples/execont/`, covering robot tasks / digital-twin runtime / measurement processes / biomedical / biopharma, with execution-compliance reconciliation and golden Q&A); M7 (execution vocabulary into SemDNS, SemBIW real-data pilot) is planned.

> Ontologies are often criticized for only describing the world's nouns; ExecOnt brings the world's verbs — process, state, transition, event — into the same reasoning substrate.

### Query Engine

| # | Innovation | One-liner |
|---|-----------|-----------|
| 11 | **OntoQL Unified Query** | One syntax for SQL + graph traversal + vector search + ontology reasoning + temporal + spatial + runtime schema extension (ALTER ONTOLOGY ADD CLASS/PROPERTY) |
| 12 | **SPARQL Support** | Standard SPARQL 1.1, FILTER/OPTIONAL/UNION/EXISTS |
| 13 | **Inference Clause** | Real-time reasoning in queries, `SELECT * FROM Device` auto-includes all subclasses |
| 14 | **Semantic Cache** | Queries with same semantic meaning hit same cache, regardless of text differences |
| 15 | **Multi-Modal Fusion Optimizer** | Vector+relational, spatial+temporal, text+vector auto-select optimal execution plan |
| 16 | **Data Lineage** | Kernel-level provenance tracking, traces to original write + every reasoning step |
| 17 | **Federated Query** | External sources (PG/MySQL/REST/CSV/JSON) mapped as namespaces, unified query |

### OntoQL: Unified Query Language

One language for all data modalities. Traditional: SQL + Cypher + vector API + SPARQL (4 languages).

```sql
-- Relational
SELECT * FROM users WHERE age > 25;

-- Graph traversal
GRAPH TRAVERSE FROM 'Person::1' OUT LABEL 'knows' DEPTH 3;

-- Vector search
VECTOR SEARCH ON documents (embedding) QUERY [0.1, 0.2] TOP 10;

-- Ontology reasoning (auto-expand subclasses)
SELECT * FROM Device;  -- auto-includes Sensor, TemperatureSensor, etc.

-- Spatio-temporal query
SELECT * FROM pois WHERE ST_Distance(location, ST_Point(116.4, 39.9)) < 1000;
```

### Living Data Management

| # | Innovation | One-liner |
|---|-----------|-----------|
| 18 | **Living Data Lifecycle** | Exponential/linear/logarithmic decay, 3-tier half-life (7h/70d/2yr), auto-activate on access |
| 19 | **Value-Driven Query** | Filter and sort by value score, high-frequency data auto-promotes |

Traditional TTL: fixed expiry, no value awareness. Living Data: **data lives like a living thing** — unused data slowly "dies", accessed data "revives".

| Feature | Description |
|---------|-------------|
| **3-Tier Half-Life** | 7 hours (hot) -> 70 days (warm) -> 2 years (cold) |
| **3 Decay Models** | Exponential (default), linear, logarithmic |
| **Auto-Activate** | Every access resets decay clock, accumulates value score |
| **Kernel Integration** | Value metadata stored with data in same record, atomic |
| **Vector Index Integration** | High-value data vectors loaded into memory first |

### Temporal & Spatial

> Status labels: **Live** = on the production path · **Engine-ready** = real code, not yet wired into server/query · **In development** = library only.

| # | Innovation | One-liner | Status |
|---|-----------|-----------|--------|
| 20 | **TSM Columnar Storage** | delta-of-delta timestamps + Gorilla XOR float codec, wired into the engine flush path; measured **0.8%–56%** of raw 16B/point (smooth series save 75%+, noisy/irregular 43–53%; `benches/tsm_bench.rs`) | **Live** |
| 21 | **Spatio-Temporal Joint Index** | Quadtree spatial partition + timeline sort in single data structure | **In development** (not in query planner yet) |
| 22 | **Embedded STTRL Engine** | 10 spatio-temporal rules (geofence enter/exit/dwell, proximity, speed, direction, recurring visit, unusual location, stop detection, time anomaly) with real `evaluate()`, SQL management (`CREATE RULE`/`SHOW RULES`/`DROP RULE`/`EVALUATE`), HTTP API | **Live** |
| 23 | **3-Tier Storage** | Hot (memory) → Warm (TSM files) → Cold (TSM archive), background migration + retention, queries read all tiers | **Live** |
| 24 | **Advanced Time Series** | DTW distance (`TS_DTW`), anomaly detection (batch 2σ `TS_ANOMALY_DETECT`), SQL windows `TIME_BUCKET`/`ROLLING_*`/`OVER RANGE` + `FILL` | **Live** (SQL); hopping/session windows = library API |

### Distributed & Scaling

| # | Innovation | One-liner |
|---|-----------|-----------|
| 25 | **Data Sharding** | Class/Range/Hash strategies, runtime scaling and rebalancing |
| 26 | **Raft Replication** | Cluster deployment (Raft replication + sharding) / high availability: persistent log, cluster whitelist, config sync |
| 27 | **Multi-Protocol Access** | PostgreSQL + MySQL + HTTP REST simultaneously |
| 28 | **Embedded API Gateway** | Load balancing, rate limiting, circuit breaking, auth |
| 29 | **3-Tier Edge Deployment** | MCU(<100KB) -> Embedded Linux -> Edge server, unified model and API |

### Security & Operations

| # | Innovation | One-liner |
|---|-----------|-----------|
| 30 | **CDC Change Capture** | Kernel-integrated, WAL real-time extraction, Flink/Spark compatible |
| 31 | **Namespace Scoped Isolation** | bare class names stamped per namespace, `ns.Class` cross-namespace addressing, no WHERE needed |
| 32 | **GB/T 22239 Separation of Duties** | System/Security/Audit admins mutually exclusive, meets China gov/finance compliance |
| 33 | **Data Masking Engine** | Kernel-level dynamic + static masking, auto-detect ID card/phone/bank card patterns |
| 34 | **CRC Validation & Guard Canary** | SSTable page-level CRC validation; corrupted data deterministically rejected, heap-corruption root cause closable |

### Authentication & Authorization (RBAC)

OntoDB ships built-in authentication and role-based access control in three shapes (full DDL, audit and design details in `docs/RBAC权限模型详细设计.md`):

| Shape | How to start | For |
|-------|-------------|-----|
| **A. No auth** | omit `--auth` | intranet demos, dev/debug (anonymous, everything open) |
| **B. API Key, 3 tiers** | `--auth --api-keys-file config/api_keys.json` | Community quick start, existing configs keep working (ReadOnly/ReadWrite/Admin) |
| **C. Full RBAC** | `--auth` (policy store takes over) | Enterprise: users/roles, object-level GRANT/REVOKE, auditing |

B and C compose: if an api_keys.json exists it is migrated into the policy store automatically, then refine from there on the RBAC plane.

**Minimal path** (shape C):

```powershell
# 1. first start mints an admin token, printed to stdout exactly once — store it now
ontodb-server --data-dir <dir> --http 127.0.0.1:7912 --listen 127.0.0.1:7913 --auth

# 2. create a role, a user, grant
CREATE ROLE analyst;
CREATE USER alice WITH PASSWORD 'pw';
GRANT ROLE analyst TO alice;
GRANT READ ON NAMESPACE _default TO analyst;

# 3. business clients connect as alice; out-of-scope access gets 403 and is audited
```

For production, inject your own managed secret (re-registered on every start, never printed): `--bootstrap-admin-token <secret>`, or env `AUTH_BOOTSTRAP_ADMIN_TOKEN`.

**Decision semantics (shorthand)**: `_admin` passes everything → explicit REVOKE deny → is_a inheritance (a CLASS grant covers subclasses unless narrowed with `ONLY`) → otherwise deny. Derived (reasoned) reads additionally require premises readable ∧ `INFER`, with explain chains redacted accordingly. Day-to-day operations go through the HTTP admin plane (`/api/admin/*`: users/roles/grants/rotation) plus DDL (`ALTER USER` / `ROTATE TOKEN` / `SHOW GRANTS`).

### Namespace: Scoped Isolation

OntoDB namespaces live at the storage-key layer as a **dot-prefix on class names**: under `USE NAMESPACE Bioet`, a bare class `Drug` is stored as `Bioet.Drug::{pk}` — a different key domain from `Drug` in the default namespace, so collisions and misreads cannot happen. Dotted names (the shared global catalog, e.g. `Bioet.Compound`) are treated as qualified and stay as-is from any namespace.

```
Traditional: App adds tenant_id -> WHERE tenant_id = ? -> easy to miss
OntoDB:      bare class names auto-scope to the session namespace -> key prefix is the scope, no WHERE needed
```

| Isolation Layer   | Description                                                                                                                                 |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| **Data**          | Bare class names are stamped with the namespace (`Bioet.rug::…`); same class name in another namespace is a separate key domain             |
| **Query**         | Bare names scope to the current namespace; qualified `ns.Class` gives explicit cross-namespace access (how the shared catalog is addressed) |
| **Introspection** | SHOW CLASSES hides other tenants' classes inside a namespace; `default` is the admin view and sees everything                               |
| **Ontology**      | Ontology records may declare their owning namespace                                                                                         |
| **Index**         | B-Tree/vector indexes are isolated per (prefixed) class name, built independently per namespace                                             |

**Isolation semantics**: prevents accidents, not explicit access — bare names never collide or leak across namespaces; qualified cross-namespace **reads** are by design (shared catalogs, cross-project references), while writes to the shared catalog require an unscoped key. `default` / `_default` is the default namespace and is always reachable via `USE NAMESPACE default`.

One OntoDB instance serves N tenants/projects: scoped isolation plus explicit sharing, at low ops cost.

---

## Performance Benchmarks

> **1M+ throughput, microsecond reasoning, 100% vector recall. One system unifies 12 data types, replacing 6 independent databases.**

### Production-Verified (a biomedical knowledge graph)

> 12 cores / 32GB RAM / NVMe SSD / **28M+ knowledge records** (105 entity/relation tables) / 32GB / 980 SSTables

| Metric | Value |
|--------|-------|
| Total records | **28M+** (105 entity/relation tables; 28.4M hierarchy-expanded) |
| Molecular structures (SMILES/InChI) | **2.45M** (ChEMBL 35) |
| **Molecular fingerprint similarity (Tanimoto)** | **21–41ms / 2.45M** |
| GROUP BY over 607K rows | **123ms** (11s before index pushdown, 90×) |
| Large-table LIMIT scan (16 concurrent) | **2,546 rps** (10.7 rps before, 238×) |
| P50 latency at 64 concurrent | **25.8ms** (8.9s before) |
| Mixed-workload soak | **180s / 69,610 queries / 0 errors** |
| Corrupted-data injection test | **All deterministically rejected, zero crashes** |

### Storage Engine

| Metric | OntoDB | SQLite | PostgreSQL | Redis |
|--------|--------|--------|-----------|-------|
| Write | **1,126,486 ops/s** | ~50K | ~30K | ~100K |
| Read | **1,306,438 ops/s** | ~200K | ~100K | ~100K |

### Vector Search

| Scale | Recall | Latency |
|-------|--------|---------|
| 10K | **100%** | **403µs** |
| 50K | **100%** | **1.03ms** |
| 200K | **99.7%** | **4.06ms** |
| **2.45M (molecular fingerprints, Tanimoto)** | — | **21–41ms** |

### OWL Reasoning (World's First Embedded Engine)

| Operation | OntoDB | External Engine |
|-----------|--------|----------------|
| is_subclass_of | **390ns** | ~10ms |
| Single fact reasoning | **50.8µs** | ~100ms |
| Batch reasoning (10K entities) | **22ms** | ~5s |

### Rule Engine

| Scale | Latency |
|-------|---------|
| 10 rules | **34.5µs** |
| 1000 rules | **1.79ms** |

### Performance vs Domain-Specific Databases

| Function | Specialist DB | Specialist Perf | OntoDB | Note |
|----------|--------------|----------------|--------|------|
| Relational | PostgreSQL | ~30K ops/s | **1,126K ops/s** | Write throughput |
| Vector search | Milvus | ~1ms / 95-99% | **403µs / 100%** | 10K scale |
| Graph query | Neo4j | ~10ms | **<1ms** | BFS/DFS |
| OWL reasoning | Apache Jena | ~100ms | **50.8µs** | Incremental fixpoint |
| Time series | InfluxDB | ~200K ops/s (vendor end-to-end) | **3.3M points/s** TSM ingest (measured, codec/ingest layer) | scopes differ: end-to-end vs measured layer (`tsm_bench`) |
| Rule engine | Drools | ~500µs/10 rules | **34.5µs/10 rules** | DSL syntax |

> See [BENCHMARK_REPORT.md](BENCHMARK_REPORT.md) · [Semantic Metadata Deep Dive](docs/marketing/SEMANTIC_METADATA.md)

---

## Quick Start

### Build from Source

```bash
# Prerequisites: Rust 1.77+
git clone https://gitee.com/ontovalue/ontodb.git
cd ontodb
cargo build --release

# Start server (PostgreSQL on 5432 + MySQL on 3306 + HTTP on 7912)
./target/release/ontodb-server --data-dir ./data --http 0.0.0.0:7912
```

### Docker

```bash
docker compose up -d
```

### Create Your First Table with OntoQL

```sql
-- Define ontology
CREATE CLASS Device;
CREATE CLASS Sensor SUBCLASS OF Device;

-- Extend ontology at runtime (add classes / properties to existing ontology)
ALTER ONTOLOGY kb ADD CLASS HumiditySensor SUBCLASS OF Sensor;
ALTER ONTOLOGY kb ADD PROPERTY humidity DOMAIN HumiditySensor RANGE FLOAT64;

-- Insert data (auto-completes 7-step pipeline: build/key/validate/serialize/sync/WAL+MemTable+B-tree/vector/N-gram/commit)
INSERT INTO Sensor (id, location, temperature)
VALUES ('T1', 'Factory_A', 36.5);

-- Query auto-expands subclasses
SELECT * FROM Device;

-- Graph traversal
GRAPH TRAVERSE FROM 'Sensor::T1' OUT LABEL 'connects_to' DEPTH 3;

-- Vector search
VECTOR SEARCH ON documents (embedding) QUERY [0.1, 0.2] TOP 10;

-- Spatial query
SELECT * FROM devices WHERE ST_Distance(location, ST_Point(116.4, 39.9)) < 1000;

-- Time series query (bucketed rollup with gap fill)
SELECT TIME_BUCKET('1m', ts) b, TS_MEAN(v), RATE(v)
FROM sensor_data
GROUP BY b FILL(PREVIOUS);
```

---

## Use Cases

> **Market positioning: AI-Ready data infrastructure for the AI / Agent era.** Models and agents need data that is machine-understandable and machine-actionable: 12 modalities in one engine, semantics in the metadata, reasoning at write time. OntoDB is the data layer where AI applications query, infer, and act — without stitching five databases and an ETL pipeline together. It complements rather than replaces the big-data stack: lakehouse / Spark / Flink handle cold batch analytics, OntoDB serves online semantic and AI workloads, connected via CDC / import pipelines.



| Scenario | Why OntoDB |
|----------|-----------|
| **LLM / AI Companies** | Vector + knowledge graph + reasoning fused, RAG + built-in ontology |
| **Biopharma / AI4S** | Molecular structure + graph + vector + ontology unified; structure-similarity → target-pathway → adverse-event in one query (delivered) |
| **Internet Companies** | 12 data types in 1 system, replace MySQL+Redis+Milvus+ES+Neo4j |
| **SaaS Platforms** | Namespace scoped isolation, one instance for N tenants, zero overhead |
| **Knowledge Graphs** | OWL reasoning embedded, write-on-reason, traceable derivation chains |
| **Intelligent Search** | Vector + full-text + semantic reasoning fused query |
| **IoT / Industrial** | Time series + spatial + graph + ontology unified, STTRL engine built-in |
| **Digital Twin** | 12 data types + living data + STTRL + CDC real-time events; ExecOnt lifts twin runtime state from in-memory mirror to inferable facts |
| **Autonomous Driving** | 3-tier edge deployment + STTRL + CDC |
| **Robotics** | Edge low-power + real-time reasoning + spatial awareness + ontology rules; ExecOnt makes task-execution semantics (state / process / intent) inferable and auditable |
| **Quality Traceability / Compliance** | ExecOnt reconciles plan-vs-actual execution and replays execution evidence chains — the execution-state currency for IATF 16949 / GxP / PPAP-style traceability |
| **Smart Healthcare** | Namespace multi-tenant + ontology + time series (vitals) + spatial (ward) |
| **Financial Risk** | Ontology rules auto-trigger risk controls + stream + CDC + audit chain |
| **E-Commerce** | Vector similarity + graph relations + living data decay + real-time events |
| **Smart City** | Spatial + temporal + graph + ontology, geofence + trajectory + device relations |
| **Multi-Project Data Hub** | One OntoDB instance for N projects, namespace scoped isolation |
| **Edge Computing** | MCU < 100KB to full server, unified data model and API |
| **Embodied Intelligence** | Edge reasoning + spatio-temporal rules + ontology-driven rule engine |

### Industry Case Studies

| Case | Pain Point | OntoDB Solution | Impact |
|------|-----------|----------------|--------|
| **Biomedical knowledge graph** (delivered) | Drug / target / pathway / adverse-event data split across 5 systems; "EGFR inhibitor" queries miss subclasses | 12 modalities in one engine + `subClassOf` auto-expansion | 607K-row aggregate **11s→123ms**; table scan **238×** |
| **Clinical trial matching** | Eligibility criteria buried in documents; patient screening takes weeks | Ontologized eligibility + reasoning-based matching | Screening **weeks→minutes**, new trials need zero code |
| **AML transaction graph** | Fund flows split across 3 databases; link mining is manual | Transaction graph + class ontology + transitive risk reasoning | Link mining **×3**, full group-risk coverage |
| **Equipment fault knowledge graph** | Fault cases unstructured; troubleshooting relies on expert experience | Fault taxonomy ontology + causal graph + sensor time series | Troubleshooting time **-50%**, alert accuracy **+30%** |
| **Product catalog management** | 5–8-level category trees; "phone" queries need recursive UNION | `subClassOf` auto-expansion + synonym equivalence | **1 SQL** replaces recursive UNION, recall **+35%** |

> Case 1 is a production-verified delivery; cases 2–5 are reference designs with industry-baseline estimates. See [Semantic Metadata Deep Dive](docs/marketing/SEMANTIC_METADATA.md) (Chinese) for details.

### Scenario Fit

Semantic metadata delivers the most value where taxonomies are deep, cross-table joins are dense, and data quality matters:

| Scenario | Taxonomy Depth | Cross-table Links | Quality Bar | Fit |
|----------|---------------|-------------------|-------------|-----|
| Biopharma / Chemistry & Materials | ★★★★★ | ★★★★ | ★★★★ | **Highest** (verified) |
| Healthcare / FinTech | ★★★★ | ★★★★★ | ★★★★ | **High** |
| Manufacturing / E-Commerce | ★★★★ | ★★★ | ★★★ | **Medium-High** |
| Smart City / Government | ★★★★ | ★★★★ | ★★★★ | **Medium** |

---

## Why OntoDB for Physical AI

Physical AI — robots, drones, autonomous vehicles, embodied agents — must fuse what a machine **senses** (time series, position, images), **knows** (task ontology, rules), and **does** (commands, execution state), and decide close to the actuator, in real time, with an auditable trail. Most stacks bolt together a time-series DB, a rules engine, a vector store and an edge gateway. OntoDB is one engine:

| Physical AI Need | OntoDB Answer |
|------------------|---------------|
| **Sense** — high-frequency sensor streams | TSM columnar time series (delta-of-delta + Gorilla codec), 3-tier hot/warm/cold storage with retention & rollups |
| **Locate** — position, trajectory, geofence | Spatial (R-Tree / GeoHash) + STTRL engine — geofence enter/exit/dwell, speed, proximity, stop detection evaluated **in-database**, not in app code |
| **Act locally** — low power, offline capable | 3-tier edge deployment (ESP32-class MCU → edge server → cloud), unified data model and API; embedded OWL 2 RL reasoning, no external engine round-trip |
| **Remember** — episodic + semantic memory | Vector + graph + triple + time series in one engine; living-data decay lets short-lived sensor facts age out by value |
| **Coordinate & audit** — multi-agent, explainable | Raft consensus + sharding + CDC events; namespace-scoped isolation per robot/site; traceable derivation chains and audit trail for replay |

> **In one line**: physical AI needs a data plane where perception, knowledge and action share one model — that is what OntoDB is.

---

## Project Structure

```
ontodb/
├── crates/
│   ├── onto-core/          # Core types (EntityId/BinaryRow/R-Tree/GeoHash/DTW)
│   ├── onto-storage/       # LSM-Tree engine (WAL/MVCC/HNSW/TSM/Tiered/Bloom)
│   ├── onto-ontology/      # OWL 2 RL reasoning (7 rules/incremental fixpoint)
│   ├── onto-query/         # Query engine (OntoQL/SPARQL/optimizer/executor/cache)
│   ├── onto-graph/         # Graph model (adjacency list/BFS/DFS)
│   ├── onto-server/        # Multi-protocol server (PG/MySQL/HTTP/TLS/Audit/CDC)
│   ├── onto-cli/           # CLI REPL + dump/restore
│   ├── onto-plugin/        # Plugin hook pipeline (INSERT/UPDATE/DELETE lifecycle)
│   ├── onto-edge/          # Edge device SDK (collector/geofence/reporter)
│   ├── onto-sharding/      # Data sharding (class/range/hash strategies)
│   ├── onto-raft/          # Raft consensus (persistent/whitelist/config sync)
│   └── ontodb-rules/       # Basic rules API server (DSL/CRUD/hot reload)
├── sdk/                    # Multi-language SDK (Go/Python/TypeScript)
├── examples/               # Example apps + rule templates
├── frontend/               # Rules editor Web UI
└── docs/                   # Documentation
```

---
## Contributing

Contributions welcome! See [CONTRIBUTING.md](CONTRIBUTING.md).

---

## License

Dual-licensed:

- **Community edition** (all crates in this workspace except `onto-enterprise`) — [Apache License 2.0](./LICENSE)
- **Enterprise edition** (`onto-enterprise` crate and `enterprise`-gated features) — proprietary, see [NOTICE](./NOTICE) and [crates/onto-enterprise/LICENSE](./crates/onto-enterprise/LICENSE)

## Trademarks

"OntoDB", "OntoDB by OntoValue", "OntoValue" and related names/logos are trademarks of Guo Jianzhu (OntoValue). The open-source licenses above do **not** grant trademark rights. See the [Trademark Usage Policy](./TRADEMARK.md) for what you may and may not do with these names.