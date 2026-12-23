//! The other end of the comment story: a product that has none.
//!
//! `tests/containers.rs` reads `remarks` off five server products, all of
//! which *can* be commented, so it never sees the edge of the contract. SQLite
//! cannot be commented at all: it has no `COMMENT ON`, no `COMMENT=` clause, no extended
//! properties, and nowhere in `sqlite_master` to keep a comment if somebody
//! invented a syntax for one. What a comment enrichment does on a product with
//! no comments is therefore a question only SQLite can ask, and there are two
//! answers a caller can live with and one it cannot: `null` is right, an empty
//! string is the same thing said differently, and an error — a vendor query
//! that ran anyway and was refused — is a product that cannot be browsed at
//! all. This file is here to keep the third from happening quietly.
//!
//! # Opt-in, and silent when it is out
//!
//! Like the container suite, and for the same reason: `cargo test --workspace`
//! has to stay green on a checkout that has set nothing up. Unlike it, what has
//! to be set up is a path rather than a server — SQLite is a file, so there is
//! no container in this and the URL can point anywhere writable.
//!
//! ```text
//! export RUDBGEN_TEST_SQLITE_URL="jdbc:sqlite:$(mktemp -u)/rudbgen.db"
//! cargo test -p rudbgen-jdbc --test sqlite
//! ```
//!
//! `jdbc:sqlite:` with no path is also a URL: it opens a private in-memory
//! database, which is enough for everything below.
//!
//! # The driver JAR
//!
//! Found the way the other two suites find theirs — the Gradle cache that
//! `cd bridge && ./gradlew drivers` fills, `org.xerial:sqlite-jdbc` this time —
//! and overridable with `RUDBGEN_TEST_SQLITE_JAR`. A missing JAR is a panic
//! rather than a skip: by the time it is looked for the developer has set a URL
//! and asked for this test to run, and a test that passes because it could not
//! find its driver is exactly the failure this file exists to catch.

use std::path::PathBuf;

use rudbgen_jdbc::{
    ConnectionSpec, DescribeRequest, Jvm, JvmConfig, Session, StatementSpec, default_bridge_jar,
};

/// The environment variable that both enables this test and says where the
/// database file is.
const URL_VAR: &str = "RUDBGEN_TEST_SQLITE_URL";

/// The process-wide JVM, started by whichever test needs it first.
fn jvm() -> &'static Jvm {
    Jvm::start(&JvmConfig::new(default_bridge_jar()).with_heap_mb(256))
        .expect("the JVM must start; build the bridge with `cd bridge && ./gradlew jar`")
}

/// Locates the SQLite driver JAR, or fails with instructions.
fn driver_jar() -> PathBuf {
    if let Some(path) = std::env::var_os("RUDBGEN_TEST_SQLITE_JAR") {
        let path = PathBuf::from(path);
        assert!(
            path.is_file(),
            "RUDBGEN_TEST_SQLITE_JAR points at {}, which is not a file",
            path.display()
        );
        return path;
    }
    find_in_gradle_cache("org.xerial", "sqlite-jdbc").unwrap_or_else(|| {
        panic!(
            "the org.xerial:sqlite-jdbc driver JAR was not found.\n\
             \n\
             {URL_VAR} is set, so this test was asked to run, and it needs a driver.\n\
             Fetch the drivers into the Gradle cache with:\n\
             \n    cd bridge && ./gradlew drivers\n\
             \n\
             or point RUDBGEN_TEST_SQLITE_JAR at a JAR you already have."
        )
    })
}

/// Walks `<gradle home>/caches/modules-2/files-2.1/<group>/<artifact>/*/*/<artifact>-<version>.jar`.
///
/// The same two-level walk `tests/containers.rs` does. Copied rather than
/// shared because integration tests are separate binaries with no module in
/// common, and a `mod` shared between them would be compiled into both anyway.
fn find_in_gradle_cache(group: &str, artifact: &str) -> Option<PathBuf> {
    let gradle_home = std::env::var_os("GRADLE_USER_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".gradle")))?;
    let root = gradle_home
        .join("caches/modules-2/files-2.1")
        .join(group)
        .join(artifact);

    let mut newest: Option<(String, PathBuf)> = None;
    for version in std::fs::read_dir(&root).ok()?.flatten() {
        let number = version.file_name().to_string_lossy().into_owned();
        // Only the binary artifact: the same directory holds `-javadoc.jar` and
        // `-sources.jar`, and picking one of those gets a class loader with no
        // classes in it.
        let wanted = format!("{artifact}-{number}.jar");
        for hash in std::fs::read_dir(version.path()).ok()?.flatten() {
            for file in std::fs::read_dir(hash.path()).ok()?.flatten() {
                if file.file_name().to_string_lossy() == wanted
                    && newest
                        .as_ref()
                        .is_none_or(|(best, _)| best.as_str() < number.as_str())
                {
                    newest = Some((number.clone(), file.path()));
                }
            }
        }
    }
    newest.map(|(_, path)| path)
}

/// An open SQLite database, with the tables it made registered for cleanup.
///
/// The file may well be a temporary one the runner throws away, but it may just
/// as well be a database a developer keeps, and a test suite that leaves its
/// fixtures behind in somebody's file is a test suite that fails the second
/// time it runs.
struct Db {
    session: Session,
    table: String,
}

impl Drop for Db {
    fn drop(&mut self) {
        // Ignored, like the container suite's: this runs on the way out of a
        // panicking test too, and a cleanup that panicked would replace the
        // real failure with its own.
        let _ = self.session.execute(&StatementSpec::new(format!(
            "DROP TABLE IF EXISTS {}",
            self.table
        )));
    }
}

impl Db {
    /// Opens the database `RUDBGEN_TEST_SQLITE_URL` names, or answers `None`
    /// and says how to ask for one.
    fn open() -> Option<Db> {
        let Ok(url) = std::env::var(URL_VAR) else {
            println!(
                "skipped: no SQLite database. Set {URL_VAR} to a `jdbc:sqlite:<path>` \
                 URL — any writable path will do, and an empty one is in-memory."
            );
            return None;
        };
        // No credentials: SQLite is a file, and the only authority over it is
        // the filesystem's.
        let spec = ConnectionSpec::new(url, "org.sqlite.JDBC").with_jars([driver_jar()]);
        let session = Session::open(jvm(), &spec)
            .unwrap_or_else(|error| panic!("{URL_VAR} is set but does not connect: {error}"));
        let table = format!("rb_remarks_{}", std::process::id());
        Some(Db { session, table })
    }

    fn exec(&self, sql: &str) {
        self.session
            .execute(&StatementSpec::new(sql.to_string()))
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }

    /// A describe request for the fixture table.
    ///
    /// Narrowed by table alone: SQLite's driver reports neither a catalog nor a
    /// schema worth naming, and the two the container suite has to supply are
    /// exactly the products that keep a table somewhere.
    fn describe(&self, kind: &str) -> Vec<serde_json::Map<String, serde_json::Value>> {
        let request = DescribeRequest::new(kind).with_table(&self.table);
        self.session
            .describe(&request)
            .unwrap_or_else(|error| {
                panic!(
                    "describe {kind} of {} was refused, which is the failure this \
                     test exists to catch: a product with no comments must answer \
                     `remarks` as null, not fail: {error}",
                    self.table
                )
            })
            .items
    }
}

/// The wire contract, on a product that can never satisfy the interesting half
/// of it.
///
/// Every `tables` and `columns` item carries `remarks`, and on SQLite what it
/// carries is nothing — null, or the empty string, which is the same fact
/// spelled differently and is read as the same thing here. What it must not be
/// is absent, and what the describe must not be is an error.
#[test]
fn sqlite_reports_no_remarks_because_it_has_none() {
    let Some(db) = Db::open() else { return };

    // Left over from a run that ended badly, on a database file somebody keeps.
    db.exec(&format!("drop table if exists {}", db.table));
    // No comment syntax exists to write here. That is the point: the columns
    // below are as commented as a SQLite column can be.
    db.exec(&format!(
        "create table {} (id integer not null, note varchar(40))",
        db.table
    ));

    let tables = db.describe("tables");
    let table = tables
        .iter()
        .find(|item| item.get("name").and_then(serde_json::Value::as_str) == Some(&db.table))
        .unwrap_or_else(|| panic!("describe tables did not list {}: {tables:?}", db.table));
    assert!(
        table.contains_key("remarks"),
        "the key is part of the contract even where the value cannot be: {table:?}"
    );
    assert_eq!(
        remarks(table),
        None,
        "SQLite has no table comments, so it has none to report: {table:?}"
    );

    let columns = db.describe("columns");
    let names: Vec<_> = columns
        .iter()
        .map(|item| item.get("name").and_then(serde_json::Value::as_str))
        .collect();
    assert_eq!(
        names,
        [Some("id"), Some("note")],
        "the columns the CREATE wrote: {columns:?}"
    );
    for column in &columns {
        assert!(
            column.contains_key("remarks"),
            "no `remarks` in a columns item: {column:?}"
        );
        assert_eq!(
            remarks(column),
            None,
            "SQLite has no column comments either: {column:?}"
        );
    }
}

/// The session the application opens — read-only, auto-commit off — opens the
/// file, reads it, and leaves the refusal of a write to SQLite.
///
/// The driver takes the flag only as the connection is made: asked afterwards
/// it threw "Cannot change read-only flag after establishing a connection", so
/// rudbgen could not open a SQLite database at all.
#[test]
fn sqlite_opens_read_only() {
    if std::env::var_os(URL_VAR).is_none() {
        println!("skipped: no SQLite database. Set {URL_VAR}.");
        return;
    }
    // A file of its own rather than the one the URL names: a read-only
    // connection makes none, and an in-memory database would be empty.
    let dir = tempfile::tempdir().expect("a folder for the database");
    let open = |name: &str, read_only: bool| {
        let url = format!("jdbc:sqlite:{}", dir.path().join(name).display());
        let mut spec = ConnectionSpec::new(url, "org.sqlite.JDBC").with_jars([driver_jar()]);
        spec.read_only = read_only;
        spec.auto_commit = !read_only;
        Session::open(jvm(), &spec)
    };

    let writer = open("app.db", false).expect("the database opens");
    for sql in ["create table t (id integer)", "insert into t values (7)"] {
        writer
            .execute(&StatementSpec::new(sql))
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    writer.close().expect("the writer closes");

    let reader = open("app.db", true).expect("a read-only session opens");
    assert_eq!(reader.info().expect("info").read_only, Some(true));
    let tables = reader
        .describe(&DescribeRequest::new("tables").with_table("t"))
        .expect("a read-only session describes")
        .items;
    assert_eq!(tables.len(), 1, "{tables:?}");
    let error = reader
        .execute(&StatementSpec::new("insert into t values (8)"))
        .expect_err("a write is refused");
    assert!(error.to_string().contains("readonly"), "{error}");
    reader.close().expect("the reader closes");

    // A mistyped path is an error, not a new empty database.
    open("missing.db", true).expect_err("there is nothing to read");
    assert!(!dir.path().join("missing.db").exists());
}

/// A describe item's `REMARKS`, with null and the empty string read alike.
///
/// A thing nobody commented comes back as one of three values depending on the
/// product — SQL NULL, the empty string, or whitespace — and none of the three
/// is a comment. Which one a driver picks is its habit, and a test that
/// asserted one of them would be asserting the habit.
fn remarks(item: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    item.get("remarks")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}
