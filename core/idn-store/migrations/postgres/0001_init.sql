-- IDN's store (idn-store) in Postgres, version 1 (spec/extensions/idn-store.md).
--
-- Run in the tenant's schema, which the application makes and names:
--
--   CREATE SCHEMA IF NOT EXISTS tenant_a;
--   SET search_path TO tenant_a;
--   \i 0001_init.sql
--
-- or let the program run it at its start (IDN_STORE_MIGRATE=on for one that takes its
-- store from the environment). Idempotent: running it again changes nothing. Names are
-- unqualified, so the search_path picks the schema. A program with several stores (a Site
-- Manager's own, its Voice's, its MQTT broker's) has a schema for each, and each gets
-- this file.

-- Every table of the store, by name: a key's bytes and a value's bytes.
-- Keys are ordered as bytes (integers big-endian, text as UTF-8), so a range of keys is
-- the primary key's index in order. "C" collation on the table name: compared as bytes,
-- whatever the database's locale.
CREATE TABLE IF NOT EXISTS kv (
    tbl text COLLATE "C" NOT NULL,
    k   bytea NOT NULL,
    v   bytea NOT NULL,
    PRIMARY KEY (tbl, k)
);

-- The program's state folder's files (a Site Manager's CA folder, settings, kept
-- releases), by their path under it with `/` between folders.
CREATE TABLE IF NOT EXISTS files (
    path       text COLLATE "C" PRIMARY KEY,
    data       bytea NOT NULL,
    sha256     bytea NOT NULL,
    mode       integer NOT NULL,
    updated_ms bigint NOT NULL
);

-- The store's own values:
--   schema_version  this file's version (a program refuses a newer one)
--   files_seeded    the state folder's files were sent once (from then on the database
--                   has them)
--   restored        set by the application after it put a backup back; the program
--                   takes it at its next start (the folder's files from the database; a
--                   Site Manager also takes a new stream id and voids unused tokens)
CREATE TABLE IF NOT EXISTS meta (
    key   text PRIMARY KEY,
    value text NOT NULL
);

INSERT INTO meta (key, value) VALUES ('schema_version', '1')
    ON CONFLICT (key) DO NOTHING;
