use super::engine::Ran;
use super::*;
use serde_json::json;

/// Collects what the module sends; `fail_after` makes the outbox refuse from then on.
#[derive(Default)]
struct List {
    sent: Mutex<Vec<(String, Json)>>,
    values: Mutex<Vec<Value>>,
    fail_after: Mutex<Option<usize>>,
}

impl Out for List {
    fn send(&self, kind: &str, payload: Vec<u8>) -> io::Result<String> {
        let mut s = self.sent.lock_ok();
        if let Some(n) = *self.fail_after.lock_ok()
            && s.len() >= n
        {
            return Err(io::Error::other("full"));
        }
        s.push((kind.into(), serde_json::from_slice(&payload).unwrap()));
        Ok("id".into())
    }
    fn send_values(&self, values: &[Value]) -> io::Result<String> {
        self.values.lock_ok().extend_from_slice(values);
        Ok("id".into())
    }
}

type Answer = Box<dyn Fn(&Job) -> Result<Table, Fail> + Send + Sync>;

/// Answers each job from a function of its parameters; remembers the jobs.
struct Fake {
    answer: Answer,
    jobs: Mutex<Vec<(Lane, Job)>>,
}

impl Run for Fake {
    fn run(&self, _c: &str, lane: Lane, job: &Job) -> Result<Table, Fail> {
        self.jobs.lock_ok().push((lane, job.clone()));
        (self.answer)(job)
    }
}

fn fake(f: impl Fn(&Job) -> Result<Table, Fail> + Send + Sync + 'static) -> Arc<Fake> {
    Arc::new(Fake {
        answer: Box::new(f),
        jobs: Mutex::new(Vec::new()),
    })
}

fn table(cols: &[&str], rows: Vec<Vec<Json>>) -> Table {
    Table {
        columns: cols.iter().map(|c| c.to_string()).collect(),
        rows,
        warnings: vec![],
        ..Default::default()
    }
}

fn cfg(toml_text: &str) -> SqlConfig {
    #[derive(Deserialize)]
    struct W {
        sql: SqlConfig,
    }
    toml::from_str::<W>(toml_text).unwrap().sql
}

const CONN: &str = r#"
[sql]
zone = "America/New_York"
[[sql.connection]]
name = "batch"
driver = "ODBC Driver 17 for SQL Server"
server = "localhost\\SQLEXPRESS"
database = "Batch"
as = "user"
"#;

fn tmp(name: &str) -> idn_common::testing::TempDir {
    idn_common::testing::TempDir::new(&format!("sql-{name}"))
}

fn engine(c: SqlConfig, run: Arc<Fake>, out: Arc<List>, dir: &Path) -> Arc<Engine> {
    Engine::new(c, Arc::new(BTreeMap::new()), run, out, dir.to_path_buf())
}

#[test]
fn only_one_reading_statement_passes() {
    for ok in [
        "SELECT a FROM t",
        "  -- a note\n select a, 'DELETE' AS x FROM [Update] WHERE b = ?",
        "WITH x AS (SELECT 1 AS n) SELECT n FROM x;",
        "SELECT \"Insert\" FROM t /* drop table t */",
        "SELECT a FROM t WHERE s = 'it''s; DROP TABLE t'",
        "SELECT REPLACE(name, 'x', 'y') AS load, copy, lock FROM loads",
    ] {
        assert_eq!(read_only(ok, Dialect::Mssql), Ok(()), "{ok}");
    }
    for bad in [
        "UPDATE t SET a = 1",
        "SELECT 1; DELETE FROM t",
        "WITH x AS (SELECT 1 AS n) DELETE FROM t",
        "SELECT * INTO copy FROM t",
        "SELECT * FROM OPENROWSET('x', 'y', 'z')",
        "EXEC sp_who",
        "SELECT 1 WAITFOR DELAY '00:10'",
        "select xp_cmdshell('dir')",
        "",
        // MySQL's dialect.
        "SELECT * FROM t /*! INTO OUTFILE '/x' */",
        "SELECT 1 # '\n; DELETE FROM t; -- '",
        "SELECT 'a\\' ; DELETE FROM t; -- '",
    ] {
        for d in DIALECTS {
            assert!(read_only(bad, d).is_err(), "{d:?}: {bad}");
        }
    }
}

const DIALECTS: [Dialect; 4] = [
    Dialect::Mssql,
    Dialect::Postgres,
    Dialect::Mysql,
    Dialect::Other,
];

/// Statements hidden in what one server takes for a comment or a string and another runs:
/// refused for the server that runs them, and where the server isn't known.
#[test]
fn a_statement_hidden_in_a_comment_or_a_string_is_found() {
    use Dialect::{Mssql, Mysql, Other, Postgres};
    let hidden: &[(Dialect, &str)] = &[
        // Comments in comments.
        (Mssql, "SELECT 1 /* /* */ ' */; COMMIT; DELETE FROM t; --'"),
        (
            Postgres,
            "SELECT 1 /* /* */ ' */; COMMIT; DELETE FROM t; --'",
        ),
        (Mysql, "SELECT 1 /* /* */; COMMIT; DELETE FROM t; -- */ */"),
        // Dollar quotes, with and without a tag, and what only looks like one.
        (
            Postgres,
            "SELECT $$'$$; COMMIT; DELETE FROM t; SELECT $$'$$",
        ),
        (
            Postgres,
            "SELECT $a$'$$ $a$; COMMIT; DELETE FROM t; SELECT $$'$$",
        ),
        (
            Postgres,
            "SELECT 1 AS a$$; COMMIT; DELETE FROM t; SELECT 1 AS b$$",
        ),
        (
            Postgres,
            "SELECT 1 AS \u{20ac}$$; COMMIT; DELETE FROM t; SELECT 1 AS b$$",
        ),
        (
            Postgres,
            "SELECT 1e5$$'$$; COMMIT; DELETE FROM t; SELECT $$'$$",
        ),
        // Escapes.
        (Postgres, r"SELECT E'\''; COMMIT; DELETE FROM t; --'"),
        (Postgres, r"SELECT '\'; COMMIT; DELETE FROM t; --'"),
        (Postgres, "SELECT E'a''; b'; COMMIT; DELETE FROM t"),
        // Names in brackets or backticks where they are none.
        (Postgres, "SELECT a[1; COMMIT; DELETE FROM t; SELECT b[1]"),
        (Mssql, "SELECT 1 `; COMMIT; DELETE FROM t; SELECT 2 `"),
        // A line's end.
        (Postgres, "SELECT 1 -- a\r; COMMIT; DELETE FROM t"),
        (Mysql, "SELECT 1 --; COMMIT; DELETE FROM t"),
        (Mysql, "SELECT 1 /*M! INTO OUTFILE '/x' */"),
    ];
    for (d, sql) in hidden {
        for d in [*d, Other] {
            assert!(read_only(sql, d).is_err(), "{d:?}: {sql}");
        }
    }
    // Whatever ends or changes the transaction, alone or after a read.
    for word in [
        "COMMIT",
        "END",
        "ROLLBACK",
        "ABORT",
        "BEGIN",
        "START TRANSACTION",
        "SAVEPOINT a",
        "RELEASE a",
        "PREPARE TRANSACTION 'a'",
        "SET TRANSACTION READ WRITE",
        "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
    ] {
        for d in DIALECTS {
            for sql in [
                word.to_owned(),
                format!("/* a */ {word}"),
                format!("SELECT 1; {word}"),
                format!("SELECT 1;; {word}"),
            ] {
                assert!(read_only(&sql, d).is_err(), "{d:?}: {sql}");
            }
        }
    }
    // What isn't closed, and what follows a `;`, be it no word.
    for bad in [
        "SELECT 'a",
        "SELECT \"a",
        "SELECT 1 /* a",
        "SELECT 1 /* /* */",
        "SELECT 1; 'a'",
        "SELECT 1\0",
    ] {
        assert!(read_only(bad, Postgres).is_err(), "{bad:?}");
    }
    assert!(read_only("SELECT $a$ $A$", Postgres).is_err());
}

/// Comments, strings and quoted names hold whatever text they like, read as the server does.
#[test]
fn comments_and_strings_are_read_as_the_server_reads_them() {
    use Dialect::{Mssql, Mysql, Other, Postgres};
    let fine: &[(Dialect, &str)] = &[
        (
            Postgres,
            "SELECT 1 /* a /* DELETE */ ; COMMIT */ -- ; DROP\n;",
        ),
        (Postgres, "SELECT 'it''s; DELETE', \"a\"\"; DROP\" FROM t"),
        (Postgres, r"SELECT E'it\'s; DELETE', e'\\', 1"),
        (
            Postgres,
            "SELECT $$it's; DELETE$$, $a_1$ $$ ; DROP $a$ $a_1$",
        ),
        (Postgres, "SELECT a$b, c[1], $1 FROM t WHERE d @> e"),
        (
            Mssql,
            "SELECT [a]]; DELETE], 'x' FROM [Update] /* /* */ DROP */",
        ),
        (Mysql, "SELECT `a``; DELETE`, 5--1 -- ; DROP\n FROM t"),
        (
            Other,
            "SELECT a, 'DELETE', \"Insert\" FROM t /* drop */ -- it's\r\n;",
        ),
    ];
    for (d, sql) in fine {
        assert_eq!(read_only(sql, *d), Ok(()), "{d:?}: {sql}");
    }
    let marks = "SELECT ?, '?', $$?$$ /* /* ? */ ? */ FROM t WHERE a = ? -- ?";
    assert_eq!(statement::placeholders(marks, Postgres), 2);
}

#[test]
fn the_server_is_known_by_its_name() {
    for (name, d) in [
        ("mssql", Dialect::Mssql),
        ("ODBC Driver 18 for SQL Server", Dialect::Mssql),
        ("Microsoft SQL Server", Dialect::Mssql),
        ("PostgreSQL Unicode", Dialect::Postgres),
        ("postgres", Dialect::Postgres),
        ("MySQL ODBC 8.0 Unicode Driver", Dialect::Mysql),
        ("MariaDB", Dialect::Mysql),
        ("SQLite3", Dialect::Other),
    ] {
        assert_eq!(Dialect::named(name), d, "{name}");
    }
    // Where the server can, every transaction is read-only.
    let (session, each) = Dialect::Postgres.read_only_first();
    assert!(session[0].ends_with("READ ONLY") && each[0].ends_with("READ ONLY"));
    assert!(Dialect::Mysql.read_only_first().0[0].ends_with("READ ONLY"));
}

#[test]
fn the_settings_are_checked() {
    let c = cfg(&format!(
        r#"{CONN}
        [[sql.query]]
        name = "ok"
        connection = "batch"
        kind = "snapshot"
        type = "scada.silos"
        sql = "SELECT a FROM t"
        [[sql.query]]
        name = "writes"
        connection = "batch"
        kind = "snapshot"
        type = "x"
        sql = "DELETE FROM t"
        [[sql.query]]
        name = "marks"
        connection = "batch"
        kind = "request"
        type = "x"
        sql = "SELECT a FROM t WHERE b = ? AND c = ?"
        params = ["b"]
        [[sql.query]]
        name = "nokey"
        connection = "nowhere"
        kind = "latest"
        type = "x"
        sql = "SELECT a FROM t"
        "#
    ));
    let bad: BTreeMap<String, String> = check(&c).into_iter().collect();
    assert!(!bad.contains_key("ok"));
    assert!(bad["writes"].contains("SELECT or WITH"));
    assert!(bad["marks"].contains("2 `?`"));
    assert!(bad["nokey"].contains("no connection") && bad["nokey"].contains("key"));
}

#[test]
fn connection_strings_and_identities() {
    let mut secrets = BTreeMap::new();
    secrets.insert("pw".to_owned(), "a;b}c".to_owned());
    let c = cfg(CONN).connection.remove(0);
    assert_eq!(
        connection_string(&c, &secrets).unwrap(),
        "Driver={ODBC Driver 17 for SQL Server};Server=localhost\\SQLEXPRESS;Database=Batch;Trusted_Connection=yes;"
    );
    assert!(is_mssql(&c));
    let exe = Helper {
        program: PathBuf::from("idn-node"),
        before: Vec::new(),
        env: Vec::new(),
    };
    let exe = &exe;
    assert!(matches!(
        launch_for(&c, &secrets, exe).unwrap(),
        worker::Launch::User { .. }
    ));
    let sql_login = cfg(r#"[sql]
        [[sql.connection]]
        name = "b"
        driver = "SQL Server"
        server = "s"
        as = "account"
        login = "reader"
        password = "${secret:pw}"
        "#)
    .connection
    .remove(0);
    let s = connection_string(&sql_login, &secrets).unwrap();
    assert!(s.contains("UID=reader;PWD={a;b}}c};"), "{s}");
    assert!(!s.contains("Trusted_Connection"));
    assert!(matches!(
        launch_for(&sql_login, &secrets, exe).unwrap(),
        worker::Launch::Same { .. }
    ));
    let win = cfg(r#"[sql]
        [[sql.connection]]
        name = "b"
        driver = "SQL Server"
        as = "account"
        account = "PLANT\\idnreader"
        password = "${secret:pw}"
        "#)
    .connection
    .remove(0);
    match launch_for(&win, &secrets, exe).unwrap() {
        worker::Launch::Account {
            account, password, ..
        } => {
            assert_eq!(account, "PLANT\\idnreader");
            assert_eq!(password, "a;b}c");
        }
        other => panic!("{other:?}"),
    }
    // A missing secret says so.
    let mut no = sql_login.clone();
    no.password = Some("${secret:nope}".into());
    assert!(
        connection_string(&no, &secrets)
            .unwrap_err()
            .contains("nope")
    );
}

#[test]
fn rows_group_into_items_with_lines() {
    let t = table(
        &["load", "truck", "material", "amount"],
        vec![
            vec![json!(7), json!("T1"), json!("cement"), json!(250.5)],
            vec![json!(8), json!("T2"), json!(null), json!(null)],
            vec![json!(7), json!("T1"), json!("sand"), json!(900)],
        ],
    );
    let items = group(
        objects(&t),
        &["load".into()],
        &["material".into(), "amount".into()],
    );
    assert_eq!(
        items,
        vec![
            json!({"load": 7, "truck": "T1", "lines": [
                {"material": "cement", "amount": 250.5}, {"material": "sand", "amount": 900}]}),
            json!({"load": 8, "truck": "T2", "lines": []}),
        ]
    );
}

#[test]
fn chunks_keep_to_the_counts_and_sizes() {
    let items: Vec<Json> = (0..250).map(|i| json!({"n": i})).collect();
    let c = chunks(items, 100, MIB);
    assert_eq!(c.iter().map(Vec::len).collect::<Vec<_>>(), [100, 100, 50]);
    let big: Vec<Json> = (0..10).map(|_| json!({"s": "x".repeat(3000)})).collect();
    let c = chunks(big, 100, 8192);
    assert!(c.len() >= 4 && c.iter().all(|p| !p.is_empty()));
    for p in &c {
        assert!(serde_json::to_vec(p).unwrap().len() <= 8192);
    }
}

#[test]
fn a_snapshot_is_one_set_in_parts() {
    let c = cfg(&format!(
        r#"{CONN}
        [[sql.query]]
        name = "silos"
        connection = "batch"
        kind = "snapshot"
        type = "scada.silos"
        sql = "SELECT silo, tons, unit FROM levels"
        max_items = 2
        "#
    ));
    let run = fake(|_| {
        Ok(table(
            &["silo", "tons", "unit"],
            vec![
                vec![json!("C1"), json!(41.5), json!("t")],
                vec![json!("C2"), json!(null), json!("t")],
                vec![json!("F1"), json!(12), json!("t")],
            ],
        ))
    });
    let out = Arc::new(List::default());
    let d = tmp("snap");
    let e = engine(c.clone(), run.clone(), out.clone(), &d);
    let q = &c.query[0];
    assert_eq!(e.run_once(q, &mut HashMap::new()), Ran::Done);
    let sent = out.sent.lock_ok().clone();
    assert_eq!(sent.len(), 2);
    assert!(sent.iter().all(|(k, _)| k == "scada.silos"));
    let (a, b) = (&sent[0].1, &sent[1].1);
    assert_eq!(a["mode"], "snapshot");
    assert_eq!(a["version"], 1);
    assert_eq!(a["zone"], "America/New_York");
    assert_eq!(
        (a["part"].clone(), a["parts"].clone()),
        (json!(1), json!(2))
    );
    assert_eq!(a["set"], b["set"], "one set");
    assert_eq!(
        a["items"][1],
        json!({"silo": "C2", "tons": null, "unit": "t"})
    );
    assert_eq!(b["items"].as_array().unwrap().len(), 1);
    // SQL Server's lock timeout and isolation go with each query.
    let jobs = run.jobs.lock_ok();
    assert_eq!(jobs[0].1.each[0], "SET LOCK_TIMEOUT 2000");
    assert!(jobs[0].1.each[1].ends_with("READ COMMITTED"));
    assert_eq!(e.states()["silos"].state, "ok");
    assert!(
        out.values
            .lock_ok()
            .iter()
            .any(|v| v.name == "sql/silos/state" && v.value == "ok")
    );
    // The figures go with the state.
    let runs: Vec<Json> = out
        .values
        .lock_ok()
        .iter()
        .filter(|v| v.name == "sql/silos/run")
        .map(|v| v.value.clone())
        .collect();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["rows"], json!(e.states()["silos"].rows));
    assert!(runs[0]["last_ok_ms"].as_i64().unwrap() > 0);
    // An empty result is still a (empty) set: everything is gone.
    let empty = engine(
        c.clone(),
        fake(|_| Ok(table(&["silo"], vec![]))),
        out.clone(),
        &d,
    );
    out.sent.lock_ok().clear();
    empty.run_once(q, &mut HashMap::new());
    let sent = out.sent.lock_ok().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1["items"], json!([]));
}

#[test]
fn latest_sends_only_what_changed() {
    let c = cfg(&format!(
        r#"{CONN}
        [[sql.query]]
        name = "usage"
        connection = "batch"
        kind = "latest"
        type = "scada.usage"
        sql = "SELECT material, used FROM today"
        key = ["material"]
        "#
    ));
    let n = Arc::new(Mutex::new(0));
    let n2 = n.clone();
    let run = fake(move |_| {
        let used = *n2.lock_ok();
        Ok(table(
            &["material", "used"],
            vec![
                vec![json!("cement"), json!(used)],
                vec![json!("sand"), json!(5)],
            ],
        ))
    });
    let out = Arc::new(List::default());
    let tdir = tmp("latest");
    let e = engine(c.clone(), run, out.clone(), &tdir);
    let mut latest = HashMap::new();
    e.run_once(&c.query[0], &mut latest);
    e.run_once(&c.query[0], &mut latest);
    *n.lock_ok() = 3;
    e.run_once(&c.query[0], &mut latest);
    let sent = out.sent.lock_ok().clone();
    assert_eq!(sent.len(), 2, "the first run, then the one change");
    assert_eq!(sent[0].1["items"].as_array().unwrap().len(), 2);
    assert_eq!(sent[1].1["mode"], "latest");
    assert_eq!(
        sent[1].1["items"],
        json!([{"material": "cement", "used": 3}])
    );
}

fn cursor_cfg() -> SqlConfig {
    cfg(&format!(
        r#"{CONN}
        [[sql.query]]
        name = "loads"
        connection = "batch"
        kind = "cursor"
        type = "scada.loads"
        version = 2
        sql = "SELECT TOP 4 modified, load, material FROM l WHERE modified > ? OR (modified = ? AND load > ?) ORDER BY modified, load"
        cursor = ["modified", "load"]
        start = ["2026-11-01 00:00:00", 0]
        params = ["modified", "modified", "load"]
        group_by = ["load"]
        lines = ["material"]
        page_rows = 4
        max_items = 1
        "#
    ))
}

/// Loads 1..=5 with two lines each, modified in order, read through the cursor.
fn loads(job: &Job) -> Result<Table, Fail> {
    let after = job.params[2].as_i64().unwrap_or(0);
    let mut rows = Vec::new();
    for load in after + 1..=5 {
        for m in ["cement", "sand"] {
            rows.push(vec![
                json!(format!("2026-11-04 0{load}:00:00")),
                json!(load),
                json!(m),
            ]);
        }
    }
    rows.truncate(4);
    Ok(table(&["modified", "load", "material"], rows))
}

#[test]
fn a_cursor_moves_only_once_stored_and_never_cuts_a_load() {
    let c = cursor_cfg();
    let q = &c.query[0];
    let run = fake(loads);
    let out = Arc::new(List::default());
    let d = tmp("cursor");
    let e = engine(c.clone(), run.clone(), out.clone(), &d);
    // A full page (4 rows: loads 1 and 2): runs again at once.
    assert_eq!(e.run_once(q, &mut HashMap::new()), Ran::More);
    {
        let jobs = run.jobs.lock_ok();
        assert_eq!(
            jobs[0].1.params,
            [
                json!("2026-11-01 00:00:00"),
                json!("2026-11-01 00:00:00"),
                json!(0)
            ]
        );
    }
    let sent = out.sent.lock_ok().clone();
    // Load 2 may be cut by the page, so it waits; load 1 goes, whole.
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1["mode"], "delta");
    assert_eq!(sent[0].1["version"], 2);
    assert_eq!(
        sent[0].1["items"],
        json!([{"modified": "2026-11-04 01:00:00", "load": 1, "lines": [
            {"material": "cement"}, {"material": "sand"}]}])
    );
    assert_eq!(
        load_cursor(&d.join(cursor_file("loads")), q).unwrap(),
        [json!("2026-11-04 01:00:00"), json!(1)]
    );
    // The outbox refuses: nothing moves.
    *out.fail_after.lock_ok() = Some(1);
    e.run_once(q, &mut HashMap::new());
    assert_eq!(e.states()["loads"].state, "error");
    assert_eq!(
        load_cursor(&d.join(cursor_file("loads")), q).unwrap()[1],
        json!(1)
    );
    // It takes again: loads 2 and 3 (one per message), then 4, then 5.
    *out.fail_after.lock_ok() = None;
    while e.run_once(q, &mut HashMap::new()) == Ran::More {}
    let all: Vec<i64> = out
        .sent
        .lock_ok()
        .iter()
        .flat_map(|(_, m)| m["items"].as_array().unwrap().clone())
        .map(|i| i["load"].as_i64().unwrap())
        .collect();
    assert_eq!(all, [1, 2, 3, 4, 5], "each once, in order");
    // A new engine (a restart) carries on from the file.
    let out2 = Arc::new(List::default());
    let e2 = engine(c.clone(), fake(loads), out2.clone(), &d);
    e2.run_once(q, &mut HashMap::new());
    assert!(out2.sent.lock_ok().is_empty());
}

/// A cursor whose last run (an engine's stopped meanwhile) still goes when it starts runs
/// as soon as that one has ended, not a whole period later.
#[test]
fn a_cursor_still_being_read_is_tried_again_soon() {
    let mut c = cursor_cfg();
    c.query[0].every_s = Some(3600);
    let d = tmp("busy");
    let last = cursor::CursorRun::take(&d.join(cursor_file("loads"))).expect("nothing else runs");
    assert!(cursor::CursorRun::take(&d.join(cursor_file("loads"))).is_none());
    let out = Arc::new(List::default());
    let e = engine(c.clone(), fake(loads), out.clone(), &d);
    assert_eq!(e.run_once(&c.query[0], &mut HashMap::new()), Ran::Busy);
    let stop = Arc::new(AtomicBool::new(false));
    e.start(stop.clone());
    // (Time for its first turn, which finds the other run.)
    std::thread::sleep(Duration::from_millis(200));
    assert!(out.sent.lock_ok().is_empty());
    drop(last);
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while out.sent.lock_ok().is_empty() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(
        !out.sent.lock_ok().is_empty(),
        "its rows, long before the hour"
    );
}

#[test]
fn failures_are_reported_and_the_next_run_retries() {
    let c = cursor_cfg();
    let q = &c.query[0];
    let up = Arc::new(Mutex::new(false));
    let up2 = up.clone();
    let run = fake(move |j| {
        if *up2.lock_ok() {
            loads(j)
        } else {
            Err(Fail::Unavailable("08001 the server isn't there".into()))
        }
    });
    let out = Arc::new(List::default());
    let d = tmp("fail");
    let e = engine(c.clone(), run, out.clone(), &d);
    e.run_once(q, &mut HashMap::new());
    let st = e.states()["loads"].clone();
    assert_eq!(st.state, "unavailable");
    assert!(st.error.unwrap().contains("08001"));
    assert!(out.sent.lock_ok().is_empty());
    *up.lock_ok() = true;
    e.run_once(q, &mut HashMap::new());
    assert_eq!(e.states()["loads"].state, "ok");
    let states: Vec<Json> = out
        .values
        .lock_ok()
        .iter()
        .filter(|v| v.name == "sql/loads/state")
        .map(|v| v.value.clone())
        .collect();
    assert_eq!(states, [json!("unavailable"), json!("ok")]);
}

#[test]
fn requests_take_their_parameters_and_big_answers_go_as_messages() {
    let c = cfg(&format!(
        r#"{CONN}
        [[sql.query]]
        name = "customers"
        connection = "batch"
        kind = "request"
        type = "batch.customers"
        sql = "SELECT id, name FROM c WHERE changed >= ? AND changed < ?"
        params = ["from", "to"]
        max_bytes = 8192
        "#
    ));
    let run = fake(|j| {
        let n = if j.params[0] == "big" { 400 } else { 2 };
        Ok(table(
            &["id", "name"],
            (0..n)
                .map(|i| vec![json!(i), json!(format!("customer {i}"))])
                .collect(),
        ))
    });
    let out = Arc::new(List::default());
    let tdir = tmp("req");
    let e = engine(c, run.clone(), out.clone(), &tdir);
    let a = e
        .request(
            "r1",
            &json!({"query": "customers", "params": {"from": "2026-01-01", "to": "2026-02-01"}}),
        )
        .unwrap();
    assert_eq!(a["mode"], "answer");
    assert_eq!(a["request"], "r1");
    assert_eq!(a["items"][1], json!({"id": 1, "name": "customer 1"}));
    {
        let jobs = run.jobs.lock_ok();
        assert_eq!(jobs[0].0, Lane::Request);
        assert_eq!(jobs[0].1.params, [json!("2026-01-01"), json!("2026-02-01")]);
    }
    assert!(
        e.request(
            "r2",
            &json!({"query": "customers", "params": {"from": "x"}})
        )
        .unwrap_err()
        .text
        .contains("\"to\"")
    );
    assert!(e.request("r3", &json!({"query": "nope"})).is_err());
    // Over the size: the rows go as messages, the answer says how many.
    let a = e
        .request(
            "r4",
            &json!({"query": "customers", "params": {"from": "big", "to": 1}}),
        )
        .unwrap();
    let n = a["sent_as_messages"].as_u64().unwrap() as usize;
    let sent = out.sent.lock_ok();
    assert!(n > 1 && sent.len() == n);
    assert!(
        sent.iter()
            .all(|(k, m)| k == "batch.customers" && m["request"] == "r4")
    );
    let rows: usize = sent
        .iter()
        .map(|(_, m)| m["items"].as_array().unwrap().len())
        .sum();
    assert_eq!(rows, 400);
}

#[test]
fn a_scheduled_query_cant_be_run_on_request() {
    let c = cursor_cfg();
    let tdir = tmp("sched");
    let e = engine(c, fake(loads), Arc::new(List::default()), &tdir);
    assert!(
        e.request("r", &json!({"query": "loads"}))
            .unwrap_err()
            .text
            .contains("schedule")
    );
}

/// A worker that never answers is ended after the hard limit.
#[cfg(unix)]
#[test]
fn a_hung_worker_is_ended() {
    use std::os::unix::fs::PermissionsExt;
    let d = tmp("hang");
    std::fs::create_dir_all(&d).unwrap();
    let exe = d.join("hang.sh");
    std::fs::write(&exe, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut w = worker::Worker::new(worker::Launch::Same {
        program: Helper {
            program: exe,
            before: Vec::new(),
            env: Vec::new(),
        },
    });
    let job = Job {
        id: 0,
        conn: String::new(),
        sql: "SELECT 1".into(),
        params: vec![],
        timeout_s: 1,
        init: vec![],
        each: vec![],
        max_rows: 10,
        cut: false,
    };
    let t0 = std::time::Instant::now();
    let r = w.call(&job, Duration::from_millis(500));
    assert!(matches!(r, Err(Fail::Timeout(_))), "{r:?}");
    assert!(t0.elapsed() < Duration::from_secs(5));
}

#[test]
fn dates_and_times_as_iso_local() {
    for (a, b) in [
        ("2026-11-04 07:12:03.1230000", "2026-11-04T07:12:03.123"),
        ("2026-11-04 07:12:03.000", "2026-11-04T07:12:03"),
        ("2026-11-04 07:12:03", "2026-11-04T07:12:03"),
        ("2026-11-04T07:12:03.5", "2026-11-04T07:12:03.5"),
        ("2026-11-04", "2026-11-04"),
        ("07:12:03.1200000", "07:12:03.12"),
        // An offset, or another form: as it came.
        (
            "2026-11-04 07:12:03.1230000 -05:00",
            "2026-11-04 07:12:03.1230000 -05:00",
        ),
        ("Nov  4 2026  7:12AM", "Nov  4 2026  7:12AM"),
    ] {
        assert_eq!(iso_local(a), b, "{a}");
    }
}

#[test]
fn the_cursor_goes_to_the_furthest_row_when_groups_interleave() {
    // Rows ordered by line id, two tickets interleaved: ticket 1 has lines 1 and 3,
    // ticket 2 line 2. The items come as ticket 1, ticket 2; the cursor is line 3, not
    // ticket 2's line 2 (which sent line 3 again as a group of its own).
    let c = cfg(&format!(
        "{CONN}
        [[sql.query]]
        name = \"lines\"
        connection = \"batch\"
        kind = \"cursor\"
        type = \"scada.lines\"
        sql = \"SELECT ticket, line FROM t WHERE line > ? ORDER BY line\"
        cursor = [\"line\"]
        params = [\"line\"]
        group_by = [\"ticket\"]
        lines = [\"line\"]
        "
    ));
    let q = &c.query[0];
    let row = |t: i64, l: i64| {
        let mut m = Map::new();
        m.insert("ticket".into(), json!(t));
        m.insert("line".into(), json!(l));
        m
    };
    let items = group(vec![row(1, 1), row(2, 2), row(1, 3)], &q.group_by, &q.lines);
    assert_eq!(items.len(), 2);
    assert_eq!(last_cursor(&items, q), Some(vec![json!(2)]));
    assert_eq!(furthest_cursor(&items, q), Some(vec![json!(3)]));
    assert_eq!(furthest_cursor(&[], q), None);
}

#[test]
fn a_full_page_holds_back_the_group_holding_its_last_row() {
    // Lines 1..=6 of tickets 1, 2, 3, 2, 2, 4, read 4 rows a page. The first page ends in
    // ticket 2, which first appears before ticket 3: ticket 2 waits from its first line
    // on, so ticket 1 goes alone. The next page (2, 3, 2, 2) starts and ends in ticket 2:
    // sent as it is. Every line goes once (holding back the last group to first appear,
    // ticket 3, lost line 3 for good).
    let c = cfg(&format!(
        "{CONN}
        [[sql.query]]
        name = \"lines\"
        connection = \"batch\"
        kind = \"cursor\"
        type = \"scada.lines\"
        sql = \"SELECT TOP 4 ticket, line FROM t WHERE line > ? ORDER BY line\"
        cursor = [\"line\"]
        start = [0]
        params = [\"line\"]
        group_by = [\"ticket\"]
        lines = [\"line\"]
        page_rows = 4
        "
    ));
    let q = &c.query[0];
    let tickets = [1, 2, 3, 2, 2, 4];
    let run = fake(move |j| {
        let after = j.params[0].as_i64().unwrap_or(0);
        let rows: Vec<Vec<Json>> = (after + 1..=6)
            .map(|l| vec![json!(tickets[l as usize - 1]), json!(l)])
            .take(4)
            .collect();
        Ok(table(&["ticket", "line"], rows))
    });
    let out = Arc::new(List::default());
    let d = tmp("cut-group");
    let e = engine(c.clone(), run, out.clone(), &d);
    while e.run_once(q, &mut HashMap::new()) == Ran::More {}
    let items: Vec<Json> = out
        .sent
        .lock_ok()
        .iter()
        .flat_map(|(_, m)| m["items"].as_array().unwrap().clone())
        .collect();
    let mut sent: Vec<(i64, i64)> = items
        .iter()
        .flat_map(|i| {
            let t = i["ticket"].as_i64().unwrap();
            i["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(move |l| (t, l["line"].as_i64().unwrap()))
                .collect::<Vec<_>>()
        })
        .collect();
    sent.sort();
    assert_eq!(sent, [(1, 1), (2, 2), (2, 4), (2, 5), (3, 3), (4, 6)]);
    assert_eq!(items[0], json!({"ticket": 1, "lines": [{"line": 1}]}));
    assert_eq!(
        items[1],
        json!({"ticket": 2, "lines": [{"line": 2}, {"line": 4}, {"line": 5}]})
    );
    assert_eq!(
        load_cursor(&d.join(cursor_file("lines")), q).unwrap(),
        [json!(6)]
    );
}

#[test]
fn an_early_chunk_never_saves_a_cursor_past_a_later_chunks_rows() {
    // Ticket 1 has lines 1 and 3, ticket 2 line 2; one item a message. The first chunk
    // (ticket 1) is stored, the outbox refuses the second (ticket 2): the cursor must not
    // be at line 3 then, or line 2 was never sent.
    let c = cfg(&format!(
        "{CONN}
        [[sql.query]]
        name = \"lines\"
        connection = \"batch\"
        kind = \"cursor\"
        type = \"scada.lines\"
        sql = \"SELECT ticket, line FROM t WHERE line > ? ORDER BY line\"
        cursor = [\"line\"]
        start = [0]
        params = [\"line\"]
        group_by = [\"ticket\"]
        lines = [\"line\"]
        max_items = 1
        "
    ));
    let q = &c.query[0];
    let tickets = [1, 2, 1];
    let run = fake(move |j| {
        let after = j.params[0].as_i64().unwrap_or(0);
        let rows: Vec<Vec<Json>> = (after + 1..=3)
            .map(|l| vec![json!(tickets[l as usize - 1]), json!(l)])
            .collect();
        Ok(table(&["ticket", "line"], rows))
    });
    let out = Arc::new(List::default());
    let d = tmp("interleaved-chunks");
    let e = engine(c.clone(), run, out.clone(), &d);
    *out.fail_after.lock_ok() = Some(1);
    e.run_once(q, &mut HashMap::new());
    assert_eq!(
        out.sent.lock_ok().len(),
        1,
        "ticket 1 stored, ticket 2 refused"
    );
    assert_eq!(
        load_cursor(&d.join(cursor_file("lines")), q).unwrap(),
        [json!(0)],
        "not moved past line 2"
    );
    // The next run sends ticket 2's line 2 (and ticket 1 again), then the cursor is at 3.
    *out.fail_after.lock_ok() = None;
    e.run_once(q, &mut HashMap::new());
    let lines: Vec<i64> = out
        .sent
        .lock_ok()
        .iter()
        .flat_map(|(_, m)| m["items"].as_array().unwrap().clone())
        .flat_map(|i| i["lines"].as_array().unwrap().clone())
        .map(|l| l["line"].as_i64().unwrap())
        .collect();
    assert!(lines.contains(&2), "{lines:?}");
    assert_eq!(
        load_cursor(&d.join(cursor_file("lines")), q).unwrap(),
        [json!(3)]
    );
    // An early chunk whose rows are all before the later ones' still saves.
    let item = |t: i64, ls: &[i64]| {
        let lines: Vec<Json> = ls.iter().map(|l| json!({ "line": l })).collect();
        json!({ "ticket": t, "lines": lines })
    };
    assert_eq!(
        chunk_cursors(&[vec![item(1, &[1, 3])], vec![item(2, &[2])]], q),
        [None, Some(vec![json!(3)])]
    );
    assert_eq!(
        chunk_cursors(&[vec![item(1, &[1])], vec![item(2, &[2, 3])]], q),
        [Some(vec![json!(1)]), Some(vec![json!(3)])]
    );
}

#[test]
fn queries_whose_names_differ_only_in_other_characters_keep_their_own_cursors() {
    assert_ne!(cursor_file("loads.a"), cursor_file("loads_a"));
    assert_ne!(cursor_file("A b"), cursor_file("A_b"));
    assert_eq!(cursor_file("loads.a"), cursor_file("loads.a"));
    assert!(cursor_file("loads.a").starts_with("cursor-loads_a-"));
    // Two such queries: the second starts from its own start, not where the first got to.
    let one = |name: &str| {
        format!(
            r#"
        [[sql.query]]
        name = "{name}"
        connection = "batch"
        kind = "cursor"
        type = "scada.loads"
        sql = "SELECT TOP 4 modified, load, material FROM l WHERE modified > ? OR (modified = ? AND load > ?) ORDER BY modified, load"
        cursor = ["modified", "load"]
        start = ["2026-11-01 00:00:00", 0]
        params = ["modified", "modified", "load"]
        group_by = ["load"]
        lines = ["material"]
        page_rows = 4
        "#
        )
    };
    let c = cfg(&format!("{CONN}{}{}", one("loads.a"), one("loads_a")));
    let run = fake(loads);
    let d = tmp("names");
    let e = engine(c.clone(), run.clone(), Arc::new(List::default()), &d);
    while e.run_once(&c.query[0], &mut HashMap::new()) == Ran::More {}
    run.jobs.lock_ok().clear();
    e.run_once(&c.query[1], &mut HashMap::new());
    assert_eq!(run.jobs.lock_ok()[0].1.params[2], json!(0));
}

/// A connection that allows a command's own reads, 3 a minute, and a cursor query.
fn run_cfg() -> SqlConfig {
    cfg(&format!(
        r#"{CONN}allow_run = true
        run_per_minute = 3
        [[sql.connection]]
        name = "closed"
        connect = "Driver=x"
        [[sql.query]]
        name = "loads"
        connection = "batch"
        kind = "cursor"
        type = "scada.loads"
        cursor = ["id"]
        start = [7]
        params = ["id"]
        sql = "SELECT id FROM loads WHERE id > ?"
        "#
    ))
}

#[test]
fn a_read_brought_by_a_command_runs_only_where_allowed() {
    let d = tmp("run-allowed");
    let run = fake(|j| {
        let mut t = table(&["n"], vec![vec![json!(1)], vec![json!(2)]]);
        t.types = vec!["integer".into()];
        t.cut = j.max_rows == 2;
        Ok(t)
    });
    let out = Arc::new(List::default());
    let e = engine(run_cfg(), run.clone(), out.clone(), d.path());
    // Not on a connection that doesn't say so, never a write, the `?`s counted.
    let no = |b: Json| e.run_now(&b).unwrap_err();
    assert!(
        no(json!({"connection": "closed", "sql": "SELECT 1"}))
            .text
            .contains("allow_run")
    );
    assert!(
        no(json!({"connection": "nope", "sql": "SELECT 1"}))
            .text
            .contains("no connection")
    );
    assert!(
        e.run_now(&json!({"connection": "batch", "sql": "DELETE FROM t"}))
            .is_err()
    );
    assert!(
        no(json!({"connection": "batch", "sql": "SELECT ? AS n", "params": []}))
            .text
            .contains("`?`")
    );
    assert!(
        no(json!({"connection": "batch", "sql": "SELECT 1", "query": "loads"}))
            .text
            .contains("both")
    );
    assert!(
        run.jobs.lock_ok().is_empty(),
        "none of those reached the database"
    );
    let v = e
        .run_now(&json!({
            "connection": "batch", "sql": "SELECT ? AS n", "params": [5],
            "max_rows": 2, "timeout_s": 100_000
        }))
        .unwrap();
    assert_eq!(v["columns"], json!([{"name": "n", "type": "integer"}]));
    assert_eq!(v["rows"], json!([[1], [2]]));
    assert_eq!(v["row_count"], 2);
    assert_eq!(v["cut"], true);
    assert_eq!(v["connection"], "batch");
    let jobs = run.jobs.lock_ok();
    let (lane, j) = &jobs[0];
    assert!(matches!(lane, Lane::Request));
    assert!(j.cut && j.max_rows == 2 && j.timeout_s == 120, "{j:?}");
    assert_eq!(j.params, vec![json!(5)]);
    // As every query on SQL Server: its lock timeout set first.
    assert!(j.each.iter().any(|s| s.starts_with("SET LOCK_TIMEOUT")));
    // Nothing sent, no state touched.
    assert!(out.sent.lock_ok().is_empty() && out.values.lock_ok().is_empty());
}

#[test]
fn a_query_tried_sends_nothing_and_moves_no_cursor() {
    let d = tmp("run-dry");
    let run = fake(|_| Ok(table(&["id"], vec![vec![json!(8)], vec![json!(9)]])));
    let out = Arc::new(List::default());
    let e = engine(run_cfg(), run.clone(), out.clone(), d.path());
    let before = e.states();
    let v = e.run_now(&json!({"query": "loads"})).unwrap();
    assert_eq!(v["query"], "loads");
    assert_eq!(v["cursor"], json!([7]), "from where its cursor stands");
    assert_eq!(v["rows"], json!([[8], [9]]));
    assert_eq!(v["cut"], false);
    assert_eq!(run.jobs.lock_ok()[0].1.params, vec![json!(7)]);
    assert!(out.sent.lock_ok().is_empty(), "nothing sent");
    assert!(
        !d.path().join(cursor_file("loads")).exists(),
        "no cursor kept"
    );
    assert_eq!(
        format!("{:?}", e.states().get("loads")),
        format!("{:?}", before.get("loads")),
        "its state is as it was"
    );
    assert!(e.run_now(&json!({"query": "nope"})).is_err());
}

#[test]
fn reads_brought_by_commands_are_counted_a_minute() {
    let d = tmp("run-rate");
    let run = fake(|_| Ok(table(&["n"], vec![])));
    let e = engine(run_cfg(), run.clone(), Arc::new(List::default()), d.path());
    let ask = || e.run_now(&json!({"connection": "batch", "sql": "SELECT 1"}));
    for _ in 0..3 {
        ask().unwrap();
    }
    let why = ask().unwrap_err();
    assert!(why.text.contains("3 a minute"), "{why}");
    assert_eq!(why.code, crate::refused::Code::Busy);
    // A dry run counts on its connection too.
    assert!(e.run_now(&json!({"query": "loads"})).is_err());
    assert_eq!(run.jobs.lock_ok().len(), 3);
    // The count is the folder's and the connection's: an engine made again goes on with it.
    let again = engine(run_cfg(), run.clone(), Arc::new(List::default()), d.path());
    assert!(
        again
            .run_now(&json!({"connection": "batch", "sql": "SELECT 1"}))
            .is_err()
    );
    // A minute later a turn is free.
    let later = std::time::Instant::now() + Duration::from_secs(61);
    assert!(engine::run_turn(d.path(), "batch", 3, later));
}

#[test]
fn an_answer_over_its_size_is_cut() {
    let d = tmp("run-size");
    let big = "x".repeat(300_000);
    let run = fake(move |_| {
        Ok(table(
            &["t"],
            (0..5).map(|_| vec![json!(big.clone())]).collect(),
        ))
    });
    let e = engine(run_cfg(), run, Arc::new(List::default()), d.path());
    let v = e
        .run_now(&json!({"connection": "batch", "sql": "SELECT t FROM big"}))
        .unwrap();
    assert_eq!(v["row_count"], 3, "a mebibyte of rows at most");
    assert_eq!(v["cut"], true);
}
