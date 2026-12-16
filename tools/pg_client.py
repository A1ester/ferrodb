"""Optional loopback smoke test, SQLite comparison and client-side timings.

Requires Python 3.10+ and psycopg2. Run against a local release binary only.
"""
import argparse
from contextlib import closing, contextmanager
import http.client
import json
import math
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import tempfile
from time import perf_counter_ns

import psycopg2

from sqlite_diff import ROOT, SUFFIX, equal, post, serial_workload


@contextmanager
def instance(exe, database):
    with subprocess.Popen(
        [exe, "--db", database, "--no-browser", "--port", "0", "--pg-port", "0",
         "--order", "64", "--cache", "64"],
        stdout=subprocess.PIPE, encoding="utf8",
    ) as process:
        try:
            url = process.stdout.readline()
            http = int(re.search(r"http://127\.0\.0\.1:(\d+)", url)[1])
            process.stdout.readline()
            process.stdout.readline()
            server = process.stdout.readline()
            pg = int(re.search(r"127\.0\.0\.1:(\d+)", server)[1])
            yield http, pg
        finally:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()


def connect(port):
    client = psycopg2.connect(
        host="127.0.0.1", port=port, user="local", dbname="ferrodb",
        connect_timeout=5, sslmode="prefer", gssencmode="disable",
    )
    client.autocommit = True
    return client


def smoke(http, pg, cur):
    cur.execute("CREATE TABLE stock (id INT PRIMARY KEY, item TEXT UNIQUE, cost FLOAT)")
    cur.execute("INSERT INTO stock VALUES (%s,%s,%s)", (1, "Bob's tea", 4.5))
    cur.execute("SELECT column_name FROM information_schema.columns "
                "WHERE table_name='stock' ORDER BY ordinal_position")
    equal("schema", cur.fetchall(), [("id",), ("item",), ("cost",)])
    read = "SELECT id,item,cost FROM stock ORDER BY id"
    post(http, "observer", "BEGIN")
    cur.execute("BEGIN")
    cur.execute("UPDATE stock SET cost=7 WHERE id=1")
    equal("uncommitted", post(http, "observer", read), [[1, "Bob's tea", 4.5]])
    cur.execute("COMMIT")
    equal("snapshot", post(http, "observer", read), [[1, "Bob's tea", 4.5]])
    post(http, "observer", "COMMIT")
    equal("published", post(http, "observer", read), [[1, "Bob's tea", 7.0]])
    post(http, "observer", "INSERT INTO stock VALUES(2,'coffee',NULL)")
    with closing(connect(pg)) as extra, extra.cursor() as other:
        other.execute("BEGIN")
        other.execute("DELETE FROM stock WHERE id=1")
        with closing(http_client(http)) as client:
            client.request("GET", "/api/wal")
            clients = json.loads(client.getresponse().read())["pgwire"]["clients"]
            if clients != 2:
                raise AssertionError(f"unexpected live client count {clients}")
    cur.execute(read)
    equal("disconnect", cur.fetchall(), [(1, "Bob's tea", 7.0), (2, "coffee", None)])


def http_client(port):
    return http.client.HTTPConnection("127.0.0.1", port, timeout=5)


def differential(cur, seed, rounds):
    queries = rows = 0
    with closing(sqlite3.connect(":memory:", isolation_level=None)) as ref:
        ref.execute("PRAGMA foreign_keys=ON")
        for sql in serial_workload(seed, rounds):
            expected = ref.execute(sql)
            try:
                cur.execute(sql)
                if expected.description:
                    values = expected.fetchall()
                    equal(sql, cur.fetchall(), values)
                    queries += 1
                    rows += len(values)
            except psycopg2.Error as exc:
                raise ValueError(f"{sql}: {exc}") from exc
    return {"sqlite": sqlite3.sqlite_version, "queries": queries, "rows": rows}


def timings(cur, sample_count):
    cur.execute("CREATE TABLE probe (id INT PRIMARY KEY, label TEXT)")
    cur.execute("BEGIN")
    for start in range(0, 10000, 500):
        batch = ",".join(f"({i},'r{i}')" for i in range(start, start + 500))
        cur.execute("INSERT INTO probe VALUES " + batch)
    cur.execute("COMMIT")
    cur.execute("CHECKPOINT")
    summary = {}
    for n in (1, 100):
        us = []
        for i in range(50 + sample_count):
            key = (37 * i) % (10001 - n)
            sql = ("SELECT id,label FROM probe WHERE id=%s" if n == 1 else
                   "SELECT id,label FROM probe WHERE id>=%s ORDER BY id LIMIT 100")
            begin = perf_counter_ns()
            cur.execute(sql, (key,))
            result = cur.fetchall()
            elapsed = (perf_counter_ns() - begin) / 1000
            equal(sql, result, [(j, f"r{j}") for j in range(key, key + n)])
            if i >= 50:
                us.append(elapsed)
        us.sort()
        summary[n] = [us[math.ceil(sample_count * q) - 1] for q in (.5, .95)]
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, default=ROOT / "target/release" / ("ferrodb" + SUFFIX))
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--seed", type=int, default=987654)
    parser.add_argument("--samples", type=int, default=500)
    parser.add_argument("--psql", type=Path)
    args = parser.parse_args()
    report = {"driver": psycopg2.__version__, "libpq": psycopg2.extensions.libpq_version(),
              "seed": args.seed, "rounds": args.rounds, "samples": args.samples}
    with tempfile.TemporaryDirectory(dir=ROOT / "target" if os.name == "nt" else None) as tmp:
        db = Path(tmp) / "client.db"
        with instance(args.exe.resolve(), db) as (http, pg), closing(connect(pg)) as conn, conn.cursor() as cur:
            smoke(http, pg, cur)
            if args.psql:
                result = subprocess.run(
                    [args.psql, "-X", "-h", "127.0.0.1", "-p", str(pg), "-U", "local",
                     "-d", "ferrodb", "-v", "ON_ERROR_STOP=1", "-At", "-c", r"\dt",
                     "-c", "SELECT item FROM stock WHERE id=2",
                     "-c", "SELECT column_name,data_type FROM information_schema.columns "
                           "WHERE table_name='stock' ORDER BY ordinal_position",
                     "-c", "BEGIN; CREATE TABLE private_test(id INT PRIMARY KEY); "
                           "INSERT INTO private_test VALUES(42);",
                     "-c", "SELECT id FROM private_test", "-c", "ROLLBACK"],
                    timeout=15, check=False, capture_output=True, encoding="utf8",
                )
                if result.returncode:
                    raise RuntimeError(result.stderr)
                if not all(v in result.stdout.splitlines() for v in
                           ["public|stock|table|local", "coffee", "cost|double precision", "42"]):
                    raise AssertionError(result.stdout)
                report["psql"] = result.stdout.strip().splitlines()
            report["diff"] = differential(cur, args.seed, args.rounds)
            report["p50_p95_us"] = timings(cur, args.samples)
            cur.execute("INSERT INTO stock VALUES(3,'water',1.25)")
            cur.execute("BEGIN")
            cur.execute("UPDATE stock SET cost=42 WHERE id=3")
        with instance(args.exe.resolve(), db) as (_, pg), closing(connect(pg)) as conn, conn.cursor() as cur:
            cur.execute("SELECT item,cost FROM stock WHERE id=3")
            equal("restart", cur.fetchall(), [("water", 1.25)])
    print(json.dumps(report))


if __name__ == "__main__":
    main()
