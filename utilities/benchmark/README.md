# Wardrobe Benchmark

`wardrobe-benchmark` version `0.26.1211` runs the US-100 library transaction battery across a configured target matrix and prints a Markdown performance table.

The default run uses only embedded Wardrobe so it works without external database services:

```bash
cargo run -p wardrobe-benchmark
```

Run a quick smoke profile:

```bash
cargo run -p wardrobe-benchmark -- --entities 100 --books 500 --traversal-queries 10 --range-lookups 10
```

Progress messages are enabled by default and are written to stderr so the Markdown report remains clean on stdout or in `--output`. Pass `--quiet` or `--no-progress` to suppress them.

Run the comparison target matrix when target drivers and services are available:

```bash
cargo run -p wardrobe-benchmark -- --targets all --output target/wardrobe-benchmark/report.md
```

Use `library-schema.sql` when you want to pre-create the SQLite or MySQL/MariaDB schema outside the harness. It mirrors the benchmark's entity/book tables and ISBN index while staying inside the SQL subset both engines accept.

## Docker Server Helpers

The benchmark directory includes helper scripts for starting the server-backed comparison targets in Docker:

```bash
bash utilities/benchmark/start-mysql-docker.sh
bash utilities/benchmark/start-postgres-docker.sh
bash utilities/benchmark/start-mongodb-docker.sh
bash utilities/benchmark/start-neo4j-docker.sh
bash utilities/benchmark/start-surrealdb-docker.sh
bash utilities/benchmark/start-wardrobe-docker.sh
```

Each script starts or reuses a named container, waits for readiness, writes any service credentials the benchmark needs under `target/wardrobe-benchmark`, and prints the matching benchmark flags. When a MySQL or Neo4j container already exists, the helper reads Docker's stored container environment first so the fallback credentials file matches the running service. The Wardrobe script runs the current workspace code inside the official Rust image, initializes managed PKI, bootstraps the `wardrobe_benchmark` administrator, and writes its client profile under `target/wardrobe-benchmark/wardrobe-security`. Named Docker volumes retain storage, Cargo caches, and the Linux build target.

Useful examples:

```bash
WARDROBE_BENCH_INIT_SCHEMA=1 bash utilities/benchmark/start-mysql-docker.sh
cargo run -p wardrobe-benchmark -- --targets mysql
```

```bash
bash utilities/benchmark/start-postgres-docker.sh
cargo run -p wardrobe-benchmark -- --targets postgres
```

```bash
bash utilities/benchmark/start-mongodb-docker.sh
cargo run -p wardrobe-benchmark -- --targets mongodb --mongo-uri mongodb://127.0.0.1:27017
```

```bash
bash utilities/benchmark/start-neo4j-docker.sh
cargo run -p wardrobe-benchmark -- --targets neo4j
```

```bash
bash utilities/benchmark/start-wardrobe-docker.sh
cargo run -p wardrobe-benchmark -- \
  --targets wardrobe-remote \
  --wardrobe-remote-uri wardrobe://127.0.0.1:24842 \
  --wardrobe-client-profile target/wardrobe-benchmark/wardrobe-security/benchmark-client/profile.toml
```

Targets:

- `wardrobe-embedded` uses the in-process Wardrobe engine directly.
- `wardrobe-remote` uses an authenticated TLS Wardrobe server. If `--wardrobe-remote-uri` is omitted, the harness initializes managed PKI and starts an authenticated in-process server on a loopback port. An existing server requires `--wardrobe-client-profile`.
- `sqlite` uses an in-process persistent `rusqlite` connection backed by a WAL file under the run directory by default.
- `redb` uses the in-process pure Rust embedded key-value database with typed tables and native multimap secondary indexes.
- `rocksdb` uses the native RocksDB crate (Unix builds only; unavailable on Windows because libclang is required).
- `mongodb` uses a persistent native MongoDB Rust client against `--mongo-uri` and `--mongo-database`.
- `mysql` uses a persistent native MySQL Rust connection against `--mysql-host`, `--mysql-port`, and `--mysql-database`.
- `postgres` uses a persistent native PostgreSQL Rust connection against `--postgres-host`, `--postgres-port`, and `--postgres-database`.
- `neo4j` uses a persistent native Neo4j Rust driver against `--neo4j-uri`, `--neo4j-database`, `--neo4j-user`, and `--neo4j-password-env`.

The MySQL helper creates a dedicated `wardrobe_benchmark` user and writes `target/wardrobe-benchmark/mysql-credentials.env`, which the benchmark reads by default. If neither the env vars nor the credentials file exists, the benchmark still sends the standard helper password `wardrobe_benchmark`. For custom credentials, set `WARDROBE_BENCH_MYSQL_USER` and `WARDROBE_BENCH_MYSQL_PASSWORD`, or pass `--mysql-user` and `--mysql-password-env <VAR>`. Use `--mysql-no-password` only for intentionally unauthenticated MySQL targets.

The Rust MySQL dependency is built with only its runtime compression, native TLS, and connection-pool features. Unused derive macros and their future-incompatible transitive dependency are intentionally disabled.

The PostgreSQL helper creates the configured database/user at container initialization and writes `target/wardrobe-benchmark/postgres-credentials.env`, which the benchmark reads by default. For custom credentials, set `WARDROBE_BENCH_POSTGRES_USER` and `WARDROBE_BENCH_POSTGRES_PASSWORD`, or pass `--postgres-user` and `--postgres-password-env <VAR>`.

The Neo4j helper writes `target/wardrobe-benchmark/neo4j-credentials.env`, which the benchmark reads by default. If neither the env vars nor the credentials file exists, the benchmark still sends the standard helper password `wardrobe_benchmark`. For custom credentials, set `WARDROBE_BENCH_NEO4J_USER` and `WARDROBE_BENCH_NEO4J_PASSWORD`, or pass `--neo4j-user` and `--neo4j-password-env <VAR>`.

The benchmark phases are:

- Massive Ingestion: upsert entity and book records.
- Point Lookup: read deterministic random book records by primary id.
- Range Lookup: read deterministic random `quantity BETWEEN low AND high` ranges, fully materialize matches, and validate returned quantities.
- Complex Traversal: query books where author and editor criteria overlap using each engine's server-side traversal behavior, without benchmark-side N+1 follow-up fetches.
- Index Mutation: create, drop, and rebuild the book ISBN index.
- Delete by ID: delete deterministic random book records by primary id and verify they are gone.
- Targeted Purge: delete books matching a purge bucket filter using one native indexed transaction or server-side filter-delete command per target phase sample.
- Compaction: run the target's compact directive or closest native maintenance equivalent.

Neo4j semantic notes:

- Massive Ingestion uses `MERGE` for `Entity` and `Book` nodes and graph relationships (`AUTHORED_BY`, `EDITED_BY`).
- Complex Traversal uses a native graph-pattern match from entity node -> book -> entity node.
- Targeted Purge uses a single set-based `MATCH ... DETACH DELETE` statement.
- Compaction/flush uses `CALL db.checkpoint()` as the closest maintenance equivalent.

Graceful unavailable target behavior:

- If a configured target cannot be initialized or queried (for example Neo4j Docker is down), the benchmark continues with remaining targets.
- The report includes an `Unavailable` row for that target with diagnostics explaining the failure.

Current parity baseline:

- All targets use equivalent set-based traversal and purge operations for the same book relationship and purge-bucket predicates.
- Range Lookup uses the same deterministic numeric `quantity` bounds and a declared `quantity` index for every target. The default is 100 range lookups to keep full matrix runs usable; pass `--range-lookups <count>` for deeper historical samples.
- The benchmark declares equivalent non-unique application indexes for traversal, purge, and range phases where the target supports them.
- The Index Mutation phase exercises the shared ISBN index lifecycle (`books.isbn`) for each target.

The Markdown report includes operations per second, mean latency, p95 latency, p99 latency, and final storage footprint in bytes.

## Lifecycle and connection pooling

Compare stateless versus persistent local and C ABI handles, and remote pool size 1 versus 4:

```bash
cargo run -p wardrobe-benchmark -- --lifecycle-pooling
```

The report records environment, durability, pool configuration, connection opens, throughput, latency percentiles, resident memory, and errors. It does not claim a speedup unless the table shows one.

Measured debug sample on Linux x86_64 with 4 logical CPUs, default durability, 200 operations, and 0 errors:

| Workload | Throughput ops/s | p50 ms | p95 ms | p99 ms | Conn opens | RSS KiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| local-stateless-ro | 4471.7 | 0.207 | 0.239 | 0.287 | 0 | 33188 |
| local-persistent-ro | 95842.4 | 0.009 | 0.009 | 0.021 | 0 | 33636 |
| local-stateless-rw | 309.9 | 3.059 | 5.088 | 9.450 | 0 | 34080 |
| local-persistent-rw | 7151.2 | 0.105 | 0.133 | 0.239 | 0 | 34152 |
| c-abi-stateless-ro | 135.6 | 6.987 | 10.048 | 12.369 | 0 | 34840 |
| c-abi-persistent-ro | 556.9 | 1.758 | 1.846 | 1.911 | 0 | 34840 |
| c-abi-stateless-rw | 78.2 | 13.062 | 14.402 | 14.885 | 0 | 34840 |
| c-abi-persistent-rw | 7693.9 | 0.125 | 0.155 | 0.165 | 0 | 34904 |
| remote-ro-pool1-c1 | 260.1 | 3.680 | 5.024 | 5.404 | 1 | 36944 |
| remote-ro-pool1-c4 | 268.6 | 14.570 | 15.387 | 18.116 | 1 | 37172 |
| remote-ro-pool4-c4 | 267.0 | 14.634 | 17.852 | 20.113 | 4 | 40160 |
| remote-rw-pool1-c1 | 3002.2 | 0.297 | 0.350 | 0.507 | 1 | 39436 |
| remote-rw-pool4-c4 | 6166.0 | 0.466 | 0.676 | 8.372 | 4 | 38576 |

These numbers are a recorded baseline for this environment. Later runs should be compared against the same command and configuration.
