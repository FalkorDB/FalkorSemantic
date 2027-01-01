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
  their ranges do not overlap, and the medians differ by 10 % or more. Two reports of 0.2.1 with 1 million statements and a similar load
  still had a mark for 1 of 56 values. So repeat both reports before you trust a single mark. The p95 of a `B` query is
  its slowest of six requests.
- **Other programs:** the report has the number of CPUs that other programs used. Repeat a run with a warning.

Only compare reports of the same machine. `compare` warns if the machine or the settings are different. It refuses reports with wrong results.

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
| Load | 25.1 s | 143 s |
| E1, median | 2.16 ms | 1.48 ms |
| E1, p95 | 3.20 ms | 3.70 ms |
| E2, median | 6.00 ms | 3.72 ms |
| E2, p95 | 9.60 ms | 5.96 ms |
| E3, median | 1.25 ms | 1.26 ms |
| E3, p95 | 1.60 ms | 1.66 ms |
| E4, median | 1.78 ms | 2.11 ms |
| E4, p95 | 2.36 ms | 3.59 ms |
| E5, median | 10.9 ms | 41.4 ms |
| E5, p95 | 17.0 ms | 64.4 ms |
| E7, median | 2.45 ms | 5.82 ms |
| E7, p95 | 3.16 ms | 10.3 ms |
| E8, median | 1.77 ms | 1.76 ms |
| E8, p95 | 2.46 ms | 2.69 ms |
| E9, median | 2.01 ms | 1.87 ms |
| E9, p95 | 2.57 ms | 2.65 ms |
| E10, median | 5.25 ms | 16.6 ms |
| E10, p95 | 6.83 ms | 33.1 ms |
| E11, median | 18.4 ms | 83.2 ms |
| E11, p95 | 19.5 ms | 85.6 ms |
| E12, median | 1.78 ms | 3.48 ms |
| E12, p95 | 2.17 ms | 4.69 ms |
| B1, median | 26.3 ms | 166 ms |
| B1, p95 | 169 ms | 754 ms |
| B2, median | 10.5 ms | 34.9 ms |
| B2, p95 | 10.7 ms | 41.5 ms |
| B3, median | 139 ms | 741 ms |
| B3, p95 | 169 ms | 936 ms |
| B4, median | 186 ms | 2,046 ms |
| B4, p95 | 468 ms | 2,859 ms |
| B5, median | 27.9 ms | 75.3 ms |
| B5, p95 | 206 ms | 831 ms |
| B6, median | 21.3 ms | 57.2 ms |
| B6, p95 | 71.1 ms | 79.7 ms |
| B7, median | 75.7 ms | 698 ms |
| B7, p95 | 382 ms | 1,538 ms |
| B8, median | 28.0 ms | 75.8 ms |
| B8, p95 | 132 ms | 887 ms |
| 1 readers: reads | 148/s | 75.6/s |
| 1 readers: reads, p95 | 18.2 ms | 71.8 ms |
| 8 readers: reads | 594/s | 237/s |
| 8 readers: reads, p95 | 34.8 ms | 141 ms |
| 32 readers: reads | 611/s | 255/s |
| 32 readers: reads, p95 | 80.9 ms | 253 ms |
| 8 readers, 1 writer: reads | 358/s | 170/s |
| 8 readers, 1 writer: reads, p95 | 40.3 ms | 136 ms |
| 8 readers, 1 writer: writes | 121/s | 78.4/s |
| 8 readers, 1 writer: writes, p95 | 12.5 ms | 27.0 ms |
| INSERT DATA, 10,000 statements, median | 248 ms | 231 ms |
| INSERT DATA, 10,000 statements, p95 | 285 ms | 286 ms |
| DELETE/INSERT WHERE, 10,000 statements, median | 2,990 ms | 3,572 ms |
| DELETE/INSERT WHERE, 10,000 statements, p95 | 3,139 ms | 3,770 ms |
| Memory after load | 454 MB | 2,017 MB |
| Memory at the end | 606 MB | 2,161 MB |

The machine was quiet: other programs used 0.28 / 0.19 / 0.13 CPUs in the runs with 1 million statements, and 0.18 / 0.18 / 0.25 with
5 million. This matters in two ways. With another program that kept one CPU busy, 8 readers had about 8 % less throughput,
but queries of 1 to 3 ms were up to twice as fast, probably because idle CPUs need time to wake up. So compare the
medians of E1, E9 and E12 only between runs with a similar load.

There are no limits for regressions yet. They need reports of more versions, to know how much the values vary.

## Maintenance

- **A new release:** run both scales on a quiet machine, add the reports to `baseline/`, and update the table above.
- **New inputs:** after a change of the seeds, scales or tools, run the program. It generates the
  inputs again, and prints the new line for `inputs.json`. Then run `bsbm.py reference --scale <scale>` for the answers.
