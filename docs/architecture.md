# rudbgen architecture

A database code generator: point it at a database, pick tables, pick
templates, and it writes one file per table per template. It is the Rust +
gpui successor of [jdbgen](https://github.com/xcomart/jdbgen) (Java/Swing),
built on the foundation of [rudbman](https://github.com/xcomart/rudbman) —
the same JDBC-over-JNI bridge, the same widget kit, the same settings, theme,
i18n and self-update machinery.

This document fixes the boundaries before any code is written, in the way
rudbman's `docs/architecture.md` does. What it does not decide, the
implementer may decide; what it does decide never changes without changing
this document.

---

## 1. Decision summary

| # | Decision | Why |
|---|---|---|
| D1 | **Copy** rudbman's crates into this repository and let them evolve on their own — *superseded by D13* | The same rule rudbman applied to logman, and the right one while the three widget trees were still diverging. Once they had stopped diverging, three byte-identical copies were three places to fix one bug |
| D2 | **Vendor rudbman's patched gpui** byte-identical, `RULOGMAN PATCH` markers and all — *superseded by D13* | Same patches, same reasons: live title-bar switch, X11 re-entrancy panic, X11 CSD transparency, KWin blur |
| D3 | The **JDBC bridge is inherited as a copy** (`bridge/`, package `comart.rudbgen.bridge`) and **trimmed**: `job/` (Backup, Transfer, Extract) and the LOB path go; `meta/`, `codec/`, `Session`, `Loaders`, `DriverProbe` stay | rudbgen never ferries row data. What it needs — open a session, `DESCRIBE` everything, run a handful of metadata SQL — is the bridge's M1/M2 surface. Trimming removes ~40% of the Java and every job-frame op |
| D4 | The **template engine is ported to Rust** as the pure crate `rudbgen-template`, byte-compatible with jdbgen's assets | rudbman kept it in Java because rows flow through the JVM there. Here nothing flows: the model is metadata already in Rust, and a Rust engine is what live preview, syntax highlighting and unknown-field diagnostics in the editor need without a JNI round trip per keystroke. jdbgen's three engine test classes (~1,350 lines) are ported first and are the compatibility canary. Padding counts **display columns** (`unicode-width`, the wcwidth table rulogman's terminal uses) rather than jdbgen's EUC-KR byte count — identical for Hangul, Hanja and ASCII, which is what the shipped assets contain, and right for everything else |
| D5 | **No master password.** Secrets go to the OS keychain through `rudbgen-core::secrets`; everything else is plain JSON | The master password gates the whole app to protect three fields. jdbgen's own docs list it as the first thing users trip over. A one-time **import from jdbgen** asks for the master password once, decrypts with jdbgen's exact scheme (AES-256-GCM/PBKDF2 v2 and the legacy CBC form), and moves the secrets into the keychain |
| D6 | **One window, no startup modal.** With no connection open, a welcome screen lists the saved connections; the update check runs in the background and surfaces as a banner | jdbgen blocks three times before the first click (update check up to 60 s, password, mandatory Connection Manager whose Cancel quits). Every one of those becomes a non-blocking state of the main window |
| D7 | **Edits are transactional.** Every dialog edits a draft; `Save` commits it to the store and disk in one step, `Cancel` discards it. The store is never touched during editing | jdbgen's `+`/clone/import leak into the saved configuration when the dialog is canceled — a documented known issue. A draft model makes the bug impossible rather than fixed |
| D8 | **Metadata is richer than jdbgen's**: primary keys, foreign keys (both directions), indexes and unique constraints are read through the bridge's `DESCRIBE` and exposed to templates as new fields. jdbgen's fields keep their names and meaning | A relational code generator that cannot see relations cannot generate joins, navigation properties or fixture order. The bridge already answers all of it |
| D9 | **Custom queries stay** (the four per-driver SQL overrides) and gain a **Test** button that runs the SQL against a chosen connection and checks the result labels | They are the only way some drivers yield a table list at all. Their failure mode today — one missing label fails the whole run, silently — is what the test button is for |
| D10 | **Abbreviation word rules match case-insensitively.** jdbgen's word rules only ever matched lower-case segments, which made them useless against upper-case identifiers | This was the first deliberate behavioral break from jdbgen (D15 and D16 followed). It is called out in the import wizard and in the template reference |
| D11 | **Generation is a cancellable job with an overwrite policy** (overwrite / skip existing / ask) and a **result summary** listing every file written, skipped or failed. A **dry run** renders to memory only | jdbgen's progress window has no cancel, no close, and a failed run leaves half the files on disk with no list of which |
| D13 | **The widget layer moves out to [`rugpui`](https://github.com/xcomart/rugpui)**, together with the patched gpui it is written against, and comes back as a dependency at a pinned revision | D1 and D2 had rulogman, rudbman and rudbgen carrying byte-identical copies of the same widget kit, grid, editor and four vendored gpui crates, kept in step by hand. rugpui is that code with the host's concepts taken out: no configuration directory (the theme store is handed a `ThemeDirs`), no template grammar (the editor composes an `Overlay` the host supplies). What was `rudbgen-ui`, `rudbgen-grid` and `rudbgen-editor` is now `rugpui`, `rugpui-grid` and `rugpui-editor`; the template highlighter stayed behind, in `rudbgen-app`, because it is jdbgen's grammar and not a widget kit's. The patch table has to point at rugpui's vendored gpui rather than a copy of its own, or two gpui crates end up in one binary |
| D13a | **The application-level shell follows it, as `rugpui-shell`** — a fourth crate at the same revision | The same argument one layer up. Window chrome, the self-updater, the about and update dialogs, the palette catalogs and their editor, the split-pane tree, the context-menu rows and the pieces a settings form is built out of were application code, and therefore not D13's to take — but they were also written once and copied twice, so a fix to one of them was three fixes or, more often, one. `rugpui-shell` is that code with rudbgen taken out of it: the name, the version, the release endpoints, the words and where the ignored-release tag is kept are injected by `main` through `AppIdentity`, `Strings` and `UpdatePolicy`. What stays here is what the shell cannot know — the `Workspace`, what a tab is (`PaneItem`), the body of the settings form, the domain icons, and the `i18n!` invocation with the locale files it compiles. Two consequences are deliberate: the restart after an update is an event the `Workspace` answers with `cx.restart()` — pointed first at `rugpui_shell::restart_path()`, the path recorded before the install renamed the running image aside, since Linux's `current_exe()` would otherwise follow the swap back onto the build that was just replaced — not something a dialog does to its host; and `rudbgen_core::TitlebarStyle` stays where it is, converted at the two call sites, because `rudbgen-core` is gpui-free and `rugpui-shell` is not. `main` also calls `rugpui_shell::init_process_identity` before `update::apply_pending` and `gpui_platform::application()`, ahead of `rugpui_shell::init` itself: those two update paths run before an `App` can exist and need the identity to answer through, not panic, if a host ever reached them without it |
| D14 | **The database plumbing moves out to [`rudbkit`](https://github.com/xcomart/rudbkit)** — `rudbkit-core`, `rudbkit-ssh` and `rudbkit-jdbc`, pinned to one revision in the root `Cargo.toml` and bumped together | What rugpui did for the widgets, one layer down: the SSH tunnel, the profile's tunnel block, the validate-then-save order of a connection dialog and finding and starting a JVM were the same code in rudbman and rudbgen. No rudbgen crate re-exports them under its own name: `TunnelConfig`/`TunnelAuth` are imported from `rudbkit-core` wherever they are used, and `rudbgen-core` keeps everything rudbgen persists; `rudbgen-jdbc` wraps `rudbkit_jdbc::Jvm`/`JvmConfig` with rudbgen's `RuntimeIdentity` (its name, `comart/rudbgen/bridge/Bridge`, `RUDBGEN_JAVA_HOME`/`RUDBGEN_BRIDGE_JAR`) and owns everything above the VM — the session workers, the wire codec and the bridge protocol. `rudbgen-app` names `rudbkit-core` directly for the URL helpers and `rudbkit_core::save`, and `rudbkit-ssh` directly for the tunnel, whose integration tests live in rudbkit with the code |
| D12 | **Templates are first-class documents**: an in-app editor with template-language highlighting, a variable palette, diagnostics for unknown fields, and a live preview against a selected table | This is where the port earns its keep. jdbgen stores a file path and nothing else; a typo in a field name is a silent empty string found in the output |
| D15 | **The block keywords `endif`, `endfor`, `else` and `elif:` match ignoring case**, like every other statement name, and an `elif` may have white space before its `:` as `if` always could | jdbgen compared them in lower case only, so `${ENDIF}` left its `if` open and `${ELSE}` was silently a lookup of a field called `ELSE` that wrote both branches. No template relies on that on purpose, and one written in lower case renders exactly as before. Supersedes the appendix A pitfall that asked for it to be reproduced |
| D16 | **`javaType` follows the precision where jdbgen's type could not hold the column's values.** `DECIMAL`/`NUMERIC` are `Integer` up to 9 whole digits, `Long` up to 18, and `BigDecimal` for a fraction, for more digits, or for a precision the driver does not report; `FLOAT` is `Double`, as JDBC defines it. Every other row of jdbgen's table is unchanged, and a custom column query may answer an optional `DECIMAL_DIGITS` — without it a `DECIMAL` is a `BigDecimal` | jdbgen's `Integer` silently dropped a `NUMERIC(18,2)`'s fraction and overflowed on a `NUMBER(12)`, and `Float` kept seven of a `FLOAT`'s fifteen digits — wrong code, not a matter of taste. Decides open question 2 by changing `javaType` in place rather than adding a second field: a second field would leave the broken one as the default the shipped templates use |
| D17 | **The template language gains numeric comparisons and a numeric processor**: the `if` conditions `gt`, `ge`, `lt` and `le`, and the key-chain processor `clamp(min, max)`, with `eq` and `ne` as short names of `equals` and `notEquals` beside them. The five numeric ones read whole numbers; a value that is not one fails the four conditions and passes `clamp` unchanged, and a bound that is not one is a parse error | jdbgen could only compare text, so a template could not tell a `VARCHAR(40)` from a `VARCHAR(4000)` or hold a `CLOB`'s reported length of `2147483647` to what a DDL accepts — the numeric fields D8 added (`precision`, `scale`, `keySeq`) made the gap wider. Every one of the seven names was a parse error in jdbgen (unknown condition, unknown processor), so no jdbgen template changes its output; a template that uses them does not render in jdbgen |
| D18 | **Dialect profiles are rudbkit's, and rudbgen reads what its bridge answers** — a profile of `<config>/dialects` (rudbman's `docs/dialect-profiles.md`) brings its driver definition, offered to `drivers.json` once like a built-in released later, and its `bridge` half's `detect`, `catalog_is_schema` and `comments`, which `meta/ProfileVendor.java` answers over the built-in its chain of bases ends in. The `sql` half is read unchecked and a script is not run | A product added for rudbman is a file rather than code, and the same file is the one rudbgen needs: the format, the directory's rules and the shipped profiles live in `rudbkit_core::dialects` so that neither application keeps a copy. rudbgen writes no SQL and has no Groovy hooks, so it takes only the part of a profile its metadata reading uses |

---

## 2. Inherited assets

### 2.1 rudbman (`~/Work/rudbman`) — the foundation

| Source | Destination | Notes |
|---|---|---|
| `vendor/gpui{,_linux,_macos,_windows}` | rugpui's `vendor/` (D13) | Byte-identical, `RULOGMAN PATCH` markers untouched. Held here until D13; the patch table now points at rugpui's copies |
| `Cargo.toml` profile tables, `[patch]` table, `.gitattributes` | same | Dependency comments rewritten where the reason differs |
| `crates/rudbman-ui/` (17 modules) | `rugpui` (D13) | Whole. `actions!(rudbman_input, …)` → `rugpui_input`. Grid tokens stay (the table inspector uses the grid). The theme store lost its `paths` dependency and takes a `ThemeDirs` instead |
| `crates/rudbman-core/` | `crates/rudbgen-core/` | `paths`, `secrets`, `settings` skeleton, `profile`'s `DriverDef`/`DriverStore`/`builtins()` and the `Redacted`/`MaskedUrl`/`MaskedProps` Debug impls. `ConnectionProfile` gains generation fields (§5). `known_hosts` stays with SSH |
| `crates/rudbman-ssh/` | `rudbkit-ssh` (D14) | Whole. Tunnels are already wired into the connection dialog; removing them costs more than keeping them. The code has since moved to `rudbkit-ssh` (D14), which `rudbgen-app` depends on directly |
| `crates/rudbman-jdbc/` | `crates/rudbgen-jdbc/` | `jvm`, `session`, `protocol`, `codec`, `error`, `response`; `spec` loses `ExtractSpec`/`TransferSpec`/`BackupSpec`; `Op` loses `Job*` and `LobRead`. JVM discovery and start-up have since moved to `rudbkit-jdbc` (D14); `jvm` wraps it under rudbgen's name |
| `bridge/` | `bridge/` | Per D3. Package renamed, `template/` dropped (it moves to Rust, D4) |
| `crates/rudbman-grid/` | `rugpui-grid` (D13) | Whole. Used by the table inspector and the custom-query test result |
| `crates/rudbman-editor/` | `rugpui-editor` (D13) | The `Highlighter` is made pluggable (a trait over a token stream) and the SQL highlighter's dependency on `rudbman-sql` is replaced by a lexer of its own. The template-language highlighter written for §8 stayed in `rudbgen-app` when the rest moved out, and composes over a base language through the crate's `Overlay` trait |
| `crates/rudbman-app/src/`: `i18n.rs` + `locales/*.yml`, `app_settings.rs`, `caption.rs`, `icons.rs`, `about_dialog.rs`, `context_menu.rs`, `pane_tree.rs`, `theme_editor.rs`, `settings_dialog.rs`, `update.rs`, `update_dialog.rs`, `maven.rs`, `connection.rs`, `connection_dialog.rs`, `driver_manager.rs`, `explorer.rs` | `crates/rudbgen-app/src/` | Keys, strings, URLs and asset names replaced. The `Workspace` shell in `main.rs` is **not** copied — its bootstrap sequence, `actions!`, `bind_shortcuts`, menus and window-chrome helpers are. Eight of these have since moved on to `rugpui-shell` (D13a): `caption.rs`, `about_dialog.rs`, `context_menu.rs`, `theme_editor.rs`, `update.rs` and `update_dialog.rs` whole, `pane_tree.rs` as `rugpui_shell::pane` with `PaneItem` left behind, and the halves of `i18n.rs`, `app_settings.rs`, `icons.rs` and `settings_dialog.rs` that were not about rudbgen |
| `.github/workflows/`, `packaging/`, `assets/render.py`, `docker/compose.yml` | same | Names and targets replaced. Container tests are opt-in exactly as in rudbman |

Not brought over: `rudbman-sql` (DDL/DML planners, dialects — nothing here writes SQL to a server), `rudbman-erd`, the data/struct panes, backup/transfer/extract dialogs, `row_apply`, `data_edit`, `struct_edit`, `query*`.

### 2.2 jdbgen (`~/Work/jdbgen`) — the specification

- `template/TemplateManager.java` and its three test classes — the **behavioral spec** of `rudbgen-template` (§7). The code, not `docs/template-reference.md`, is authoritative where they disagree (they do: `${no}` counts rendered elements only).
- `utils/StrUtils.java` — the case conversions (`toCamelCase` …) and the v2/legacy decryption, needed by the import wizard.
- `types/JDBGenConfig.java`, `JDBConnection`, `JDBDriver`, `JDBTemplate`, `JDBPreset`, `JDBAbbr` — the shape of `config.json` the import wizard reads.
- `types/db/DBMeta.java` — the custom-query contract: which labels the four SQLs must return (`TABLE_CAT`, `TABLE_SCHEM`, `TABLE_NAME`, `TABLE_TYPE`, `REMARKS`; `COLUMN_NAME`, `DATA_TYPE`, `TYPE_NAME`, `COLUMN_SIZE`, `NULLABLE`, `REMARKS`, `COLUMN_DEF`, `IS_KEY`; and the positional name/comment pairs).
- `types/db/SqlTypes.java` — the `java.sql.Types` → `jdbcType`/`javaType` table, kept for template compatibility (including its oddities: `TIMESTAMP`→`String`, `ROWID`→`Integer`) — except where its Java type could not hold the column's values: `DECIMAL`/`NUMERIC` are sized by precision and scale and `FLOAT` is `Double` (D16).
- `templates/*.{java,xml,php}` — shipped as the built-in template set; `src/main/resources/icons/*.png` — driver icons; `defaultConfig.json` — the ten stock drivers (merged with rudbman's seven: same product → one entry, jdbgen's custom queries and props carried over).

---

## 3. Repository layout

```
rudbgen/
├── Cargo.toml
├── docs/architecture.md        this document
├── docs/status.md              progress and handoff
├── docs/template-reference.md  the template language (ported from jdbgen, corrected)
├── bridge/                     Gradle → rudbgen-bridge.jar
├── assets/                     icon, driver icons, the sample H2 database
├── templates/                  built-in template set (copied to the config dir on first run)
├── packaging/
└── crates/
    ├── rudbgen-core/           settings, profiles, drivers, dialect profiles, secrets,
    │                            paths, known_hosts; the tunnel block and the profile
    │                            format are rudbkit-core's
    ├── rudbgen-jdbc/           JNI: session worker, DESCRIBE, EXECUTE; the JVM bootstrap
    │                            is rudbkit-jdbc's, under rudbgen's name
    ├── rudbgen-template/       the template engine — pure, no gpui, no JNI
    ├── rudbgen-meta/           the table model: DESCRIBE + custom queries → template Model
    ├── rudbgen-gen/            the generation job: plan → render → write (§9), no gpui
    ├── rudbgen-import/         reads a jdbgen config.json (D5): decryption and store mapping, no gpui
    └── rudbgen-app/            the binary
```

The widget layer is not here: `rugpui` (the gpui widget kit and themes), `rugpui-grid`
(the virtualized grid), `rugpui-editor` (the code editor with pluggable
highlighting) and `rugpui-shell` (the application-level shell: window chrome, the
self-updater, the about and update dialogs, the palette catalogs and their
editor, the split-pane tree, the context-menu rows and the pieces a settings
form is built out of) come from [rugpui](https://github.com/xcomart/rugpui) at a
pinned revision, along with the patched gpui they are written against (D13).
Taken as `git` dependencies at that one revision; see the root `Cargo.toml`.
The database plumbing — the SSH tunnel, the profile's tunnel block, the
connection dialog's validate-then-save order and the JVM start-up — comes the
same way from [rudbkit](https://github.com/xcomart/rudbkit) as `rudbkit-core`,
`rudbkit-ssh` and `rudbkit-jdbc`, all three at one pinned revision (D14).

Dependency direction (no cycles, no back-edges):

```
rudbgen-app
 ├─→ rugpui-shell ──┐
 ├─→ rugpui-grid ───┤
 ├─→ rugpui-editor ─┼─→ rugpui ─→ gpui          (all four from rugpui, D13)
 ├─→ rudbgen-template          (pure: unicode-width, regex, chrono only)
 ├─→ rudbgen-meta ─→ rudbgen-jdbc, rudbgen-template, rudbgen-core
 ├─→ rudbgen-gen ─→ rudbgen-meta, rudbgen-template, rudbgen-core
 ├─→ rudbgen-import ─→ rudbgen-core
 ├─→ rudbgen-jdbc ─┬→ rudbkit-jdbc
 │                 └→ rudbgen-core
 ├─→ rudbkit-ssh ──→ rudbkit-core                  (all three from rudbkit, D14)
 └─→ rudbgen-core ──→ rudbkit-core
```

`rudbgen-app` also names `rudbkit-core` directly, for the URL helpers and the
save order its connection dialog shares with the other applications'
(`rudbkit_core::save`).

`rudbgen-template` knows nothing of JDBC: it renders a `Model` trait (§7.3) that the app implements over metadata. This is what makes it testable with the ported jdbgen fixtures and reusable for the output-file-name templates.

---

## 4. The UI

### 4.1 Principles

1. **Nothing blocks the first click.** Startup is: settings → theme → window. Update check, keychain and JVM start happen after the window is on screen.
2. **One window.** Connections are not a modal gate; they are the first thing the welcome screen offers. Dialogs are entities rendered over the workspace (rudbman's `modal()`), never nested.
3. **Selection lives in the explorer, options live in the work area, the verdict lives in the status bar.** The three never overlap.
4. **Every edit is a draft** (D7). A dialog's `Save` is the only write.
5. **What the generator will do is visible before it does it**: the status bar counts tables × templates, the preview renders one of them, the dry run renders all of them.

### 4.2 Window structure

```
┌ [⌂ rudbgen] [≡] [● Sample H2 ▾]                            ─ □ ✕ ┐
├──────────────┬─────────────────────────────────┬─────────────────┤
│ EXPLORER     │ WORK AREA (tabs)                │ INSPECTOR       │
│ 🔍 filter    │ ┌ Generate ┐┌ java_model ┐┌ … ┐ │ T_SAMPLE_ALBUM  │
│ ☐ views      │ │                                │ Columns │Keys│FK│
│ ▾ PUBLIC     │ │  Template set  [Java + MyBatis▾]│ # name  type  K │
│   ☑ T_ALBUM  │ │  ☑ Java Model  ${…}Model.java  │ 1 ALBUM_ID INT ● │
│   ☑ T_ARTIST │ │  ☑ Mapper XML  ${…}-mapper.xml │ 2 NAME  VARCHAR  │
│   ☐ T_TRACK  │ │  ☐ PHP CI      …               │ …               │
│ ▸ INFO_SCHEMA│ │                                │                 │
│              │ │  Output   ~/out/src      [...]  │                 │
│              │ │  Author   comart                │                 │
│              │ │  Variables  package=com.abc.x   │                 │
│              │ │  ☑ apply abbreviations  [rules…]│                 │
│              │ │ [Preview] [Dry run] [Generate] │                 │
│              │ └────────────────────────────────┘                 │
├──────────────┴─────────────────────────────────┴─────────────────┤
│ 2 tables · 2 templates → 4 files into ~/out/src                    │
└──────────────────────────────────────────────────────────────────┘
```

- **Title bar**: the mark and the name (drawn only when the window draws its own title bar), the application menu (≡ — settings, about, update check and every other command; on macOS the menu bar carries it instead), and the connection selector (a `TabBar`-less `Select` with the status dot: connecting / connected / error). Switching the connection swaps the explorer and the Generate tab's options (they are per connection), never the open template tabs.
- **Explorer** (left, collapsible): catalog → schema → table tree with a filter box (contains, case-insensitive — jdbgen's `filterTables` rule), a *views* toggle, and a **checkbox per table row**. Selection is the set of ticked rows, which survives filtering and schema switching, and is kept in the connection's generation profile (`selected_tables`): a reconnection ticks the same tables again, after confirming each against its schema's list — one that is gone is unticked and named under the filter. Context menu: select all visible, clear, invert, open in inspector, refresh.
- **Work area** (center): a tab strip. The **Generate** tab is permanent and has no close button. Template tabs open from the template list (§4.4). A **Preview** tab opens from the Generate tab's action row. The strip has a focus handle (`F6`), keys to walk it (`Ctrl+PageDown`/`PageUp`, `Ctrl+Tab`, `Ctrl+1`–`9`) and close the tab on top (`Ctrl+W`, through the same unsaved-edits question as the close button), and a context menu: close, close others, close to the right, copy path, add to the generation list.
- **Inspector** (right, collapsible): the table under the cursor or the last ticked one — columns (ordinal, name, type, nullable, default, comment, PK marker), keys, foreign keys in and out, indexes. This replaces jdbgen's Table View modal. When a template tab is active it shows the **variable palette** instead (§4.5).
- **Status bar**: the connection state and the arithmetic of the run.

### 4.3 Welcome screen

Shown in the work area when no connection is open: the saved connections through the connection dialog's own rows (`connection_dialog::profile_rows` — folders, color tags, tab stops) with each driver's display name, the last connection highlighted (`AppSettings::last_connection`, marked, never opened by itself); **New connection** (a blank profile — **Manage connections…** in the menu edits the saved ones); **Import from jdbgen…** (when `~/.config/jdbgen/config.json` or its platform equivalent exists); and **Open a template** (templates can be edited without a database). A row's context menu is Connect, Edit…, Duplicate and Delete… (asks first). While a row is connecting it carries a spinner and Cancel, and a second press does not start over; a failed attempt leaves a banner with the error hint, *Trust this key* for an unknown key of the bastion or of a jump host before it, *Edit connection…* and *Retry*, and a refused password is asked for again. The explorer and inspector stay out of the frame until a connection opens.

### 4.4 Generate tab

- **Template set** selector (jdbgen's presets, renamed): `Built-in: Java + MyBatis`, user sets, `Custom` once the list diverges, and *Choose a set…* while the list is empty. `Save as set…` stores the current list; under the name of an existing set it overwrites that set in place. Picking a set over an edited list replaces it and leaves an **Undo** above the list; so does removing a row. The seeded sample connection starts with the first built-in set and an output folder of its own.
- **Template list**: column headings, then one row per template — tick, name, file, output name template (its tooltip says it may name folders), and an **Edit** glyph that opens the template tab. Inline add/remove; an empty list offers each set as a button. The file picker starts in `<config>/templates` (`prompt_for_paths_in`), and a template tab offers *Add to generation list* besides. The ticks are stored per connection as in jdbgen.
- **Options**: output directory (with the `...` chooser), author, custom variables (key/value table with the trailing empty row rule), **Existing files** — the overwrite policy of the next generate, starting at the setting and back to it after that run — and the abbreviation toggle, marked *(all connections)* because it lives in `abbreviations.json`, with a link to the rules editor.
- **Actions**: standard-sized **Preview**, **Dry run**, and **Generate** buttons in a fixed row at the bottom, outside the scrolling form. The row appears only while the connected Generate tab is active; the dry-run tab carries its own **Generate**. Each action is disabled with a reason in a tooltip when its requirements are missing or a generation job is running. A run over a ticked template whose tab has unsaved edits asks *Save and run* / *Run without saving* / *Cancel* first.
- All of it is the connection's generation profile, saved when it changes (debounced) — there is no second place to edit it.

### 4.5 Template tab

The editor (`rugpui-editor`) with the template highlighter, split with a **live preview** rendered against the first ticked table (selectable from a dropdown in the preview header). The inspector becomes the **variable palette**: every field the current model offers (table fields, column fields inside a `for`, custom variables, statements, decorators) — clicking inserts `${…}` at the caret. Diagnostics are gutter marks with a message: parse errors from the engine, and *unknown field* warnings computed against the preview model. `Ctrl+S` writes the file; the tab shows a dirty marker.

### 4.6 Dialogs

Every dialog that edits something — connection, driver editor, abbreviation rules, settings — asks before `Esc` or its Cancel drops a changed draft, ignores the backdrop while it has one (rugpui's `Modal::dismiss_guard`), and saves on `Ctrl+S`; while any dialog is up the window's own shortcuts stand down. Every question puts the keyboard on its default or safe button when it goes up (`Modal::initial_focus`), with `Enter` its default answer (`Modal::on_confirm`). A window close, a quit and an update's restart go through `rugpui_shell::CloseGuard`, which asks while a template tab is unsaved, a run is writing or a dialog holds a draft (`Workspace::unsaved_lines`).

| Dialog | From | Notes |
|---|---|---|
| Connection | welcome, app menu | rudbman's connection dialog: name, driver, URL with placeholder substitution, credentials (keychain), properties, keep-alive, SSH tunnel, **Test**. The driver editor replaces the form body (one tab ring, never nested) |
| Driver editor | connection dialog | rudbman's driver manager plus a **Custom queries** section: four `[enable] [SQL editor] [Test]` rows. Test runs the SQL on a chosen open connection and reports the labels it found against the labels required |
| Abbreviation rules | Generate tab | The four-column table (apply, whole name, abbreviation, replacement), the trailing empty row, duplicate rejection, and a table-name picker for whole-name rows |
| Settings | app menu | Theme, editor theme, language (live, no restart), fonts, word wrap, window opacity and blur, title-bar style, the default overwrite policy, JVM heap and arguments |
| Generation progress | Generate | Bar + log (following the newest line) + **Cancel**. On completion a **result summary**: files written / skipped / failed with paths, every warning by table × template, `Open output directory`, and for conflicts under the *ask* policy a per-file choice (`Enter` Overwrite, `Esc` Cancel) |
| Import from jdbgen | welcome | Asks for the master password once, shows what it found (connections, drivers, sets, rules) with checkboxes, then writes the stores and the keychain. Reports the D10 behavior change |
| About | app menu | rudbman's |

---

## 5. Configuration

`directories::ProjectDirs::from("", "", "rudbgen")` — the same layout rule as rudbman, read-leniently / write-atomically:

```
settings.json          AppSettings (theme, language, fonts, jvm, window, overwrite policy default)
connections.json       ConnectionStore — profiles with a GenerationProfile each
drivers.json           DriverStore — incl. custom queries
template-sets.json     TemplateSetStore (jdbgen's presets)
abbreviations.json     AbbreviationStore
templates/             template files (built-ins copied here on first run, never overwritten)
drivers/               downloaded JDBC JARs
dialects/              dialect profiles (D18): the shipped ones, kept by shipped.json, and the user's
themes/, editor-themes/
known_hosts
```

`GenerationProfile { templates: Vec<TemplateRef { name, file, out_template, selected }>, output_dir: Option, author, custom_vars: Vec<(String, String)> }` (a list of pairs, in the order the user typed them) lives inside `ConnectionProfile`. Paths are stored relative to the config dir when below it, absolute otherwise (jdbgen's rule; the install-dir fallback goes — a Rust binary has no `templates/` beside it).

A set leaves the machine as a **bundle** (`rudbgen_core::TemplateBundle`, `*.rudbgen-set.json`): `{ format: "rudbgen-template-set", version: 1, name, templates: [{ name, file, out_template, selected, content }], variables? }` — the set with each template's UTF-8 body in place of its path, and optionally the exporting connection's custom variables. JSON rather than an archive because templates are UTF-8 text by rule. `version` moves only for a change an older reader would misread, and a newer one is refused. Importing writes the bodies into a **new** directory under `templates/` (named after the set, numbered when taken, created with a call that fails if it exists), with file names reduced to one portable component — a bundle is outside input — and removes that directory again if anything after it fails.

Secrets: `SecretSlot::Connection` for the database password, stored under the profile id, `SecretSlot::Tunnel` for the bastion, under `<profile-id>:tunnel`, and `SecretSlot::Jump(hop)` for each jump host before the bastion, under `<profile-id>:jump:<hop-id>` — keyed by the hop's id in the profile's `tunnel.jumps`, so removing one hop leaves the others' slots their own. The URL and user name are **not** secrets here (they were encrypted in jdbgen only because the master password existed); `MaskedUrl` still keeps inline credentials out of logs.

---

## 6. Metadata

All through the bridge's `DESCRIBE` (`catalogs`, `schemas`, `tables`, `columns`, `primary_keys`, `imported_keys`, `exported_keys`, `indexes`). The `rudbgen-meta` crate builds the template model (and implements `rudbgen_template::Model` for it), so it is testable against H2 without a window:

- `Table { catalog, schema, name, table, title, type, remarks, columns, keys, not_keys, imports, exports, indexes, no }` — the first nine exactly as jdbgen; `imports`/`exports`/`indexes` new.
- `Column { … jdbgen's 18 fields …, precision, scale, auto_increment, fk: Option<ForeignKeyRef> }`.
- `ForeignKey { name, columns[], ref_table, ref_columns[], on_update, on_delete }`, `Index { name, unique, columns[] }`.

Custom queries (D9) run through `EXECUTE` on the session, **on the Rust side**, with jdbgen's contract exactly — so a driver definition imported from jdbgen works unedited: the table-list and column-list queries are read **by label** (`TABLE_CAT, TABLE_SCHEM, TABLE_NAME, TABLE_TYPE, REMARKS` / the eleven column labels including `IS_KEY`), the two comment queries are read **positionally** (1 = name, 2 = comment), and the parameters are `${catalog}`, `${schema}` and, for the per-table ones, `${table}`. The comment queries apply only to names they return (jdbgen's column-comment path overwrote comments it did not return — that is a bug, not a contract, and is not reproduced). The bridge's own comment enrichment (`meta/Comments.java`, inherited from rudbman and scoped per schema) is an internal detail of `DESCRIBE` and is not exposed as a user-editable query; a custom comment query, when enabled, replaces its result for the names it returns.

Every catalog read is one round trip on the session worker; the UI thread never waits.

---

## 7. The template engine (`rudbgen-template`)

### 7.1 Scope

jdbgen's language, exactly: `${item}` shorthand and long forms, `super`, `if/elif/else/endif` with the ten conditions, `for/endfor` with `inStr`/`indent`/`skipList`, `date`, `user`, `author`, literal escapes, the twelve decorators, the five extra decorators, the quoting and escaping rules, the error messages with line numbers. Parse once, render many; the parsed template is immutable. `if` and `for` nest at most 64 deep — deeper is a parse error, so a template cannot overflow the stack.

### 7.2 Compatibility canary

`TemplateManagerTest`, `TemplateManagerSyntaxTest`, `TemplateManagerErrorTest` are ported case for case before the engine is written; the three shipped templates rendered against jdbgen's `TestResultSet` fixture must be byte-identical to jdbgen's output (captured once from the Java build and checked in as fixtures).

Known deliberate differences, listed in `docs/template-reference.md`:
- D10 — word-level abbreviation rules match case-insensitively.
- D15 — `endif`/`endfor`/`else`/`elif:` match case-insensitively.
- D16 — `javaType` of `DECIMAL`/`NUMERIC` follows precision and scale, and `FLOAT` is `Double`.
- Column-comment custom queries do not erase comments they do not return.

### 7.3 Model

```rust
pub trait Model {
    fn get(&self, key: &str) -> Option<Value<'_>>;      // Value: Str(Cow<str>) | Int | Bool | List(Vec<&dyn Model>) | Null
}
```
The `for` loop counter is not part of the trait: the renderer hands `no` to the element it is rendering, so a model needs no interior mutability and a whole metadata tree renders through a shared reference. `rudbgen-meta` implements it for `Table`, `Column`, `ForeignKey`, `Index` and the rest of its model (§6); the engine implements it for the custom-variable map, a `HashMap<String, String>` (the fallback, looked up after the model, as in jdbgen). `Diagnostics` collects unknown-field warnings with source spans so the editor can mark them.

### 7.4 Width

Padding and `indent` count **display columns** of the decorated value —
`unicode_width::UnicodeWidthStr::width`, the same wcwidth-compatible table
rulogman's terminal lays cells out by — not jdbgen's EUC-KR byte count. The
two agree on every character the shipped templates and the golden fixtures
contain (ASCII, Hangul, Hanja: one column per byte pair), so the byte-identity
canary holds; they part on what EUC-KR encodes as two bytes but terminals draw
in one column (Cyrillic, Greek, box drawing) and on what EUC-KR cannot encode
at all (emoji, most of CJK Ext-B), where the column count is the one the
generated file is actually viewed in. Zero-width characters count zero.
A `padSize` or `indent` above 4096 columns is refused at parse time, so a
template cannot ask for gigabytes of blanks.

---

## 8. The editor and highlighting

`rugpui-editor` is rudbman's editor with `Highlighter` behind a trait:

```rust
pub trait Highlighter: Send + Sync + 'static { fn line(&self, text: &str, state: LineState) -> (Vec<Span>, LineState); }
```
It ships the base lexers — `SqlHighlighter` (keywords, strings, comments, `${placeholder}`) for the custom-query editors, and one per language a generated file is written in — and no template grammar at all: jdbgen's is rudbgen's business, so `TemplateHighlighter` (text, `${`…`}` statement, statement name, option name, value, decorator, literal; unbalanced `}` as error) lives in `rudbgen-app/src/template_syntax.rs`. It implements the crate's `Overlay` trait — spans plus the byte ranges it took charge of — and `CompositeHighlighter` cuts the base language's spans around those ranges, so a `Model.java.tpl` is Java with its statements standing out of it. The editor theme's fourteen token colors are mapped onto both halves.

---

## 9. Generation

`rudbgen-gen`'s `generate(plan: &Plan, policy: Overwrite, cancel: &CancelToken, progress: &dyn Fn(Progress)) -> Outcome`, run by the app on a background thread:

1. Load columns (and keys/FKs/indexes) for every ticked table — one `DESCRIBE` each, cached per connection until refresh. This step is the app's: the `Plan` hands `generate` the tables already loaded.
2. Parse every ticked template and every output-name template once; a parse error aborts **before** any file is written.
3. For each table × template: render the name and resolve it against the output dir (and refuse anything that escapes it, and any name Windows cannot hold — a reserved device name, `<>:"|?*` or a control character, a trailing dot or space — on every platform). Two pairs that resolve to one file abort **before** any file is written.
4. For each table × template: apply the policy to the resolved path, then render the body, then write atomically — a skipped file is never rendered.
5. `Outcome { written, skipped, failed: Vec<Failure>, canceled, diagnostics }` — a failure names the table, the template, the path when there is one and the reason; `diagnostics` the unknown-field warnings per table × template.

Dry run is `dry_run`, which renders the same way into memory with no policy. Preview is `preview`, which renders exactly one pair.

---

## 10. Milestones

| | Scope | Done when |
|---|---|---|
| **M0** | Workspace shell: vendored gpui, the widget kit (now `rugpui`, D13), `rudbgen-core` (settings/paths/secrets), i18n (8 locales, rudbgen keys), themes, settings dialog, about, update, window chrome, welcome screen placeholder | `cargo test --workspace` green on CI's three platforms; the window opens with the welcome screen |
| **M1** | `rudbgen-template`: ported tests, engine, diagnostics, byte-identical fixtures | All ported tests pass; the three shipped templates match jdbgen's output |
| **M2** | Bridge (trimmed, renamed) + `rudbgen-jdbc`, driver store with merged stock drivers, Maven download, connection dialog with test, SSH, explorer tree with ticks and filter, inspector | Connect to the sample H2, tick tables, read columns/keys/FKs in the inspector |
| **M3** | Generate tab, template sets, generation job (cancel, policy, summary), status bar, preview & dry run | End-to-end generation against H2 produces jdbgen's fixture output |
| **M4** | Template tabs: editor with highlighter, variable palette, live preview, diagnostics | Editing a template updates the preview; an unknown field is marked |
| **M5** | Custom queries with Test, abbreviation rules dialog with D10 semantics, jdbgen import wizard (both encryption forms) | A jdbgen `config.json` imports with every connection usable |
| **M6** | Packaging (jlink runtime, three platforms), release workflow, `docs/template-reference.md`, `docs/ui-guide.md`, README | A tagged build installs and runs without a JDK on each platform |

Each milestone is a PR onto `main` from `dev` (rudbman's flow); `docs/status.md` is updated when one ends.

---

## 11. Open questions

1. Should the output-name template and the body template be allowed to come from the same file (a front-matter header), so a template is one file rather than a file plus a row in a set? Decided in M4 at the latest — and decided **no** (see `docs/status.md`).
2. A second, saner `javaType` mapping (`DECIMAL`→`BigDecimal`, `TIMESTAMP`→`LocalDateTime`) is offered under a new field name — which name? (`javaType2` is ugly; `jtype`? `modernJavaType`?) Decided **neither**: `javaType` itself follows precision and scale (D16); `TIMESTAMP` and the other rows are unchanged.

---

## Appendix A — pitfalls carried over from rudbman

Everything in rudbman's Appendix A applies unchanged: do not drop the gpui patches; never `DriverManager`; `Driver.connect` returning `null` is "not my URL"; `-Xrs` or the window will not close; one `URLClassLoader` per JAR set, not per session; never fetch on the UI thread; reclaim focus in the same update that hides a subtree; never call back into gpui with a `RefCell` borrowed.

Two of jdbgen's own:
- `${a.b}` is a **processor chain**, not a nested path. `Models.getValue` supports dotted paths but the template syntax never passes one through; the Rust `Model::get` takes a single key.
- `endif`/`endfor`/`else`/`elif:` are matched **lower-case only** while everything else is case-insensitive; `${ELSE}` silently becomes an item lookup. *No longer reproduced* (D15): rudbgen matches them ignoring case, and the shipped assets, all written in lower case, render the same.
