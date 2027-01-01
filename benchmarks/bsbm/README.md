# BSBM benchmark for packaged releases

`bsbm.py` measures a Docker image of FalkorSemantic over HTTP with the
[Berlin SPARQL Benchmark](http://wbsg.informatik.uni-mannheim.de/bizer/berlinsparqlbenchmark/), on data, queries and
settings that are always the same. So releases and optimizations can be compared.

It needs Linux with control groups version 2, Docker and Python 3.9 or later, and about 4 GB of disk in `target/bsbm`.

```bash
# Three runs with 1 million statements
./benchmarks/bsbm/bsbm.py run falkordb/falkorsemantic:0.2.1

# An image of this checkout
docker build -t falkorsemantic:new .
./benchmarks/bsbm/bsbm.py run falkorsemantic:new

# What has changed
./benchmarks/bsbm/bsbm.py compare target/bsbm/results/falkorsemantic-{0.2.1,new}-1m.json
```

`--scale` is `1m` (default), `5m`, or `tiny` to try the program. `run --help` lists all settings.

## What is measured

Each run uses a new container with the HTTP server of the image. The clients use the CPUs that the server does not.

| Part | Workload |
|---|---|
| Load | `RDF.BULK_INSERT` of the data set |
| One client | 11 Explore queries (`E`) and 8 Business Intelligence queries (`B`), with up to 10 and 3 different inputs. The first request of each is not counted |
| Readers | The Explore mix from 1, 8 and 32 clients, which each send the next request after an answer |
| Readers and a writer | 8 readers, while one client sends `INSERT DATA` with 100 statements |
| Large updates | 10 times `INSERT DATA` and `DELETE/INSERT WHERE`, each with 10,000 statements |

The report is JSON. It has the median, p95, throughput, timeouts and errors of each part, the digest of the image, the
versions, the CPU and memory limits, the durability settings that the server reports, and the number of clients.
Failed requests have no latency, but are counted.

## Why two runs can be compared

- **Data and queries:** the official BSBM tools 0.2 generate them in a container with fixed seeds and time zone. They
  are downloaded, because their license is the GPL. `inputs.json` has the checksums of the results, and the program stops
  if they differ.
- **Answers:** `answers-*.json` has checksums of the answers of Oxigraph 0.5.14. Each run compares the first answer to each
  query of the single client, and all answers to the readers, and fails if one is wrong or in the wrong order. Calculated
  floating-point numbers may differ by 0.001 %. `E9` is not compared, because the answer of a `DESCRIBE` is up to the
  database, and neither are queries that Oxigraph did not finish in two minutes.
- **Writes:** a run also fails if the statements of a confirmed write are wrong or missing at the end. A request that failed
  or timed out may have any result.
- **Noise:** reports have the range of all runs. `compare` marks a change only if both reports have at least three runs,
  their ranges do not overlap, and the medians differ by 10 % or more. Two reports of 0.2.1 with 1 million statements
  still had a mark for 1 of 56 values. So repeat both reports before you trust a single mark. The p95 of a `B` query is
  its slowest of six requests.
- **Other programs:** the report has the number of CPUs that other programs used. Repeat a run with a warning.

Only compare reports of the same machine. `compare` warns if the machine or the settings are different.

## Durability

By default, the append-only file is off (`--server-options "--appendonly no"`). To measure it:

```bash
./benchmarks/bsbm/bsbm.py run falkordb/falkorsemantic:0.2.1 --server-options "--appendonly yes --appendfsync always"
```

## Baseline

`baseline/` has the full reports of 0.2.1, with the range of each value. `bsbm.py show <report>` prints them. Each value is
the median of three runs on an Intel Core i7-13700H, with CPUs 0–7 and 8 GB of memory for the server, and without
append-only file. All checked answers were correct, and there were no timeouts, errors or lost writes.

| | 1 million statements | 5 million statements |
|---|---:|---:|
| Load | 26.7 s | 150 s |
| E1, median | 1.27 ms | 1.31 ms |
| E1, p95 | 1.96 ms | 2.71 ms |
| E2, median | 4.08 ms | 4.13 ms |
| E2, p95 | 5.26 ms | 6.08 ms |
| E3, median | 1.30 ms | 1.66 ms |
| E3, p95 | 1.84 ms | 2.27 ms |
| E4, median | 1.88 ms | 2.31 ms |
| E4, p95 | 2.60 ms | 3.61 ms |
| E5, median | 11.2 ms | 42.9 ms |
| E5, p95 | 18.5 ms | 69.8 ms |
| E7, median | 2.52 ms | 6.01 ms |
| E7, p95 | 3.29 ms | 10.8 ms |
| E8, median | 1.65 ms | 1.84 ms |
| E8, p95 | 2.22 ms | 2.52 ms |
| E9, median | 1.20 ms | 1.20 ms |
| E9, p95 | 1.43 ms | 1.44 ms |
| E10, median | 4.83 ms | 16.7 ms |
| E10, p95 | 6.97 ms | 34.0 ms |
| E11, median | 19.1 ms | 91.2 ms |
| E11, p95 | 23.6 ms | 103 ms |
| E12, median | 1.68 ms | 3.55 ms |
| E12, p95 | 2.15 ms | 4.49 ms |
| B1, median | 28.7 ms | 176 ms |
| B1, p95 | 182 ms | 747 ms |
| B2, median | 10.2 ms | 37.1 ms |
| B2, p95 | 10.8 ms | 46.4 ms |
| B3, median | 146 ms | 799 ms |
| B3, p95 | 181 ms | 996 ms |
| B4, median | 200 ms | 2,227 ms |
| B4, p95 | 489 ms | 3,022 ms |
| B5, median | 29.2 ms | 76.5 ms |
| B5, p95 | 214 ms | 863 ms |
| B6, median | 23.1 ms | 58.2 ms |
| B6, p95 | 72.9 ms | 84.0 ms |
| B7, median | 79.7 ms | 698 ms |
| B7, p95 | 391 ms | 1,579 ms |
| B8, median | 28.8 ms | 77.3 ms |
| B8, p95 | 136 ms | 876 ms |
| 1 readers: reads | 142/s | 72.2/s |
| 1 readers: reads, p95 | 19.1 ms | 75.3 ms |
| 8 readers: reads | 546/s | 218/s |
| 8 readers: reads, p95 | 37.7 ms | 151 ms |
| 32 readers: reads | 582/s | 244/s |
| 32 readers: reads, p95 | 83.8 ms | 269 ms |
| 8 readers, 1 writer: reads | 329/s | 156/s |
| 8 readers, 1 writer: reads, p95 | 43.9 ms | 143 ms |
| 8 readers, 1 writer: writes | 110/s | 72.4/s |
| 8 readers, 1 writer: writes, p95 | 13.8 ms | 30.7 ms |
| INSERT DATA, 10,000 statements, median | 259 ms | 253 ms |
| INSERT DATA, 10,000 statements, p95 | 292 ms | 320 ms |
| DELETE/INSERT WHERE, 10,000 statements, median | 3,124 ms | 3,763 ms |
| DELETE/INSERT WHERE, 10,000 statements, p95 | 3,197 ms | 4,122 ms |
| Memory after load | 458 MB | 2,016 MB |
| Memory at the end | 558 MB | 2,094 MB |

Another program used about one CPU during these runs. The server and the clients have fixed CPUs, but other programs can
use the same ones, so an idle machine may be a little faster. The CPUs that other programs used were 0.97 / 0.94 / 0.93 with 1 million
statements, and 0.98 / 0.98 / 0.99 with 5 million.

There are no limits for regressions yet. They need reports of more versions, to know how much the values vary.

## Maintenance

- **A new release:** run both scales on a quiet machine, add the reports to `baseline/`, and update the table above.
- **New inputs:** after a change of the seeds, scales or tools, run the program. It generates the
  inputs again, and prints the new line for `inputs.json`. Then run `bsbm.py reference --scale <scale>` for the answers.
