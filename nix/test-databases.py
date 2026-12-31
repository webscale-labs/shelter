"""An app for the tests of stored data. At its start it checks what SQLite and PostgreSQL kept in /data, and says so.
Then it commits numbers to both, and prints each one once it is confirmed."""

import http.server
import os
import pathlib
import sqlite3
import subprocess
import threading
import time

import psycopg2

PG = "/data/pg"
said = threading.Lock()


def say(text):
    with said:
        print(text, flush=True)


def open_sqlite():
    db = sqlite3.connect("/data/app.db", isolation_level=None, check_same_thread=False)
    db.execute("PRAGMA journal_mode = WAL")
    db.execute("PRAGMA synchronous = FULL")
    db.execute("CREATE TABLE IF NOT EXISTS numbers (n INTEGER PRIMARY KEY, text TEXT)")
    fine = db.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
    return db, db.cursor(), "INSERT INTO numbers VALUES (?, ?)", fine


def open_postgres():
    if not pathlib.Path(PG, "PG_VERSION").exists():
        # A first start that was cut off leaves a part of it.
        subprocess.run(["rm", "-rf", PG], check=True)
        subprocess.run(["initdb", "-D", PG + ".new", "-A", "trust", "--no-locale", "-E", "UTF8"], check=True,
                       stdout=subprocess.DEVNULL)
        os.rename(PG + ".new", PG)
    # Only one machine has the disk, so nobody runs with this. Its number may be that of another process now.
    pathlib.Path(PG, "postmaster.pid").unlink(missing_ok=True)
    subprocess.run(["pg_ctl", "-D", PG, "-w", "-l", "/tmp/pg.log", "-o", "-c listen_addresses= -k /tmp", "start"],
                   check=True, stdout=subprocess.DEVNULL)
    db = psycopg2.connect(host="/tmp", dbname="postgres")
    db.autocommit = True
    cursor = db.cursor()
    cursor.execute("CREATE TABLE IF NOT EXISTS numbers (n BIGINT PRIMARY KEY, text TEXT)")
    cursor.execute("CREATE EXTENSION IF NOT EXISTS amcheck")
    cursor.execute("SELECT bt_index_check('numbers_pkey', true)")
    cursor.execute("SELECT count(*) FROM verify_heapam('numbers')")
    fine = cursor.fetchone() == (0,)
    return db, cursor, "INSERT INTO numbers VALUES (%s, %s)", fine


def work(name, cursor, insert, last):
    while True:
        last += 1
        cursor.execute(insert, (last, "x" * 200))
        say(f"{name} {last}")


class Answer(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"runs\n")

    def log_message(self, *_):
        pass


def main():
    os.umask(0o077)
    subprocess.run(["rm", "-rf", PG + ".new"], check=True)
    started = time.monotonic()
    threads = []
    for name, opened in [("sqlite", open_sqlite), ("postgres", open_postgres)]:
        db, cursor, insert, fine = opened()
        cursor.execute("SELECT coalesce(max(n), 0), count(*) FROM numbers")
        last, count = cursor.fetchone()
        whole = "whole" if fine and last == count else "broken"
        say(f"kept {name} {last} {whole}")
        threads.append((db, threading.Thread(target=work, args=(name, cursor, insert, last), daemon=True)))
    say(f"opened {time.monotonic() - started:.2f}")
    for _, thread in threads:
        thread.start()
    port = int(os.environ["PORT"])
    http.server.ThreadingHTTPServer(("127.0.0.1", port), Answer).serve_forever()


main()
