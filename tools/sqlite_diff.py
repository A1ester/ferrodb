"""Seeded CLI and snapshot comparisons against the standard SQLite driver."""

import argparse
from contextlib import closing, contextmanager
import http.client
import json
import os
from pathlib import Path
from queue import Queue
import random
import re
import sqlite3
import subprocess
import tempfile
from threading import Thread

ROOT = Path(__file__).resolve().parents[1]
SUFFIX = ".exe" if os.name == "nt" else ""
SUMMARY = re.compile(r"^\w+  rows=(\d+)  affected=\d+  scanned=\d+  reads=")


def serial_workload(seed, rounds):
    """Generate one total order per SELECT, including ties and NULLs."""
    rng = random.Random(seed)

    def number():
        return rng.choice(["NULL", *range(-4, 6)])

    def tag():
        return rng.choice(["NULL", "'p'", "'pabc'", "'z'", "'w'"])

    for table, size in (("a", 245), ("b", 80), ("c", 18)):
        yield f"CREATE TABLE {table} (id INT PRIMARY KEY, grp INT, val INT, tag TEXT)"
        values = ",".join(f"({i},{number()},{number()},{tag()})" for i in range(size))
        yield f"INSERT INTO {table} VALUES {values}"
        yield f"CREATE INDEX {table}_pair ON {table}(grp,val)"
        yield f"CREATE INDEX {table}_tag ON {table}(tag)"
    for step in range(rounds):
        if step % 3 == 0:
            yield "BEGIN"
        lo, hi = rng.randint(-5, 0), rng.randint(1, 6)
        yield f"UPDATE a SET val={number()},tag={tag()} WHERE grp={number()}"
        yield f"UPDATE a SET id={-100-step} WHERE id={step}"
        for term in ["grp IS NULL", "grp IS NOT NULL", f"grp={number()}",
                     f"grp>={lo} AND grp<{hi}", "tag>='p' AND tag<'z'"]:
            yield (f"SELECT id,grp,val,tag FROM a WHERE {term} AND NOT "
                   f"(val>={hi} OR val IS NULL) ORDER BY id LIMIT 23")
            yield (f"SELECT id,grp,val FROM a WHERE {term} AND val <= {hi} "
                   f"AND val>{lo} ORDER BY val DESC,id")
            yield (f"SELECT tag,COUNT(*),COUNT(val),SUM(val),MIN(val),MAX(val) "
                   f"FROM a WHERE {term} GROUP BY tag HAVING COUNT(*)>1 ORDER BY SUM(val),tag")
        for kind in ["INNER", "LEFT"]:
            yield (f"SELECT a.id,b.id,c.id FROM a {kind} JOIN b ON a.grp=b.grp "
                   "AND a.val > b.val LEFT JOIN c ON c.tag=b.tag "
                   f"WHERE b.val IS NULL OR a.val={number()} ORDER BY a.id,b.id,c.id LIMIT 30")
            yield (f"SELECT a.tag,b.grp,COUNT(*),COUNT(b.val),SUM(a.val) FROM a {kind} JOIN b "
                   f"ON a.grp=b.grp AND a.tag=b.tag WHERE a.val>{lo} GROUP BY a.tag,b.grp "
                   "HAVING COUNT(b.id)>=1 ORDER BY a.tag,b.grp")
        if step % 3 == 2:
            yield "COMMIT" if step % 2 else "ROLLBACK"
    if rounds % 3:
        yield "ROLLBACK"


    #Exercise DDL and defaults on the same file as the random workload.
    yield "CREATE TABLE groups5(id INT PRIMARY KEY, name TEXT UNIQUE)"
    yield "INSERT INTO groups5 VALUES(1,'A'),(2,'B')"
    yield ("CREATE TABLE orders5(id INT PRIMARY KEY, code TEXT UNIQUE, "
           "parent INT REFERENCES groups5(id), qty INT NOT NULL DEFAULT 3 CHECK(qty>=0))")
    yield "INSERT INTO orders5(id,code,parent) VALUES(1,'p',1),(2,'q',2),(3,NULL,NULL)"
    yield "ALTER TABLE orders5 ADD COLUMN note TEXT DEFAULT 'ok'"
    yield "SELECT * FROM orders5 ORDER BY id"
    yield "BEGIN"
    yield "UPDATE orders5 SET qty=qty*3-1 WHERE id IN (1,2)"
    yield "SELECT id,qty,note||'!' FROM orders5 ORDER BY id"
    yield "ROLLBACK"
    yield "ALTER TABLE orders5 RENAME COLUMN note TO title"
    yield "SELECT * FROM orders5 ORDER BY id"
    yield "ALTER TABLE orders5 DROP COLUMN title"
    yield "ALTER TABLE orders5 RENAME TO sales5"
    yield "SELECT * FROM sales5 ORDER BY id"
    for _ in range(rounds):
        lo, hi = rng.randint(-6, 0), rng.randint(1, 5)
        yield (f"SELECT DISTINCT grp, tag FROM a WHERE val BETWEEN {lo} AND {hi} "
               "ORDER BY grp,tag LIMIT 9 OFFSET 2")
        yield (f"SELECT id, (val+2)*3, val%3, val/2, tag||'!' FROM a WHERE grp IN "
               f"({lo},{hi},NULL) ORDER BY id")
        yield (f"SELECT id,CASE WHEN grp>{lo} THEN 'high' WHEN grp IS NULL THEN 'empty' "
               "ELSE 'low' END FROM a WHERE tag LIKE 'p%' ORDER BY id LIMIT 11 OFFSET 3")
        yield (f"WITH q AS (SELECT id,grp FROM a WHERE val<{hi}) SELECT grp,COUNT(*) "
               "FROM q GROUP BY grp ORDER BY grp")
        yield (f"SELECT id FROM a WHERE val=(SELECT MAX(val) FROM b WHERE grp>={lo}) ORDER BY id")
        yield "SELECT id FROM a WHERE val NOT IN (1,NULL,2) OR tag NOT LIKE '_a%' ORDER BY id LIMIT 21"
        yield (f"SELECT id FROM a WHERE grp NOT BETWEEN {lo} AND {hi} AND val IN "
               "(SELECT val FROM b WHERE id<9) ORDER BY id LIMIT 19")


def equal(sql, actual, expected):
    if actual == expected:
        return
    i = next((j for j, pair in enumerate(zip(actual, expected)) if pair[0] != pair[1]),
             min(len(actual), len(expected)))
    raise AssertionError(f"{sql}\nrow {i}: FerroDB {actual[i:i+1]!r}, SQLite {expected[i:i+1]!r}")


def serial(exe, workdir, seed, rounds):
    statements = list(serial_workload(seed, rounds))
    output = subprocess.run(
        [exe, "--cli", "--db", workdir / "serial.db", "--cache", "3", "--order", "5", "--work-mem", "65536"],
        input=";\n".join(statements) + ";\n", capture_output=True, encoding="utf8", timeout=300,
    )
    if output.returncode:
        raise RuntimeError(output.stderr)
    buffer = []
    index = queries = rows = 0
    with closing(sqlite3.connect(":memory:", isolation_level=None)) as ref:
        ref.execute("PRAGMA foreign_keys=ON")
        for line in output.stdout.splitlines():
            match = SUMMARY.match(line)
            if not match:
                buffer.append(line)
                continue
            sql = statements[index]
            cursor = ref.execute(sql)
            if cursor.description:
                #The generated text domain excludes "null", newlines and the display separator.
                expected = [" | ".join("null" if v is None else str(v) for v in row)
                            for row in cursor]
                if not buffer or int(match[1]) != len(buffer) - 1:
                    raise ValueError(f"invalid CLI row count: {sql}")
                equal(sql, buffer[1:], expected)
                rows += len(expected)
                queries += 1
            elif buffer:
                raise ValueError(f"unexpected output: {buffer}")
            index += 1
            buffer.clear()
    if index != len(statements) or buffer:
        raise ValueError(f"expected {len(statements)} statements, got {index}")
    return {"statements": index, "queries": queries, "rows": rows}


@contextmanager
def studio(exe, workdir):
    #Use an ephemeral port and an isolated file, never an existing Studio session.
    with subprocess.Popen(
        [exe, "--no-browser", "--port", "0", "--db", workdir / "sessions.db", "--cache", "3"],
        stdout=subprocess.PIPE, encoding="utf8",
    ) as process:
        try:
            log = Queue()
            Thread(target=lambda: log.put(process.stdout.readline()), daemon=True).start()
            line = log.get(timeout=20)
            match = re.search(r"http://127\.0\.0\.1:(\d+)", line)
            if not match:
                raise RuntimeError(f"could not detect Studio port: {line}")
            yield int(match[1])
        finally:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()


def post(port, actor, sql):
    with closing(http.client.HTTPConnection("127.0.0.1", port, timeout=15)) as conn:
        conn.request("POST", "/api/query", json.dumps({"sql": sql}),
                     {"Content-Type": "application/json", "X-Ferro-Session": actor})
        response = conn.getresponse()
        payload = json.loads(response.read())
        if response.status != 200:
            raise ValueError(f"{actor}: {sql}\n{response.status} {payload!r}")
        return payload["results"][0]["rows"]


def snapshot_workload(seed, rounds):
    rng = random.Random(seed)
    yield "w", "CREATE TABLE items (id INT PRIMARY KEY, grp INT, price INT)"
    values = ",".join(f"({i},{i%5},{i})" for i in range(50))
    yield "w", f"INSERT INTO items VALUES {values}"
    yield "w", "CREATE INDEX by_group ON items(grp,price)"
    for step in range(rounds):
        key = rng.randrange(50)
        price = rng.choice(["NULL", *range(-20, 20)])
        read = f"SELECT id,price FROM items WHERE grp={key%5} ORDER BY id"
        groups = "SELECT grp,COUNT(*),COUNT(price),SUM(price) FROM items GROUP BY grp ORDER BY grp"
        yield "r", "BEGIN"
        #SQLite defers its snapshot until the first read.
        yield "r", read
        yield "w", "BEGIN"
        yield "w", f"UPDATE items SET price={price} WHERE id={key}"
        yield "w", f"INSERT INTO items VALUES ({step+100},{key%5},{step})"
        yield "w", read
        yield "r", read
        yield "r", groups
        yield "w", "ROLLBACK" if step % 3 == 2 else "COMMIT"
        yield "w", read
        yield "r", read
        yield "r", groups
        yield "r", "COMMIT"
        yield "r", read
        yield "r", groups


def snapshots(exe, workdir, seed, rounds):
    ref = workdir / "reference.db"
    count = queries = rows = 0
    with (closing(sqlite3.connect(ref, isolation_level=None)) as writer,
          closing(sqlite3.connect(ref, isolation_level=None)) as reader,
          studio(exe, workdir) as port):
        if writer.execute("PRAGMA journal_mode=WAL").fetchone()[0] != "wal":
            raise RuntimeError("SQLite WAL unavailable")
        for actor, sql in snapshot_workload(seed, rounds):
            cursor = (writer if actor == "w" else reader).execute(sql)
            actual = post(port, actor, sql)
            expected = [list(row) for row in cursor]
            equal(f"{actor}: {sql}", actual, expected)
            count += 1
            queries += int(cursor.description is not None)
            rows += len(expected)
    return {"statements": count, "queries": queries, "rows": rows}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, default=ROOT / "target/release" / ("ferrodb" + SUFFIX))
    parser.add_argument("--seed", type=int, default=987654)
    parser.add_argument("--rounds", type=int, default=18)
    parser.add_argument("--cli-only", action="store_true")
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    exe = args.exe.resolve(strict=True)
    report = {"sqlite": sqlite3.sqlite_version, "seed": args.seed, "rounds": args.rounds}
    with tempfile.TemporaryDirectory(dir=ROOT / "target" if os.name == "nt" else None) as tmp:
        report["cli"] = serial(exe, Path(tmp), args.seed, args.rounds)
        if not args.cli_only:
            report["sessions"] = snapshots(exe, Path(tmp), args.seed, args.rounds)
    print(json.dumps(report))


if __name__ == "__main__":
    main()
