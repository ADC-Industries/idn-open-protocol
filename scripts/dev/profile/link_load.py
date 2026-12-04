#!/usr/bin/env python3
"""Load on the Site Manager's link for round7.sh, from fake machines (idn-fake-machine).

  link_load.py RATE SECONDS DIR...
      each machine (DIR/in: the FIFO its stdin reads, DIR/out: its stdout's file) is
      sent RATE messages a second (`batch.ticket`, about 300 bytes) for SECONDS; the last
      line: how many were written and how many the machines reported sent.
  link_load.py --make-db FILE ROWS
      a SQLite database with a `loads` table of ROWS rows (the SQL module's load)."""

import json
import random
import sqlite3
import sys
import threading
import time


def make_db(path, rows):
    c = sqlite3.connect(path)
    c.execute("DROP TABLE IF EXISTS loads")
    c.execute("CREATE TABLE loads (id INTEGER, modified TEXT, truck TEXT, tons REAL, note TEXT)")
    c.executemany(
        "INSERT INTO loads VALUES (?,?,?,?,?)",
        [(i, "2026-11-07 06:%02d:00" % (i % 60), "T%d" % (i % 40),
          round(random.uniform(5, 12), 2), None) for i in range(rows)])
    c.commit()


def sent(d):
    try:
        with open(f"{d}/out") as f:
            return sum(1 for line in f if '"event":"sent"' in line.replace(" ", ""))
    except OSError:
        return 0


def machine(d, rate, seconds, results):
    before = sent(d)
    written = 0
    start = time.monotonic()
    with open(f"{d}/in", "w", buffering=1) as fifo:
        while time.monotonic() - start < seconds:
            fifo.write(json.dumps({"send": {"type": "batch.ticket", "payload": {
                "ticket": written, "plant": "P7", "truck": f"T{written % 40}", "mix": "C30/37",
                "tons": round(random.uniform(5, 12), 2), "water_l": 412.5, "cement_kg": 1630,
                "aggregate_kg": 9120, "admix_ml": 870, "operator": "night shift",
                "started": "2026-11-07T06:10:00Z", "ended": "2026-11-07T06:14:12Z"}}}) + "\n")
            written += 1
            time.sleep(max(0.0, start + written / rate - time.monotonic()))
    time.sleep(3)
    results.append((written, sent(d) - before))


def main():
    a = sys.argv[1:]
    if a[:1] == ["--make-db"]:
        make_db(a[1], int(a[2]))
        return
    rate, seconds = float(a[0]), float(a[1])
    results = []
    threads = [threading.Thread(target=machine, args=(d, rate, seconds, results)) for d in a[2:]]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    written = sum(r[0] for r in results)
    taken = sum(r[1] for r in results)
    print(f"written {written} in {seconds:.0f} s ({written / seconds:.0f}/s) to {len(results)}"
          f" machines, reported sent {taken}")


if __name__ == "__main__":
    main()
