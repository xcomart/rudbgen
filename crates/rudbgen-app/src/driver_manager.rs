//! The JDBC driver manager: which drivers exist, where their JARs are, and how
//! to fetch one from Maven Central.
//!
//! Edits [`DriverStore`] and nothing else. It opens on top of the connection
//! dialog — the two are one workflow, since the first thing a new profile needs
//! is a driver with a JAR behind it — and reports back through
//! [`DriverManagerEvent`] so that the picker reloads when a driver is added or
//! removed.
//!
//! # A JAR arrives one of two ways
//!
//! Either the user points at a copy they already have ([`DriverManager::add_jars`],
//! a platform file dialog), or rudbgen fetches it from the coordinate the
//! definition carries ([`DriverManager::download`]). Both end in the same place:
//! a path in [`DriverDef::jars`], which is the class path the bridge builds an
//! isolated loader from.
//!
//! # The class name is looked up, not typed
//!
//! [`DriverManager::detect_class`] asks the bridge which `java.sql.Driver`
//! implementations the registered JARs hold ([`Jvm::probe_drivers`][probe]), so
//! the user does not have to find a fully qualified class name in a vendor's
//! documentation. The scan never runs a static initializer, so looking at a file
//! opens no socket and loads no native library.
//!
//! [probe]: rudbgen_jdbc::Jvm::probe_drivers
//!
//! # The four custom queries, and the button that tries them
//!
//! Architecture document D9: a driver definition carries four SQL overrides —
//! the table list, the column list and the two comment queries — because for
//! some products they are the only way to get a table list at all. Their
//! failure mode in jdbgen is what the **Test** button is for: one missing
//! label failed the whole run and said nothing about which. Test runs the
//! statement against a session — the one that is open on this driver, or a
//! temporary one opened from the connection form — and reads the result's
//! labels back against
//! [`CustomQueryKind::required_labels`](rudbgen_core::CustomQueryKind::required_labels)
//! and
//! [`positional_columns`](rudbgen_core::CustomQueryKind::positional_columns),
//! so that "missing labels: IS_KEY" is said here rather than discovered
//! halfway through a generation run.
//!
//! Three outcomes that are *not* the same thing, and are not worded as if they
//! were: an archive with no driver in it means the wrong file was picked — a
//! sources or javadoc JAR, which is the mistake people actually make; a damaged
//! archive means a broken download; a path that is not there means the file
//! moved. Each names its own fix.
//!
//! # The download does not block the window
//!
//! [`maven::download`] is synchronous and runs on a background task; progress
//! arrives on a channel that a `cx.spawn` drains into the view. Canceling sets
//! a flag the download checks once per chunk, so the button takes effect within
//! one read rather than at the end of the transfer.

use rugpui::SmoothScrollExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{
    App, Context, DragMoveEvent, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    MouseButton, MouseUpEvent, PathPromptOptions, Render, ScrollHandle, SharedString, Task, Window,
    div, img, prelude::*, px,
};
use rudbgen_core::{ConnectionProfile, CustomQueryKind, DriverDef, DriverStore, drivers_dir};
use rudbgen_jdbc::{BridgeErrorKind, DriverProbe, Error as JdbcError, StatementSpec};
use rugpui::{
    Button, ButtonVariant, Checkbox, DraggedThumb, Scrollbar, ScrollbarAxis, ScrollbarState,
    TextInput, Theme, form_row, hide_later, hide_now, scroll_to, scrolled, theme,
};
use rugpui_editor::{EditorView, SqlHighlighter};

use crate::app_settings;
use crate::connection::{self, ConnectError, Connected, Credentials, SessionHandle};
use crate::generate_pane::read_modify_write;
use crate::i18n::ts;
use crate::icons;
use crate::maven::{self, Cancel, Coordinate, DownloadError, Progress};

/// Element id of the driver list's overlay scroll indicator.
const LIST_SCROLLBAR: &str = "driver-list-scrollbar";

/// Element id of the detail pane's overlay scroll indicator.
const BODY_SCROLLBAR: &str = "driver-body-scrollbar";

/// Width of the driver list column.
const LIST_WIDTH: f32 = 200.;

/// Edge length of the product logo beside each driver of the list: as tall as
/// the row's two lines of text are, so it stands beside both.
const DRIVER_MARK_SIZE: f32 = 20.;

/// Height at which the two columns start scrolling.
const BODY_MAX_HEIGHT: f32 = 460.;

/// Height of each custom-query SQL editor: about six lines, enough to read a
/// `select` with its `where` line without the field becoming the dialog.
/// Anything longer scrolls inside it, the way the editor already does
/// everywhere else it is hosted.
const QUERY_EDITOR_HEIGHT: f32 = 132.;

/// Tab order of the manager's controls.
mod tab {
    /// First index of the driver list; one per driver from there.
    pub const LIST: isize = 300;
    /// Ceiling of the list's range, so a long driver list cannot run into the
    /// form below it.
    pub const LIST_LIMIT: isize = 399;
    /// Display name.
    pub const NAME: isize = 400;
    /// Driver class.
    pub const CLASS: isize = 410;
    /// The "detect it from the JAR" button beside the class.
    pub const DETECT: isize = 411;
    /// First index of the rows offered when a JAR holds several drivers.
    ///
    /// Nine of them before the URL template's index, which is more drivers than
    /// any archive has ever shipped; a tenth would simply share the last index.
    pub const PROBE_CHOICE: isize = 412;
    /// URL template.
    pub const URL_TEMPLATE: isize = 420;
    /// Default port.
    pub const PORT: isize = 430;
    /// SQL dialect id.
    pub const DIALECT: isize = 440;
    /// Maven coordinate.
    pub const MAVEN: isize = 450;
    /// The download button beside the coordinate.
    pub const DOWNLOAD: isize = 455;
    /// "Add JAR…".
    pub const ADD_JAR: isize = 460;
    /// First index of the per-JAR remove buttons.
    pub const REMOVE_JAR: isize = 461;
    /// Whether the product has no user and no password to ask for.
    pub const NO_AUTH: isize = 465;
    /// The three values the custom-query test substitutes.
    pub const TEST_CATALOG: isize = 466;
    /// The schema the test substitutes.
    pub const TEST_SCHEMA: isize = 467;
    /// The table the two per-table statements are tested against.
    pub const TEST_TABLE: isize = 468;
    /// First index of the four custom-query rows; three controls each — the
    /// tick, the statement and the test button — so a row is
    /// `QUERY + kind * QUERY_STRIDE`.
    pub const QUERY: isize = 470;
    /// Controls per custom-query row.
    pub const QUERY_STRIDE: isize = 3;
    /// New driver.
    pub const NEW: isize = 500;
    /// Delete driver.
    pub const DELETE: isize = 510;
    /// Close.
    pub const CLOSE: isize = 520;
    /// Save.
    pub const SAVE: isize = 530;
}

/// What the manager tells the dialog that opened it.
pub enum DriverManagerEvent {
    /// A driver was added, edited or removed and `drivers.json` was rewritten.
    /// The connection dialog re-reads its picker.
    Changed,
    /// The manager was closed.
    Dismissed,
}

/// Where a driver-class probe has got to.
enum Probe {
    /// The scan is running. The task is held rather than detached so that
    /// closing the manager abandons it.
    Running {
        /// Dropped, and so canceled, with the manager.
        _task: Task<()>,
    },
    /// Several drivers were found and the user has to say which.
    Choosing {
        /// Every class found, the declared services first.
        candidates: Vec<String>,
        /// The one [`DriverProbe::recommended`] would pick, preselected.
        recommended: Option<String>,
    },
}

/// Why a probe produced no class name.
///
/// Four cases rather than one string, because each has a different fix and the
/// UI says so; see [`DriverManager::probed`].
#[derive(Debug)]
enum ProbeFailure {
    /// The JVM would not start — no Java runtime, or no bridge JAR.
    Jvm(String),
    /// A registered JAR is not where the definition says it is.
    Missing(String),
    /// The archive could not be read to the end.
    Damaged(String),
    /// Anything else the JNI layer reported.
    Other(String),
}

impl From<JdbcError> for ProbeFailure {
    fn from(error: JdbcError) -> Self {
        match error {
            JdbcError::JvmStart(message) => ProbeFailure::Jvm(message),
            // The bridge tells the two archive failures apart for us: a path
            // that is not there is `driver`, a stream that dies part way
            // through is `io`.
            JdbcError::Bridge(bridge) => match bridge.kind {
                BridgeErrorKind::Driver => ProbeFailure::Missing(bridge.message),
                BridgeErrorKind::Io => ProbeFailure::Damaged(bridge.message),
                _ => ProbeFailure::Other(bridge.to_string()),
            },
            other => ProbeFailure::Other(other.to_string()),
        }
    }
}

/// The classes a probe offers, in the order to offer them.
///
/// The `META-INF/services` declarations first — that is the vendor naming its
/// own entry point — then whatever the scan turned up that the declaration did
/// not already cover. Deduplicated, because the two lists overlap for every
/// well-formed driver JAR.
fn candidates_of(probe: &DriverProbe) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for class in probe.services.iter().chain(probe.classes.iter()) {
        if !found.contains(class) {
            found.push(class.clone());
        }
    }
    found
}

/// What a probe failure is shown as.
///
/// Separate from [`DriverManager::probed`] so that "a damaged archive says the
/// download is broken" can be asserted without a window.
fn probe_message(failure: &ProbeFailure) -> SharedString {
    match failure {
        ProbeFailure::Jvm(error) => ts!("driver.probe_jvm_failed", error = error.clone()),
        ProbeFailure::Missing(error) => ts!("driver.probe_missing", error = error.clone()),
        ProbeFailure::Damaged(error) => ts!("driver.probe_damaged", error = error.clone()),
        ProbeFailure::Other(error) => ts!("driver.probe_failed", error = error.clone()),
    }
}

/// Where the **Test** button gets a session from.
///
/// Two answers, in this order: a session the workspace already has open on
/// this driver, which costs nothing and tests against the database the user is
/// actually looking at; or the connection form's draft, from which a temporary
/// session is opened and closed again around the one statement. A driver the
/// neither names is not testable, and the button says so rather than opening a
/// connection to whatever happens to be at hand.
pub struct TestTarget {
    /// Driver the profile below connects through.
    pub driver_id: String,
    /// The connection form's draft, for opening a session of our own.
    pub profile: ConnectionProfile,
    /// The password typed into the form, which may not be the saved one.
    pub password: Option<String>,
    /// A session already open on `driver_id`, used as it stands.
    pub session: Option<SessionHandle>,
}

/// How many rows the test statement is allowed to bring back.
///
/// The test is about the *shape* of the result, not its contents: the labels
/// are known from the first row's metadata and the count is only there to say
/// that something came back. A cap keeps a `select *` over a million-row
/// catalog from being fetched into a dialog nobody asked to fill.
const TEST_ROW_LIMIT: u32 = 200;

/// How the four custom-query rows are numbered, in
/// [`CustomQueryKind::ALL`] order.
fn kind_index(kind: CustomQueryKind) -> usize {
    CustomQueryKind::ALL
        .iter()
        .position(|other| *other == kind)
        .expect("every kind is in ALL")
}

/// What a custom query's result set turned out to look like.
///
/// The two facts the contract is checked against — which labels came back, and
/// how many columns there were — plus the row count, which is the difference
/// between "the statement is right" and "the statement is right and this
/// database has nothing to say".
#[derive(Debug, Default, PartialEq, Eq)]
struct Shape {
    /// The labels of the result set, upper-cased, in order.
    labels: Vec<String>,
    /// Rows the statement produced, up to [`TEST_ROW_LIMIT`].
    rows: usize,
}

impl Shape {
    /// What is wrong with this result for a query of `kind`, if anything.
    ///
    /// Reads by label for the two lists and by count for the two comment
    /// queries, which is exactly how the metadata reader will read them —
    /// jdbgen's contract, checked here rather than discovered in the middle of
    /// a generation run.
    ///
    /// A positional query is complained about only when it comes back *narrow*.
    /// The reader — `rudbgen_meta`'s `Rows::require_width` — takes the first
    /// `n` columns and ignores whatever follows, so a
    /// `select name, comment, owner from …` — the shape a user gets by adding a
    /// column to a working statement — runs perfectly well and must not be
    /// reported here as broken. The test and the reader now answer the same
    /// question: are the columns the reader indexes there at all?
    fn complaint(&self, kind: CustomQueryKind) -> Option<SharedString> {
        if let Some(wanted) = kind.positional_columns()
            && self.labels.len() < wanted
        {
            return Some(ts!(
                "custom_query.wrong_columns",
                expected = wanted.to_string(),
                actual = self.labels.len().to_string()
            ));
        }
        let missing: Vec<&str> = kind
            .required_labels()
            .iter()
            .filter(|label| !self.labels.iter().any(|found| found == *label))
            .copied()
            .collect();
        (!missing.is_empty()).then(|| ts!("custom_query.missing", labels = missing.join(", ")))
    }
}

/// Runs `statement` on `session` and reports the shape of what came back.
///
/// **Blocks.** Called from `cx.background_spawn`.
///
/// A statement that produced no result set at all — an `update`, a `call` —
/// comes back with no labels, which the contract check then reports as every
/// label missing. That is the right answer: a table list that returns nothing
/// to read is as broken as one that returns the wrong names.
fn shape_of(session: &rudbgen_jdbc::Session, statement: &str) -> Result<Shape, ConnectError> {
    let spec = StatementSpec {
        max_rows: TEST_ROW_LIMIT,
        ..StatementSpec::new(statement).with_fetch_size(TEST_ROW_LIMIT)
    };
    let cursor = session.execute(&spec)?;
    let labels: Vec<String> = cursor
        .columns()
        .iter()
        // The *label* is what a `TABLE_NAME as "TABLE_CAT"` alias renames the
        // column to, and the label is what the contract is written in; the
        // name underneath it is the driver's business.
        .map(|column| {
            column
                .label
                .as_deref()
                .or(column.name.as_deref())
                .unwrap_or_default()
                .to_uppercase()
        })
        .collect();
    let rows = if cursor.result().has_result_set {
        cursor.fetch(TEST_ROW_LIMIT)?.rows()
    } else {
        0
    };
    // Closed here rather than left to the session: a cursor per press of a
    // button people press repeatedly is a leak with a shape.
    if let Err(error) = cursor.close() {
        log::warn!("the custom-query test cursor did not close: {error:#}");
    }
    Ok(Shape { labels, rows })
}

/// Fills the `${name}` holes of a custom query with what the test row offers.
///
/// A hole whose value is blank is **left standing**, deliberately: the
/// statement then fails naming `${schema}`, which tells the user that this
/// query needs one, where substituting the empty string would produce a
/// `where owner = ''` that answers nothing and looks like the query's fault.
fn substitute_values(sql: &str, values: &[(&str, String)]) -> String {
    let mut out = sql.to_string();
    for (name, value) in values {
        if value.is_empty() {
            continue;
        }
        out = out.replace(&format!("${{{name}}}"), value);
    }
    out
}

/// The example shown in an empty custom-query field.
///
/// Real statements, none of them a word in any language, so none is
/// translated: what a user needs from an empty field is the shape of the
/// answer, and the shape is the label list.
fn query_placeholder(kind: CustomQueryKind) -> SharedString {
    match kind {
        CustomQueryKind::Tables => {
            "select TABLE_CATALOG as \"TABLE_CAT\", TABLE_SCHEMA as \"TABLE_SCHEM\", \
             TABLE_NAME, TABLE_TYPE, REMARKS from information_schema.tables \
             where TABLE_SCHEMA = '${schema}'"
        }
        CustomQueryKind::Columns => {
            "select TABLE_CATALOG as \"TABLE_CAT\", TABLE_SCHEMA as \"TABLE_SCHEM\", \
             TABLE_NAME, COLUMN_NAME, DATA_TYPE, TYPE_NAME, COLUMN_SIZE, NULLABLE, \
             REMARKS, COLUMN_DEF, IS_KEY from information_schema.columns \
             where TABLE_SCHEMA = '${schema}' and TABLE_NAME = '${table}'"
        }
        CustomQueryKind::TableComments => {
            "select table_name, comments from all_tab_comments where owner = '${schema}'"
        }
        CustomQueryKind::ColumnComments => {
            "select column_name, comments from all_col_comments \
             where owner = '${schema}' and table_name = '${table}'"
        }
    }
    .into()
}

/// A download in flight.
struct Download {
    /// What is being fetched, for the message.
    file_name: SharedString,
    /// How far it has got.
    progress: Progress,
    /// The flag the cancel button raises.
    cancel: Cancel,
}

/// The driver manager view.
pub struct DriverManager {
    /// The store as it stands, including unsaved edits to the selected driver.
    store: DriverStore,
    /// Id of the driver being edited, or `None` when the store is empty.
    selected: Option<String>,
    /// A download in flight, if any.
    download: Option<Download>,
    /// A driver-class probe running, or waiting for the user to pick.
    probe: Option<Probe>,
    /// Message strip under the form.
    status: Option<SharedString>,
    /// Whether the message is a failure rather than a report.
    status_is_error: bool,
    /// Whether the delete confirmation is showing.
    confirming: bool,
    /// The drivers as `drivers.json` last held them, which every question
    /// about unsaved edits is a comparison against, and what a save compares
    /// with to write only what was changed here.
    saved: DriverStore,
    /// Why `drivers.json` could not be read when the manager opened, while
    /// that still stands. Shown whenever nothing newer is.
    load_error: Option<SharedString>,
    /// The file read and written in place of the application's own, for a
    /// test; `None` is the application's.
    file: Option<PathBuf>,
    /// Whether "discard your edits?" is up; the connection dialog draws it,
    /// over the whole window rather than inside the panel this is drawn in.
    discarding: bool,
    /// Width of the form's label column, the widest of its labels in the
    /// language on screen; measured as each frame is drawn.
    label_width: gpui::Pixels,
    /// Focus of the manager's root.
    focus_handle: FocusHandle,
    /// Scroll of the driver list.
    list_scroll: ScrollHandle,
    /// Whether the list's overlay bar is on screen.
    list_scrollbar: ScrollbarState,
    /// Scroll of the detail pane.
    body_scroll: ScrollHandle,
    /// Whether the detail pane's overlay bar is on screen.
    body_scrollbar: ScrollbarState,
    /// Display name of the selected driver.
    name_input: Entity<TextInput>,
    /// Fully qualified driver class.
    class_input: Entity<TextInput>,
    /// URL skeleton with `{placeholder}` holes.
    url_template_input: Entity<TextInput>,
    /// Port the connection editor pre-fills; blank for a file-backed database.
    port_input: Entity<TextInput>,
    /// SQL dialect id.
    dialect_input: Entity<TextInput>,
    /// The dialect profiles of the configuration directory, as last read:
    /// what the note under the dialect says of the profile it names.
    profiles: Arc<rudbgen_core::dialects::Report>,
    /// Maven coordinate, `group:artifact:version`.
    maven_input: Entity<TextInput>,
    /// The four custom-query statements, in [`CustomQueryKind::ALL`] order.
    ///
    /// SQL-highlighted rather than a plain field, since a driver's table list
    /// or comment query is exactly the kind of `select` a color hint on
    /// `${schema}` and its keywords is worth having. Read-only whenever the
    /// row's tick is off: a statement that would not run is not a statement
    /// to be typing over by mistake.
    query_editors: [Entity<EditorView>; 4],
    /// Catalog the test substitutes for `${catalog}`; blank leaves the hole.
    test_catalog_input: Entity<TextInput>,
    /// Schema the test substitutes for `${schema}`.
    test_schema_input: Entity<TextInput>,
    /// Table the two per-table statements are tested against.
    test_table_input: Entity<TextInput>,
    /// Where a test gets its session; `None` until the connection dialog says.
    test_target: Option<TestTarget>,
    /// The kind whose test is running, and the task running it.
    testing: Option<(CustomQueryKind, Task<()>)>,
    /// What the last test of each kind said, in [`CustomQueryKind::ALL`] order.
    test_result: [Option<(SharedString, bool)>; 4],
}

impl DriverManager {
    /// Builds the manager over the drivers on disk.
    ///
    /// A `drivers.json` that cannot be read is reported and the built-in
    /// definitions are shown instead. They are only shown: [`Self::write`]
    /// leaves the file alone for as long as it cannot be read.
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self::over(None, cx)
    }

    /// The manager over `file`, or over the application's own.
    fn over(file: Option<PathBuf>, cx: &mut Context<Self>) -> Self {
        let field = |cx: &mut Context<Self>, placeholder: SharedString, index: isize| {
            cx.new(move |cx| TextInput::new(cx).placeholder(placeholder).tab_index(index))
        };
        // `Enter` in the coordinate field fetches it, as the button beside it
        // does — deferred, because the field is still leased while its own
        // submit runs and the download reads the form back.
        let weak = cx.weak_entity();
        let maven_input = cx.new(move |cx| {
            TextInput::new(cx)
                .placeholder(SharedString::from("org.postgresql:postgresql:42.7.15"))
                .tab_index(tab::MAVEN)
                .on_submit(move |_, _window, cx| {
                    let weak = weak.clone();
                    cx.defer(move |cx| {
                        weak.update(cx, |manager, cx| manager.download(cx)).ok();
                    });
                })
        });

        let (store, load_error) = match load_drivers(file.as_deref()) {
            Ok(store) => (store, None),
            Err(error) => {
                log::error!("could not read drivers.json: {error:#}");
                (
                    DriverStore::default(),
                    Some(ts!("driver.load_failed", error = format!("{error:#}"))),
                )
            }
        };
        let selected = store.drivers().first().map(|driver| driver.id.clone());

        // The placeholders are examples, and every one of them is a value a
        // driver actually uses; none of them is a word, so none is translated.
        let mut manager = Self {
            profiles: profiles_now(),
            saved: store.clone(),
            load_error,
            file,
            discarding: false,
            label_width: px(rugpui::modal::FORM_LABEL_WIDTH),
            store,
            selected,
            download: None,
            probe: None,
            status: None,
            status_is_error: false,
            confirming: false,
            focus_handle: cx.focus_handle(),
            list_scroll: ScrollHandle::new(),
            list_scrollbar: ScrollbarState::new(),
            body_scroll: ScrollHandle::new(),
            body_scrollbar: ScrollbarState::new(),
            name_input: field(cx, "PostgreSQL".into(), tab::NAME),
            class_input: field(cx, "org.postgresql.Driver".into(), tab::CLASS),
            url_template_input: field(
                cx,
                "jdbc:postgresql://{host}:{port}/{database}".into(),
                tab::URL_TEMPLATE,
            ),
            port_input: field(cx, "5432".into(), tab::PORT),
            dialect_input: field(cx, "postgres".into(), tab::DIALECT),
            maven_input,
            // `fill_form`, called below, seeds the text and the read-only
            // state from the selected driver; nothing here depends on which
            // one that is.
            query_editors: std::array::from_fn(|_| {
                cx.new(|cx| {
                    EditorView::new(cx)
                        .highlighter(Arc::new(SqlHighlighter))
                        .word_wrap(app_settings::effective(cx).editor_word_wrap)
                })
            }),
            test_catalog_input: field(cx, "".into(), tab::TEST_CATALOG),
            test_schema_input: field(cx, "PUBLIC".into(), tab::TEST_SCHEMA),
            test_table_input: field(cx, "".into(), tab::TEST_TABLE),
            test_target: None,
            testing: None,
            test_result: [None, None, None, None],
        };
        manager.fill_form(cx);
        manager
    }

    /// The driver currently being edited.
    fn current(&self) -> Option<&DriverDef> {
        self.selected.as_deref().and_then(|id| self.store.get(id))
    }

    /// Copies the selected driver into the fields.
    fn fill_form(&mut self, cx: &mut App) {
        let driver = self.current().cloned().unwrap_or_default();
        set_text(&self.name_input, driver.name, cx);
        set_text(&self.class_input, driver.class, cx);
        set_text(&self.url_template_input, driver.url_template, cx);
        set_text(
            &self.port_input,
            driver
                .default_port
                .map(|port| port.to_string())
                .unwrap_or_default(),
            cx,
        );
        set_text(&self.dialect_input, driver.dialect, cx);
        set_text(&self.maven_input, driver.maven.unwrap_or_default(), cx);
        for (index, kind) in CustomQueryKind::ALL.into_iter().enumerate() {
            let query = driver.custom_queries.get(kind);
            set_editor_text(&self.query_editors[index], &query.sql, cx);
            self.query_editors[index].update(cx, |editor, cx| {
                editor.set_read_only(!query.enabled, cx);
            });
        }
        // A result belongs to the statement it was produced from, and the
        // statement has just been replaced.
        self.test_result = [None, None, None, None];
    }

    /// Reads the fields back into the selected driver.
    ///
    /// Called before every action that leaves the form — switching drivers,
    /// adding a JAR, saving — so that a half-typed edit is never silently lost.
    /// The JAR list is not a field and is written directly, so it is left alone
    /// here.
    fn collect(&mut self, cx: &App) {
        if let Some(driver) = self.form_driver(cx) {
            self.store.upsert(driver);
        }
    }

    /// The selected driver as the fields describe it, without writing it
    /// anywhere.
    fn form_driver(&self, cx: &App) -> Option<DriverDef> {
        let id = self.selected.clone()?;
        let existing = self.store.get(&id).cloned()?;
        let port = text(&self.port_input, cx);
        Some(DriverDef {
            name: text(&self.name_input, cx),
            class: text(&self.class_input, cx),
            url_template: text(&self.url_template_input, cx),
            // A blank port is a database with no port, which is what SQLite and
            // an embedded H2 are; it is not zero.
            default_port: port.parse::<u16>().ok().filter(|port| *port > 0),
            dialect: {
                let dialect = text(&self.dialect_input, cx);
                if dialect.is_empty() {
                    "generic".to_string()
                } else {
                    dialect
                }
            },
            maven: Some(text(&self.maven_input, cx)).filter(|text| !text.is_empty()),
            custom_queries: {
                // The statements are kept whatever their flags say: a user who
                // turns a query off is switching it off, not throwing it away.
                let mut queries = existing.custom_queries.clone();
                for (index, kind) in CustomQueryKind::ALL.into_iter().enumerate() {
                    queries.get_mut(kind).sql = editor_text(&self.query_editors[index], cx);
                }
                queries
            },
            ..existing
        })
    }

    /// Whether closing now would throw away an edit: to a field, to a JAR
    /// list, to a query's switch, or a driver added since the last save.
    pub fn is_dirty(&self, cx: &App) -> bool {
        let mut store = self.store.clone();
        if let Some(driver) = self.form_driver(cx) {
            store.upsert(driver);
        }
        store.drivers() != self.saved.drivers()
    }

    /// Whether "discard your edits?" is up.
    pub fn is_discarding(&self) -> bool {
        self.discarding
    }

    /// What Close, `Escape` and the backdrop mean: back to the connection
    /// form — once the user has said the edits may go, when there are any.
    pub fn request_close(&mut self, cx: &mut Context<Self>) {
        if self.is_dirty(cx) {
            self.discarding = true;
            cx.notify();
            return;
        }
        cx.emit(DriverManagerEvent::Dismissed);
    }

    /// Takes "discard your edits?" down and goes back to the form.
    pub fn keep_editing(&mut self, cx: &mut Context<Self>) {
        self.discarding = false;
        cx.notify();
    }

    /// Throws the edits away and goes back to the connection form.
    pub fn discard(&mut self, cx: &mut Context<Self>) {
        self.discarding = false;
        cx.emit(DriverManagerEvent::Dismissed);
    }

    /// `Ctrl+S`: what Save does.
    pub fn save_draft(&mut self, cx: &mut Context<Self>) {
        if !self.discarding {
            self.save(cx);
        }
    }

    /// Turns one of the four custom queries on or off.
    ///
    /// The flags are not text fields, so they are written straight into the
    /// store the way the JAR list is, rather than being read back by
    /// [`DriverManager::collect`].
    fn toggle_query(&mut self, kind: CustomQueryKind, enabled: bool, cx: &mut Context<Self>) {
        self.collect(cx);
        let Some(id) = self.selected.clone() else {
            return;
        };
        let Some(mut driver) = self.store.get(&id).cloned() else {
            return;
        };
        driver.custom_queries.get_mut(kind).enabled = enabled;
        self.store.upsert(driver);
        let index = kind_index(kind);
        self.query_editors[index].update(cx, |editor, cx| editor.set_read_only(!enabled, cx));
        cx.notify();
    }

    /// Turns the "this product has no user and no password" switch.
    fn toggle_no_auth(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.collect(cx);
        let Some(id) = self.selected.clone() else {
            return;
        };
        let Some(mut driver) = self.store.get(&id).cloned() else {
            return;
        };
        driver.no_auth = enabled;
        self.store.upsert(driver);
        cx.notify();
    }

    /// Tells the manager where a custom-query test may get a session.
    ///
    /// Set by the connection dialog every time it opens the manager, because
    /// both halves of it — which profile is being edited, and whether the
    /// workspace has a session open — change while the manager is closed.
    pub fn set_test_target(&mut self, target: Option<TestTarget>) {
        self.test_target = target;
    }

    /// Selects `id`, keeping whatever was typed into the driver being left.
    fn select(&mut self, id: String, cx: &mut Context<Self>) {
        self.collect(cx);
        self.confirming = false;
        self.status = None;
        // A chooser listing another driver's classes would be answered into
        // this one's class field.
        self.probe = None;
        self.selected = Some(id);
        self.fill_form(cx);
        cx.notify();
    }

    /// Adds a driver definition with nothing in it and selects it.
    fn new_driver(&mut self, cx: &mut Context<Self>) {
        self.collect(cx);
        self.probe = None;
        let id = unique_id("driver", &self.store);
        self.store.upsert(DriverDef {
            id: id.clone(),
            name: ts!("driver.new_name").to_string(),
            dialect: "generic".to_string(),
            ..DriverDef::default()
        });
        self.selected = Some(id);
        self.confirming = false;
        self.status = None;
        self.fill_form(cx);
        cx.notify();
    }

    /// Removes the selected driver, once confirmed.
    ///
    /// Profiles that name it are left alone: a profile whose driver has gone
    /// reports "no driver definition named …" when it is opened, which is a
    /// message the user can act on, whereas rewriting their profiles behind
    /// their back is not.
    fn delete_driver(&mut self, cx: &mut Context<Self>) {
        self.confirming = false;
        let Some(id) = self.selected.clone() else {
            return;
        };
        self.collect(cx);
        let kept = self.store.clone();
        self.store.remove(&id);
        if !self.write(cx) {
            // Still in the file, so still in the list.
            self.store = kept;
        }
        cx.notify();
    }

    /// Reads the form, writes `drivers.json` and tells the connection dialog
    /// to re-read it. Answers whether the file was written; when it was not,
    /// the reason is under the form.
    fn persist(&mut self, cx: &mut Context<Self>) -> bool {
        self.collect(cx);
        self.write(cx)
    }

    /// [`Self::persist`] once the form has been read.
    ///
    /// The manager's list was read when it opened, and another window or the
    /// import wizard may have written the file since; saving the list would
    /// undo that, and saving it after the read failed would replace every
    /// definition with the built-ins on screen. So the file is read again and
    /// only what was changed here is applied to it. One that cannot be read is
    /// left exactly as it is.
    fn write(&mut self, cx: &mut Context<Self>) -> bool {
        let mut selected = None;
        let written = read_modify_write(
            || load_drivers(self.file.as_deref()),
            |store| {
                selected = apply_edits(store, &self.saved, &self.store, self.selected.as_deref());
            },
            |store| match &self.file {
                Some(path) => store.save_to(path),
                None => store.save(),
            },
        );
        let store = match written {
            Ok(written) => written,
            Err(error) => {
                log::error!("drivers.json was not changed: {error:#}");
                self.report(
                    ts!("driver.save_failed", error = format!("{error:#}")),
                    true,
                    cx,
                );
                return false;
            }
        };
        let shown = self.current().cloned();
        self.saved = store.clone();
        self.store = store;
        self.load_error = None;
        // Nothing said before this is still true of the file: least of all
        // that it could not be written.
        self.status = None;
        self.selected =
            selected.or_else(|| self.store.drivers().first().map(|driver| driver.id.clone()));
        if self.current() != shown.as_ref() {
            self.fill_form(cx);
        }
        cx.emit(DriverManagerEvent::Changed);
        true
    }

    /// Saves and closes.
    fn save(&mut self, cx: &mut Context<Self>) {
        if self.persist(cx) {
            cx.emit(DriverManagerEvent::Dismissed);
        }
    }

    /// Puts a message under the form.
    fn report(&mut self, message: SharedString, is_error: bool, cx: &mut Context<Self>) {
        self.status = Some(message);
        self.status_is_error = is_error;
        cx.notify();
    }

    /// Asks the platform for JAR files and appends what it hands back.
    ///
    /// Nothing waits on the prompt: on X11 that call is exactly the one gpui had
    /// to be patched around, so the click returns immediately and the answer is
    /// picked up on a task of its own — the same shape the settings dialog's
    /// import uses.
    fn add_jars(&mut self, cx: &mut Context<Self>) {
        self.collect(cx);
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(ts!("driver.add_jar_select")),
        });

        cx.spawn(async move |manager, cx| {
            let chosen = match paths.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => {
                    log::warn!("the file picker could not be opened: {error:#}");
                    return;
                }
            };
            manager
                .update(cx, |manager, cx| manager.install_jars(chosen, cx))
                .ok();
        })
        .detach();
    }

    /// Appends `paths` to the selected driver's class path, in the order picked.
    ///
    /// Order is part of the identity of the loader the bridge caches: when two
    /// JARs carry the same class, the first one wins, so appending rather than
    /// sorting is what keeps a user-chosen precedence.
    ///
    /// Answers whether they are on it in `drivers.json` too.
    fn install_jars(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.selected.clone() else {
            return false;
        };
        let Some(mut driver) = self.store.get(&id).cloned() else {
            return false;
        };
        for path in paths {
            if !driver.jars.contains(&path) {
                driver.jars.push(path);
            }
        }
        self.store.upsert(driver);
        self.status = None;
        cx.notify();
        self.persist(cx)
    }

    /// Drops one JAR from the selected driver's class path.
    fn remove_jar(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        let Some(mut driver) = self.store.get(&id).cloned() else {
            return;
        };
        if index >= driver.jars.len() {
            return;
        }
        driver.jars.remove(index);
        self.store.upsert(driver);
        self.persist(cx);
        cx.notify();
    }

    /// Fetches the selected driver's Maven coordinate into the drivers
    /// directory and adds the result to its class path.
    fn download(&mut self, cx: &mut Context<Self>) {
        self.collect(cx);
        if self.download.is_some() {
            return;
        }
        let coordinate = text(&self.maven_input, cx);
        let Some(coordinate) = Coordinate::parse(&coordinate) else {
            self.report(
                ts!("driver.bad_coordinate", coordinate = coordinate),
                true,
                cx,
            );
            return;
        };
        let directory = match drivers_dir() {
            Ok(directory) => directory,
            Err(error) => {
                self.report(
                    ts!("driver.save_failed", error = format!("{error:#}")),
                    true,
                    cx,
                );
                return;
            }
        };

        let cancel = Cancel::new();
        self.download = Some(Download {
            file_name: coordinate.file_name().into(),
            progress: Progress {
                received: 0,
                total: None,
            },
            cancel: cancel.clone(),
        });
        self.status = None;
        cx.notify();

        // The download blocks; the progress channel is what brings it back to
        // the window without the view ever waiting on it.
        let (reporter, mut reports) = mpsc::unbounded::<Progress>();
        let flag = cancel.clone();
        let fetch = cx.background_spawn(async move {
            maven::download(&coordinate, &directory, &flag, |progress| {
                // A closed receiver means the view is gone; the cancel flag is
                // what stops the transfer in that case, not this send.
                let _ = reporter.unbounded_send(progress);
            })
        });

        cx.spawn(async move |manager, cx| {
            // Drained on the same task as the result is awaited on, so a
            // progress report can never arrive after the outcome.
            let drain = async {
                while let Some(progress) = reports.next().await {
                    let updated = manager.update(cx, |manager, cx| {
                        if let Some(download) = manager.download.as_mut() {
                            download.progress = progress;
                            cx.notify();
                        }
                    });
                    if updated.is_err() {
                        return;
                    }
                }
            };
            let (outcome, ()) = futures::join!(fetch, drain);
            manager
                .update(cx, |manager, cx| manager.downloaded(outcome, cx))
                .ok();
        })
        .detach();
    }

    /// Takes the progress bar down and reports what the download produced.
    fn downloaded(&mut self, outcome: Result<PathBuf, DownloadError>, cx: &mut Context<Self>) {
        self.download = None;
        match outcome {
            Ok(path) => {
                let name = file_name_of(&path);
                if self.install_jars(vec![path], cx) {
                    self.report(ts!("driver.downloaded", file = name), false, cx);
                }
            }
            // A canceled download is a thing the user did, not a failure, so it
            // is reported in the neutral color.
            Err(DownloadError::Canceled) => {
                self.report(ts!("driver.download_canceled"), false, cx);
            }
            Err(error) => {
                let message = match error {
                    DownloadError::NotFound(url) => ts!("driver.not_found", url = url),
                    DownloadError::Network(message) => {
                        ts!("driver.network_failed", error = message)
                    }
                    DownloadError::Checksum { expected, actual } => {
                        ts!(
                            "driver.checksum_failed",
                            expected = expected,
                            actual = actual
                        )
                    }
                    DownloadError::Io(message) => ts!("driver.save_failed", error = message),
                    DownloadError::Canceled => unreachable!("handled above"),
                };
                self.report(message, true, cx);
            }
        }
    }

    /// Raises the cancel flag of the download in flight.
    fn cancel_download(&mut self, cx: &mut Context<Self>) {
        if let Some(download) = self.download.as_ref() {
            download.cancel.cancel();
            cx.notify();
        }
    }

    /// `Escape`, one layer at a time.
    pub fn escape(&mut self, cx: &mut Context<Self>) {
        if self.discarding {
            self.keep_editing(cx);
            return;
        }
        if self.confirming {
            self.confirming = false;
            cx.notify();
            return;
        }
        // Backing out of the class chooser — or of a probe still running —
        // undoes only that, not the whole form.
        if self.probe.take().is_some() {
            cx.notify();
            return;
        }
        if self.download.is_some() {
            self.cancel_download(cx);
            return;
        }
        self.request_close(cx);
    }

    /// The two overlay bars, as they stand.
    fn scrollbar(&self, id: &'static str) -> Scrollbar {
        let (handle, state) = if id == LIST_SCROLLBAR {
            (&self.list_scroll, &self.list_scrollbar)
        } else {
            (&self.body_scroll, &self.body_scrollbar)
        };
        Scrollbar::for_handle(id, ScrollbarAxis::Vertical, handle).fade(state.fade())
    }

    /// The same bar, listening for the pointer reaching the edge it rides.
    ///
    /// Only the bars that are drawn need it: the ones the drag path builds are
    /// there to be measured, and never reach an element tree.
    fn hovering_scrollbar(&self, id: &'static str, cx: &mut Context<Self>) -> Scrollbar {
        let list = id == LIST_SCROLLBAR;
        self.scrollbar(id)
            .on_hover(cx.listener(move |manager, hovered: &bool, _window, cx| {
                manager.hover_scrollbar(list, *hovered, cx);
            }))
    }

    /// Puts each bar up when its surface has moved, and starts the clock.
    fn watch_scroll(&mut self, cx: &mut Context<Self>) {
        for list in [true, false] {
            let (handle, state) = if list {
                (&self.list_scroll, &mut self.list_scrollbar)
            } else {
                (&self.body_scroll, &mut self.body_scrollbar)
            };
            let moved = scrolled(handle, ScrollbarAxis::Vertical);
            if let Some(epoch) = state.moved(moved) {
                hide_later(epoch, cx, move |manager: &mut Self| {
                    Some(if list {
                        &mut manager.list_scrollbar
                    } else {
                        &mut manager.body_scrollbar
                    })
                });
            }
        }
    }

    /// Scrolls whichever bar's thumb is being dragged.
    fn drag_scrollbar(&mut self, event: &DragMoveEvent<DraggedThumb>, cx: &mut Context<Self>) {
        for id in [LIST_SCROLLBAR, BODY_SCROLLBAR] {
            let Some(progress) = self.scrollbar(id).dragged(event, cx) else {
                continue;
            };
            let list = id == LIST_SCROLLBAR;
            let (handle, state) = if list {
                (&self.list_scroll, &mut self.list_scrollbar)
            } else {
                (&self.body_scroll, &mut self.body_scrollbar)
            };
            state.hold();
            let handle = handle.clone();
            scroll_to(&handle, ScrollbarAxis::Vertical, progress);
            cx.notify();
            return;
        }
    }

    /// Lets go of whichever thumb was held.
    fn release_scrollbars(&mut self, cx: &mut Context<Self>) {
        for list in [true, false] {
            let state = if list {
                &mut self.list_scrollbar
            } else {
                &mut self.body_scrollbar
            };
            if let Some(epoch) = state.release() {
                hide_later(epoch, cx, move |manager: &mut Self| {
                    Some(if list {
                        &mut manager.list_scrollbar
                    } else {
                        &mut manager.body_scrollbar
                    })
                });
                cx.notify();
            }
        }
    }

    /// Puts one surface's bar up while the pointer rests on the edge it rides,
    /// and starts it going the moment the pointer leaves.
    ///
    /// Told which bar rather than asked to work it out: each strip senses only
    /// its own edge.
    fn hover_scrollbar(&mut self, list: bool, hovered: bool, cx: &mut Context<Self>) {
        let state = if list {
            &mut self.list_scrollbar
        } else {
            &mut self.body_scrollbar
        };
        if hovered {
            if state.hover_enter() {
                cx.notify();
            }
            return;
        }

        let Some(epoch) = state.hover_leave() else {
            return;
        };
        hide_now(self, epoch, cx, move |manager: &mut Self| {
            Some(if list {
                &mut manager.list_scrollbar
            } else {
                &mut manager.body_scrollbar
            })
        });
    }

    /// The list of driver definitions.
    fn render_list(
        &self,
        chrome: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let this = cx.entity();
        let rows: Vec<_> = self
            .store
            .drivers()
            .iter()
            .enumerate()
            .map(|(index, driver)| {
                let id = driver.id.clone();
                let selected = self.selected.as_deref() == Some(driver.id.as_str());
                let name = if driver.name.is_empty() {
                    SharedString::from(driver.id.clone())
                } else {
                    SharedString::from(driver.name.clone())
                };
                // A driver with no JAR cannot open anything, and that is the one
                // fact about it worth carrying in a one-line row.
                let subtitle = if driver.jars.is_empty() {
                    ts!("driver.no_jar")
                } else {
                    ts!("driver.jar_count", count = driver.jars.len())
                };
                let this = this.clone();
                // Resampled to the pixels it covers: drawn from its 64 px file by
                // the GPU, it would come out stepped (see `rugpui::scaled_image`).
                let mark_size = rugpui::scaled(DRIVER_MARK_SIZE, cx);
                let mark =
                    rugpui::scaled_image(&icons::driver_icon(driver, cx), mark_size, window, cx)
                        .unwrap_or_else(|| SharedString::new_static(icons::GENERIC_DRIVER).into());
                div()
                    .id(("driver-row", index))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .px(px(8.))
                    .py(px(5.))
                    .rounded_md()
                    .cursor_pointer()
                    .tab_index((tab::LIST + index as isize).min(tab::LIST_LIMIT))
                    .when(selected, |row| row.bg(chrome.surface_active))
                    .when(!selected, |row| {
                        row.hover(|row| row.bg(chrome.surface_hover))
                    })
                    .child(img(mark).size(mark_size).flex_none())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(rugpui::TextSize::Sm.size(cx))
                                    .text_color(chrome.text)
                                    .truncate()
                                    .child(name),
                            )
                            .child(
                                div()
                                    .text_size(rugpui::scaled(10., cx))
                                    .text_color(if driver.jars.is_empty() {
                                        chrome.danger
                                    } else {
                                        chrome.text_muted
                                    })
                                    .truncate()
                                    .child(subtitle),
                            ),
                    )
                    .on_click(move |_, _window, cx| {
                        this.update(cx, |manager, cx| manager.select(id.clone(), cx));
                    })
            })
            .collect();

        div()
            .relative()
            .flex()
            .flex_col()
            .flex_none()
            .w(rugpui::scaled(LIST_WIDTH, cx))
            .min_h_0()
            .child(
                div()
                    .id("driver-list")
                    .track_scroll(&self.list_scroll)
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .min_h_0()
                    .max_h(rugpui::scaled(BODY_MAX_HEIGHT, cx))
                    .overflow_y_scroll()
                    .smooth_scroll(&self.list_scroll)
                    .restrict_scroll_to_axis()
                    .children(rows),
            )
            .children(self.hovering_scrollbar(LIST_SCROLLBAR, cx).render(chrome))
    }

    /// The driver class field, its "detect" button, and whatever the last probe
    /// had to say.
    ///
    /// The button is held while the selected driver has no JAR: there is nothing
    /// to look inside of, and a button that can only report "add a JAR first" is
    /// a worse way of saying what the JAR row already says.
    fn render_class_row(&self, chrome: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let has_jars = self.current().is_some_and(|driver| !driver.jars.is_empty());
        let probing = matches!(self.probe, Some(Probe::Running { .. }));

        let detect = Button::new("driver-detect", ts!("driver.detect"))
            .variant(ButtonVariant::Secondary)
            .disabled(!has_jars || probing)
            .tab_index(tab::DETECT)
            .on_click({
                let this = this.clone();
                move |_, _window, cx| {
                    this.update(cx, |manager, cx| manager.detect_class(cx));
                }
            });

        // Starting the JVM is part of the first probe of a process and takes
        // seconds, so the wait is said out loud rather than left to a button
        // that has simply gone quiet.
        let running = probing.then(|| hint(ts!("driver.detecting"), cx));

        // More than one driver in the archive: the vendor's own
        // `META-INF/services` declaration heads the list and is preselected, and
        // the rest — internal and deprecated drivers, mostly — follow. Picking
        // one for the user silently is exactly what the scan cannot be trusted
        // to do.
        let choice = match &self.probe {
            Some(Probe::Choosing {
                candidates,
                recommended,
            }) => {
                let rows: Vec<_> = candidates
                    .iter()
                    .enumerate()
                    .map(|(index, class)| {
                        let this = this.clone();
                        let picked = class.clone();
                        let preferred = Some(class) == recommended.as_ref();
                        div()
                            .id(("driver-probe-choice", index))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .px(px(8.))
                            .py(px(4.))
                            .rounded_md()
                            .cursor_pointer()
                            .tab_index(tab::PROBE_CHOICE + index as isize)
                            .when(preferred, |row| row.bg(chrome.surface_active))
                            .when(!preferred, |row| {
                                row.hover(|row| row.bg(chrome.surface_hover))
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(rugpui::TextSize::Xs.size(cx))
                                    .text_color(chrome.text)
                                    .child(SharedString::from(class.clone())),
                            )
                            .when(preferred, |row| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .text_size(rugpui::scaled(10., cx))
                                        .text_color(chrome.accent)
                                        .child(ts!("driver.probe_recommended")),
                                )
                            })
                            .on_click(move |_, _window, cx| {
                                this.update(cx, |manager, cx| {
                                    manager.take_class(picked.clone(), cx);
                                });
                            })
                    })
                    .collect();

                Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(hint(ts!("driver.probe_choose"), cx))
                        .children(rows),
                )
            }
            _ => None,
        };

        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().min_w_0().child(self.class_input.clone()))
                    .child(detect),
            )
            .children(running)
            .children(choice)
            .child(hint(ts!("driver.class_hint"), cx))
    }

    /// The dialect field, and under it what the dialect is when it names a
    /// dialect profile.
    fn dialect_row(&self, chrome: &Theme, cx: &mut App) -> impl IntoElement + use<> {
        // An icon file that is no image is drawn as another mark, which says
        // nothing of why; the note does.
        let unreadable = self
            .form_driver(cx)
            .and_then(|driver| icons::unreadable_icon(&driver, cx));
        let notes = dialect_notes(
            &text(&self.dialect_input, cx),
            &self.profiles,
            unreadable.as_deref(),
        )
        .into_iter()
        .map(|(note, problem)| {
            div()
                .text_size(rugpui::TextSize::Xs.size(cx))
                .text_color(if problem {
                    chrome.danger
                } else {
                    chrome.text_muted
                })
                .child(note)
        });
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(self.dialect_input.clone())
            .children(notes)
    }

    /// Asks the bridge which `java.sql.Driver` implementations the selected
    /// driver's JARs hold.
    ///
    /// Everything about this blocks — the first probe of a process starts the
    /// JVM, and the scan then reads every entry of every archive — so it runs on
    /// a background task and the view only ever sees the answer.
    fn detect_class(&mut self, cx: &mut Context<Self>) {
        self.collect(cx);
        let jars = self
            .current()
            .map(|driver| driver.jars.clone())
            .unwrap_or_default();
        if jars.is_empty() || matches!(self.probe, Some(Probe::Running { .. })) {
            return;
        }

        let settings = app_settings::current(cx);
        self.status = None;
        cx.notify();

        let scan = cx.background_spawn(async move {
            // The same bootstrap the connection path uses, so a probe and the
            // connection that follows it run in one VM under one set of options.
            let jvm = connection::start_jvm(&settings).map_err(|error| match error {
                ConnectError::JvmStart(message) => ProbeFailure::Jvm(message),
                other => ProbeFailure::Other(other.message()),
            })?;
            jvm.probe_drivers(&jars).map_err(ProbeFailure::from)
        });

        let task = cx.spawn(async move |manager, cx| {
            let outcome = scan.await;
            manager
                .update(cx, |manager, cx| manager.probed(outcome, cx))
                .ok();
        });
        self.probe = Some(Probe::Running { _task: task });
    }

    /// Runs one custom query and reports what its result looks like.
    ///
    /// The whole of D9's answer to jdbgen's silent failure: the statement goes
    /// to a real session with the three holes filled in, and what comes back is
    /// checked against the contract of its kind — the labels for the two lists,
    /// two columns for the two comment queries. Everything blocking happens on
    /// a background task; the dialog stays live, which matters most when the
    /// statement is the one that hangs.
    fn test_query(&mut self, kind: CustomQueryKind, cx: &mut Context<Self>) {
        if self.testing.is_some() {
            return;
        }
        self.collect(cx);
        let index = kind_index(kind);
        let Some(driver) = self.current().cloned() else {
            return;
        };
        let sql = driver.custom_queries.get(kind).sql.trim().to_string();
        if sql.is_empty() {
            self.test_result[index] = Some((ts!("custom_query.empty"), true));
            cx.notify();
            return;
        }
        // A session opened on another product would answer this statement with
        // a syntax error that says nothing about the statement.
        let Some(target) = self
            .test_target
            .as_ref()
            .filter(|target| target.driver_id == driver.id)
        else {
            self.test_result[index] = Some((ts!("custom_query.no_session"), true));
            cx.notify();
            return;
        };

        let statement = substitute_values(
            &sql,
            &[
                ("catalog", text(&self.test_catalog_input, cx)),
                ("schema", text(&self.test_schema_input, cx)),
                ("table", text(&self.test_table_input, cx)),
            ],
        );
        let session = target.session.clone();
        let profile = target.profile.clone();
        let password = target.password.clone();
        let settings = app_settings::current(cx);

        self.test_result[index] = None;
        self.status = None;
        let run = cx.background_spawn(async move {
            match session {
                // A session the workspace already has open: the statement runs
                // on it and nothing is opened or closed.
                Some(handle) => shape_of(handle.session(), &statement),
                None => {
                    let credentials = Credentials::typed(password, None);
                    let connected: Connected =
                        connection::connect(&profile, &driver, &credentials, &settings)?;
                    let shape = shape_of(connected.session(), &statement);
                    // Closed whether the statement worked or not: a test that
                    // leaked a session would leave a lock on an embedded
                    // database the next attempt could not get past.
                    if let Err(error) = connected.close() {
                        log::warn!("the custom-query test session did not close: {error:#}");
                    }
                    shape
                }
            }
        });

        let task = cx.spawn(async move |manager, cx| {
            let outcome = run.await;
            manager
                .update(cx, |manager, cx| manager.tested(kind, outcome, cx))
                .ok();
        });
        self.testing = Some((kind, task));
        cx.notify();
    }

    /// Turns what the test found into the line under the row it belongs to.
    fn tested(
        &mut self,
        kind: CustomQueryKind,
        outcome: Result<Shape, ConnectError>,
        cx: &mut Context<Self>,
    ) {
        self.testing = None;
        let index = kind_index(kind);
        self.test_result[index] = Some(match outcome {
            Ok(shape) => match shape.complaint(kind) {
                Some(complaint) => (complaint, true),
                None => (ts!("custom_query.ok", rows = shape.rows.to_string()), false),
            },
            Err(error) => (ts!("custom_query.failed", error = error.message()), true),
        });
        cx.notify();
    }

    /// Records what a probe found.
    ///
    /// The three failure modes get three different sentences on purpose. An
    /// archive with nothing in it is a *wrong file* — a sources or javadoc JAR,
    /// which is the mistake that is actually made; a damaged archive is a *broken
    /// download*; a path that is not there is a *moved file*. One "could not
    /// probe" for all three would leave the user guessing which.
    fn probed(&mut self, outcome: Result<DriverProbe, ProbeFailure>, cx: &mut Context<Self>) {
        self.probe = None;
        let probe = match outcome {
            Ok(probe) => probe,
            Err(failure) => {
                self.report(probe_message(&failure), true, cx);
                return;
            }
        };

        let candidates = candidates_of(&probe);
        match candidates.len() {
            0 => self.report(ts!("driver.probe_none"), true, cx),
            1 => self.take_class(candidates[0].clone(), cx),
            _ => {
                self.probe = Some(Probe::Choosing {
                    recommended: probe.recommended().map(str::to_owned),
                    candidates,
                });
                cx.notify();
            }
        }
    }

    /// Writes a probed class into the field and puts the chooser away.
    fn take_class(&mut self, class: String, cx: &mut Context<Self>) {
        self.probe = None;
        set_text(&self.class_input, class.clone(), cx);
        self.report(ts!("driver.probe_found", class = class), false, cx);
    }

    /// The class path: one row per JAR, plus the two ways to add one.
    fn render_jars(&self, chrome: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let jars = self
            .current()
            .map(|driver| driver.jars.clone())
            .unwrap_or_default();

        let rows: Vec<_> = jars
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let this = this.clone();
                let missing = !path.is_file();
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(rugpui::TextSize::Xs.size(cx))
                            .text_color(if missing { chrome.danger } else { chrome.text })
                            .child(SharedString::from(path.display().to_string())),
                    )
                    // A path in `drivers.json` that no longer exists is worth
                    // saying out loud: the failure it otherwise produces is a
                    // ClassNotFoundException, which points at the class rather
                    // than at the file that is missing.
                    .when(missing, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .text_size(rugpui::scaled(10., cx))
                                .text_color(chrome.danger)
                                .child(ts!("driver.jar_missing")),
                        )
                    })
                    .child(
                        Button::new(("driver-remove-jar", index), ts!("driver.remove_jar"))
                            .variant(ButtonVariant::Secondary)
                            .tab_index(tab::REMOVE_JAR + index as isize)
                            .on_click(move |_, _window, cx| {
                                this.update(cx, |manager, cx| manager.remove_jar(index, cx));
                            }),
                    )
            })
            .collect();

        let empty = jars.is_empty().then(|| hint(ts!("driver.no_jar_hint"), cx));
        let add = {
            let this = this.clone();
            Button::new("driver-add-jar", ts!("driver.add_jar"))
                .variant(ButtonVariant::Secondary)
                .tab_index(tab::ADD_JAR)
                .on_click(move |_, _window, cx| {
                    this.update(cx, |manager, cx| manager.add_jars(cx));
                })
        };

        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .children(rows)
            .children(empty)
            .child(add)
    }

    /// The Maven coordinate, its download button, and the progress of a fetch
    /// in flight.
    fn render_maven(&self, chrome: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let downloading = self.download.is_some();

        let button = {
            let this = this.clone();
            Button::new("driver-download", ts!("driver.download"))
                .variant(ButtonVariant::Secondary)
                .disabled(downloading)
                .tab_index(tab::DOWNLOAD)
                .on_click(move |_, _window, cx| {
                    this.update(cx, |manager, cx| manager.download(cx));
                })
        };

        let progress = self.download.as_ref().map(|download| {
            let fraction = download.progress.fraction();
            let label = match fraction {
                Some(fraction) => ts!(
                    "driver.downloading_percent",
                    file = download.file_name.clone(),
                    percent = (fraction * 100.).round() as u32
                ),
                None => ts!("driver.downloading", file = download.file_name.clone()),
            };
            let this = this.clone();

            div()
                .flex()
                .flex_col()
                .gap(px(5.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(rugpui::TextSize::Xs.size(cx))
                                .text_color(chrome.text_muted)
                                .child(label),
                        )
                        .child(
                            Button::new("driver-cancel-download", ts!("common.cancel"))
                                .variant(ButtonVariant::Secondary)
                                .on_click(move |_, _window, cx| {
                                    this.update(cx, |manager, cx| manager.cancel_download(cx));
                                }),
                        ),
                )
                // A determinate bar when the server declared a length and a full
                // muted track when it did not: a bar that never moves would read
                // as a stalled download rather than an unknown one.
                .child(
                    div()
                        .w_full()
                        .h(px(4.))
                        .rounded_full()
                        .bg(chrome.surface_active)
                        .child(
                            div()
                                .h_full()
                                .rounded_full()
                                .bg(chrome.accent)
                                .w(gpui::relative(fraction.unwrap_or(1.))),
                        ),
                )
        });

        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().min_w_0().child(self.maven_input.clone()))
                    .child(button),
            )
            .children(progress)
    }

    /// The **Custom queries** section: the three test values, then one row per
    /// query.
    ///
    /// D9 in one block. Each row is the tick that switches the statement on,
    /// the statement itself, a **Test** button, the contract the statement has
    /// to keep, and — once a test has run — what the database actually
    /// answered. The tick is separate from the text on purpose: turning a
    /// query off must not mean deleting it.
    fn render_custom_queries(
        &self,
        chrome: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_none()
                            .text_size(rugpui::TextSize::Body.size(cx))
                            .text_color(chrome.text)
                            .child(ts!("custom_query.section")),
                    )
                    .child(div().flex_1().min_w_0().h(px(1.)).bg(chrome.border)),
            )
            .child(hint(ts!("custom_query.section_hint"), cx))
            // One set of values for all four rows: they name the same schema
            // in the same database, and asking for it four times over would be
            // three chances to type it differently.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_none()
                            .text_size(rugpui::TextSize::Xs.size(cx))
                            .text_color(chrome.text_muted)
                            .child(ts!("custom_query.test_values")),
                    )
                    .child(test_value(
                        "${catalog}",
                        self.test_catalog_input.clone(),
                        chrome,
                        cx,
                    ))
                    .child(test_value(
                        "${schema}",
                        self.test_schema_input.clone(),
                        chrome,
                        cx,
                    ))
                    .child(test_value(
                        "${table}",
                        self.test_table_input.clone(),
                        chrome,
                        cx,
                    )),
            )
            .children(
                CustomQueryKind::ALL
                    .into_iter()
                    .map(|kind| self.render_custom_query(kind, chrome, cx)),
            )
    }

    /// One row of the custom-query section.
    fn render_custom_query(
        &self,
        kind: CustomQueryKind,
        chrome: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let this = cx.entity();
        let index = kind_index(kind);
        let enabled = self
            .current()
            .is_some_and(|driver| driver.custom_queries.get(kind).enabled);
        let running = matches!(self.testing, Some((testing, _)) if testing == kind);
        let base = tab::QUERY + index as isize * tab::QUERY_STRIDE;

        let contract = match kind.positional_columns() {
            // Read positionally: the labels are the driver's business, the
            // order is not.
            Some(columns) => ts!(
                "custom_query.contract_positional",
                columns = columns.to_string(),
                names = ts!(match kind {
                    CustomQueryKind::TableComments => "custom_query.pair_table",
                    _ => "custom_query.pair_column",
                })
            ),
            None => ts!(
                "custom_query.contract_labels",
                labels = kind.required_labels().join(", ")
            ),
        };
        let placeholders = ts!(
            "custom_query.placeholders",
            names = kind.placeholders().join(" ")
        );

        let result = self.test_result[index].clone().map(|(message, is_error)| {
            div()
                .text_size(rugpui::TextSize::Xs.size(cx))
                .text_color(if is_error {
                    chrome.danger
                } else {
                    chrome.success
                })
                .child(message)
        });

        // The example is what the field used to show as placeholder text; an
        // editor has no such thing, so an empty statement shows it as a hint
        // underneath instead. It disappears the moment there is real SQL to
        // read, exactly as a placeholder would have.
        let example = editor_text(&self.query_editors[index], cx)
            .is_empty()
            .then(|| hint(query_placeholder(kind), cx));

        let mono = app_settings::editor_font(cx);
        let font_size = app_settings::effective(cx).editor_font_size;
        app_settings::apply_word_wrap(&self.query_editors[index], cx);
        let editor = div()
            .flex()
            .flex_col()
            .h(px(QUERY_EDITOR_HEIGHT))
            .min_h_0()
            .rounded_md()
            .overflow_hidden()
            .border_1()
            .border_color(chrome.border)
            .font_family(mono)
            .text_size(px(font_size))
            .when(!enabled, |el| el.opacity(0.6))
            .child(self.query_editors[index].clone());

        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div().flex_1().min_w_0().child(
                            Checkbox::new(("custom-query", index), query_label(kind))
                                .checked(enabled)
                                .tab_index(base)
                                .on_toggle(move |checked, _window, cx| {
                                    this.update(cx, |manager, cx| {
                                        manager.toggle_query(kind, checked, cx);
                                    });
                                }),
                        ),
                    )
                    .child({
                        let entity = cx.entity();
                        Button::new(
                            ("custom-query-test", index),
                            if running {
                                ts!("custom_query.testing")
                            } else {
                                ts!("custom_query.test")
                            },
                        )
                        .variant(ButtonVariant::Secondary)
                        .disabled(self.testing.is_some())
                        .tab_index(base + 2)
                        .on_click(move |_, _window, cx| {
                            entity.update(cx, |manager, cx| manager.test_query(kind, cx));
                        })
                    }),
            )
            .child(editor)
            .children(example)
            .child(hint(contract, cx))
            .child(hint(placeholders, cx))
            .children(result)
    }

    /// The detail pane for the selected driver.
    fn render_details(&self, chrome: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        if self.selected.is_none() {
            return div()
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .justify_center()
                .text_size(rugpui::TextSize::Sm.size(cx))
                .text_color(chrome.text_muted)
                .child(ts!("driver.none_selected"))
                .into_any_element();
        }

        let class_row = self.render_class_row(chrome, cx);
        let jars = self.render_jars(chrome, cx);
        let maven = self.render_maven(chrome, cx);
        let queries = self.render_custom_queries(chrome, cx);
        let no_auth = self.current().is_some_and(|driver| driver.no_auth);
        let this = cx.entity();

        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(
                div()
                    .id("driver-body")
                    .track_scroll(&self.body_scroll)
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .min_h_0()
                    .max_h(rugpui::scaled(BODY_MAX_HEIGHT, cx))
                    .overflow_y_scroll()
                    .smooth_scroll(&self.body_scroll)
                    .restrict_scroll_to_axis()
                    .child(labeled_row(
                        self.label_width,
                        ts!("driver.name"),
                        self.name_input.clone(),
                    ))
                    .child(labeled_row(
                        self.label_width,
                        ts!("driver.class"),
                        class_row,
                    ))
                    .child(labeled_row(
                        self.label_width,
                        ts!("driver.url_template"),
                        self.url_template_input.clone(),
                    ))
                    .child(labeled_row(
                        self.label_width,
                        ts!("driver.default_port"),
                        self.port_input.clone(),
                    ))
                    .child(labeled_row(
                        self.label_width,
                        ts!("driver.dialect"),
                        self.dialect_row(chrome, cx),
                    ))
                    .child(labeled_row(self.label_width, ts!("driver.maven"), maven))
                    .child(labeled_row(self.label_width, ts!("driver.jars"), jars))
                    .child(
                        Checkbox::new("driver-no-auth", ts!("driver.no_auth"))
                            .checked(no_auth)
                            .tab_index(tab::NO_AUTH)
                            .on_toggle(move |checked, _window, cx| {
                                this.update(cx, |manager, cx| {
                                    manager.toggle_no_auth(checked, cx);
                                });
                            }),
                    )
                    .child(queries),
            )
            .children(self.hovering_scrollbar(BODY_SCROLLBAR, cx).render(chrome))
            .into_any_element()
    }

    /// The message strip and the buttons.
    fn render_footer(&self, chrome: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let has_selection = self.selected.is_some();

        let status = self
            .status
            .clone()
            .map(|message| (message, self.status_is_error))
            .or_else(|| self.load_error.clone().map(|message| (message, true)));
        let status = status.map(|(message, is_error)| {
            div()
                .text_size(rugpui::TextSize::Xs.size(cx))
                .text_color(if is_error {
                    chrome.danger
                } else {
                    chrome.success
                })
                .child(message)
        });

        let confirm = self.confirming.then(|| {
            let name = self
                .current()
                .map(|driver| driver.name.clone())
                .unwrap_or_default();
            let cancel = this.clone();
            let delete = this.clone();
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(rugpui::TextSize::Sm.size(cx))
                        .child(ts!("driver.delete_confirm", name = name)),
                )
                .child(
                    Button::new("driver-delete-cancel", ts!("common.cancel"))
                        .variant(ButtonVariant::Secondary)
                        .on_click(move |_, _window, cx| {
                            cancel.update(cx, |manager, cx| {
                                manager.confirming = false;
                                cx.notify();
                            });
                        }),
                )
                .child(
                    Button::new("driver-delete-confirm", ts!("driver.delete"))
                        .variant(ButtonVariant::Danger)
                        .on_click(move |_, _window, cx| {
                            delete.update(cx, |manager, cx| manager.delete_driver(cx));
                        }),
                )
        });

        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(10.))
            .child(div().h(px(1.)).w_full().flex_none().bg(chrome.border))
            .children(status)
            .children(confirm)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        Button::new("driver-new", ts!("driver.new"))
                            .variant(ButtonVariant::Secondary)
                            .tab_index(tab::NEW)
                            .on_click({
                                let this = this.clone();
                                move |_, _window, cx| {
                                    this.update(cx, |manager, cx| manager.new_driver(cx));
                                }
                            }),
                    )
                    .child(
                        Button::new("driver-delete", ts!("driver.delete"))
                            .variant(ButtonVariant::Secondary)
                            .disabled(!has_selection || self.confirming)
                            .tab_index(tab::DELETE)
                            .on_click({
                                let this = this.clone();
                                move |_, _window, cx| {
                                    this.update(cx, |manager, cx| {
                                        manager.confirming = true;
                                        cx.notify();
                                    });
                                }
                            }),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("driver-close", ts!("common.close"))
                            .variant(ButtonVariant::Secondary)
                            .tab_index(tab::CLOSE)
                            .on_click({
                                let this = this.clone();
                                move |_, _window, cx| {
                                    this.update(cx, |manager, cx| manager.request_close(cx));
                                }
                            }),
                    )
                    .child(
                        Button::new("driver-save", ts!("common.save"))
                            .variant(ButtonVariant::Primary)
                            .tab_index(tab::SAVE)
                            .on_click({
                                let this = this.clone();
                                move |_, _window, cx| {
                                    this.update(cx, |manager, cx| manager.save(cx));
                                }
                            }),
                    ),
            )
    }

    /// The manager's title, which the dialog puts in the modal's header.
    pub fn title(&self) -> SharedString {
        ts!("driver.title")
    }
}

impl EventEmitter<DriverManagerEvent> for DriverManager {}

impl Focusable for DriverManager {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for DriverManager {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.label_width = rugpui::fit_label_width(
            [
                ts!("driver.name"),
                ts!("driver.class"),
                ts!("driver.url_template"),
                ts!("driver.default_port"),
                ts!("driver.dialect"),
                ts!("driver.maven"),
                ts!("driver.jars"),
            ],
            window,
            cx,
        );
        self.watch_scroll(cx);
        let chrome = theme(cx);
        let list = self.render_list(&chrome, window, cx);
        let details = self.render_details(&chrome, cx);
        let footer = self.render_footer(&chrome, cx);

        div()
            .id("driver-manager")
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .min_h_0()
            .gap(px(12.))
            .on_drag_move::<DraggedThumb>(cx.listener(
                |manager, event: &DragMoveEvent<DraggedThumb>, _window, cx| {
                    manager.drag_scrollbar(event, cx);
                },
            ))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|manager, _: &MouseUpEvent, _window, cx| {
                    manager.release_scrollbars(cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|manager, _: &MouseUpEvent, _window, cx| {
                    manager.release_scrollbars(cx);
                }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .min_h_0()
                    .gap(px(12.))
                    .child(list)
                    .child(details),
            )
            .child(footer)
    }
}

/// Reads the definitions from `file`, or from the application's own.
fn load_drivers(file: Option<&Path>) -> anyhow::Result<DriverStore> {
    match file {
        Some(path) => DriverStore::load_from(path),
        None => DriverStore::load(),
    }
}

/// Applies to `file` what turned `saved` into `shown`, and nothing else: the
/// definitions added, the ones removed, and the fields changed in the rest.
///
/// Answers the id `selected` goes by in `file`, or `None` when it is not
/// there. That is another id where a new driver's was taken by one another
/// window added meanwhile.
fn apply_edits(
    file: &mut DriverStore,
    saved: &DriverStore,
    shown: &DriverStore,
    selected: Option<&str>,
) -> Option<String> {
    let mut renamed = selected.map(ToString::to_string);
    for driver in shown.drivers() {
        let mut driver = driver.clone();
        match saved.get(&driver.id) {
            Some(before) if *before == driver => continue,
            Some(before) => {
                if let Some(now) = file.get(&driver.id) {
                    driver = merge_edits(before, driver, now.clone());
                }
            }
            None if file.get(&driver.id).is_some() => {
                let id = unique_id("driver", file);
                if selected == Some(driver.id.as_str()) {
                    renamed = Some(id.clone());
                }
                driver.id = id;
            }
            None => {}
        }
        file.upsert(driver);
    }
    for driver in saved.drivers() {
        if shown.get(&driver.id).is_none() {
            file.remove(&driver.id);
        }
    }
    renamed.filter(|id| file.get(id).is_some())
}

/// `now` with the fields that differ between `before` and `mine` as `mine`
/// has them.
///
/// Field by field, because the definition edited may not be the one in the
/// file: another window changed another part of it, or the file could not be
/// read and what was edited was the built-in shown in its place — whose empty
/// JAR list must not replace the user's.
fn merge_edits(before: &DriverDef, mine: DriverDef, now: DriverDef) -> DriverDef {
    fn pick<T: PartialEq>(before: &T, mine: T, now: T) -> T {
        if mine == *before { now } else { mine }
    }
    let mut jars = now.jars;
    jars.retain(|jar| !before.jars.contains(jar) || mine.jars.contains(jar));
    for jar in mine.jars {
        if !before.jars.contains(&jar) && !jars.contains(&jar) {
            jars.push(jar);
        }
    }
    let mut custom_queries = now.custom_queries;
    for kind in CustomQueryKind::ALL {
        let (before, mine) = (
            before.custom_queries.get(kind),
            mine.custom_queries.get(kind),
        );
        let now = custom_queries.get_mut(kind);
        if mine.enabled != before.enabled {
            now.enabled = mine.enabled;
        }
        if mine.sql != before.sql {
            now.sql.clone_from(&mine.sql);
        }
    }
    DriverDef {
        id: now.id,
        name: pick(&before.name, mine.name, now.name),
        icon: pick(&before.icon, mine.icon, now.icon),
        class: pick(&before.class, mine.class, now.class),
        jars,
        maven: pick(&before.maven, mine.maven, now.maven),
        url_template: pick(&before.url_template, mine.url_template, now.url_template),
        default_port: pick(&before.default_port, mine.default_port, now.default_port),
        dialect: pick(&before.dialect, mine.dialect, now.dialect),
        no_auth: pick(&before.no_auth, mine.no_auth, now.no_auth),
        props: pick(&before.props, mine.props, now.props),
        custom_queries,
    }
}

/// An id nothing in `store` answers to yet.
fn unique_id(prefix: &str, store: &DriverStore) -> String {
    let mut index = 1;
    loop {
        let candidate = format!("{prefix}-{index}");
        if store.get(&candidate).is_none() {
            return candidate;
        }
        index += 1;
    }
}

/// The last component of a path, for a message that names a file.
fn file_name_of(path: &std::path::Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// A muted paragraph under a control.
/// One of the three little fields the custom-query test substitutes from.
///
/// The hole's own name is the label, untranslated: it is what the statement
/// beside it writes, and a translated `${schema}` would name nothing.
fn test_value(
    name: &'static str,
    input: Entity<TextInput>,
    chrome: &Theme,
    cx: &App,
) -> impl IntoElement + use<> {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .child(
            div()
                .flex_none()
                .text_size(rugpui::TextSize::Xs.size(cx))
                .text_color(chrome.text_muted)
                .child(name),
        )
        .child(div().w(rugpui::scaled(110., cx)).child(input))
}

/// What a custom-query row is called.
fn query_label(kind: CustomQueryKind) -> SharedString {
    match kind {
        CustomQueryKind::Tables => ts!("custom_query.tables"),
        CustomQueryKind::Columns => ts!("custom_query.columns"),
        CustomQueryKind::TableComments => ts!("custom_query.table_comments"),
        CustomQueryKind::ColumnComments => ts!("custom_query.column_comments"),
    }
}

fn hint(text: SharedString, cx: &App) -> impl IntoElement + use<> {
    let chrome = theme(cx);
    div()
        .text_size(rugpui::TextSize::Xs.size(cx))
        .text_color(chrome.text_muted)
        .child(text)
}

/// The dialect profiles of the configuration directory, read again: what the
/// manager shows when it opens.
///
/// A test reads none. `reload` reads the user's real `<config>/dialects` and
/// makes it what `DriverStore` offers drivers from for the rest of the test
/// binary, so a test that opened a manager would hand every test after it the
/// profiles of whoever ran it.
fn profiles_now() -> Arc<rudbgen_core::dialects::Report> {
    if cfg!(test) {
        rudbgen_core::dialects::current()
    } else {
        rudbgen_core::dialects::reload()
    }
}

/// What the note under the dialect says, each line with whether it is a
/// problem: what a profile `dialect` names stands on and where it was read
/// from, or why it did not load; that its script is not run here; and a newer
/// shipped version waiting beside it. A problem reading the profiles at all
/// comes first, whatever the dialect.
fn dialect_notes(
    dialect: &str,
    profiles: &rudbgen_core::dialects::Report,
    unreadable_icon: Option<&std::path::Path>,
) -> Vec<(SharedString, bool)> {
    let mut notes: Vec<(SharedString, bool)> = profiles
        .problems
        .iter()
        .map(|error| (ts!("driver.dialect_profiles_problem", error = error), true))
        .collect();
    if let Some(path) = unreadable_icon {
        notes.push((
            ts!("driver.icon_unreadable", path = path.display().to_string()),
            true,
        ));
    }
    let Some(entry) = profiles.entry_for(dialect) else {
        return notes;
    };
    let path = entry.path.display().to_string();
    match entry.failure() {
        Some(error) => notes.push((
            ts!(
                "driver.dialect_profile_failed_hint",
                path = path,
                error = error
            ),
            true,
        )),
        None => {
            let base = entry.base.clone().unwrap_or_default();
            notes.push((
                ts!("driver.dialect_profile_hint", base = base, path = path),
                false,
            ));
            if let Some(script) = &entry.script {
                notes.push((ts!("driver.dialect_profile_script", file = script), false));
            }
        }
    }
    if !entry.pending.is_empty() {
        let files = entry
            .pending
            .iter()
            .filter_map(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(", ");
        notes.push((ts!("driver.dialect_profile_pending", files = files), false));
    }
    notes
}

/// Trimmed content of `input`.
fn text(input: &Entity<TextInput>, cx: &App) -> String {
    input.read(cx).content().trim().to_owned()
}

/// Replaces the contents of `input`.
fn set_text(input: &Entity<TextInput>, value: impl Into<SharedString>, cx: &mut App) {
    input.update(cx, |input, cx| input.set_content(value, cx));
}

/// Trimmed content of a custom-query editor.
fn editor_text(editor: &Entity<EditorView>, cx: &App) -> String {
    editor.read(cx).text().trim().to_owned()
}

/// Replaces the contents of a custom-query editor.
fn set_editor_text(editor: &Entity<EditorView>, value: &str, cx: &mut App) {
    editor.update(cx, |editor, cx| editor.set_text(value, cx));
}

/// A labeled form row with the label column at `width` — the widest label of
/// the form, measured in the language on screen (see
/// [`rugpui::fit_label_width`]), so that "Authentifizierung" is not broken in
/// the middle of a word and every row of the form lines up with every other.
fn labeled_row(
    width: gpui::Pixels,
    label: impl Into<SharedString>,
    control: impl IntoElement,
) -> rugpui::FormRow {
    form_row(label, control).label_width(width)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn a_generated_driver_id_never_collides() {
        let mut store = DriverStore::default();
        assert_eq!(unique_id("driver", &store), "driver-1");
        store.upsert(DriverDef {
            id: "driver-1".into(),
            ..DriverDef::default()
        });
        assert_eq!(unique_id("driver", &store), "driver-2");
    }

    /// A manager over `path`, and the events it emits.
    fn manager_at(
        path: &Path,
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<DriverManager>, Rc<RefCell<Vec<&'static str>>>) {
        cx.update(|cx| {
            app_settings::init(cx);
            rugpui::init(cx);
        });
        let manager = cx.new(|cx| DriverManager::over(Some(path.to_path_buf()), cx));
        let events = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&manager, move |_, event: &DriverManagerEvent, _| {
                events.borrow_mut().push(match event {
                    DriverManagerEvent::Changed => "changed",
                    DriverManagerEvent::Dismissed => "dismissed",
                });
            })
            .detach();
        });
        (manager, events)
    }

    /// While `drivers.json` cannot be read, nothing the manager does writes it:
    /// every way there is to a save says why and leaves the file as it is. Once
    /// the file is repaired, the next save goes through and adds to the user's
    /// definitions rather than putting the built-ins in their place.
    #[gpui::test]
    fn a_damaged_drivers_file_is_never_written_over(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("drivers.json");
        let damaged = r#"{ "drivers": [ { "id": "postgresql", "#;
        std::fs::write(&path, damaged).expect("write");
        let (manager, events) = manager_at(&path, cx);

        cx.update(|cx| {
            manager.update(cx, |manager, cx| {
                // Selecting clears the message strip, but not this.
                manager.select("postgresql".to_string(), cx);
                assert!(manager.load_error.is_some(), "the user is told");

                let refused = |manager: &mut DriverManager, what: &str| {
                    let now = std::fs::read_to_string(&path).expect("read");
                    assert_eq!(now, damaged, "{what}");
                    let status = manager.status.take().unwrap_or_default();
                    assert!(manager.status_is_error, "{what}: {status}");
                    assert!(status.contains("drivers.json"), "{what}: {status}");
                };
                manager.save(cx);
                refused(manager, "save");
                let listed = manager.store.len();
                manager.delete_driver(cx);
                refused(manager, "delete");
                assert_eq!(manager.store.len(), listed, "still in the list");
                assert_eq!(manager.selected.as_deref(), Some("postgresql"));
                manager.install_jars(vec!["/opt/one.jar".into()], cx);
                refused(manager, "add JAR");
                manager.downloaded(Ok("/opt/two.jar".into()), cx);
                refused(manager, "download");
                manager.remove_jar(1, cx);
                refused(manager, "remove JAR");
            });
        });
        assert!(
            events.borrow().is_empty(),
            "nothing changed, nothing closed"
        );

        // Repaired: the user's own PostgreSQL, one more driver, and none of
        // the built-ins they had deleted.
        let mut mine = DriverStore::load_from(&dir.path().join("absent.json")).expect("built-ins");
        let all: Vec<String> = mine.drivers().iter().map(|d| d.id.clone()).collect();
        for id in all.iter().filter(|id| *id != "postgresql") {
            mine.remove(id);
        }
        let mut postgres = mine.get("postgresql").cloned().expect("built-in");
        postgres.name = "Ours".to_owned();
        postgres.jars = vec!["/opt/mine.jar".into()];
        postgres.custom_queries.tables = rudbgen_core::CustomQuery::on("select 1");
        mine.upsert(postgres);
        mine.upsert(DriverDef {
            id: "house".to_owned(),
            ..DriverDef::default()
        });
        mine.save_to(&path).expect("repaired");

        cx.update(|cx| manager.update(cx, |manager, cx| manager.save(cx)));
        assert_eq!(*events.borrow(), ["changed", "dismissed"]);
        let store = DriverStore::load_from(&path).expect("reads");
        let ids: Vec<&str> = store.drivers().iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["postgresql", "house"]);
        let postgres = store.get("postgresql").expect("kept");
        assert_eq!(postgres.name, "Ours");
        assert_eq!(postgres.tables_query(), Some("select 1"));
        assert_eq!(
            postgres.jars,
            [PathBuf::from("/opt/mine.jar"), "/opt/one.jar".into()]
        );
        cx.update(|cx| {
            let manager = manager.read(cx);
            assert!(manager.load_error.is_none());
            assert!(!manager.is_dirty(cx));
            assert_eq!(manager.name_input.read(cx).content(), "Ours");
        });
    }

    /// Another window's changes survive a save here: only what this one
    /// changed, added or removed is applied to the file as it is now.
    #[gpui::test]
    fn a_save_keeps_what_another_window_wrote(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("drivers.json");
        DriverStore::default().save_to(&path).expect("write");
        let (here, _) = manager_at(&path, cx);
        let there = cx.new(|cx| DriverManager::over(Some(path.clone()), cx));
        let tables = kind_index(CustomQueryKind::Tables);

        cx.update(|cx| {
            there.update(cx, |manager, cx| {
                manager.select("h2-embedded".to_string(), cx);
                manager.install_jars(vec!["/opt/h2.jar".into()], cx);
                set_text(&manager.name_input, "H2 there", cx);
                set_editor_text(&manager.query_editors[tables], "select 'there'", cx);
                manager.select("sqlite".to_string(), cx);
                manager.delete_driver(cx);
                manager.new_driver(cx);
                set_text(&manager.name_input, "Added there", cx);
                assert!(manager.persist(cx));
            });
            here.update(cx, |manager, cx| {
                manager.select("h2-embedded".to_string(), cx);
                set_text(&manager.class_input, "org.h2.Here", cx);
                manager.toggle_query(CustomQueryKind::Tables, false, cx);
                manager.select("mysql".to_string(), cx);
                manager.delete_driver(cx);
                manager.new_driver(cx);
                set_text(&manager.name_input, "Added here", cx);
                assert!(manager.persist(cx));
                assert_eq!(
                    manager.current().expect("the new driver").name,
                    "Added here",
                    "still the one being edited, under the id it was given"
                );
            });
        });

        let store = DriverStore::load_from(&path).expect("reads");
        let h2 = store.get("h2-embedded").expect("H2");
        assert_eq!(h2.name, "H2 there");
        assert_eq!(h2.jars, [PathBuf::from("/opt/h2.jar")]);
        assert_eq!(h2.custom_queries.tables.sql, "select 'there'");
        assert_eq!(h2.class, "org.h2.Here");
        assert!(!h2.custom_queries.tables.enabled);
        assert!(store.get("sqlite").is_none(), "removed there");
        assert!(store.get("mysql").is_none(), "removed here");
        let name = |id: &str| store.get(id).map(|driver| driver.name.as_str());
        assert_eq!(name("driver-1"), Some("Added there"));
        assert_eq!(name("driver-2"), Some("Added here"));
    }

    /// A custom query survives the trip through the form, tick and all.
    ///
    /// The tick and the statement are two separate decisions, and the form has
    /// to keep both: turning a query off must leave the text where it was, so
    /// that turning it back on does not mean typing it again.
    #[gpui::test]
    fn a_custom_query_and_its_tick_round_trip_through_the_form(cx: &mut gpui::TestAppContext) {
        let manager = manager_over(Vec::new(), cx);
        let query = "SELECT TABLE_NAME, 'x' FROM META WHERE OWNER = '${schema}'";
        let index = kind_index(CustomQueryKind::TableComments);

        cx.update(|cx| {
            manager.update(cx, |manager, cx| {
                set_editor_text(&manager.query_editors[index], query, cx);
                manager.toggle_query(CustomQueryKind::TableComments, true, cx);
            });
        });
        cx.update(|cx| {
            let driver = manager.read(cx).current().expect("H2 is selected");
            assert!(driver.custom_queries.table_comments.enabled);
            assert_eq!(driver.table_comments_query(), Some(query));
            // The column query was never touched and stays off and empty.
            assert!(!driver.custom_queries.column_comments.enabled);
            assert!(driver.custom_queries.column_comments.sql.is_empty());
        });

        // Switching it off keeps the statement.
        cx.update(|cx| {
            manager.update(cx, |manager, cx| {
                manager.toggle_query(CustomQueryKind::TableComments, false, cx);
            });
        });
        cx.update(|cx| {
            let driver = manager.read(cx).current().expect("H2 is selected");
            assert!(!driver.custom_queries.table_comments.enabled);
            assert_eq!(driver.custom_queries.table_comments.sql, query);
            assert_eq!(driver.table_comments_query(), None);
        });

        // And leaving the driver and coming back shows what was typed.
        cx.update(|cx| {
            manager.update(cx, |manager, cx| {
                manager.select("postgresql".to_string(), cx);
                manager.select("h2-embedded".to_string(), cx);
            });
        });
        cx.update(|cx| {
            assert_eq!(manager.read(cx).query_editors[index].read(cx).text(), query);
        });
    }

    /// The built-in table list of H2 is the one the form opens over.
    ///
    /// A regression guard for the seeding path: `drivers.json` is written from
    /// `DriverDef::builtins()`, and a form that showed an empty field over a
    /// seeded statement would have the user believe there was none.
    #[gpui::test]
    fn a_seeded_statement_shows_in_the_field_it_belongs_to(cx: &mut gpui::TestAppContext) {
        let manager = manager_over(Vec::new(), cx);
        let index = kind_index(CustomQueryKind::Tables);
        cx.update(|cx| {
            let sql = manager.read(cx).query_editors[index].read(cx).text();
            assert!(sql.contains("information_schema.tables"), "{sql}");
            assert!(
                manager
                    .read(cx)
                    .current()
                    .expect("H2 is selected")
                    .custom_queries
                    .tables
                    .enabled
            );
        });
    }

    /// Pressing **Test** reads whatever is in the editor at that moment, not
    /// whatever `drivers.json` last held.
    ///
    /// `test_query` calls `collect` before it looks at the statement, the same
    /// way `save` does; this is the guard that the wiring from editor to
    /// draft actually runs on that path too, and not only on save.
    #[gpui::test]
    fn the_test_button_reads_the_editors_current_text(cx: &mut gpui::TestAppContext) {
        let manager = manager_over(Vec::new(), cx);
        let index = kind_index(CustomQueryKind::Tables);
        let sql = "select 1 as TABLE_NAME from dual";

        cx.update(|cx| {
            manager.update(cx, |manager, cx| {
                set_editor_text(&manager.query_editors[index], sql, cx);
                // No session is wired up in this test; the button still has
                // to read the field before it can say so.
                manager.test_query(CustomQueryKind::Tables, cx);
            });
        });
        cx.update(|cx| {
            let driver = manager.read(cx).current().expect("H2 is selected");
            assert_eq!(driver.custom_queries.tables.sql, sql);
        });
    }

    /// What the result of a test is measured against, per kind.
    #[test]
    fn the_contract_of_each_kind_is_checked_the_way_jdbgen_reads_it() {
        // The table list is read by label, and a missing one is named.
        let short = Shape {
            labels: vec![
                "TABLE_CAT".into(),
                "TABLE_SCHEM".into(),
                "TABLE_NAME".into(),
            ],
            rows: 3,
        };
        let complaint = short
            .complaint(CustomQueryKind::Tables)
            .expect("two labels are missing");
        assert!(complaint.contains("TABLE_TYPE"), "{complaint}");
        assert!(complaint.contains("REMARKS"), "{complaint}");

        // All five, in any order, with extras alongside: accepted.
        let whole = Shape {
            labels: vec![
                "REMARKS".into(),
                "TABLE_TYPE".into(),
                "TABLE_NAME".into(),
                "TABLE_SCHEM".into(),
                "TABLE_CAT".into(),
                "SOMETHING_ELSE".into(),
            ],
            rows: 0,
        };
        assert_eq!(whole.complaint(CustomQueryKind::Tables), None);

        // The comment queries are read positionally: the count is the contract
        // and the labels are the driver's business.
        let pair = Shape {
            labels: vec!["WHATEVER".into(), "ALSO_WHATEVER".into()],
            rows: 12,
        };
        assert_eq!(pair.complaint(CustomQueryKind::TableComments), None);

        // Wider than the contract is not an error: the reader takes the first
        // two columns and ignores the rest, so the test has to as well or it
        // would fail a statement that generates perfectly good comments.
        let three = Shape {
            labels: vec!["A".into(), "B".into(), "C".into()],
            rows: 1,
        };
        assert_eq!(three.complaint(CustomQueryKind::ColumnComments), None);

        // Narrower is: the second column the reader indexes is not there.
        let one = Shape {
            labels: vec!["A".into()],
            rows: 1,
        };
        let complaint = one
            .complaint(CustomQueryKind::ColumnComments)
            .expect("one column where two are read");
        assert!(complaint.contains('1'), "{complaint}");
        assert!(complaint.contains('2'), "{complaint}");
    }

    /// A hole with nothing to fill it stays in the statement.
    #[test]
    fn only_the_values_that_were_given_are_substituted() {
        let sql = "select 1 from t where c = '${catalog}' and s = '${schema}' and n = '${table}'";
        let filled = substitute_values(
            sql,
            &[
                ("catalog", String::new()),
                ("schema", "PUBLIC".to_string()),
                ("table", "T_ALBUM".to_string()),
            ],
        );
        assert_eq!(
            filled,
            "select 1 from t where c = '${catalog}' and s = 'PUBLIC' and n = 'T_ALBUM'"
        );
        // Repeated holes are all filled.
        assert_eq!(
            substitute_values("${schema}.${schema}", &[("schema", "S".to_string())]),
            "S.S"
        );
    }

    /// A throwaway file under the temp directory, removed with the test.    /// A throwaway file under the temp directory, removed with the test.
    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str, contents: &[u8]) -> TempFile {
            let path = std::env::temp_dir().join(format!("rudbgen-app-probe-{name}"));
            std::fs::write(&path, contents).expect("the temp directory is writable");
            TempFile(path)
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// The 22 bytes of an archive with no entries at all: a valid JAR holding no
    /// driver, which is what a sources or javadoc archive looks like here.
    const EMPTY_ZIP: [u8; 22] = [
        0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];

    /// Probes `jars` through the real JVM and the real bridge.
    fn probe(jars: &[PathBuf]) -> Result<DriverProbe, ProbeFailure> {
        let jvm = connection::start_jvm(&rudbgen_core::AppSettings::default())
            .expect("the JVM starts; build the bridge with `cd bridge && ./gradlew jar`");
        jvm.probe_drivers(jars).map_err(ProbeFailure::from)
    }

    /// A manager whose selected driver is H2 with `jars` and no class name.
    fn manager_over(
        jars: Vec<PathBuf>,
        cx: &mut gpui::TestAppContext,
    ) -> gpui::Entity<DriverManager> {
        cx.update(|cx| {
            app_settings::init(cx);
            rugpui::init(cx);
        });
        let manager = cx.new(DriverManager::new);
        cx.update(|cx| {
            manager.update(cx, |manager, cx| {
                // The built-in definitions rather than whatever is on this
                // machine, so the test says the same thing everywhere.
                manager.store = DriverStore::default();
                let mut driver = manager
                    .store
                    .get("h2-embedded")
                    .cloned()
                    .expect("built-in H2");
                driver.jars = jars;
                driver.class = String::new();
                manager.store.upsert(driver);
                manager.selected = Some("h2-embedded".to_string());
                manager.fill_form(cx);
            });
        });
        manager
    }

    /// What the manager is currently showing under the form.
    fn status(
        manager: &gpui::Entity<DriverManager>,
        cx: &mut gpui::TestAppContext,
    ) -> (SharedString, bool) {
        cx.update(|cx| {
            let manager = manager.read(cx);
            (
                manager.status.clone().unwrap_or_default(),
                manager.status_is_error,
            )
        })
    }

    /// The whole point of the button, against the real H2 archive: the user
    /// registers a JAR and is told the class name instead of having to find it.
    #[gpui::test]
    fn detecting_the_class_of_a_real_driver_jar_fills_the_field(cx: &mut gpui::TestAppContext) {
        let jar = crate::connection::h2::jar();
        let manager = manager_over(vec![jar.clone()], cx);
        let probed = probe(&[jar]);

        cx.update(|cx| {
            manager.update(cx, |manager, cx| manager.probed(probed, cx));
        });

        cx.update(|cx| {
            let manager = manager.read(cx);
            assert_eq!(
                manager.class_input.read(cx).content(),
                "org.h2.Driver",
                "the declared service is what lands in the field"
            );
            // H2 ships exactly one driver, so there is nothing to choose.
            assert!(manager.probe.is_none());
        });
        let (message, is_error) = status(&manager, cx);
        assert!(!is_error, "{message}");
        assert!(message.contains("org.h2.Driver"), "{message}");
    }

    /// A sources or javadoc JAR: a perfectly good archive with no driver in it.
    /// Not an error from the bridge, and a sentence of its own here.
    #[gpui::test]
    fn an_archive_with_no_driver_says_so_rather_than_failing(cx: &mut gpui::TestAppContext) {
        let jar = TempFile::new("empty.jar", &EMPTY_ZIP);
        let manager = manager_over(vec![jar.0.clone()], cx);
        let probed = probe(std::slice::from_ref(&jar.0));
        assert!(
            probed.is_ok(),
            "an archive without a driver is not a failure"
        );

        cx.update(|cx| {
            manager.update(cx, |manager, cx| manager.probed(probed, cx));
        });

        let (message, is_error) = status(&manager, cx);
        assert!(is_error);
        assert_eq!(message, ts!("driver.probe_none"));
        // Nothing was written into the field on the way past.
        cx.update(|cx| {
            assert_eq!(manager.read(cx).class_input.read(cx).content(), "");
        });
    }

    /// A half-written download: the archive starts reading and then fails. It
    /// must not be reported as "no driver in it" — the file is right, the bytes
    /// are not, and the fix is to fetch it again.
    #[gpui::test]
    fn a_damaged_archive_is_reported_as_a_broken_download(cx: &mut gpui::TestAppContext) {
        let whole = std::fs::read(crate::connection::h2::jar()).expect("the H2 jar is readable");
        let jar = TempFile::new("truncated.jar", &whole[..whole.len() / 2]);
        let manager = manager_over(vec![jar.0.clone()], cx);

        let probed = probe(std::slice::from_ref(&jar.0));
        let Err(ProbeFailure::Damaged(reported)) = &probed else {
            panic!("the bridge answers `io` for a truncated archive, got {probed:?}");
        };
        let expected = ts!("driver.probe_damaged", error = reported.clone());

        cx.update(|cx| {
            manager.update(cx, |manager, cx| manager.probed(probed, cx));
        });

        let (message, is_error) = status(&manager, cx);
        assert!(is_error);
        assert_eq!(message, expected);
        assert_ne!(
            message,
            ts!("driver.probe_none"),
            "a broken file is not an empty one"
        );
    }

    /// A path the definition names and the disk does not have.
    #[gpui::test]
    fn a_jar_that_is_not_there_names_the_file_rather_than_the_archive(
        cx: &mut gpui::TestAppContext,
    ) {
        let missing = PathBuf::from("/nonexistent/rudbgen/nope.jar");
        let manager = manager_over(vec![missing.clone()], cx);
        let probed = probe(&[missing]);
        assert!(
            matches!(probed, Err(ProbeFailure::Missing(_))),
            "expected a driver error"
        );

        cx.update(|cx| {
            manager.update(cx, |manager, cx| manager.probed(probed, cx));
        });
        let (message, is_error) = status(&manager, cx);
        assert!(is_error);
        assert!(message.contains("nope.jar"), "{message}");
    }

    /// Several drivers in one archive: nothing is chosen for the user, and the
    /// vendor's own declaration is what comes up preselected.
    #[gpui::test]
    fn several_drivers_are_offered_rather_than_guessed_between(cx: &mut gpui::TestAppContext) {
        let manager = manager_over(vec![PathBuf::from("/tmp/whatever.jar")], cx);
        // The shape a driver JAR with an internal second driver has: the scan
        // finds both, the declaration names one.
        let probed = DriverProbe {
            classes: vec![
                "com.example.LegacyDriver".to_string(),
                "com.example.Driver".to_string(),
            ],
            services: vec!["com.example.Driver".to_string()],
        };

        cx.update(|cx| {
            manager.update(cx, |manager, cx| manager.probed(Ok(probed), cx));
        });

        cx.update(|cx| {
            let manager = manager.read(cx);
            let Some(Probe::Choosing {
                candidates,
                recommended,
            }) = &manager.probe
            else {
                panic!("two drivers must be offered, not picked between")
            };
            // The declaration heads the list and is the default.
            assert_eq!(
                candidates,
                &vec![
                    "com.example.Driver".to_string(),
                    "com.example.LegacyDriver".to_string()
                ]
            );
            assert_eq!(recommended.as_deref(), Some("com.example.Driver"));
            // And nothing has been written into the field yet.
            assert_eq!(manager.class_input.read(cx).content(), "");
        });

        // Picking one fills the field and puts the chooser away.
        cx.update(|cx| {
            manager.update(cx, |manager, cx| {
                manager.take_class("com.example.LegacyDriver".to_string(), cx);
            });
        });
        cx.update(|cx| {
            let manager = manager.read(cx);
            assert_eq!(
                manager.class_input.read(cx).content(),
                "com.example.LegacyDriver"
            );
            assert!(manager.probe.is_none());
        });
    }

    #[test]
    fn the_declared_service_heads_the_candidate_list_and_duplicates_collapse() {
        let probe = DriverProbe {
            classes: vec!["a.B".to_string(), "a.C".to_string()],
            services: vec!["a.C".to_string()],
        };
        assert_eq!(
            candidates_of(&probe),
            vec!["a.C".to_string(), "a.B".to_string()],
            "the vendor's own declaration comes first and is not repeated"
        );

        // No declaration: the scan order stands.
        let scanned = DriverProbe {
            classes: vec!["a.B".to_string(), "a.C".to_string()],
            services: Vec::new(),
        };
        assert_eq!(
            candidates_of(&scanned),
            vec!["a.B".to_string(), "a.C".to_string()]
        );

        assert!(
            candidates_of(&DriverProbe {
                classes: Vec::new(),
                services: Vec::new()
            })
            .is_empty()
        );
    }

    #[test]
    fn the_four_probe_failures_read_as_four_different_things() {
        // Each names a different fix; one sentence for all four would leave the
        // user guessing which of them they are looking at.
        let messages = [
            probe_message(&ProbeFailure::Jvm("no runtime".into())),
            probe_message(&ProbeFailure::Missing("/nope.jar".into())),
            probe_message(&ProbeFailure::Damaged("unexpected end".into())),
            probe_message(&ProbeFailure::Other("something".into())),
        ];
        for message in &messages {
            assert!(!message.is_empty());
            assert!(!message.contains("driver."), "untranslated: {message:?}");
        }
        let mut unique: Vec<&str> = messages.iter().map(SharedString::as_ref).collect();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 4, "two failures read the same: {messages:?}");
        // And none of them reads like the empty-archive case, which is not a
        // failure at all.
        assert!(!unique.contains(&ts!("driver.probe_none").as_ref()));
    }

    #[test]
    fn every_label_the_manager_draws_has_a_translation() {
        // `t!` answers with the key path when a key is missing, so a typo
        // reaches the screen as "driver.nmae".
        for label in [
            ts!("driver.title"),
            ts!("driver.name"),
            ts!("driver.class"),
            ts!("driver.class_hint"),
            ts!("driver.url_template"),
            ts!("driver.default_port"),
            ts!("driver.dialect"),
            ts!("driver.dialect_profile_hint", base = "mysql", path = "p"),
            ts!(
                "driver.dialect_profile_failed_hint",
                path = "p",
                error = "e"
            ),
            ts!("driver.dialect_profile_script", file = "f"),
            ts!("driver.dialect_profile_pending", files = "f"),
            ts!("driver.dialect_profiles_problem", error = "e"),
            ts!("driver.icon_unreadable", path = "p"),
            ts!("driver.maven"),
            ts!("driver.jars"),
            ts!("driver.add_jar"),
            ts!("driver.add_jar_select"),
            ts!("driver.remove_jar"),
            ts!("driver.jar_missing"),
            ts!("driver.no_jar"),
            ts!("driver.no_jar_hint"),
            ts!("driver.jar_count", count = 2),
            ts!("driver.download"),
            ts!("driver.downloading", file = "x.jar"),
            ts!("driver.downloading_percent", file = "x.jar", percent = 40),
            ts!("driver.downloaded", file = "x.jar"),
            ts!("driver.download_canceled"),
            ts!("driver.bad_coordinate", coordinate = "x"),
            ts!("driver.not_found", url = "u"),
            ts!("driver.network_failed", error = "e"),
            ts!("driver.checksum_failed", expected = "a", actual = "b"),
            ts!("driver.load_failed", error = "e"),
            ts!("driver.save_failed", error = "e"),
            ts!("driver.new"),
            ts!("driver.new_name"),
            ts!("driver.delete"),
            ts!("driver.delete_confirm", name = "X"),
            ts!("driver.none_selected"),
            ts!("driver.detect"),
            ts!("driver.detecting"),
            ts!("driver.probe_found", class = "org.h2.Driver"),
            ts!("driver.probe_choose"),
            ts!("driver.probe_recommended"),
            ts!("driver.probe_none"),
            ts!("driver.probe_damaged", error = "e"),
            ts!("driver.probe_missing", error = "e"),
            ts!("driver.probe_jvm_failed", error = "e"),
            ts!("driver.probe_failed", error = "e"),
            ts!("driver.no_auth"),
        ] {
            assert!(!label.is_empty(), "empty label");
            assert!(
                !label.starts_with("driver."),
                "untranslated label {label:?}"
            );
        }

        // The custom-query section, whose own namespace is checked the same
        // way: `t!` answers with the key path when a key is missing, so a typo
        // reaches the screen as "custom_query.tabels".
        let mut labels = vec![
            ts!("custom_query.section"),
            ts!("custom_query.section_hint"),
            ts!("custom_query.test_values"),
            ts!("custom_query.test"),
            ts!("custom_query.testing"),
            ts!("custom_query.ok", rows = 12),
            ts!("custom_query.missing", labels = "IS_KEY"),
            ts!("custom_query.wrong_columns", expected = 2, actual = 3),
            ts!("custom_query.failed", error = "e"),
            ts!("custom_query.empty"),
            ts!("custom_query.no_session"),
            ts!("custom_query.pair_table"),
            ts!("custom_query.pair_column"),
        ];
        for kind in CustomQueryKind::ALL {
            labels.push(query_label(kind));
            labels.push(ts!(
                "custom_query.placeholders",
                names = kind.placeholders().join(" ")
            ));
            labels.push(match kind.positional_columns() {
                Some(columns) => ts!(
                    "custom_query.contract_positional",
                    columns = columns,
                    names = ts!("custom_query.pair_table")
                ),
                None => ts!(
                    "custom_query.contract_labels",
                    labels = kind.required_labels().join(", ")
                ),
            });
        }
        for label in labels {
            assert!(!label.is_empty(), "empty label");
            assert!(
                !label.starts_with("custom_query."),
                "untranslated label {label:?}"
            );
        }
    }
}
