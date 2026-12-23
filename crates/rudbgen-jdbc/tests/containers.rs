//! Opt-in metadata tests against real PostgreSQL, MySQL, MariaDB, SQL Server,
//! Oracle and Db2 servers, and TiDB, CockroachDB and Firebird through the
//! dialect profiles rudbkit ships.
//!
//! `tests/h2.rs` proves that Rust reads what Java wrote. It cannot prove the
//! other half of what rudbgen depends on: that `DESCRIBE` answers the *same
//! shape* whichever driver is underneath. Every field the template model is
//! built from — a column's type name and nullability, a primary key's order, a
//! foreign key's two ends, an index's uniqueness (architecture.md §6, D8) —
//! comes out of `DatabaseMetaData`, and every driver has its own habits about
//! it. Which of catalog and schema a database even is, whether `getSchemas`
//! answers at all, whether an unquoted name comes back folded: none of that is
//! visible from H2.
//!
//! So each test here creates a small fixture — a parent, a child that
//! references it, a unique index — and **reads the catalog back** through
//! `DescribeRequest`. Nothing is written by a planner and nothing is asserted
//! against a string somebody reasoned out; the assertions are about what the
//! server says it holds.
//!
//! rudbman's version of this file drove its DDL and transfer planners against
//! the same servers. Those planners are not in rudbgen (architecture.md
//! D3), so what is left is the reading — which is all this application ever
//! does to a database anyway.
//!
//! # Opt-in, and silent when it is out
//!
//! Every test here passes by doing nothing when its server's URL is unset, and
//! says so in one line. That is deliberately *not* what `h2_jar()` does: H2 is
//! a dependency the repository guarantees, so a missing H2 is a broken
//! checkout and a panic; a database server is a container the developer chose
//! to start. `cargo test --workspace` must stay green on a machine with no
//! Docker — and a developer who started one container out of six gets that
//! container's tests and five skips.
//!
//! ```text
//! docker compose -f docker/compose.yml up -d      # then wait for "healthy"
//! export RUDBGEN_TEST_PG_URL='jdbc:postgresql://127.0.0.1:55432/rudbgen'
//! export RUDBGEN_TEST_MYSQL_URL='jdbc:mysql://127.0.0.1:33306/rudbgen?allowPublicKeyRetrieval=true&useSSL=false'
//! export RUDBGEN_TEST_MARIADB_URL='jdbc:mariadb://127.0.0.1:53306/rudbgen'
//! export RUDBGEN_TEST_MSSQL_URL='jdbc:sqlserver://127.0.0.1:51433;encrypt=false'
//! export RUDBGEN_TEST_ORACLE_URL='jdbc:oracle:thin:@//127.0.0.1:51521/FREEPDB1'
//! export RUDBGEN_TEST_DB2_URL='jdbc:db2://127.0.0.1:55000/RUDBGEN'
//! export RUDBGEN_TEST_TIDB_URL='jdbc:mysql://127.0.0.1:54000/test?useSSL=false'
//! export RUDBGEN_TEST_COCKROACH_URL='jdbc:postgresql://127.0.0.1:56257/defaultdb?sslmode=disable'
//! export RUDBGEN_TEST_FIREBIRD_URL='jdbc:firebird://127.0.0.1:53050//var/lib/firebird/data/rudbgen.fdb?encoding=UTF8'
//! cargo test -p rudbgen-jdbc --test containers
//! ```
//!
//! TiDB, CockroachDB and Firebird have no built-in: their sessions open with
//! the shipped profile the application would hand the bridge, brought into a
//! folder of the test's own and read by `rudbgen_core::dialects`. TiDB and
//! CockroachDB log in as `root` with no password; TiDB takes MySQL's driver
//! JAR, and CockroachDB PostgreSQL's at the version its profile names.
//! `RUDBGEN_TEST_COCKROACH_JAR` and `RUDBGEN_TEST_FIREBIRD_JAR` override the
//! search for that and for Jaybird.
//!
//! The user and password default to `rudbgen`/`rudbgen`, which is what
//! `docker/compose.yml` sets up for five of the six; `RUDBGEN_TEST_PG_USER`,
//! `RUDBGEN_TEST_PG_PASSWORD` and their `MYSQL`, `MARIADB`, `MSSQL`, `ORACLE`
//! and `DB2` counterparts override them. SQL Server is the exception, and not by
//! choice: its `sa` password has a complexity rule that `rudbgen` fails, so the
//! default there is `sa`/`Rudbgen!Passw0rd` and the URL names no database at
//! all — the image ships none but `master`, and every table here is named
//! uniquely enough to live in it.
//!
//! # The driver JARs
//!
//! Found the way `tests/h2.rs` finds H2's, and for the same reason — the
//! Gradle cache is already the one place in this checkout where a driver
//! lives. What fills it is `cd bridge && ./gradlew drivers`, a task whose only
//! job is to resolve the six drivers; they are *not* `testImplementation`,
//! because no Java test in this project loads any of them.
//! `RUDBGEN_TEST_PG_JAR` and its five counterparts override the search.
//!
//! A missing JAR **is** a panic, unlike a missing server: by the time one is
//! looked for the developer has already set a URL and asked for the test to
//! run, and a test that passes because it could not find its driver is the
//! thing this file exists to avoid.
//!
//! # Case folding
//!
//! Every identifier this file writes is unquoted, so a product that folds
//! unquoted names to upper case stores them shouted and answers `getColumns`
//! shouted. [`Server::name`] applies that fold to the names the test then
//! looks for, which keeps the assertions about the metadata rather than about
//! Oracle's and Db2's case rules.
//!
//! # Cleaning up
//!
//! Every table is named `rb_<what>_<pid>_<n>`, so two runs — or two developers
//! against one server — cannot collide, and every one of them is registered
//! with the [`Server`] that drops it however the test ends. Tables go in
//! reverse order of creation, so a child goes before the parent it references.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use rudbgen_jdbc::{
    Batch, ConnectionSpec, DescribeRequest, Error, Jvm, JvmConfig, KeepAliveSpec, Session,
    StatementSpec, Value, default_bridge_jar,
};

/// The process-wide JVM, started by whichever test needs it first.
fn jvm() -> &'static Jvm {
    Jvm::start(&JvmConfig::new(default_bridge_jar()).with_heap_mb(256))
        .expect("the JVM must start; build the bridge with `cd bridge && ./gradlew jar`")
}

// --- finding the drivers ---------------------------------------------------

/// Locates a driver JAR, or fails with instructions.
///
/// Only ever called once a server URL has been set, so a JAR that is not there
/// is a panic rather than a skip — see the module documentation.
fn driver_jar(env: &str, group: &str, artifact: &str) -> PathBuf {
    if let Some(path) = std::env::var_os(env) {
        let path = PathBuf::from(path);
        assert!(
            path.is_file(),
            "{env} points at {}, which is not a file",
            path.display()
        );
        return path;
    }
    find_in_gradle_cache(group, artifact).unwrap_or_else(|| {
        panic!(
            "the {group}:{artifact} driver JAR was not found.\n\
             \n\
             A server URL is set, so this test was asked to run, and it needs a driver.\n\
             Fetch the drivers into the Gradle cache with:\n\
             \n    cd bridge && ./gradlew drivers\n\
             \n\
             or point {env} at a JAR you already have."
        )
    })
}

/// The JAR a shipped dialect profile names for its product, at the version it
/// names: a product need not take its driver's newest release.
fn profile_jar(env: &str, driver: &rudbgen_core::DriverDef) -> PathBuf {
    if std::env::var_os(env).is_some() {
        return driver_jar(env, "", "");
    }
    let maven = driver.maven.as_deref().expect("a coordinate");
    let [group, artifact, version] = maven.split(':').collect::<Vec<_>>()[..] else {
        panic!("{maven} is no group:artifact:version");
    };
    find_version_in_gradle_cache(group, artifact, Some(version)).unwrap_or_else(|| {
        panic!(
            "the {maven} driver JAR was not found.\n\
             \n\
             Fetch the drivers into the Gradle cache with:\n\
             \n    cd bridge && ./gradlew drivers\n\
             \n\
             or point {env} at a JAR you already have."
        )
    })
}

/// Walks `<gradle home>/caches/modules-2/files-2.1/<group>/<artifact>/*/*/<artifact>-<version>.jar`.
///
/// The same two-level walk `tests/h2.rs` does, with the coordinates as
/// arguments rather than baked in: the shape of the cache is fixed, and one
/// crate with two copies of it would be two places for the same mistake.
fn find_in_gradle_cache(group: &str, artifact: &str) -> Option<PathBuf> {
    find_version_in_gradle_cache(group, artifact, None)
}

/// [`find_in_gradle_cache`], for one version rather than the newest.
fn find_version_in_gradle_cache(
    group: &str,
    artifact: &str,
    only: Option<&str>,
) -> Option<PathBuf> {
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
        if only.is_some_and(|only| only != number) {
            continue;
        }
        // Only the binary artifact. The same directory also holds
        // `-javadoc.jar` and `-sources.jar`, and picking one of those gets a
        // class loader with no classes in it — a ClassNotFoundException a long
        // way from its cause.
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

// --- the six products ------------------------------------------------------

/// Which server a test wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Product {
    Postgres,
    MySql,
    MariaDb,
    MsSql,
    Oracle,
    /// Db2 for Linux, UNIX and Windows, through IBM's JCC.
    Db2,
    /// TiDB, through MySQL's driver and the shipped profile `tidb`.
    TiDb,
    /// CockroachDB, through PostgreSQL's driver and the shipped profile
    /// `cockroachdb`.
    Cockroach,
    /// Firebird, through Jaybird and the shipped profile `firebird`.
    Firebird,
}

impl Product {
    /// The environment variable that both enables the product and says where
    /// it is.
    fn url_var(self) -> &'static str {
        match self {
            Product::Postgres => "RUDBGEN_TEST_PG_URL",
            Product::MySql => "RUDBGEN_TEST_MYSQL_URL",
            Product::MariaDb => "RUDBGEN_TEST_MARIADB_URL",
            Product::MsSql => "RUDBGEN_TEST_MSSQL_URL",
            Product::Oracle => "RUDBGEN_TEST_ORACLE_URL",
            Product::Db2 => "RUDBGEN_TEST_DB2_URL",
            Product::TiDb => "RUDBGEN_TEST_TIDB_URL",
            Product::Cockroach => "RUDBGEN_TEST_COCKROACH_URL",
            Product::Firebird => "RUDBGEN_TEST_FIREBIRD_URL",
        }
    }

    fn driver_class(self) -> &'static str {
        match self {
            Product::Postgres => "org.postgresql.Driver",
            Product::MySql => "com.mysql.cj.jdbc.Driver",
            Product::MariaDb => "org.mariadb.jdbc.Driver",
            Product::MsSql => "com.microsoft.sqlserver.jdbc.SQLServerDriver",
            Product::Oracle => "oracle.jdbc.OracleDriver",
            Product::Db2 => "com.ibm.db2.jcc.DB2Driver",
            Product::TiDb => Product::MySql.driver_class(),
            Product::Cockroach => Product::Postgres.driver_class(),
            Product::Firebird => "org.firebirdsql.jdbc.FBDriver",
        }
    }

    fn jar(self) -> PathBuf {
        match self {
            Product::Postgres => driver_jar("RUDBGEN_TEST_PG_JAR", "org.postgresql", "postgresql"),
            Product::MySql => {
                driver_jar("RUDBGEN_TEST_MYSQL_JAR", "com.mysql", "mysql-connector-j")
            }
            Product::MariaDb => driver_jar(
                "RUDBGEN_TEST_MARIADB_JAR",
                "org.mariadb.jdbc",
                "mariadb-java-client",
            ),
            Product::MsSql => driver_jar(
                "RUDBGEN_TEST_MSSQL_JAR",
                "com.microsoft.sqlserver",
                "mssql-jdbc",
            ),
            Product::Oracle => driver_jar(
                "RUDBGEN_TEST_ORACLE_JAR",
                "com.oracle.database.jdbc",
                "ojdbc11",
            ),
            Product::Db2 => driver_jar("RUDBGEN_TEST_DB2_JAR", "com.ibm.db2", "jcc"),
            Product::TiDb => Product::MySql.jar(),
            Product::Cockroach => {
                let entry = profiles().entry_for("cockroachdb");
                let driver = entry.and_then(|entry| entry.driver.as_ref());
                profile_jar(
                    "RUDBGEN_TEST_COCKROACH_JAR",
                    driver.expect("the profile brings a driver"),
                )
            }
            Product::Firebird => driver_jar(
                "RUDBGEN_TEST_FIREBIRD_JAR",
                "org.firebirdsql.jdbc",
                "jaybird",
            ),
        }
    }

    /// The id of the shipped dialect profile this product is supported
    /// through; `None` for a built-in.
    fn profile_id(self) -> Option<&'static str> {
        match self {
            Product::TiDb => Some("tidb"),
            Product::Cockroach => Some("cockroachdb"),
            Product::Firebird => Some("firebird"),
            _ => None,
        }
    }

    /// That profile, as the application would hand it the bridge.
    fn profile(self) -> Option<serde_json::Value> {
        let id = self.profile_id()?;
        Some(
            profiles()
                .session_profile(id)
                .unwrap_or_else(|| panic!("the shipped profile {id} loads")),
        )
    }

    /// Whether this product folds an unquoted identifier to upper case.
    fn folds_upper(self) -> bool {
        matches!(self, Product::Oracle | Product::Db2 | Product::Firebird)
    }

    /// `(user, password)`, from the environment or the compose file's defaults.
    fn credentials(self) -> (String, String) {
        let (user_var, password_var) = match self {
            Product::Postgres => ("RUDBGEN_TEST_PG_USER", "RUDBGEN_TEST_PG_PASSWORD"),
            Product::MySql => ("RUDBGEN_TEST_MYSQL_USER", "RUDBGEN_TEST_MYSQL_PASSWORD"),
            Product::MariaDb => ("RUDBGEN_TEST_MARIADB_USER", "RUDBGEN_TEST_MARIADB_PASSWORD"),
            Product::MsSql => ("RUDBGEN_TEST_MSSQL_USER", "RUDBGEN_TEST_MSSQL_PASSWORD"),
            Product::Oracle => ("RUDBGEN_TEST_ORACLE_USER", "RUDBGEN_TEST_ORACLE_PASSWORD"),
            Product::Db2 => ("RUDBGEN_TEST_DB2_USER", "RUDBGEN_TEST_DB2_PASSWORD"),
            Product::TiDb => ("RUDBGEN_TEST_TIDB_USER", "RUDBGEN_TEST_TIDB_PASSWORD"),
            Product::Cockroach => (
                "RUDBGEN_TEST_COCKROACH_USER",
                "RUDBGEN_TEST_COCKROACH_PASSWORD",
            ),
            Product::Firebird => (
                "RUDBGEN_TEST_FIREBIRD_USER",
                "RUDBGEN_TEST_FIREBIRD_PASSWORD",
            ),
        };
        // SQL Server's `sa` password has a complexity rule `rudbgen` fails, so
        // that one image gets a login of its own; `docker/compose.yml` says the
        // same thing in its header.
        // TiDB's and CockroachDB's images come with `root` and no password.
        let (user, password) = match self {
            Product::MsSql => ("sa", "Rudbgen!Passw0rd"),
            Product::TiDb | Product::Cockroach => ("root", ""),
            _ => ("rudbgen", "rudbgen"),
        };
        (
            std::env::var(user_var).unwrap_or_else(|_| user.to_string()),
            std::env::var(password_var).unwrap_or_else(|_| password.to_string()),
        )
    }
}

/// The shipped dialect profiles, written into a folder and read from it as the
/// application does.
fn profiles() -> &'static rudbgen_core::dialects::Report {
    static PROFILES: OnceLock<rudbgen_core::dialects::Report> = OnceLock::new();
    PROFILES.get_or_init(|| {
        let dir = tempfile::tempdir().expect("a folder for the profiles");
        rudbgen_core::dialects::sync_shipped(dir.path(), rudbgen_core::dialects::SHIPPED)
            .expect("the shipped profiles are written");
        rudbgen_core::dialects::load_from(dir.path())
    })
}

/// A connected server, with the two names a `DescribeRequest` has to be
/// narrowed by.
///
/// The products disagree about which of the two a database even is. PostgreSQL
/// and SQL Server put a table in a *schema* of a catalog; MySQL's and
/// MariaDB's drivers report the database as the *catalog* and no schema at all;
/// Oracle and Db2 have no catalog and call the owning user the schema. Every describe
/// below goes through [`Server::describe`] so that difference is written once.
struct Server {
    product: Product,
    session: Session,
    catalog: Option<String>,
    schema: Option<String>,
    /// Tables to drop when the test ends, in creation order.
    tables: RefCell<Vec<String>>,
    /// Firebird's turn: its DDL takes turns between sessions, and two
    /// changing the catalog at once fail with an update conflict. Held for
    /// the whole test, and released after the tables are dropped.
    _turn: Option<MutexGuard<'static, ()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        // Reverse order, so a child that references a parent goes first. Every
        // drop is `IF EXISTS` and every failure is ignored: this runs on the way
        // out of a panicking test too, and a cleanup that panicked would replace
        // the real failure with its own.
        // Firebird 5 has no `IF EXISTS`; a table that is not there fails, and
        // the failure is ignored like any other.
        let drop = if self.product == Product::Firebird {
            "DROP TABLE"
        } else {
            "DROP TABLE IF EXISTS"
        };
        for table in self.tables.borrow().iter().rev() {
            let _ = self
                .session
                .execute(&StatementSpec::new(format!("{drop} {table}")));
        }
    }
}

impl Server {
    /// Opens the product's server, or answers `None` and says how to get one.
    fn open(product: Product) -> Option<Server> {
        let Ok(url) = std::env::var(product.url_var()) else {
            println!(
                "skipped: no {product:?} server. Start one with \
                 `docker compose -f docker/compose.yml up -d` and set {} \
                 (the URL is in that file's header).",
                product.url_var()
            );
            return None;
        };
        static FIREBIRD: Mutex<()> = Mutex::new(());
        let turn = (product == Product::Firebird).then(|| {
            FIREBIRD
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        });
        let session = connect(product, &url);

        // Asked of the server rather than parsed out of the URL: the URL may
        // leave the database to the driver's default, and a catalog request
        // has to name the one the session really landed in.
        let (catalog, schema) = match product {
            Product::Postgres | Product::Cockroach => {
                (None, Some(scalar(&session, "select current_schema()")))
            }
            // A Firebird database has no catalogs or schemas: every name is a
            // table's own.
            Product::Firebird => (None, None),
            Product::MySql | Product::MariaDb | Product::TiDb => {
                (Some(scalar(&session, "select database()")), None)
            }
            // The one product here that has both, and the only URL that names
            // no database: `master` is where a session with nothing else asked
            // for lands, and `db_name()` is how it says so.
            Product::MsSql => (
                Some(scalar(&session, "select db_name()")),
                Some(scalar(&session, "select schema_name()")),
            ),
            // Oracle's `getTables` takes no catalog at all, and the schema is
            // the connected user's — asked of the session rather than assumed
            // from the credentials, since `ALTER SESSION` can move it.
            Product::Oracle => (
                None,
                Some(scalar(
                    &session,
                    "select sys_context('userenv', 'current_schema') from dual",
                )),
            ),
            // Db2's JCC reports no catalog, and the schema is the session's
            // `CURRENT SCHEMA` — the connecting user's name until a
            // `SET SCHEMA` moves it. The register is fixed-width on the wire
            // for a schema Db2 created implicitly, hence the trim.
            Product::Db2 => (
                None,
                Some(
                    scalar(&session, "values current schema")
                        .trim_end()
                        .to_string(),
                ),
            ),
        };
        Some(Server {
            product,
            session,
            catalog,
            schema,
            tables: RefCell::new(Vec::new()),
            _turn: turn,
        })
    }

    /// Runs a statement that returns no rows.
    fn exec(&self, sql: &str) {
        self.session
            .execute(&StatementSpec::new(sql.to_string()))
            .unwrap_or_else(|error| panic!("{:?}: {sql}: {error}", self.product));
    }

    /// A table name no other test and no other run of this one uses,
    /// registered for cleanup and folded the way this product will store it.
    fn table(&self, what: &str) -> String {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let name = self.name(&format!(
            "rb_{what}_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        self.tables.borrow_mut().push(name.clone());
        name
    }

    /// A name in the case this product's catalog will hold it.
    ///
    /// Everything this file writes is unquoted, so on a folding product the
    /// server stores the upper-case spelling and `getColumns` answers it. The
    /// fold belongs here rather than in each assertion.
    fn name(&self, name: &str) -> String {
        if self.product.folds_upper() {
            name.to_uppercase()
        } else {
            name.to_string()
        }
    }

    /// A describe request narrowed to this session's catalog and schema.
    fn narrowed(&self, kind: &str) -> DescribeRequest {
        let mut request = DescribeRequest::new(kind);
        if let Some(catalog) = &self.catalog {
            request = request.with_catalog(catalog);
        }
        if let Some(schema) = &self.schema {
            request = request.with_schema(schema);
        }
        request
    }

    /// Runs a describe of `kind`, narrowed to this session.
    fn describe(&self, kind: &str) -> Vec<serde_json::Map<String, serde_json::Value>> {
        self.run(self.narrowed(kind), kind, "")
    }

    /// Runs a describe of `kind` for one table, narrowed to this session.
    fn describe_table(
        &self,
        kind: &str,
        table: &str,
    ) -> Vec<serde_json::Map<String, serde_json::Value>> {
        self.run(self.narrowed(kind).with_table(table), kind, table)
    }

    fn run(
        &self,
        request: DescribeRequest,
        kind: &str,
        what: &str,
    ) -> Vec<serde_json::Map<String, serde_json::Value>> {
        self.session
            .describe(&request)
            .unwrap_or_else(|error| panic!("{:?}: describe {kind} {what}: {error}", self.product))
            .items
    }

    /// The `describe tables` row for exactly `table`, or a panic naming what
    /// came back instead.
    ///
    /// The row has to be picked out by name rather than taken as the only one:
    /// `getTables` takes its table argument as a `LIKE` pattern, and every name
    /// this file makes has underscores in it — each of which matches any single
    /// character, so a request for `rb_parent_9_0` can quite legitimately come
    /// back with somebody else's table beside it.
    fn table_item(&self, table: &str) -> serde_json::Map<String, serde_json::Value> {
        let items = self.describe_table("tables", table);
        items
            .iter()
            .find(|item| string(item, "name") == table)
            .unwrap_or_else(|| {
                panic!(
                    "{:?}: describe tables did not list {table}: {items:?}",
                    self.product
                )
            })
            .clone()
    }

    /// One table's columns, as the catalog holds them, in ordinal order.
    fn columns(&self, table: &str) -> Vec<CatalogColumn> {
        let mut columns: Vec<CatalogColumn> = self
            .describe_table("columns", table)
            .iter()
            .map(|item| {
                // The wire contract, asserted where every reader of it passes:
                // the key is always there, carrying a value or a JSON null. A
                // driver with no REMARKS column would otherwise read as "no
                // comment", and one with no ORDINAL_POSITION as "column 0".
                for key in ["remarks", "ordinal", "is_nullable", "data_type"] {
                    assert!(
                        item.contains_key(key),
                        "{:?}: no `{key}` in a columns item: {item:?}",
                        self.product
                    );
                }
                CatalogColumn {
                    name: string(item, "name"),
                    type_name: string(item, "type_name").to_lowercase(),
                    nullable: item.get("is_nullable").and_then(serde_json::Value::as_bool),
                    ordinal: item
                        .get("ordinal")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(0),
                }
            })
            .collect();
        columns.sort_by_key(|column| column.ordinal);
        columns
    }

    /// The primary key's columns, in key order.
    fn primary_key(&self, table: &str) -> Vec<String> {
        let mut rows: Vec<(i64, String)> = self
            .describe_table("primary_keys", table)
            .iter()
            .map(|item| {
                (
                    item.get("seq")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(0),
                    string(item, "column"),
                )
            })
            .collect();
        rows.sort();
        rows.into_iter().map(|(_, column)| column).collect()
    }

    /// Every foreign key of `table`, as `(this column, referenced table,
    /// referenced column)`, sorted.
    fn references(&self, table: &str) -> Vec<(String, String, String)> {
        let mut rows: Vec<_> = self
            .describe_table("imported_keys", table)
            .iter()
            .map(|item| {
                (
                    string(item, "fk_column"),
                    string(item, "pk_table"),
                    string(item, "pk_column"),
                )
            })
            .collect();
        rows.sort();
        rows
    }

    /// Whether `table` carries a unique index called `name`.
    fn has_unique_index(&self, table: &str, name: &str) -> bool {
        self.describe_table("indexes", table).iter().any(|item| {
            item.get("name").and_then(serde_json::Value::as_str) == Some(name)
                && item.get("non_unique").and_then(serde_json::Value::as_bool) == Some(false)
        })
    }
}

/// Opens one connection to `product` at `url`.
fn connect(product: Product, url: &str) -> Session {
    open(product, &spec(product, url))
}

/// What a connection to `product` at `url` is opened with.
fn spec(product: Product, url: &str) -> ConnectionSpec {
    let (user, password) = product.credentials();
    let mut spec = ConnectionSpec::new(url.to_string(), product.driver_class())
        .with_credentials(user, password)
        .with_jars([product.jar()]);
    spec.profile = product.profile();
    if let Some(id) = product.profile_id() {
        spec.props = profiles().driver_props(id);
    }
    spec
}

fn open(product: Product, spec: &ConnectionSpec) -> Session {
    Session::open(jvm(), spec).unwrap_or_else(|error| {
        panic!("{} is set but does not connect: {error}", product.url_var())
    })
}

/// A second session on the product's server, opened the way the application
/// opens every one of its own: read-only, with auto-commit off.
///
/// Only after a [`Server`] of the product, which has checked the URL is set.
fn reader(product: Product, keep_alive: Option<KeepAliveSpec>) -> Session {
    let url = std::env::var(product.url_var()).expect("the server is open, so its URL is set");
    let mut spec = spec(product, &url);
    spec.read_only = true;
    spec.auto_commit = false;
    spec.keep_alive = keep_alive;
    open(product, &spec)
}

/// A column as the catalog reports it, which is the only reading these tests
/// trust.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogColumn {
    name: String,
    /// Lower-cased: PostgreSQL says `int4` and MySQL says `INT`, and the case
    /// is the driver's habit rather than anything worth asserting.
    type_name: String,
    /// `IS_NULLABLE`, as JDBC's tri-state. `None` is "the driver does not
    /// know", which none of these six ever answers.
    nullable: Option<bool>,
    /// `ORDINAL_POSITION`. The template model numbers columns by it, so a
    /// driver that answered them out of order would reorder a generated class.
    ordinal: i64,
}

/// A string field of a describe item, or a panic.
fn string(item: &serde_json::Map<String, serde_json::Value>, key: &str) -> String {
    item.get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| panic!("no `{key}` in {item:?}"))
        .to_string()
}

/// The first column of the first row of `sql`, as text.
fn scalar(session: &Session, sql: &str) -> String {
    let batch = session
        .execute(&StatementSpec::new(sql.to_string()))
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .fetch(200)
        .expect("the batch decodes");
    text(&batch, 0, 0).unwrap_or_else(|| panic!("{sql} answered NULL"))
}

/// One cell, as text.
fn text(batch: &Batch, row: usize, column: usize) -> Option<String> {
    match batch.value(row, column)? {
        Value::Null => None,
        Value::Str(text) => Some(text.to_string()),
        Value::I64(value) => Some(value.to_string()),
        other => Some(format!("{other:?}")),
    }
}

/// Opens the product's server, or returns from the test having said why not.
///
/// A macro rather than a function because the `return` has to happen in the
/// test body: a skipped test is one that passed by doing nothing, and that is
/// what keeps this file out of the way of a checkout with no Docker.
macro_rules! server {
    ($product:expr) => {
        match Server::open($product) {
            Some(server) => server,
            None => return,
        }
    };
}

/// One test per product for a suite that runs against each of them, named
/// `<name>::<product>`, so that a filter on the product's name still selects
/// every test of its server, the way CI runs Db2's on their own.
///
/// The list here is the one list of products a shared suite runs on: a
/// product added to [`Product`] is added here, and every shared suite then
/// runs against it.
macro_rules! on_every_product {
    ($name:ident => $suite:ident) => {
        on_products!($name => $suite:
            postgres Postgres,
            mysql MySql,
            mariadb MariaDb,
            mssql MsSql,
            oracle Oracle,
            db2 Db2,
            tidb TiDb,
            cockroach Cockroach,
            firebird Firebird,
        );
    };
}

/// [`on_every_product`] for a suite only some products run: the ones listed.
macro_rules! on_products {
    ($name:ident => $suite:ident: $($test:ident $product:ident),+ $(,)?) => {
        mod $name {
            use super::*;
            $(
                #[test]
                fn $test() {
                    let server = server!(Product::$product);
                    $suite(&server);
                }
            )+
        }
    };
}

// --- the fixture -----------------------------------------------------------

/// A parent, a child that references it, and a unique index — spelled in the
/// subset of SQL all six products accept unchanged.
///
/// `integer` and `varchar(n)` are synonyms every one of them takes, and the key
/// and reference clauses are written out as table constraints rather than
/// inline: MySQL parses a column-level `REFERENCES` and then silently ignores
/// it, which would make [`imported_keys_carry_both_ends_of_the_reference`] pass
/// against nothing at all on two of the six.
fn create_fixture(server: &Server) -> (String, String, String) {
    let parent = server.table("parent");
    let child = server.table("child");
    server.exec(&format!(
        "create table {parent} (\
           id integer not null, \
           code varchar(20) not null, \
           label varchar(40), \
           primary key (id))"
    ));
    server.exec(&format!(
        "create table {child} (\
           id integer not null, \
           parent_id integer not null, \
           note varchar(40), \
           primary key (id), \
           foreign key (parent_id) references {parent} (id))"
    ));
    let unique = server.name(&format!("{parent}_ux"));
    server.exec(&format!("create unique index {unique} on {parent} (code)"));
    (parent, child, unique)
}

/// Everything the template model is built from, read back off one server.
fn metadata_round_trip(server: &Server) {
    let (parent, child, unique) = create_fixture(server);

    // `schemas` and `catalogs`: whichever of the two this product files a table
    // under has to list the one the session is actually in, or every narrowed
    // request below would be narrowing to a name the driver never answers.
    if let Some(schema) = &server.schema {
        let names: Vec<String> = server
            .describe("schemas")
            .iter()
            .map(|item| string(item, "name"))
            .collect();
        assert!(
            names.contains(schema),
            "{:?}: getSchemas does not list {schema}: {names:?}",
            server.product
        );
    }
    if let Some(catalog) = &server.catalog {
        let names: Vec<String> = server
            .describe("catalogs")
            .iter()
            .map(|item| string(item, "name"))
            .collect();
        assert!(
            names.contains(catalog),
            "{:?}: getCatalogs does not list {catalog}: {names:?}",
            server.product
        );
    }

    // `tables`: the explorer tree draws the type, and the *views* toggle filters
    // on it, so a product that answered something other than TABLE here would
    // hide every table behind that toggle.
    let item = server.table_item(&parent);
    assert_eq!(
        item.get("type").and_then(serde_json::Value::as_str),
        Some("TABLE"),
        "{:?}: {item:?}",
        server.product
    );
    assert!(
        item.contains_key("remarks"),
        "{:?}: no `remarks` in a tables item: {item:?}",
        server.product
    );

    // `columns`: names, order and nullability, which is most of what a template
    // renders per column.
    let columns = server.columns(&child);
    let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
    assert_eq!(
        names,
        [
            server.name("id"),
            server.name("parent_id"),
            server.name("note")
        ]
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>(),
        "{:?}",
        server.product
    );
    assert_eq!(columns[0].nullable, Some(false), "{:?}", server.product);
    assert_eq!(columns[2].nullable, Some(true), "{:?}", server.product);
    assert!(
        !columns[2].type_name.is_empty(),
        "{:?}: a column with no type name",
        server.product
    );
    // Ordinals are one-based in JDBC and the model relies on it: a zero-based
    // driver would put `${no}` one out on every generated file.
    assert_eq!(columns[0].ordinal, 1, "{:?}", server.product);

    // `primary_keys`: in KEY_SEQ order, which is what makes a composite key
    // usable at all.
    assert_eq!(
        server.primary_key(&child),
        vec![server.name("id")],
        "{:?}",
        server.product
    );

    // `imported_keys`: both ends, which is the whole of D8.
    assert_eq!(
        server.references(&child),
        vec![(server.name("parent_id"), parent.clone(), server.name("id"))],
        "{:?}",
        server.product
    );
    // And the child has no exported keys of its own — the direction really is
    // a different query and not the same rows relabelled.
    assert!(
        server.describe_table("exported_keys", &child).is_empty(),
        "{:?}: the child is referenced by nothing",
        server.product
    );

    // `indexes`: uniqueness, which the inspector shows and a template can key
    // a lookup method off.
    assert!(
        server.has_unique_index(&parent, &unique),
        "{:?}: {unique} is missing or not unique in {:?}",
        server.product,
        server.describe_table("indexes", &parent)
    );
}

// --- one test per product --------------------------------------------------

on_every_product!(answers_every_metadata_kind_the_model_needs => metadata_round_trip);

/// Db2's comments reach the model through the driver alone.
///
/// The bridge's comment repair asks a vendor catalog only for the products
/// whose drivers hide what the server holds, and Db2 is not one of them: JCC
/// reads `REMARKS` out of `SYSCAT.TABLES` and `SYSCAT.COLUMNS` itself. This is
/// what keeps it off that list — a `COMMENT ON` read back through
/// `describe tables` and `describe columns` with nothing else asked.
#[test]
fn db2_comments_come_back_as_remarks() {
    let server = server!(Product::Db2);
    let t = server.table("comment");
    server.exec(&format!(
        "create table {t} (id integer not null, note varchar(40))"
    ));
    server.exec(&format!("comment on table {t} is 'A commented table'"));
    server.exec(&format!(
        "comment on column {t}.note is 'A commented column'"
    ));

    let item = server.table_item(&t);
    assert_eq!(
        item.get("remarks").and_then(serde_json::Value::as_str),
        Some("A commented table"),
        "{item:?}"
    );
    let note = server.name("note");
    let columns = server.describe_table("columns", &t);
    let column = columns
        .iter()
        .find(|item| string(item, "name") == note)
        .unwrap_or_else(|| panic!("no {note} in {columns:?}"));
    assert_eq!(
        column.get("remarks").and_then(serde_json::Value::as_str),
        Some("A commented column"),
        "{column:?}"
    );
}

/// A refused statement says what was wrong in words, not only in codes.
///
/// IBM's JCC answers `getMessage` with `SQLCODE=-204, SQLSTATE=42704,
/// SQLERRMC=...` and nothing a person reads, unless the connection asks it to
/// fetch the server's own text; the bridge asks on every JCC session that has
/// not said otherwise. A custom query with a typo in it is where a rudbgen user
/// meets this.
#[test]
fn db2_errors_carry_the_servers_own_message() {
    let server = server!(Product::Db2);
    let error = server
        .session
        .execute(&StatementSpec::new("select * from rb_no_such_table"))
        .expect_err("there is no such table");
    let text = error.to_string();
    assert!(text.contains("42704"), "{text}");
    assert!(text.contains("is an undefined name"), "{text}");
}

/// The products a shipped profile describes, their comments read back through
/// the session the profile opened: TiDB's from `information_schema` by the
/// MySQL vendor its profile stands on, CockroachDB's and Firebird's from what
/// their drivers report. Not ASCII, so that a connection character set that
/// loses them shows.
fn profiled_comments(server: &Server) {
    let t = server.table("comment");
    let note = server.name("note");
    match server.product {
        Product::TiDb => server.exec(&format!(
            "create table {t} (id integer not null, note varchar(40) comment '메모 / the note') \
             comment = '주문 / orders'"
        )),
        _ => {
            server.exec(&format!(
                "create table {t} (id integer not null, note varchar(40))"
            ));
            server.exec(&format!("comment on table {t} is '주문 / orders'"));
            server.exec(&format!(
                "comment on column {t}.{note} is '메모 / the note'"
            ));
        }
    }
    let item = server.table_item(&t);
    assert_eq!(
        item.get("remarks").and_then(serde_json::Value::as_str),
        Some("주문 / orders"),
        "{:?}: {item:?}",
        server.product
    );
    let columns = server.describe_table("columns", &t);
    let column = columns
        .iter()
        .find(|item| string(item, "name") == note)
        .unwrap_or_else(|| panic!("no {note} in {columns:?}"));
    assert_eq!(
        column.get("remarks").and_then(serde_json::Value::as_str),
        Some("메모 / the note"),
        "{:?}: {column:?}",
        server.product
    );
}

on_products!(profiled_products_read_their_comments => profiled_comments:
    tidb TiDb,
    cockroach Cockroach,
    firebird Firebird,
);

// --- the application's own session -----------------------------------------

/// What a read leaves behind on the session the application opens: nothing.
///
/// A custom query that fails does not take the reads after it along, a write
/// never reaches the database — refused by the products that enforce
/// `setReadOnly`, undone with its transaction on the others — and no lock
/// outlives the read that took it, so somebody else can still change the table.
fn reads_leave_nothing_behind(server: &Server) {
    let (parent, child, _) = create_fixture(server);
    let reader = reader(server.product, None);
    let count = format!("select count(*) from {parent}");

    for _ in 0..2 {
        reader
            .execute(&StatementSpec::new("select nothing from rb_no_such_table"))
            .expect_err("there is no such table");
        let columns = reader
            .describe(&server.narrowed("columns").with_table(&parent))
            .unwrap_or_else(|error| {
                panic!("{:?}: a read after a failed one: {error}", server.product)
            })
            .items;
        assert_eq!(columns.len(), 3, "{:?}: {columns:?}", server.product);
        assert_eq!(scalar(&reader, &count), "0", "{:?}", server.product);
    }

    let _ = reader.execute(&StatementSpec::new(format!(
        "insert into {parent} (id, code) values (1, 'one')"
    )));
    assert_eq!(scalar(&reader, &count), "0", "{:?}", server.product);

    // The timeout is for the failure this is here to catch: a table the reader
    // still holds is waited for, on some products without an end.
    for table in [&child, &parent] {
        let sql = format!("drop table {table}");
        server
            .session
            .execute(&StatementSpec::new(&sql).with_timeout_s(20))
            .unwrap_or_else(|error| panic!("{:?}: {sql}: {error}", server.product));
    }
}

// TiDB among them through its profile's connection properties alone: it refuses
// the `SET SESSION TRANSACTION READ ONLY` Connector/J sends without them.
on_products!(a_read_leaves_nothing_behind => reads_leave_nothing_behind:
    postgres Postgres,
    mysql MySql,
    mariadb MariaDb,
    mssql MsSql,
    oracle Oracle,
    db2 Db2,
    tidb TiDb,
    cockroach Cockroach,
    firebird Firebird,
);

/// The same on PostgreSQL, as the server sees it: between two reads the session
/// is idle, and not in a transaction, aborted or otherwise.
///
/// The transactions themselves have to stay. pgjdbc enforces `setReadOnly` by
/// starting them `READ ONLY`, so a session with auto-commit on would run the
/// two writes below.
#[test]
fn a_postgres_session_is_idle_between_reads() {
    let server = server!(Product::Postgres);
    let reader = reader(Product::Postgres, None);
    let pid = scalar(&reader, "select pg_backend_pid()");
    let state = || {
        scalar(
            &server.session,
            &format!("select state from pg_stat_activity where pid = {pid}"),
        )
    };
    let tables = server.narrowed("tables");
    assert_eq!(state(), "idle", "after a query");

    reader.describe(&tables).expect("the tables");
    assert_eq!(state(), "idle", "after a describe");
    reader.info().expect("the session information");
    assert_eq!(state(), "idle", "after the session information");
    reader.ping().expect("a ping");
    assert_eq!(state(), "idle", "after a ping");
    reader
        .execute(&StatementSpec::new("select nothing from rb_no_such_table"))
        .expect_err("there is no such table");
    assert_eq!(state(), "idle", "after a query that failed");
    reader.describe(&tables).expect("a read after a failed one");

    let t = server.table("refused");
    server.exec(&format!("create table {t} (id integer)"));
    for sql in [
        format!("insert into {t} values (1)"),
        format!("create table {t}_too (id integer)"),
    ] {
        let error = reader
            .execute(&StatementSpec::new(&sql))
            .expect_err("a read-only session writes nothing");
        let Error::Bridge(error) = error else {
            panic!("expected an error envelope, got {error:?}")
        };
        assert_eq!(error.sql_state.as_deref(), Some("25006"), "{sql}: {error}");
        assert_eq!(state(), "idle", "after a write that was refused");
    }

    // Rows still on the server are fetched from the transaction their query
    // started, so that one outlives the reads that come between two batches.
    let cursor = reader
        .execute(&StatementSpec::new("select generate_series(1, 5)").with_fetch_size(2))
        .expect("the rows");
    assert_eq!(cursor.fetch(2).expect("the first batch").rows(), 2);
    reader
        .describe(&tables)
        .expect("a read between two batches");
    assert_eq!(state(), "idle in transaction", "with rows left to fetch");
    assert_eq!(cursor.fetch(10).expect("the rest").rows(), 3);
    cursor.close().expect("the cursor closes");
    assert_eq!(state(), "idle", "after the cursor closed");

    std::thread::scope(|scope| {
        let running = scope.spawn(|| reader.execute(&StatementSpec::new("select pg_sleep(60)")));
        for _ in 0..100 {
            if state() == "active" {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        reader.cancel().expect("the cancel is answered");
        running
            .join()
            .expect("the thread survives")
            .expect_err("a canceled query fails");
    });
    assert_eq!(state(), "idle", "after a query that was canceled");
    reader
        .describe(&tables)
        .expect("a read after a canceled one");
}

/// A keep-alive query runs on the same connection and fails like any other.
#[test]
fn a_failing_keep_alive_leaves_a_postgres_session_readable() {
    let server = server!(Product::Postgres);
    let reader = reader(
        Product::Postgres,
        Some(KeepAliveSpec {
            enabled: true,
            interval_s: 1,
            query: "select nothing from rb_no_such_table".to_string(),
        }),
    );
    let pid = scalar(&reader, "select pg_backend_pid()");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        scalar(
            &server.session,
            &format!("select state from pg_stat_activity where pid = {pid}"),
        ),
        "idle"
    );
    reader
        .describe(&server.narrowed("tables"))
        .expect("a read after the keep-alive failed");
}
