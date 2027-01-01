#!/usr/bin/env python3
"""Measure a packaged FalkorSemantic image with the Berlin SPARQL Benchmark (BSBM).

Needs Linux, Docker and Python 3.9 or later. See README.md in this directory.
"""

import argparse
import collections
import datetime
import decimal
import hashlib
import http.client
import http.server
import itertools
import json
import math
import multiprocessing
import os
import pathlib
import platform
import queue
import random
import re
import secrets
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import threading
import time
import urllib.parse
import urllib.request
import zipfile

HERE = pathlib.Path(__file__).resolve().parent
WORK = HERE.parents[1] / "target" / "bsbm"

TOOLS_URL = (
    "https://downloads.sourceforge.net/project/bsbmtools/bsbmtools/bsbmtools-0.2/bsbmtools-v0.2.zip"
)
TOOLS_SHA256 = "40f5e59baadec3af0014b7647989d3e0fc0476af25e84a4bc9d7f8cd81520aaa"
JAVA_IMAGE = (
    "eclipse-temurin:17-jre"
    "@sha256:7b3f930567d8ba7b2abb76dda6a57a4ee8d626e561358e59913dd10a86284acf"
)
REFERENCE_IMAGE = "ghcr.io/oxigraph/oxigraph:0.5.14"

# Number of products. Each has the statements and the checksums of all inputs in `inputs.json`.
SCALES = {"tiny": 100, "1m": 2785, "5m": 14200}
QUERY_SEED = 808080
CLIENT_SEED = 378
# Query mixes that are generated
MIXES = {"explore": 50, "bi": 10}
# Different inputs of each Business Intelligence query that are measured
BI_INPUTS = 3

GRAPH = "bsbm"
UPDATE_STATEMENTS = 10_000
WRITER_STATEMENTS = 100
TEST_IRI = "http://benchmark.invalid/"
XSD = "http://www.w3.org/2001/XMLSchema#"
# The answer of a DESCRIBE is up to the database.
WITHOUT_ONE_ANSWER = {"E9"}
# Oxigraph calculates xsd:float with 32 bits, and FalkorSemantic with 64.
FLOAT_TOLERANCE = 1e-5
# Other programs that use more CPUs than this disturb a run.
MOST_OTHER_CPUS = 1
# Percent. Smaller changes are not marked in a comparison.
LEAST_CHANGE = 10
# These return triples.
GRAPH_QUERIES = {"E9", "E12"}

# Python 3.9 has two.
TIMEOUTS = (TimeoutError, socket.timeout)
FORK = multiprocessing.get_context("fork")


def docker(*args, check=True, timeout=None):
    done = subprocess.run(["docker", *args], capture_output=True, text=True, timeout=timeout)
    if check and done.returncode != 0:
        message = done.stderr.strip() or done.stdout.strip()
        sys.exit(f"docker {' '.join(args[:3])} failed: {message}")
    return done.stdout.strip()


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as file:
        for block in iter(lambda: file.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def read_json(path, default=None):
    return json.loads(path.read_text()) if path.exists() else default


def write_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=1, sort_keys=True) + "\n")


# --- Inputs ---------------------------------------------------------------------------------------


def tools():
    """The directory of the BSBM tools, which are not part of this repository (GPL)."""
    archive = WORK / "bsbmtools.zip"
    if not archive.exists():
        WORK.mkdir(parents=True, exist_ok=True)
        print(f"Downloading {TOOLS_URL}")
        part = archive.with_suffix(".part")
        with urllib.request.urlopen(TOOLS_URL, timeout=60) as reply:
            part.write_bytes(reply.read())
        part.rename(archive)
    if sha256(archive) != TOOLS_SHA256:
        sys.exit(f"{archive} has another checksum than expected. Delete it to download it again")
    directory = WORK / f"tools-{TOOLS_SHA256[:12]}"
    if not directory.exists():
        with zipfile.ZipFile(archive) as content:
            content.extractall(directory)
    return directory / "bsbmtools-0.2"


def java(*args, out):
    # The dates in the data depend on the time zone.
    docker(
        "run", "--rm", "--network", "host", "--user", f"{os.getuid()}:{os.getgid()}",
        "-e", "TZ=UTC", "-v", f"{tools()}:/bsbm", "-v", f"{out}:/out", "-w", "/bsbm",
        "--entrypoint", "java", JAVA_IMAGE, "-Xmx2g", "-cp", "/bsbm:/bsbm/lib/*", *args,
    )  # fmt: skip


class Recorder(http.server.BaseHTTPRequestHandler):
    """Keeps the queries of the BSBM test driver, and gives each an empty answer."""

    queries = []

    def do_GET(self):
        parameters = urllib.parse.parse_qs(urllib.parse.urlparse(self.path).query)
        self.queries.append(parameters["query"][0])
        body = (
            b'<?xml version="1.0"?><sparql xmlns="http://www.w3.org/2005/sparql-results#">'
            b"<head></head><results></results></sparql>"
        )
        self.send_response(200)
        self.send_header("Content-Type", "application/sparql-results+xml")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


def record_queries(out, use_case):
    """The queries of the official test driver, as pairs of a name such as E1 and the text."""
    Recorder.queries = []
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Recorder)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    directory = {"explore": "explore", "bi": "businessIntelligence"}[use_case]
    java(
        "benchmark.testdriver.TestDriver", "-seed", str(QUERY_SEED), "-w", "0",
        "-runs", str(MIXES[use_case]), "-idir", "/out/td", "-o", "/out/driver.xml",
        "-ucf", f"usecases/{directory}/sparql.txt",
        f"http://127.0.0.1:{server.server_port}/sparql", out=out,
    )  # fmt: skip
    server.shutdown()
    # Find the template of each query.
    templates = {}
    for number in range(1, 13):
        path = tools() / "queries" / use_case / f"query{number}.txt"
        if path.exists():
            parts = re.split(r"%\w+%", " ".join(path.read_text().split()))
            pattern = ".+?".join(re.escape(part) for part in parts)
            templates[("E" if use_case == "explore" else "B") + str(number)] = re.compile(pattern)
    named = []
    for query in Recorder.queries:
        text = " ".join(query.split())
        names = [name for name, pattern in templates.items() if pattern.fullmatch(text)]
        if len(names) != 1:
            sys.exit(f"a query fits the templates {names}:\n{query}")
        named.append([names[0], query])
    return named


def prepare(scale):
    """Create the data and the queries of a scale, and check that they are always the same."""
    directory = WORK / scale
    data, queries = directory / "dataset.nt", directory / "queries.json"
    seal = directory / "checked.json"
    source = [TOOLS_SHA256, JAVA_IMAGE, SCALES[scale], QUERY_SEED, MIXES]
    if read_json(seal) != source:
        shutil.rmtree(directory, ignore_errors=True)
        directory.mkdir(parents=True)
        print(f"Generating the data and queries of {scale}")
        java(
            "benchmark.generator.Generator", "-s", "nt", "-pc", str(SCALES[scale]), "-fc",
            "-dir", "/out/td", "-fn", "/out/dataset", out=directory,
        )  # fmt: skip
        write_json(queries, {name: record_queries(directory, name) for name in MIXES})
    with open(data, "rb") as file:
        statements = sum(1 for _ in file)
    actual = {"statements": statements, "data": sha256(data), "queries": sha256(queries)}
    inputs = read_json(HERE / "inputs.json", {})
    if scale not in inputs:
        sys.exit(f"inputs.json has no entry for {scale}. This would be: {json.dumps(actual)}")
    if inputs[scale] != actual:
        sys.exit(f"the inputs of {scale} are {actual}, but inputs.json has {inputs[scale]}")
    write_json(seal, source)
    return data, read_json(queries), actual


def distinct(queries, most):
    """The first different queries of each type."""
    types = collections.defaultdict(list)
    for name, query in queries:
        if query not in types[name] and len(types[name]) < most:
            types[name].append(query)
    return dict(sorted(types.items(), key=lambda item: int(item[0][1:])))


# --- Servers --------------------------------------------------------------------------------------


class Server:
    """A container with a database, which is removed at the end."""

    def __init__(self, image, options, command=(), port=8080):
        self.name = f"bsbm-{secrets.token_hex(4)}"
        self.port = port
        self.arguments = ["run", "-d", "--name", self.name, *options, image, *command]

    def __enter__(self):
        try:
            docker(*self.arguments)
            self.find()
        except BaseException:
            # Python calls `__exit__` only after this function has returned.
            self.__exit__()
            raise
        return self

    def find(self):
        # A published port would add the time of Docker's proxy.
        networks = "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}"
        self.address = f"{docker('inspect', '--format', networks, self.name)}:{self.port}"

    def __exit__(self, *_):
        docker("rm", "-f", "-v", self.name, check=False)

    def run(self, *command, check=True):
        return docker("exec", self.name, *command, check=check)

    def wait(self, ready, what):
        for _ in range(300):
            if ready():
                return
            time.sleep(0.2)
        sys.exit(f"{what} is not ready:\n{docker('logs', '--tail', '30', self.name, check=False)}")

    def cpu_seconds(self):
        stat = self.run("cat", "/sys/fs/cgroup/cpu.stat")
        used = re.search(r"^usage_usec (\d+)$", stat, re.MULTILINE)
        return int(used[1]) / 1e6

    def memory(self):
        """Bytes of the processes, without the page cache."""
        stat = self.run("cat", "/sys/fs/cgroup/memory.stat", check=False)
        found = re.search(r"^anon (\d+)$", stat, re.MULTILINE)
        return int(found[1]) if found else None


def limits(args):
    return [
        "--cpuset-cpus", args.server_cpus, "--memory", args.memory, "--memory-swap", args.memory,
    ]  # fmt: skip


class Client:
    """A connection that stays open, like those of an application."""

    def __init__(self, address, paths, headers, timeout):
        self.address, self.paths, self.headers, self.timeout = address, paths, headers, timeout
        self.connection = None

    def send(self, kind, text, accept="*/*"):
        """Returns the seconds, the outcome (ok, timeout or error) and the body."""
        headers = {"Content-Type": f"application/sparql-{kind}", "Accept": accept, **self.headers}
        start = time.perf_counter()
        try:
            if self.connection is None:
                # The server has to report a timeout first.
                self.connection = http.client.HTTPConnection(
                    self.address, timeout=self.timeout + 10
                )
            self.connection.request("POST", self.paths[kind], text.encode(), headers)
            reply = self.connection.getresponse()
            body, status = reply.read(), reply.status
        except (OSError, http.client.HTTPException) as error:
            if self.connection is not None:
                self.connection.close()
            self.connection = None
            outcome = "timeout" if isinstance(error, TIMEOUTS) else "error"
            return time.perf_counter() - start, outcome, repr(error).encode()
        seconds = time.perf_counter() - start
        outcome = "ok" if status in (200, 201, 204) else "timeout" if status == 504 else "error"
        return seconds, outcome, body

    def query(self, name, text):
        # The N-Triples of both databases can be compared as lines.
        accept = "text/turtle" if name in GRAPH_QUERIES else "application/sparql-results+json"
        if name in GRAPH_QUERIES and self.paths["query"] == "/query":
            accept = "application/n-triples"
        return self.send("query", text, accept)

    def count(self, pattern):
        _, outcome, body = self.query("count", f"SELECT (COUNT(*) AS ?n) {{ {pattern} }}")
        if outcome != "ok":
            return None
        return int(json.loads(body)["results"]["bindings"][0]["n"]["value"])


# --- Answers --------------------------------------------------------------------------------------


def order_variables(query):
    """The variables of the result that `ORDER BY` sorts by, up to one that is not in the result"""
    compact = lambda text: "".join(text.split())
    head = query[re.search(r"\bselect\b", query, re.IGNORECASE).end() : query.index("{")]
    names = {f"({expression}": name for expression, name in
             re.findall(r"\((.+?)as\?(\w+)\)", compact(head), re.IGNORECASE)}  # fmt: skip
    tail = query[query.rindex("}") + 1 :]
    order = re.search(r"\border\s+by\b(.*?)(\blimit\b|\boffset\b|$)", tail, re.I | re.S)
    found, rest = [], order[1].strip() if order else ""
    while rest:
        depth = end = 0
        while end < len(rest) and (depth or not rest[end].isspace()):
            depth += {"(": 1, ")": -1}.get(rest[end], 0)
            end += 1
        expression, rest = compact(rest[:end]), rest[end:].strip()
        expression = re.sub(r"^(?:asc|desc)\((.*)\)$", r"\1", expression, flags=re.IGNORECASE)
        # The price is the same variable, as a number.
        variable = re.fullmatch(r"\?(\w+)|xsd:double\(str\(\?(\w+)\)\)", expression)
        name = variable and (variable[1] or variable[2]) or names.get(f"({expression}")
        if name is None or not re.search(rf"\?{name}\b", head):
            break
        found.append(name)
    return found


def split_terms(binding):
    """The terms to compare exactly, and the floating-point numbers, which databases calculate
    with different precision"""
    exact, numbers = [], []
    for variable, term in binding:
        datatype = term.get("datatype", "")
        if datatype in (f"{XSD}float", f"{XSD}double"):
            numbers.append(float(f"{float(term['value']):.8g}"))
            exact.append([variable, datatype])
        elif datatype == f"{XSD}decimal":
            exact.append([variable, datatype, str(decimal.Decimal(term["value"]).normalize())])
        else:
            language = term.get("xml:lang", "").lower()
            exact.append([variable, term["type"], term["value"], datatype, language])
    return exact, numbers


def checksum(rows):
    """Of the exact terms of all rows, and the numbers of all rows"""
    text = json.dumps([exact for exact, _ in rows], ensure_ascii=False)
    numbers = [number for _, part in rows for number in part]
    return [hashlib.sha256(text.encode()).hexdigest()[:16], numbers]


def answer(name, query, body):
    """What has to be the same in two answers: the columns, the number of rows, the rows in any order,
    and the order of what `ORDER BY` sorts by. Rows that are equal there can have any order."""
    if name in GRAPH_QUERIES:
        rows = [(line, []) for line in sorted(set(body.decode().splitlines())) if line.strip()]
        return [name, "", len(rows), *checksum(rows), *checksum([])]
    result = json.loads(body)
    columns, bindings = set(result["head"]["vars"]), result["results"]["bindings"]
    unknown = set().union(*bindings) - columns
    columns = " ".join(sorted(columns)) + "".join(f" +{column}" for column in sorted(unknown))
    rows = sorted(split_terms(sorted(binding.items())) for binding in bindings)
    order = []
    variables = order_variables(query)
    for binding in bindings:
        exact, numbers = [], []
        for variable in variables:
            exact_, numbers_ = split_terms([(variable, binding[variable])])
            exact += exact_
            numbers += numbers_
            if numbers_:
                # With another precision, other rows are equal. So what comes next can differ.
                break
        order.append((exact, numbers))
    return [name, columns, len(rows), *checksum(rows), *checksum(order)]


def is_same(actual, expected):
    if [type(part) for part in actual] != [type(part) for part in expected]:
        return False
    return all(
        len(a) == len(b) and all(map(is_close, a, b)) if isinstance(a, list) else a == b
        for a, b in zip(actual, expected)
    )


def is_close(a, b):
    return math.isclose(a, b, rel_tol=FLOAT_TOLERANCE)


def check(name, query, body, answers, result):
    """Compare an answer with the one of Oxigraph, if that is known."""
    expected = answers.get(key(query))
    if expected is None:
        result["not_checked"] += 1
        return
    result["checked"] += 1
    actual = answer(name, query, body)
    if not is_same(actual, expected):
        result["wrong"].append({"query": query, "expected": expected, "actual": actual})


def no_answers():
    return {"checked": 0, "not_checked": 0, "wrong": []}


def key(query):
    return hashlib.sha256(query.encode()).hexdigest()[:16]


def reference(args):
    """Write the answers of Oxigraph to `answers-<scale>.json`."""
    data, queries, _ = prepare(args.scale)
    volume = f"bsbm-{secrets.token_hex(4)}"
    docker("volume", "create", volume)
    try:
        docker(
            "run", "--rm", "-v", f"{volume}:/data", "-v", f"{data.parent}:/in:ro", REFERENCE_IMAGE,
            "load", "--location", "/data", "--file", "/in/dataset.nt",
        )  # fmt: skip
        serve = ("serve", "--location", "/data", "--bind", "0.0.0.0:7878")
        with Server(REFERENCE_IMAGE, ["-v", f"{volume}:/data"], serve, 7878) as server:
            client = Client(server.address, {"query": "/query"}, {}, args.timeout)
            server.wait(lambda: client.count("?s ?p ?o"), "Oxigraph")
            answers, missing = {}, collections.Counter()
            # The concurrent clients use all queries of the Explore mixes.
            for use_case, most in (("explore", len(queries["explore"])), ("bi", BI_INPUTS)):
                for name, texts in distinct(queries[use_case], most).items():
                    for text in texts if name not in WITHOUT_ONE_ANSWER else ():
                        _, outcome, body = client.query(name, text)
                        if outcome == "ok":
                            answers[key(text)] = answer(name, text, body)
                        elif outcome == "timeout":
                            missing[name] += 1
                            # It still works on the query.
                            docker("restart", "-t", "1", server.name)
                            server.find()
                            client = Client(server.address, client.paths, {}, args.timeout)
                            server.wait(lambda: client.count("?s ?p ?o"), "Oxigraph")
                        else:
                            sys.exit(f"Oxigraph has no answer to {name}: {body[:200]!r}")
    finally:
        docker("volume", "rm", volume, check=False)
    path = HERE / f"answers-{args.scale}.json"
    lines = (f'  "{query}": {json.dumps(value)}' for query, value in sorted(answers.items()))
    path.write_text("{\n" + ",\n".join(lines) + "\n}\n")
    print(f"{path}: {len(answers)} answers, not finished: {dict(missing) or 'none'}")


class OtherPrograms:
    """Measures how many CPUs programs use that do not belong to the benchmark."""

    def __init__(self, server):
        self.server = server
        self.start = time.perf_counter(), self.used()

    def used(self):
        ticks = pathlib.Path("/proc/stat").read_text().split("\n", 1)[0].split()[1:]
        user, nice, system, _, _, irq, softirq, steal = map(int, ticks[:8])
        everything = (user + nice + system + irq + softirq + steal) / os.sysconf("SC_CLK_TCK")
        return everything - self.server.cpu_seconds() - sum(os.times()[:4])

    def cpus(self):
        seconds = time.perf_counter() - self.start[0]
        return round((self.used() - self.start[1]) / seconds, 2)


# --- Measurements ---------------------------------------------------------------------------------


def summary(samples):
    """`samples` are pairs of seconds and outcome. Only successful requests have a latency."""
    times = sorted(1000 * time_ for time_, outcome in samples if outcome == "ok")
    result = {
        "requests": len(samples),
        "timeouts": sum(outcome == "timeout" for _, outcome in samples),
        "errors": sum(outcome == "error" for _, outcome in samples),
    }
    if times:
        result["median_ms"] = round(statistics.median(times), 3)
        result["p95_ms"] = round(times[math.ceil(0.95 * len(times)) - 1], 3)
        result["max_ms"] = round(times[-1], 3)
    return result


def one_client(args, client, queries, answers):
    """Each query type on its own. Returns the latencies and the answers that are wrong."""
    results, checks = {}, no_answers()
    for use_case, inputs, rounds in (
        ("explore", args.inputs, args.rounds),
        ("bi", min(args.inputs, BI_INPUTS), max(1, args.rounds // 2)),
    ):
        for name, texts in distinct(queries[use_case], inputs).items():
            samples = []
            for text in texts:
                # The first answer is checked. Its time does not count, unless it fails.
                seconds, outcome, body = client.query(name, text)
                if outcome != "ok":
                    samples.append((seconds, outcome))
                    print(f"  {name}: {outcome} {body[:200]!r}")
                    continue
                check(name, text, body, answers, checks)
                for _ in range(rounds):
                    seconds, outcome, _ = client.query(name, text)
                    samples.append((seconds, outcome))
            results[name] = summary(samples)
    return results, checks


def write_statements(number, size):
    lines = (
        f'<{TEST_IRI}w{number}_{i // 5}> <{TEST_IRI}written{i % 5}> "value {i}" .'
        for i in range(size)
    )
    return f"INSERT DATA {{ {' '.join(lines)} }}"


def worker(client, kind, number, queries, answers, seconds, cpus, start, results):
    """Sends requests until the time is over, and then checks what it got."""
    try:
        os.sched_setaffinity(0, cpus)
        choose = random.Random(CLIENT_SEED + number)
        samples, confirmed, bodies = [], [], collections.Counter()
        client.query(*queries[0])  # Connect.
        start.wait()
        begin = time.perf_counter()
        while time.perf_counter() < begin + seconds:
            if kind == "read":
                query = choose.choice(queries)
                seconds_, outcome, body = client.query(*query)
                if outcome == "ok":
                    bodies[(*query, body)] += 1
            else:
                name = f"{number}-{len(samples)}"
                seconds_, outcome, _ = client.send(
                    "update", write_statements(name, WRITER_STATEMENTS)
                )
                if outcome == "ok":
                    confirmed.append(name)
            samples.append((seconds_, outcome))
        elapsed = time.perf_counter() - begin
        checks = no_answers()
        for (name, text, body), count in bodies.items():
            one = no_answers()
            check(name, text, body, answers, one)
            checks["checked"] += count * one["checked"]
            checks["not_checked"] += count * one["not_checked"]
            checks["wrong"] += one["wrong"]
        results.put((kind, samples, elapsed, confirmed, checks))
    except BaseException as error:
        results.put(("failed", repr(error)))
        raise


def concurrent(args, client, queries, answers, readers, writers):
    """The Explore mix with clients that each send the next request after an answer. Returns the
    numbers, and the names of the writes that were confirmed."""
    barrier = FORK.Barrier(readers + writers)
    results = FORK.Queue()
    client.connection = None
    common = (args.seconds, args.client_cpus, barrier, results)
    processes = [
        FORK.Process(target=worker, args=(client, kind, n, queries, answers, *common))
        for kind, count in (("read", readers), ("write", writers))
        for n in range(count)
    ]
    samples, rates = collections.defaultdict(list), collections.Counter()
    confirmed, checks = [], no_answers()
    try:
        for process in processes:
            process.start()
        for _ in processes:
            kind, *part = results.get(timeout=args.seconds + args.timeout + 60)
            if kind == "failed":
                sys.exit(f"a client failed: {part[0]}")
            samples[kind] += part[0]
            # The last request of a client can end after the time is over.
            rates[kind] += sum(outcome == "ok" for _, outcome in part[0]) / part[1]
            confirmed += part[2]
            for name, value in part[3].items():
                checks[name] += value
        for process in processes:
            process.join()
    except queue.Empty:
        sys.exit("a client ended without a result")
    finally:
        # After a failure, the other clients can wait for the one that is gone.
        for process in processes:
            if process.is_alive():
                process.terminate()
                process.join()
    result = {"readers": readers, "writers": writers, "seconds": args.seconds, "answers": checks}
    for kind, part in samples.items():
        result[kind] = {**summary(part), "per_second": round(rates[kind], 1)}
    return result, confirmed


def stored_statements(client, letter, predicate, count, subjects):
    """The number of statements of each request and predicate, or None if that is not known. It is -1
    if one of them is not a statement that the request has."""
    cells = collections.Counter()
    for k in range(count):
        # Such as u3_14, which is the 15th subject of the fourth request. The server has to count,
        # as FalkorDB can have a limit for the rows of a result.
        query = (
            f"SELECT ?request (COUNT(*) AS ?n) (SUM(?is_right) AS ?right) {{ "
            f"?s <{TEST_IRI}{predicate}{k}> ?o "
            f"BIND(STRBEFORE(STRAFTER(STR(?s), '{TEST_IRI}{letter}'), '_') AS ?request) "
            f"BIND(<{XSD}integer>(STRAFTER(STR(?s), '_')) AS ?subject) "
            f"BIND(IF(?subject < {subjects} && "
            f"?o = CONCAT('value ', STR(?subject * {count} + {k})), 1, 0) AS ?is_right) }} "
            "GROUP BY ?request"
        )
        _, outcome, body = client.query("stored", query)
        if outcome != "ok":
            print(f"  cannot count the written statements: {outcome} {body[:200]!r}")
            return None
        for binding in json.loads(body)["results"]["bindings"]:
            found, right = (int(binding[name]["value"]) for name in ("n", "right"))
            cells[binding["request"]["value"], k] = found if found == right else -1
    return cells


def updates(args, client):
    """Insert statements, and then replace those of one predicate at a time."""
    rounds = args.updates
    share = UPDATE_STATEMENTS // rounds
    insert, change = [], []
    for n in range(rounds):
        lines = (
            f'<{TEST_IRI}u{n}_{i // rounds}> <{TEST_IRI}old{i % rounds}> "value {i}" .'
            for i in range(UPDATE_STATEMENTS)
        )
        insert.append(client.send("update", f"INSERT DATA {{ {' '.join(lines)} }}"))
    before = stored_statements(client, "u", "old", rounds, share)
    for n in range(rounds):
        # Each predicate has the same number of statements.
        old, new = f"?s <{TEST_IRI}old{n}> ?o", f"?s <{TEST_IRI}new{n}> ?o"
        text = f"DELETE {{ {old} }} INSERT {{ {new} }} WHERE {{ {old} }}"
        change.append(client.send("update", text))
    for name, samples in (("insert", insert), ("change", change)):
        for _, outcome, body in samples:
            if outcome != "ok":
                print(f"  {name}: {outcome} {body[:200]!r}")
    after = [stored_statements(client, "u", name, rounds, share) for name in ("old", "new")]
    correct = None
    if None not in (before, *after):
        # Each request counts on its own, as a failed one can have any result, even later. But what
        # it has stored before the changes must be changed like all other statements.
        correct = True
        for n, k in itertools.product(range(rounds), repeat=2):
            is_stored = before[str(n), k] == share
            is_changed = after[0][str(n), k] == 0 and after[1][str(n), k] == share
            if insert[n][1] == "ok" and not is_stored:
                correct = False
            if change[k][1] == "ok" and is_stored and not is_changed:
                correct = False
    return {
        "INSERT DATA": summary([sample[:2] for sample in insert]),
        "DELETE/INSERT WHERE": summary([sample[:2] for sample in change]),
        "statements": UPDATE_STATEMENTS,
        "correct": correct,
    }


def measure(args, data, queries, inputs, answers):
    """All measurements on one new server."""
    token = secrets.token_urlsafe(32)
    config = {
        "bind": "0.0.0.0:8080",
        "redis_url": "redis://127.0.0.1:6379/",
        "users": {"bench": {"token_sha256": hashlib.sha256(token.encode()).hexdigest()}},
        "datasets": {GRAPH: {"graph": GRAPH, "read": ["bench"], "write": ["bench"]}},
        "query_timeout_ms": args.timeout * 1000,
        "max_concurrent_queries": 64,
        "max_request_bytes": 8 << 20,
        "allow_writes": True,
    }
    options = [
        *limits(args), "-v", f"{data.parent}:/in:ro", "-e", "BROWSER=0",
        "-e", "RDF_BULK_INSERT_ALLOWED_DIR=/in",
        "-e", f"VALKEY_ARGS={args.server_options}",
    ]  # fmt: skip
    with Server(args.image_id, options) as server:
        cli = lambda *command: server.run("redis-cli", "--raw", *command)
        server.wait(lambda: server.run("redis-cli", "ping", check=False) == "PONG", "Valkey")
        others = OtherPrograms(server)
        start = time.perf_counter()
        load = cli("RDF.BULK_INSERT", GRAPH, "/in/dataset.nt").splitlines()
        load_seconds = time.perf_counter() - start
        if load[0] != str(inputs["statements"]) or load[2] != "0":
            sys.exit(f"the import failed: {load}")
        print(f"  load: {load_seconds:.1f} s")
        write = f"umask 077; printf %s '{json.dumps(config)}' > /tmp/http.json"
        server.run("sh", "-c", write)
        docker("exec", "-d", server.name, "falkorsemantic-http", "/tmp/http.json")
        paths = {kind: f"/datasets/{GRAPH}/{path}" for kind, path in
                 (("query", "sparql"), ("update", "update"))}  # fmt: skip
        headers = {"Authorization": f"Bearer {token}"}
        client = Client(server.address, paths, headers, args.timeout)
        server.wait(lambda: client.count("?s ?p ?o") == inputs["statements"], "the HTTP server")

        result = {"load_seconds": round(load_seconds, 2), "memory_after_load": server.memory()}
        os.sched_setaffinity(0, args.client_cpus)
        result["one_client"], result["answers"] = one_client(args, client, queries, answers)
        print(f"  one client: done, {len(result['answers']['wrong'])} wrong answers")
        result["concurrent"] = []
        for readers, writers in [*((n, 0) for n in args.readers), (args.mixed_readers, 1)]:
            part, confirmed = concurrent(
                args, client, queries["explore"], answers, readers, writers
            )
            result["concurrent"].append(part)
            print(f"  {readers} readers, {writers} writers: {part['read']['per_second']}/s")
        stored = stored_statements(client, "w", "written", 5, WRITER_STATEMENTS // 5)
        part["write"]["correct"] = None
        if stored is not None:
            part["write"]["correct"] = all(
                stored[name, k] == WRITER_STATEMENTS // 5 for name in confirmed for k in range(5)
            )
        result["updates"] = updates(args, client)
        result["memory_at_end"] = server.memory()
        result["cpus_of_other_programs"] = others.cpus()
        settings = {}
        for name in ("appendonly", "appendfsync", "save", "maxmemory", "io-threads"):
            settings[name] = cli("CONFIG", "GET", name).partition("\n")[2]
        graph = {}
        for name in ("THREAD_COUNT", "OMP_THREAD_COUNT"):
            graph[name] = cli("GRAPH.CONFIG", "GET", name).partition("\n")[2]
        version = re.search(r"^valkey_version:(\S+)", cli("INFO", "server"), re.MULTILINE)
        modules = re.findall(r"name=(\w+),ver=(\d+)", cli("INFO", "modules"))
        software = {"valkey": version and version[1], "modules": dict(modules)}
    return result, {"server": settings, "graph": graph, "software": software}


def cpu_set(text):
    cpus = set()
    for part in text.split(","):
        first, _, last = part.partition("-")
        cpus.update(range(int(first), int(last or first) + 1))
    return cpus


def host():
    model = re.search(r"model name\s*: (.+)", pathlib.Path("/proc/cpuinfo").read_text())
    memory = os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES")
    return {
        "cpu": model[1] if model else platform.machine(),
        "cpus": os.cpu_count(),
        "memory": memory,
        "kernel": platform.release(),
        "docker": docker("version", "--format", "{{.Server.Version}}"),
    }


def all_answers(result):
    return [result["answers"], *(part["answers"] for part in result["concurrent"])]


def problems(result):
    """What makes the numbers of a run useless, or hides a defect"""
    # Many clients can get the same wrong answer.
    found = {wrong["query"]: wrong for part in all_answers(result) for wrong in part["wrong"]}
    found = [f"wrong answer: {wrong}" for wrong in found.values()]
    writes = [part["write"] for part in result["concurrent"] if "write" in part]
    for part in (*writes, result["updates"]):
        if part["correct"] is None:
            found.append("the written statements could not be checked")
        elif not part["correct"]:
            found.append("the statements of a confirmed write are wrong or missing")
    return found


def run(args):
    available = os.sched_getaffinity(0)
    args.client_cpus = available - cpu_set(args.server_cpus)
    if not cpu_set(args.server_cpus) <= available or not args.client_cpus:
        sys.exit(f"--server-cpus must leave some of the CPUs {sorted(available)} for the clients")
    if not pathlib.Path("/sys/fs/cgroup/cgroup.controllers").exists():
        sys.exit("this needs version 2 of Linux control groups")
    data, queries, inputs = prepare(args.scale)
    answers = read_json(HERE / f"answers-{args.scale}.json", {})
    if not answers:
        sys.exit(f"answers-{args.scale}.json is missing or empty. Run the command reference first")
    if not docker("image", "inspect", args.image, check=False):
        docker("pull", args.image)
    image = json.loads(docker("image", "inspect", args.image))[0]
    args.image_id = image["Id"]
    busy = os.getloadavg()[0]
    if busy > 0.1 * os.cpu_count():
        print(f"Warning: other programs use this machine (load {busy:.1f})")
    report = {
        "date": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
        "scale": args.scale,
        "inputs": inputs,
        "image": {"name": args.image, "id": image["Id"], "digests": image["RepoDigests"]},
        "host": {**host(), "load_before": round(busy, 2)},
        "settings": {
            "server_cpus": args.server_cpus,
            "client_cpus": sorted(args.client_cpus),
            "memory": args.memory,
            "server_options": args.server_options,
            "timeout_seconds": args.timeout,
            "seconds": args.seconds,
            "inputs": args.inputs,
            "rounds": args.rounds,
            "updates": args.updates,
            "query_seed": QUERY_SEED,
            "client_seed": CLIENT_SEED,
            "writer_statements": WRITER_STATEMENTS,
        },
        "runs": [],
    }
    for number in range(args.repeat):
        print(f"Run {number + 1} of {args.repeat}: {args.image}, {args.scale}")
        result, report["reported"] = measure(args, data, queries, inputs, answers)
        report["runs"].append(result)
        if result["cpus_of_other_programs"] > MOST_OTHER_CPUS:
            print(f"  Warning: other programs used {result['cpus_of_other_programs']} CPUs")
    name = re.sub(r"[^\w.-]+", "-", args.image.rpartition("/")[2])
    output = args.output or WORK / "results" / f"{name}-{args.scale}.json"
    write_json(output, report)
    show(report)
    print(f"\n{output}")
    found = [problem for result in report["runs"] for problem in problems(result)]
    if found:
        sys.exit("\n".join(["error: this version gives wrong results", *found]))


# --- Reports --------------------------------------------------------------------------------------


def query_order(item):
    return "EB".index(item[0][0]), int(item[0][1:])


def rows(result):
    """All numbers of one run: name, unit, and whether more is better"""
    yield "Load", "s", False, result["load_seconds"]
    for name, part in sorted(result["one_client"].items(), key=query_order):
        yield f"{name}, median", "ms", False, part.get("median_ms")
        yield f"{name}, p95", "ms", False, part.get("p95_ms")
    for part in result["concurrent"]:
        clients = f"{part['readers']} readers" + (", 1 writer" if part["writers"] else "")
        for kind in ("read", "write"):
            if kind in part:
                yield f"{clients}: {kind}s", "/s", True, part[kind]["per_second"]
                yield f"{clients}: {kind}s, p95", "ms", False, part[kind].get("p95_ms")
    for name in ("INSERT DATA", "DELETE/INSERT WHERE"):
        part = result["updates"][name]
        label = f"{name}, {result['updates']['statements']:,} statements"
        yield f"{label}, median", "ms", False, part.get("median_ms")
        yield f"{label}, p95", "ms", False, part.get("p95_ms")
    for name, label in (("memory_after_load", "after load"), ("memory_at_end", "at the end")):
        size = result[name]
        yield f"Memory {label}", "MB", False, size and size / 1e6


def table(report):
    """The median, the smallest and the largest value of all runs for each row"""
    values = collections.OrderedDict()
    for result in report["runs"]:
        for name, unit, more, value in rows(result):
            values.setdefault((name, unit, more), []).append(value)
    return {
        row: (statistics.median(all_), min(all_), max(all_)) if None not in all_ else None
        for row, all_ in values.items()
    }


def failures(report):
    """Timeouts and errors by what was measured"""
    found = collections.Counter()
    for result in report["runs"]:
        parts = list(result["one_client"].items())
        for part in result["concurrent"]:
            name = f"{part['readers']} readers, {part['writers']} writers"
            parts += [(name, part[kind]) for kind in ("read", "write") if kind in part]
        updates_ = result["updates"].items()
        parts += [(name, part) for name, part in updates_ if isinstance(part, dict)]
        for name, part in parts:
            for kind in ("timeouts", "errors"):
                found[f"{name}: {kind}"] += part[kind]
    return {name: count for name, count in found.items() if count}


def digits(value):
    return f"{value:,.0f}" if value >= 100 else f"{value:.1f}" if value >= 10 else f"{value:.2f}"


def show(report):
    settings, server = report["settings"], report["reported"]["server"]
    answers = [part for result in report["runs"] for part in all_answers(result)]
    print(f"\n{report['image']['name']}, {report['inputs']['statements']:,} statements")
    print(
        f"{report['host']['cpu']}, CPUs {settings['server_cpus']}, {settings['memory']} memory, "
        f"appendonly {server['appendonly']}, save \"{server['save']}\""
    )
    print(f"\n| | Median of {len(report['runs'])} runs | Range |\n|---|---:|---:|")
    for (name, unit, _), value in table(report).items():
        if value is None:
            print(f"| {name} | - | |")
        else:
            middle, least, most = map(digits, value)
            print(f"| {name} | {middle} {unit} | {least}–{most} |")
    wrong = {wrong["query"] for part in answers for wrong in part["wrong"]}
    print(
        f"\nAnswers: {sum(part['checked'] for part in answers):,} checked, "
        f"{sum(part['not_checked'] for part in answers):,} without a known answer, "
        f"{len(wrong)} queries with a wrong one. "
        f"Timeouts and errors: {failures(report) or 'none'}"
    )
    others = [result["cpus_of_other_programs"] for result in report["runs"]]
    print(f"CPUs that other programs used in each run: {', '.join(map(str, others))}")


def compare(args):
    """Two reports side by side, with the changes that are larger than the noise of the runs"""
    old, new = (json.loads(path.read_text()) for path in (args.old, args.new))
    for path, report in ((args.old, old), (args.new, new)):
        found = [problem for result in report["runs"] for problem in problems(result)]
        if found:
            sys.exit("\n".join([f"error: {path} has wrong results, so its times say nothing", *found]))
    for part in ("inputs", "settings", "host", "reported"):
        skip = {"load_before", "software"}
        before, after = ({k: v for k, v in r[part].items() if k not in skip} for r in (old, new))
        if before != after:
            changed = [k for k in {**before, **after} if before.get(k) != after.get(k)]
            print(f"Warning: the reports have different {part}: {', '.join(sorted(changed))}")
    enough = min(len(old["runs"]), len(new["runs"])) >= 3
    if not enough:
        print("Warning: changes are only marked if both reports have at least three runs")
    for report in (old, new):
        others = max(result["cpus_of_other_programs"] for result in report["runs"])
        if others > MOST_OTHER_CPUS:
            print(f"Warning: other programs used {others} CPUs, {report['image']['name']}")
    before, after = table(old), table(new)
    for path, missing in ((args.old, after.keys() - before), (args.new, before.keys() - after)):
        if missing:
            names = ", ".join(sorted(name for name, _, _ in missing))
            print(f"Warning: {path} does not have: {names}")
    print(f"| | {old['image']['name']} | {new['image']['name']} | Change |\n|---|---:|---:|---|")
    for row in {**before, **after}:
        name, unit, more = row
        base, value = before.get(row), after.get(row)
        if base is None or value is None:
            shown = [f"{digits(v[0])} {unit}" if v else "-" for v in (base, value)]
            print(f"| {name} | {shown[0]} | {shown[1]} | |")
            continue
        change = ""
        # Without any successful request, there is no percentage.
        percent = 100 * (value[0] / base[0] - 1) if base[0] else math.inf
        is_apart = base[2] < value[1] or value[2] < base[1]
        if enough and is_apart and abs(percent) >= LEAST_CHANGE:
            better = (value[0] > base[0]) == more
            change = f"{percent:+.0f} %, " if base[0] else ""
            change += "better" if better else "worse"
        print(f"| {name} | {digits(base[0])} {unit} | {digits(value[0])} {unit} | {change} |")
    for report in (old, new):
        print(f"\n{report['image']['name']}: timeouts and errors: {failures(report) or 'none'}")


def positive(text):
    if int(text) < 1:
        raise argparse.ArgumentTypeError("must be at least 1")
    return int(text)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    formatter = {"formatter_class": argparse.ArgumentDefaultsHelpFormatter}

    part = commands.add_parser("run", help="measure an image", **formatter)
    part.set_defaults(action=run)
    part.add_argument("image", help="such as falkordb/falkorsemantic:0.2.1")
    part.add_argument("--scale", choices=SCALES, default="1m")
    part.add_argument("--repeat", type=positive, default=3, help="runs, each on a new server")
    part.add_argument("--server-cpus", default="0-7", help="the clients use all others")
    part.add_argument("--memory", default="8g", help="limit of the container")
    part.add_argument(
        "--server-options", default="--appendonly no", help="options of Valkey, such as durability"
    )
    part.add_argument("--timeout", type=positive, default=30, help="seconds for each request")
    part.add_argument(
        "--seconds", type=positive, default=10, help="duration of each concurrent test"
    )
    part.add_argument("--readers", type=positive, nargs="+", default=[1, 8, 32])
    part.add_argument(
        "--mixed-readers", type=positive, default=8, help="readers next to the writer"
    )
    part.add_argument("--inputs", type=positive, default=10, help="different queries of each type")
    part.add_argument(
        "--rounds", type=positive, default=5, help="requests for each query, one client"
    )
    part.add_argument("--updates", type=positive, default=10, help="number of large updates")
    part.add_argument("--output", type=pathlib.Path, help="the report, as JSON")

    part = commands.add_parser("show", help="print a report as a table", **formatter)
    part.add_argument("report", type=pathlib.Path)
    part.set_defaults(action=lambda args: show(json.loads(args.report.read_text())))

    part = commands.add_parser("compare", help="compare two reports", **formatter)
    part.add_argument("old", type=pathlib.Path)
    part.add_argument("new", type=pathlib.Path)
    part.set_defaults(action=compare)

    part = commands.add_parser("reference", help="get correct answers from Oxigraph", **formatter)
    part.set_defaults(action=reference)
    part.add_argument("--scale", choices=SCALES, default="1m")
    part.add_argument("--timeout", type=positive, default=120)

    args = parser.parse_args()
    if UPDATE_STATEMENTS % getattr(args, "updates", 1):
        parser.error(f"--updates must be a divisor of {UPDATE_STATEMENTS}")
    # Remove the containers when this program is stopped.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit("stopped"))
    args.action(args)


if __name__ == "__main__":
    main()
