//! The connection dialog: saved profiles on the left, one profile's form on the
//! right.
//!
//! Edits [`ConnectionStore`] and the keychain, and hands a profile to the shell
//! to open. The driver manager ([`crate::driver_manager`]) opens *instead of*
//! the form rather than over it, the way the theme editor does inside the
//! settings dialog — one tab ring on screen at a time.
//!
//! # The URL is assembled, not typed
//!
//! A [`DriverDef`] carries a `url_template` with `{host}`, `{port}` and one of
//! `{database}` / `{service}` / `{sid}` / `{file}` in it. The form breaks those
//! into fields and shows the assembled URL underneath, live, because the URL is
//! what actually reaches the driver and a user debugging a refused connection
//! needs to see it. A template hole the form has no field for survives into the
//! preview as `{name}`, which is how a hand-written `drivers.json` says it needs
//! something the editor cannot supply.
//!
//! The assembled URL can be overridden outright: several products accept URL
//! shapes no template covers — an embedded H2 file, an Oracle TNS alias, a
//! failover list — and refusing to let the user type one would make those
//! unreachable.
//!
//! # Secrets
//!
//! The password field is masked and its content goes to
//! [`SecretStore`](rudbgen_core::SecretStore) on save, never to
//! `connections.json`. Deleting a profile deletes both of its keychain slots:
//! a password left behind under an id nothing references is a leak the user
//! cannot see, let alone clean up.
//!
//! # Nothing here blocks
//!
//! "Test connection" opens a real session, pings it and closes it — on a
//! background task, with the outcome delivered through `cx.spawn`. The window
//! stays live throughout, which matters most precisely when the connection is
//! the one that hangs.

use rugpui::SmoothScrollExt;
use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Context as _;
use gpui::{
    App, Context, DragMoveEvent, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point, Render, ScrollHandle, SharedString,
    Subscription, Task, Window, div, prelude::*, px,
};
use rudbgen_core::{
    ConnectionProfile, ConnectionStore, DriverDef, DriverStore, KeepAlive, SecretSlot, SecretStore,
};
use rudbkit_core::url::{CATALOG_PLACEHOLDERS, placeholders_of, substitute};
use rudbkit_core::{JumpHost, TunnelAuth, TunnelConfig};
use rugpui::{
    Button, ButtonVariant, Checkbox, Collapsible, DraggedThumb, Scrollbar, ScrollbarAxis,
    ScrollbarState, Segmented, Select, SelectOption, TextInput, Theme, form_row, hide_later,
    hide_now, modal, scroll_to, scrolled, theme,
};
use uuid::Uuid;

use crate::app_settings;
use crate::connection::SessionHandle;
use crate::connection::{self, ConnectError, Credentials};
use crate::driver_manager::{DriverManager, DriverManagerEvent, TestTarget};
use crate::generate_pane::read_modify_write;
use crate::i18n::ts;
use crate::icons;
use crate::prompt;
use crate::{NewProfile, SaveDialog};

/// Width of the dialog panel.
///
/// Wider than the settings dialog because this one carries two columns: the
/// profile list has to stay readable beside a form that is itself two columns
/// of label and control.
const DIALOG_WIDTH: f32 = 860.;

/// Width of the profile list column.
const LIST_WIDTH: f32 = 220.;

/// Height at which the form body starts scrolling.
const BODY_MAX_HEIGHT: f32 = 480.;

/// Prefix of the debug selector every saved-profile row carries, followed by
/// the profile's id.
///
/// The id and not the row's position: a test that seeds its own profiles is
/// then asserting about its own rows, and gpui never clears the debug bounds of
/// a frame it has drawn, so a selector two lists could share would answer with
/// whichever drew last.
///
/// Compiled away outside a test build; see [`profile_rows`].
pub(crate) const ROW_SELECTOR: &str = "profile-row:";

/// What a right-click on a saved-profile row is answered with.
///
/// Shared rather than generic because the one list that has no menu — the
/// dialog's own — passes `None`, and a `None` of an unnameable closure type is
/// something the caller cannot write.
///
/// The `bool` says the menu was asked for from the keyboard — `Shift+F10` or
/// the Menu key on a focused row — and so should open on its first row.
pub(crate) type ProfileContextHandler =
    std::rc::Rc<dyn Fn(Uuid, Point<Pixels>, bool, &mut Window, &mut App)>;

/// What a saved-profile row carries after its name; see [`profile_rows`].
pub(crate) type ProfileTrailing<'a> = dyn Fn(&ConnectionProfile) -> Option<gpui::AnyElement> + 'a;

/// Folder disclosure controls used by the connection dialog.
pub(crate) struct ProfileFolderControls<'a> {
    collapsed: &'a HashSet<String>,
    on_toggle: FolderToggleHandler,
}

type FolderToggleHandler = std::rc::Rc<dyn Fn(&str, &mut App)>;

/// Key context of the dialog's root, which `Ctrl+N` and `Ctrl+S` are bound in
/// (see the workspace's `bind_shortcuts`): inside the dialog they mean a new
/// profile and a save, where the shell behind it would read them as reopening
/// the dialog and saving a template.
pub(crate) const KEY_CONTEXT: &str = "ConnectionDialog";

/// The dialog's two scrolling surfaces and the id of each one's overlay bar.
const SCROLLBARS: [(&str, Surface); 2] = [
    ("connect-list-scrollbar", Surface::List),
    ("connect-body-scrollbar", Surface::Body),
];

/// Which scrolling surface is meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    /// The saved profile list.
    List,
    /// The form body.
    Body,
}

/// Color tags a profile may be marked with.
///
/// Fixed rather than free-form: the tag's job is to make a production
/// connection recognizable at a glance in the tab strip, and a palette of six
/// does that better than a color picker, which invites two profiles a shade
/// apart. `None` — the first swatch — is "no tag".
const COLORS: [&str; 6] = [
    "#e06c75", "#e5c07b", "#98c379", "#56b6c2", "#61afef", "#c678dd",
];

/// The most jump hosts the tunnel section takes. A chain longer than this is
/// a network nobody should have to reach a database through, and the bound
/// keeps the rows inside their range of tab stops.
const MAX_JUMPS: usize = 8;

/// Tab order of the form.
mod tab {
    /// First index of the profile list; one per profile from there.
    pub const LIST: isize = 10;
    /// Ceiling of the list's range, so a long profile list cannot run into the
    /// form below it.
    pub const LIST_LIMIT: isize = 99;
    /// Profile name.
    pub const NAME: isize = 100;
    /// Folder.
    pub const FOLDER: isize = 105;
    /// First index of the color swatches.
    pub const COLOR: isize = 110;
    /// Driver picker.
    pub const DRIVER: isize = 120;
    /// "Manage drivers…".
    pub const MANAGE_DRIVERS: isize = 121;
    /// First index of the URL part fields.
    pub const URL_PART: isize = 130;
    /// The assembled URL.
    pub const URL: isize = 140;
    /// User name.
    pub const USERNAME: isize = 150;
    /// Password.
    pub const PASSWORD: isize = 155;
    /// "Remember password".
    pub const REMEMBER: isize = 156;
    /// Driver property key/value rows.
    pub const PROPS: isize = 160;
    /// Keep-alive toggle.
    pub const KEEP_ALIVE: isize = 190;
    /// Keep-alive interval.
    pub const KEEP_ALIVE_INTERVAL: isize = 191;
    /// Keep-alive query.
    pub const KEEP_ALIVE_QUERY: isize = 192;
    /// The tunnel section's disclosure.
    pub const TUNNEL: isize = 200;
    /// The checkbox beside it, which arms the tunnel.
    ///
    /// Its own stop rather than the disclosure's: the two sit in one row and do
    /// two different things, and the header is skipped entirely while the
    /// tunnel is off, which would otherwise take the checkbox with it.
    pub const TUNNEL_ENABLED: isize = 201;
    /// Bastion host.
    pub const TUNNEL_HOST: isize = 202;
    /// Bastion port.
    pub const TUNNEL_PORT: isize = 203;
    /// Bastion user.
    pub const TUNNEL_USER: isize = 204;
    /// Authentication method.
    pub const TUNNEL_AUTH: isize = 205;
    /// Private key path.
    pub const TUNNEL_KEY: isize = 206;
    /// Tunnel password or passphrase.
    pub const TUNNEL_SECRET: isize = 207;
    /// Target host, as named inside the remote network.
    pub const TUNNEL_REMOTE_HOST: isize = 208;
    /// Target port.
    pub const TUNNEL_REMOTE_PORT: isize = 209;
    /// First index of the jump host rows, [`JUMP_STRIDE`] per row.
    pub const JUMPS: isize = 300;
    /// Indices one jump host row takes: host, port, user, remove, method,
    /// key file, secret.
    pub const JUMP_STRIDE: isize = 8;
    /// "Add jump host", after the most rows the section allows.
    pub const JUMP_ADD: isize = JUMPS + JUMP_STRIDE * super::MAX_JUMPS as isize;
    /// New profile.
    pub const NEW: isize = 420;
    /// Duplicate profile.
    pub const DUPLICATE: isize = 421;
    /// Delete profile.
    pub const DELETE: isize = 422;
    /// Test connection.
    pub const TEST: isize = 430;
    /// Cancel.
    pub const CANCEL: isize = 440;
    /// Save.
    pub const SAVE: isize = 441;
    /// Connect.
    pub const CONNECT: isize = 442;
}

/// What the dialog tells the shell.
pub enum ConnectionDialogEvent {
    /// The user asked to open this profile. The shell connects and opens a tab;
    /// the dialog has already saved it.
    ///
    /// The secrets typed into the form go with it, taken through
    /// [`ConnectionDialog::take_handoff`]: a profile that does not remember
    /// its password has none in the keychain to read back, and one whose
    /// keychain write just failed has a stale one there.
    Connect(Box<ConnectionProfile>),
    /// The dialog was dismissed.
    Dismissed,
}

/// Severity of the message strip at the bottom of the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    /// A test succeeded, or a profile was saved.
    Ok,
    /// Something failed.
    Error,
    /// Something is in flight.
    Busy,
}

/// A bastion host key the user has been asked to rule on.
///
/// Never a *changed* key: [`ConnectError::HostKeyMismatch`] is what a possible
/// machine-in-the-middle looks like, and offering a one-click "trust it anyway"
/// for that would defeat the whole point of storing the key in the first place.
/// Editing `known_hosts` by hand is the deliberate act that case deserves.
///
/// Shared with the shell, whose welcome screen offers the same button when a
/// connection opened from the list fails on the same question.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostKey {
    /// The host, as the profile names it.
    pub host: String,
    /// Its SSH port.
    pub port: u16,
    /// The key algorithm, e.g. `ssh-ed25519`.
    pub algorithm: String,
    /// The OpenSSH-style SHA-256 fingerprint.
    pub fingerprint: String,
}

impl HostKey {
    /// The key `error` asks about, when it is an unknown one — never a
    /// changed one (see above). The bastion's, or a jump host's before it, on
    /// the port that host listens on.
    pub(crate) fn of(error: &ConnectError) -> Option<Self> {
        match error {
            ConnectError::HostKeyUnknown {
                host,
                port,
                fingerprint,
                algorithm,
            } => Some(Self {
                host: host.clone(),
                port: *port,
                algorithm: algorithm.clone(),
                fingerprint: fingerprint.clone(),
            }),
            _ => None,
        }
    }

    /// Writes the key to `known_hosts`.
    pub(crate) fn trust(&self) -> anyhow::Result<()> {
        connection::trust_host_key(&self.host, self.port, &self.algorithm, &self.fingerprint)
    }
}

/// What the form held when it was last filled or saved, which every question
/// about unsaved edits is a comparison against.
///
/// The secrets are in it because they are on the form and in no profile: a
/// password retyped is an edit as much as a host is.
#[derive(Clone, PartialEq)]
struct FormSnapshot {
    /// The profile the form describes.
    profile: ConnectionProfile,
    /// The database password field.
    password: String,
    /// The tunnel password or passphrase field.
    tunnel_secret: String,
    /// Each jump host's secret field, by hop id, in row order.
    jump_secrets: Vec<(Uuid, String)>,
}

/// One jump host of the tunnel section, as the form holds it.
struct JumpRow {
    /// The hop's id, which names its keychain slot.
    id: Uuid,
    /// Its host.
    host: Entity<TextInput>,
    /// Its SSH port.
    port: Entity<TextInput>,
    /// The login user on it.
    user: Entity<TextInput>,
    /// Its authentication method.
    auth: TunnelAuth,
    /// Private key path, when the method is a key.
    key: Entity<TextInput>,
    /// Its password or key passphrase, masked.
    secret: Entity<TextInput>,
}

impl JumpRow {
    /// The hop the row describes, or `None` for a row left blank — one added
    /// and never typed into, which is not a hop worth saving.
    fn hop(&self, cx: &App) -> Option<JumpHost> {
        let host = text(&self.host, cx);
        let username = text(&self.user, cx);
        let key = text(&self.key, cx);
        if host.is_empty() && username.is_empty() && key.is_empty() {
            return None;
        }
        Some(JumpHost {
            id: self.id,
            host,
            port: parse_or(&self.port, 22, cx),
            username,
            auth: match self.auth {
                TunnelAuth::Key { .. } => TunnelAuth::Key { path: key.into() },
                TunnelAuth::Password => TunnelAuth::Password,
                TunnelAuth::Agent => TunnelAuth::Agent,
            },
        })
    }
}

/// What [`ConnectionDialog::connect`] hands the shell along with the profile.
pub(crate) struct Handoff {
    /// The secrets as they were typed.
    pub credentials: Credentials,
    /// Something the user has to hear about the save that went with it — that
    /// the keychain refused the password — or `None`.
    pub warning: Option<SharedString>,
}

/// One driver property row, as the form holds it.
///
/// Two text fields rather than a map, because a key being typed passes through
/// states — empty, half-written, briefly equal to another row's — that a map
/// cannot represent without rows disappearing under the cursor.
struct PropRow {
    /// The property name.
    key: Entity<TextInput>,
    /// Its value.
    value: Entity<TextInput>,
}

/// The connection dialog.
pub struct ConnectionDialog {
    /// Whether the dialog is visible.
    open: bool,
    /// The profiles on disk, plus unsaved edits to the selected one.
    ///
    /// What the list shows, never what a save writes over the file: see
    /// [`write_changes`].
    store: ConnectionStore,
    /// The profiles in [`Self::store`] that differ from `connections.json`:
    /// edits left behind by selecting another profile, and added or duplicated
    /// profiles not saved yet. A save writes them along with the selected one.
    edited: HashSet<Uuid>,
    /// Why `connections.json` could not be read when the dialog opened, while
    /// that still stands.
    ///
    /// Shown under the form whenever no newer message is. A save or delete
    /// still re-reads the file first, so it refuses for as long as the file
    /// stays unreadable and goes through, and clears this, once it is fixed.
    load_error: Option<SharedString>,
    /// The drivers, re-read whenever the manager reports a change.
    drivers: DriverStore,
    /// Id of the profile being edited.
    selected: Option<Uuid>,
    /// Folded folders, retained while this dialog exists.
    collapsed_folders: HashSet<String>,
    /// Whether the driver dropdown is showing its list.
    driver_list_open: bool,
    /// Whether the tunnel section is expanded.
    tunnel_open: bool,
    /// Whether the profile has a tunnel at all.
    tunnel_enabled: bool,
    /// The tunnel's authentication method.
    tunnel_auth: TunnelAuth,
    /// The jump hosts before the bastion, in the order they are reached.
    jumps: Vec<JumpRow>,
    /// Whether the profile has a keep-alive probe.
    keep_alive_enabled: bool,
    /// The color tag, or `None`.
    color: Option<SharedString>,
    /// Whether the URL field has been edited away from the assembled one.
    ///
    /// Once set, the part fields stop rewriting it: the user has said the
    /// template does not cover what they need, and having their URL overwritten
    /// by the next keystroke in a port field would be maddening.
    url_overridden: bool,
    /// Driver property rows.
    props: Vec<PropRow>,
    /// The driver manager, while one is open.
    manager: Option<Entity<DriverManager>>,
    /// The session the workspace has open, and the driver it runs through.
    ///
    /// Handed in by the shell every time the dialog opens, and passed on to
    /// the driver editor so that a custom-query test can run against a
    /// database that is already connected rather than opening one of its own
    /// (architecture document, §4.6).
    open_session: Option<(String, SessionHandle)>,
    /// Keeps the manager's subscription alive.
    manager_events: Option<Subscription>,
    /// Message strip under the form.
    status: Option<(Level, SharedString)>,
    /// A host key the last attempt refused, and the button to trust it.
    ///
    /// The verifier runs inside the SSH key exchange on the transport thread
    /// and cannot put a dialog up and wait, so an unknown key fails the attempt
    /// and the fingerprint arrives here instead — where a dialog *is* allowed to
    /// take its time (§9.3).
    pending_host_key: Option<HostKey>,
    /// The test connection in flight, if any. Dropping it abandons the task.
    test: Option<Task<()>>,
    /// Whether the delete confirmation is showing.
    confirming: bool,
    /// Whether the form's secrets are to be kept in the keychain.
    remember_password: bool,
    /// What the form held when it was last filled or saved; see
    /// [`ConnectionDialog::is_dirty`].
    baseline: Option<FormSnapshot>,
    /// The blank profile the dialog made for the user to fill in, while it is
    /// still as blank as it was made.
    ///
    /// It sits in [`Self::edited`] like any unsaved profile, but closing over
    /// it loses nothing anybody typed, so it is no reason to ask.
    pristine_new: Option<Uuid>,
    /// Whether "discard your edits?" is up over the form.
    discarding: bool,
    /// The *Keep editing* of the discard question — this dialog's, or the
    /// driver editor's, which is drawn from here — holding the keyboard while
    /// the question is up.
    prompt_focus: FocusHandle,
    /// The secrets the last Connect typed, until the shell takes them.
    handoff: Option<Handoff>,
    /// Width of the form's label column, the widest of its labels in the
    /// language on screen; measured as each frame is drawn.
    label_width: gpui::Pixels,
    /// Focus of the dialog root.
    focus_handle: FocusHandle,
    /// Whether focus should move into the form on the next render.
    pending_focus: bool,
    /// Scroll of the profile list.
    list_scroll: ScrollHandle,
    /// Whether the list's overlay bar is on screen.
    list_scrollbar: ScrollbarState,
    /// Scroll of the form body.
    body_scroll: ScrollHandle,
    /// Whether the body's overlay bar is on screen.
    body_scrollbar: ScrollbarState,
    /// Profile name.
    name_input: Entity<TextInput>,
    /// Folder the profile is grouped under.
    folder_input: Entity<TextInput>,
    /// One field per `{placeholder}` the driver's template uses.
    url_parts: HashMap<String, Entity<TextInput>>,
    /// The assembled URL, editable.
    url_input: Entity<TextInput>,
    /// Login user on the database.
    username_input: Entity<TextInput>,
    /// The database password, masked.
    password_input: Entity<TextInput>,
    /// Keep-alive interval in seconds.
    keep_alive_interval_input: Entity<TextInput>,
    /// Keep-alive probe statement.
    keep_alive_query_input: Entity<TextInput>,
    /// Bastion host.
    tunnel_host_input: Entity<TextInput>,
    /// Bastion SSH port.
    tunnel_port_input: Entity<TextInput>,
    /// Login user on the bastion.
    tunnel_user_input: Entity<TextInput>,
    /// Private key path, when the method is a key.
    tunnel_key_input: Entity<TextInput>,
    /// The bastion password or the key passphrase, masked.
    tunnel_secret_input: Entity<TextInput>,
    /// The database as named inside the remote network.
    tunnel_remote_host_input: Entity<TextInput>,
    /// The database's port there.
    tunnel_remote_port_input: Entity<TextInput>,
}

impl ConnectionDialog {
    /// Builds the dialog. Nothing is read from disk until it is opened.
    pub fn new(cx: &mut Context<Self>) -> Self {
        // `Enter` in any one-line field connects, as the primary button does.
        let weak = cx.weak_entity();
        let field = {
            let weak = weak.clone();
            move |cx: &mut Context<Self>, placeholder: &str, index: isize| {
                let placeholder = SharedString::from(placeholder.to_owned());
                let weak = weak.clone();
                cx.new(move |cx| {
                    TextInput::new(cx)
                        .placeholder(placeholder)
                        .tab_index(index)
                        .on_submit(submit(weak))
                })
            }
        };
        let secret = {
            let weak = weak.clone();
            move |cx: &mut Context<Self>, index: isize| {
                let weak = weak.clone();
                cx.new(move |cx| {
                    TextInput::new(cx)
                        .masked(true)
                        .tab_index(index)
                        .on_submit(submit(weak))
                })
            }
        };

        // Every placeholder is a sample value — a host name, a port, a
        // statement — and reads the same in every language.
        Self {
            open: false,
            store: ConnectionStore::default(),
            edited: HashSet::new(),
            load_error: None,
            drivers: DriverStore::default(),
            selected: None,
            collapsed_folders: HashSet::new(),
            driver_list_open: false,
            tunnel_open: false,
            tunnel_enabled: false,
            tunnel_auth: TunnelAuth::Agent,
            jumps: Vec::new(),
            keep_alive_enabled: false,
            color: None,
            url_overridden: false,
            props: Vec::new(),
            manager: None,
            open_session: None,
            manager_events: None,
            status: None,
            pending_host_key: None,
            test: None,
            confirming: false,
            remember_password: true,
            baseline: None,
            pristine_new: None,
            discarding: false,
            prompt_focus: cx.focus_handle(),
            handoff: None,
            label_width: px(rugpui::modal::FORM_LABEL_WIDTH),
            focus_handle: cx.focus_handle(),
            pending_focus: false,
            list_scroll: ScrollHandle::new(),
            list_scrollbar: ScrollbarState::new(),
            body_scroll: ScrollHandle::new(),
            body_scrollbar: ScrollbarState::new(),
            name_input: field(cx, "staging", tab::NAME),
            folder_input: field(cx, "production", tab::FOLDER),
            url_parts: HashMap::new(),
            url_input: field(cx, "jdbc:postgresql://db:5432/app", tab::URL),
            username_input: field(cx, "app", tab::USERNAME),
            password_input: secret(cx, tab::PASSWORD),
            keep_alive_interval_input: field(cx, "300", tab::KEEP_ALIVE_INTERVAL),
            keep_alive_query_input: field(cx, "select 1", tab::KEEP_ALIVE_QUERY),
            tunnel_host_input: field(cx, "bastion.example.com", tab::TUNNEL_HOST),
            tunnel_port_input: field(cx, "22", tab::TUNNEL_PORT),
            tunnel_user_input: field(cx, "ops", tab::TUNNEL_USER),
            tunnel_key_input: field(cx, "~/.ssh/id_ed25519", tab::TUNNEL_KEY),
            tunnel_secret_input: secret(cx, tab::TUNNEL_SECRET),
            tunnel_remote_host_input: field(cx, "db.internal", tab::TUNNEL_REMOTE_HOST),
            tunnel_remote_port_input: field(cx, "5432", tab::TUNNEL_REMOTE_PORT),
        }
    }

    /// Shows the dialog with `id` selected and its form filled in.
    ///
    /// What the welcome screen's "edit…" row opens: that list offers one
    /// profile at a time and the dialog it leads to has to be showing that
    /// one, not whichever happens to be first. An id no saved profile answers
    /// to leaves [`ConnectionDialog::open`]'s own choice standing rather than
    /// opening a form over nothing — a profile can be deleted between the
    /// screen being drawn and the row being clicked.
    pub fn open_at(&mut self, id: Uuid, cx: &mut Context<Self>) {
        self.open_showing(Some(id), cx);
    }

    /// Shows the dialog, re-reading both stores.
    pub fn open(&mut self, cx: &mut Context<Self>) {
        self.open_showing(None, cx);
    }

    /// Shows the dialog on a blank profile of its own, the saved ones listed
    /// beside it — what *New connection…* means.
    pub fn open_new(&mut self, cx: &mut Context<Self>) {
        self.open_showing(None, cx);
        // Over whatever `open_showing` picked: that one was only ever filled
        // in to be left, and leaving an untouched profile records nothing.
        if self.pristine_new.is_none() {
            self.add_profile(cx);
        }
    }

    /// The whole of both, differing only in which profile the form opens over.
    fn open_showing(&mut self, wanted: Option<Uuid>, cx: &mut Context<Self>) {
        self.reload(cx);
        self.pristine_new = None;
        self.selected = profile_to_show(&self.store, wanted);
        if self.selected.is_none() {
            self.add_profile(cx);
        } else {
            self.fill_form(cx);
        }
        self.open = true;
        self.status = None;
        self.pending_host_key = None;
        self.confirming = false;
        self.discarding = false;
        self.manager = None;
        self.manager_events = None;
        self.pending_focus = true;
        cx.notify();
    }

    /// Whether closing now would throw away something typed: an edit to the
    /// profile on the form, an edit left on another one, a profile added or
    /// duplicated and never saved.
    ///
    /// The blank profile the dialog made itself is not one, while it is still
    /// blank — and neither is an edit made to the form and then undone.
    pub fn is_dirty(&self, cx: &App) -> bool {
        if !self.open {
            return false;
        }
        let elsewhere = self
            .edited
            .iter()
            .any(|id| Some(*id) != self.selected && Some(*id) != self.pristine_new);
        let selected_unsaved = self
            .selected
            .is_some_and(|id| self.edited.contains(&id) && Some(id) != self.pristine_new);
        elsewhere || selected_unsaved || self.form_changed(cx)
    }

    /// Whether the form differs from what it was filled with.
    fn form_changed(&self, cx: &App) -> bool {
        self.baseline
            .as_ref()
            .is_some_and(|baseline| *baseline != self.snapshot(cx))
    }

    /// What the form holds now.
    fn snapshot(&self, cx: &App) -> FormSnapshot {
        FormSnapshot {
            profile: self.collect(cx),
            password: text(&self.password_input, cx),
            tunnel_secret: text(&self.tunnel_secret_input, cx),
            jump_secrets: self
                .jumps
                .iter()
                .map(|row| (row.id, text(&row.secret, cx)))
                .collect(),
        }
    }

    /// Takes the form as it stands as the state nothing has been changed from.
    fn mark_clean(&mut self, cx: &App) {
        self.baseline = Some(self.snapshot(cx));
    }

    /// The secrets and the warning the last Connect left for the shell.
    pub(crate) fn take_handoff(&mut self) -> Option<Handoff> {
        self.handoff.take()
    }

    /// Whether the dialog is visible.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Tells the dialog which session the workspace has open, if any.
    ///
    /// Only the driver editor uses it, and only for the **Test** button: a
    /// custom query tested against a database that is already connected costs
    /// nothing and asks no password.
    pub fn set_open_session(&mut self, session: Option<(String, SessionHandle)>) {
        self.open_session = session;
    }

    /// Hides the dialog, abandoning any test in flight.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        self.status = None;
        self.pending_host_key = None;
        self.confirming = false;
        self.discarding = false;
        self.baseline = None;
        self.pristine_new = None;
        self.manager = None;
        self.manager_events = None;
        self.driver_list_open = false;
        // Dropping the task detaches from the connection attempt; the session it
        // may still open is closed by its own `Drop` when the future is
        // canceled at its next await point.
        self.test = None;
        cx.notify();
    }

    /// Re-reads `connections.json` and `drivers.json`.
    ///
    /// A connections file that cannot be read shows as an empty list with the
    /// reason under the form. The empty list is only ever *shown*: every write
    /// re-reads the file (see [`write_changes`]), so it is never what gets saved
    /// over the one that could not be read.
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.edited.clear();
        match ConnectionStore::load() {
            Ok(store) => {
                self.store = store;
                self.load_error = None;
            }
            Err(error) => {
                log::error!("could not read connections.json: {error:#}");
                self.store = ConnectionStore::default();
                self.load_error = Some(ts!("connect.load_failed", error = format!("{error:#}")));
            }
        }
        match DriverStore::load() {
            Ok(drivers) => self.drivers = drivers,
            Err(error) => {
                log::error!("could not read drivers.json: {error:#}");
                self.drivers = DriverStore::default();
            }
        }
        cx.notify();
    }

    /// The profile being edited, as it stands on disk.
    fn current(&self) -> Option<&ConnectionProfile> {
        self.selected.and_then(|id| self.store.get(id))
    }

    /// The driver the form currently names.
    fn current_driver(&self) -> Option<&DriverDef> {
        self.current()
            .and_then(|profile| self.drivers.get(&profile.driver_id))
    }

    /// Copies the selected profile into every control.
    fn fill_form(&mut self, cx: &mut Context<Self>) {
        let profile = self.current().cloned().unwrap_or_default();

        set_text(&self.name_input, profile.name.clone(), cx);
        set_text(
            &self.folder_input,
            profile.folder.clone().unwrap_or_default(),
            cx,
        );
        self.color = profile.color.clone().map(SharedString::from);
        set_text(&self.url_input, profile.url.clone(), cx);
        set_text(&self.username_input, profile.username.clone(), cx);

        // The password is read from the keychain, not from the file, and only
        // when a saved profile is selected — a profile that has never been saved
        // has no keychain entry to read.
        let password = if self.store.get(profile.id).is_some() && profile.save_secret {
            SecretStore::get(profile.id, SecretSlot::Connection)
                .unwrap_or_default()
                .unwrap_or_default()
        } else {
            String::new()
        };
        set_text(&self.password_input, password, cx);
        self.remember_password = profile.save_secret;

        self.keep_alive_enabled = profile.keep_alive.is_some();
        let keep_alive = profile.keep_alive.clone().unwrap_or_default();
        set_text(
            &self.keep_alive_interval_input,
            keep_alive.interval_s.to_string(),
            cx,
        );
        set_text(&self.keep_alive_query_input, keep_alive.query, cx);

        self.tunnel_enabled = profile.tunnel.is_some();
        self.tunnel_open = self.tunnel_enabled;
        let tunnel = profile.tunnel.clone().unwrap_or_default();
        self.tunnel_auth = tunnel.auth.clone();
        set_text(&self.tunnel_host_input, tunnel.host, cx);
        set_text(&self.tunnel_port_input, tunnel.port.to_string(), cx);
        set_text(&self.tunnel_user_input, tunnel.username, cx);
        set_text(
            &self.tunnel_key_input,
            match &tunnel.auth {
                TunnelAuth::Key { path } => path.display().to_string(),
                _ => String::new(),
            },
            cx,
        );
        let tunnel_secret = if self.store.get(profile.id).is_some() && profile.save_secret {
            SecretStore::get(profile.id, SecretSlot::Tunnel)
                .unwrap_or_default()
                .unwrap_or_default()
        } else {
            String::new()
        };
        set_text(&self.tunnel_secret_input, tunnel_secret, cx);
        let kept = self.store.get(profile.id).is_some() && profile.save_secret;
        let jumps = tunnel
            .jumps
            .iter()
            .map(|hop| {
                // Read only for a hop that uses one, as the reader does, so an
                // agent hop costs no keychain prompt.
                let secret = if kept && hop.auth.needs_secret() {
                    SecretStore::get(profile.id, SecretSlot::Jump(hop.id))
                        .unwrap_or_default()
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                (hop.clone(), secret)
            })
            .collect();
        self.set_jump_rows(jumps, cx);
        set_text(&self.tunnel_remote_host_input, tunnel.remote_host, cx);
        set_text(
            &self.tunnel_remote_port_input,
            if tunnel.remote_port == 0 {
                String::new()
            } else {
                tunnel.remote_port.to_string()
            },
            cx,
        );

        self.rebuild_props(&profile.props, cx);
        // A different profile starts with its own URL values and driver defaults.
        // Reusing the previous inputs would retain its host, port and database
        // whenever the new profile has no URL to decompose.
        self.url_parts.clear();
        self.rebuild_url_parts(cx);
        // A stored URL that the template cannot reproduce is an override, and
        // saying so up front is what stops the first keystroke in a port field
        // from throwing it away.
        self.url_overridden = !profile.url.is_empty() && profile.url != self.assembled_url(cx);
        self.mark_clean(cx);
        cx.notify();
    }

    /// Rebuilds the property rows from `props`, plus one blank row to type into.
    fn rebuild_props(&mut self, props: &BTreeMap<String, String>, cx: &mut Context<Self>) {
        self.props.clear();
        for (index, (key, value)) in props.iter().enumerate() {
            let row = self.new_prop_row(index, cx);
            set_text(&row.key, key.clone(), cx);
            set_text(&row.value, value.clone(), cx);
            self.props.push(row);
        }
        let blank = self.new_prop_row(self.props.len(), cx);
        self.props.push(blank);
    }

    /// One key/value pair of driver properties.
    /// Replaces the jump host rows with `hops`, each with its secret.
    ///
    /// Also how a row is removed: the rows after it are built again, so that
    /// each one's tab stops follow its new place.
    fn set_jump_rows(&mut self, hops: Vec<(JumpHost, String)>, cx: &mut Context<Self>) {
        self.jumps.clear();
        for (index, (hop, secret)) in hops.into_iter().enumerate() {
            let row = self.new_jump_row(index, hop.id, cx);
            set_text(&row.host, hop.host, cx);
            set_text(&row.port, hop.port.to_string(), cx);
            set_text(&row.user, hop.username, cx);
            if let TunnelAuth::Key { path } = &hop.auth {
                set_text(&row.key, path.display().to_string(), cx);
            }
            set_text(&row.secret, secret, cx);
            self.jumps.push(JumpRow {
                auth: hop.auth,
                ..row
            });
        }
    }

    /// An empty jump host row at `index`, for the hop `id`.
    fn new_jump_row(&self, index: usize, id: Uuid, cx: &mut Context<Self>) -> JumpRow {
        let base = tab::JUMPS + index as isize * tab::JUMP_STRIDE;
        let field = |cx: &mut Context<Self>, placeholder: &'static str, offset: isize| {
            let weak = cx.weak_entity();
            cx.new(move |cx| {
                TextInput::new(cx)
                    .placeholder(placeholder)
                    .tab_index(base + offset)
                    .on_submit(submit(weak))
            })
        };
        let weak = cx.weak_entity();
        JumpRow {
            id,
            host: field(cx, "jump.example.com", 0),
            port: field(cx, "22", 1),
            user: field(cx, "ops", 2),
            auth: TunnelAuth::Agent,
            key: field(cx, "~/.ssh/id_ed25519", 5),
            secret: cx.new(move |cx| {
                TextInput::new(cx)
                    .masked(true)
                    .tab_index(base + 6)
                    .on_submit(submit(weak))
            }),
        }
    }

    /// Adds an empty jump host row at the end, up to [`MAX_JUMPS`].
    fn add_jump(&mut self, cx: &mut Context<Self>) {
        if self.jumps.len() >= MAX_JUMPS {
            return;
        }
        let row = self.new_jump_row(self.jumps.len(), Uuid::new_v4(), cx);
        self.jumps.push(row);
        cx.notify();
    }

    /// Removes the jump host row at `index`.
    ///
    /// Nothing is written: the hop's keychain slot is deleted when the profile
    /// is saved without it, and kept when the edit is discarded.
    fn remove_jump(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.jumps.len() {
            return;
        }
        let rows: Vec<_> = self
            .jumps
            .iter()
            .enumerate()
            .filter(|(at, _)| *at != index)
            .map(|(_, row)| {
                let hop = row.hop(cx).unwrap_or_else(|| JumpHost {
                    id: row.id,
                    auth: row.auth.clone(),
                    ..JumpHost::new()
                });
                (hop, text(&row.secret, cx))
            })
            .collect();
        self.set_jump_rows(rows, cx);
        cx.notify();
    }

    /// Each jump host's secret as typed, by hop id, for the rows that ask for
    /// one.
    fn jump_secrets(&self, cx: &App) -> HashMap<Uuid, String> {
        self.jumps
            .iter()
            .filter(|row| row.auth.needs_secret())
            .map(|row| (row.id, text(&row.secret, cx)))
            .collect()
    }

    fn new_prop_row(&self, index: usize, cx: &mut Context<Self>) -> PropRow {
        let base = tab::PROPS + (index as isize) * 2;
        let (key, value) = (cx.weak_entity(), cx.weak_entity());
        PropRow {
            key: cx.new(move |cx| {
                TextInput::new(cx)
                    .placeholder(ts!("connect.prop_key"))
                    .tab_index(base)
                    .on_submit(submit(key))
            }),
            value: cx.new(move |cx| {
                TextInput::new(cx)
                    .placeholder(ts!("connect.prop_value"))
                    .tab_index(base + 1)
                    .on_submit(submit(value))
            }),
        }
    }

    /// Rebuilds the URL part fields to match the selected driver's template.
    ///
    /// Keeps whatever the matching field already held, so switching from
    /// PostgreSQL to MySQL does not lose the host that both of them need.
    fn rebuild_url_parts(&mut self, cx: &mut Context<Self>) {
        let template = self
            .current_driver()
            .map(|driver| driver.url_template.clone())
            .unwrap_or_default();
        let default_port = self.current_driver().and_then(|driver| driver.default_port);
        let names = placeholders_of(&template);

        let mut parts = HashMap::new();
        for (index, name) in names.iter().enumerate() {
            if let Some(existing) = self.url_parts.remove(name) {
                parts.insert(name.clone(), existing);
                continue;
            }
            let placeholder = placeholder_for(name);
            let tab_index = tab::URL_PART + index as isize;
            let weak = cx.weak_entity();
            let input = cx.new(move |cx| {
                TextInput::new(cx)
                    .placeholder(placeholder)
                    .tab_index(tab_index)
                    .on_submit(submit(weak))
            });
            // A driver's own default port is a better starting point than an
            // empty field: it is right nearly every time and it says what the
            // product listens on.
            if name == "port"
                && let Some(port) = default_port
            {
                set_text(&input, port.to_string(), cx);
            }
            parts.insert(name.clone(), input);
        }
        self.url_parts = parts;

        // A saved URL is picked apart back into the fields where it can be, so
        // that opening a profile shows a host in the host field rather than an
        // empty form beside a full URL.
        let url = text(&self.url_input, cx);
        if !url.is_empty()
            && let Some(values) = decompose(&template, &url)
        {
            for (name, value) in values {
                if let Some(input) = self.url_parts.get(&name) {
                    set_text(input, value, cx);
                }
            }
        }
    }

    /// The URL the part fields assemble, without touching the URL field.
    fn assembled_url(&self, cx: &App) -> String {
        let Some(driver) = self.current_driver() else {
            return String::new();
        };
        let values: HashMap<String, String> = self
            .url_parts
            .iter()
            .map(|(name, input)| (name.clone(), text(input, cx)))
            .collect();
        substitute(&driver.url_template, &values)
    }

    /// Writes the assembled URL into the URL field, unless it was overridden.
    fn refresh_url(&mut self, cx: &mut Context<Self>) {
        if self.url_overridden {
            return;
        }
        let url = self.assembled_url(cx);
        set_text(&self.url_input, url, cx);
        cx.notify();
    }

    /// Reads the form back into a profile.
    ///
    /// Starts from the stored profile so that anything the form does not edit —
    /// nothing today, but that will not stay true — survives the trip.
    fn collect(&self, cx: &App) -> ConnectionProfile {
        let mut profile = self.current().cloned().unwrap_or_default();
        profile.name = text(&self.name_input, cx);
        profile.folder = Some(text(&self.folder_input, cx)).filter(|text| !text.is_empty());
        profile.color = self.color.as_ref().map(ToString::to_string);
        profile.url = text(&self.url_input, cx);
        profile.username = text(&self.username_input, cx);
        profile.save_secret = self.remember_password;

        profile.props = self
            .props
            .iter()
            .map(|row| (text(&row.key, cx), text(&row.value, cx)))
            // A row whose key is blank is the empty row at the end, or one the
            // user cleared to remove it.
            .filter(|(key, _)| !key.is_empty())
            .collect();

        profile.keep_alive = self.keep_alive_enabled.then(|| KeepAlive {
            interval_s: parse_or(&self.keep_alive_interval_input, 300, cx),
            query: {
                let query = text(&self.keep_alive_query_input, cx);
                if query.is_empty() {
                    "select 1".to_string()
                } else {
                    query
                }
            },
        });

        profile.tunnel = self.tunnel_enabled.then(|| TunnelConfig {
            host: text(&self.tunnel_host_input, cx),
            port: parse_or(&self.tunnel_port_input, 22, cx),
            username: text(&self.tunnel_user_input, cx),
            auth: match self.tunnel_auth {
                TunnelAuth::Key { .. } => TunnelAuth::Key {
                    path: text(&self.tunnel_key_input, cx).into(),
                },
                TunnelAuth::Password => TunnelAuth::Password,
                TunnelAuth::Agent => TunnelAuth::Agent,
            },
            remote_host: text(&self.tunnel_remote_host_input, cx),
            remote_port: parse_or(&self.tunnel_remote_port_input, 0, cx),
            // Always the OS's choice: two profiles that pin the same port cannot
            // be open at once, and nothing downstream needs to know which port
            // it was — the bound one is substituted into the URL.
            local_port: 0,
            jumps: self.jumps.iter().filter_map(|row| row.hop(cx)).collect(),
        });

        profile
    }

    /// Writes the form to `connections.json` and the keychain.
    ///
    /// Returns the saved profile or the error from this save attempt.
    fn persist(&mut self, cx: &mut Context<Self>) -> Result<ConnectionProfile, SaveError> {
        let profile = self.collect(cx);
        let password = text(&self.password_input, cx);
        let tunnel_secret = self
            .tunnel_enabled
            .then(|| text(&self.tunnel_secret_input, cx));
        let jump_secrets = self.jump_secrets(cx);
        // Every hop the profile had — on disk, in an edit left in the list, or
        // on the form as it was filled — whose slot this save may have to
        // delete.
        let had_jumps: Vec<Uuid> = ConnectionStore::load()
            .ok()
            .and_then(|store| store.get(profile.id).map(jump_ids))
            .into_iter()
            .flatten()
            .chain(
                self.store
                    .get(profile.id)
                    .map(jump_ids)
                    .into_iter()
                    .flatten(),
            )
            .chain(
                self.baseline
                    .as_ref()
                    .map(|baseline| jump_ids(&baseline.profile))
                    .into_iter()
                    .flatten(),
            )
            .collect();
        let jump_writes = jump_writes(&profile, &jump_secrets, &had_jumps);
        let remember = profile.save_secret;
        // A profile that stopped remembering has its entries taken out, so
        // the keychain holds nothing the form says it does not keep; one that
        // never did has nothing there to take.
        let forget = !remember
            && self
                .baseline
                .as_ref()
                .is_none_or(|baseline| baseline.profile.save_secret);
        rudbkit_core::save::save_connection(
            &profile.name,
            &profile.url,
            || {
                let changes = changes_to_save(&self.store, &self.edited, &profile);
                let written = write_changes(
                    || ConnectionStore::load().context(Unreadable),
                    ConnectionStore::save,
                    changes,
                    None,
                )?;
                // Every unsaved profile went with this one, so the file now
                // holds all of them — and whatever another window added.
                self.store = written;
                self.edited.clear();
                self.load_error = None;
                Ok(())
            },
            || {
                if !remember {
                    // Best effort: the keychain is not to be written for this
                    // profile at all, and one that cannot be reached to have an
                    // old entry removed must not keep the profile from saving.
                    if forget
                        && let Err(error) = SecretStore::delete_all(
                            profile.id,
                            had_jumps.iter().copied().chain(jump_ids(&profile)),
                        )
                    {
                        log::warn!("could not remove the secrets of {}: {error:#}", profile.id);
                    }
                    return Ok(());
                }
                write_secret(profile.id, SecretSlot::Connection, &password)?;
                if let Some(secret) = tunnel_secret {
                    write_secret(profile.id, SecretSlot::Tunnel, &secret)?;
                }
                for (hop, secret) in &jump_writes {
                    write_secret(profile.id, SecretSlot::Jump(*hop), secret)?;
                }
                Ok(())
            },
        )?;
        self.selected = Some(profile.id);
        self.pristine_new = None;
        self.mark_clean(cx);
        Ok(profile)
    }

    /// The secrets on the form, as a connection would be opened with them.
    fn typed_credentials(&self, cx: &App) -> Credentials {
        Credentials::typed(
            Some(text(&self.password_input, cx)),
            self.tunnel_enabled
                .then(|| text(&self.tunnel_secret_input, cx)),
        )
        .with_jumps(self.jump_secrets(cx))
    }

    fn saved(
        &mut self,
        result: Result<ConnectionProfile, SaveError>,
        connect: bool,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(profile) => {
                if connect {
                    cx.emit(ConnectionDialogEvent::Connect(Box::new(profile)));
                    self.close(cx);
                } else {
                    self.report(Level::Ok, ts!("connect.saved"), cx);
                }
            }
            Err(error) => {
                let message = match error {
                    SaveError::Name => ts!("connect.name_required"),
                    SaveError::Url => ts!("connect.url_required"),
                    SaveError::Store(error) => store_failed(&error),
                    SaveError::Secret(error) => {
                        ts!("connect.keychain_failed", error = format!("{error:#}"))
                    }
                };
                self.report(Level::Error, message, cx);
            }
        }
        cx.notify();
    }

    /// Saves and reports it.
    fn save(&mut self, cx: &mut Context<Self>) {
        let result = self.persist(cx);
        self.saved(result, false, cx);
    }

    /// Saves, then asks the shell to open the profile.
    fn connect(&mut self, cx: &mut Context<Self>) {
        let credentials = self.typed_credentials(cx);
        let result = self.persist(cx);
        self.connect_after(result, credentials, cx);
    }

    /// What a Connect does once its save has been tried.
    ///
    /// A keychain that would not take the password is not a reason to stay:
    /// the profile is on disk by then — the store is written first — and the
    /// password is on the form, so the connection opens with what was typed
    /// and the shell is told to say the keychain refused it. Anything else a
    /// save can fail on is the form's to fix, and keeps the dialog up.
    fn connect_after(
        &mut self,
        result: Result<ConnectionProfile, SaveError>,
        credentials: Credentials,
        cx: &mut Context<Self>,
    ) {
        match result {
            Err(SaveError::Secret(error)) => {
                log::warn!("connecting without the password in the keychain: {error:#}");
                let profile = self.collect(cx);
                self.handoff = Some(Handoff {
                    credentials,
                    warning: Some(ts!(
                        "connect.keychain_failed_connected",
                        error = format!("{error:#}")
                    )),
                });
                cx.emit(ConnectionDialogEvent::Connect(Box::new(profile)));
                self.close(cx);
                cx.notify();
            }
            result => {
                if result.is_ok() {
                    self.handoff = Some(Handoff {
                        credentials,
                        warning: None,
                    });
                }
                self.saved(result, true, cx);
            }
        }
    }

    /// Opens a session with what the form currently holds, pings it, closes it.
    ///
    /// Deliberately does **not** save first: the point of the button is to find
    /// out whether an edit works before committing to it. The secrets therefore
    /// come from the fields rather than from the keychain.
    fn test_connection(&mut self, cx: &mut Context<Self>) {
        let profile = self.collect(cx);
        let Some(driver) = self.drivers.get(&profile.driver_id).cloned() else {
            self.report(
                Level::Error,
                ts!("connect.no_driver", driver = profile.driver_id.clone()),
                cx,
            );
            return;
        };
        let credentials = self.typed_credentials(cx);
        let settings = app_settings::current(cx);

        self.pending_host_key = None;
        self.report(Level::Busy, ts!("connect.testing"), cx);
        let attempt = cx.background_spawn(async move {
            let connected = connection::connect(&profile, &driver, &credentials, &settings)?;
            let product = connected.product();
            // A session that opened but cannot answer a PING is not a working
            // connection, and finding that out here is the whole point of a
            // test that does more than call `getConnection`.
            let ping = connected.session().ping();
            let closed = connected.close();
            ping.map_err(ConnectError::from)?;
            closed.map_err(ConnectError::from)?;
            Ok::<_, ConnectError>(product)
        });

        self.test = Some(cx.spawn(async move |dialog, cx| {
            let outcome = attempt.await;
            dialog
                .update(cx, |dialog, cx| dialog.tested(outcome, cx))
                .ok();
        }));
    }

    /// Reports what a test produced.
    fn tested(&mut self, outcome: Result<Option<String>, ConnectError>, cx: &mut Context<Self>) {
        self.test = None;
        match outcome {
            Ok(Some(product)) => {
                self.report(Level::Ok, ts!("connect.test_ok", product = product), cx)
            }
            // A driver that answers nothing useful to `DatabaseMetaData` still
            // connected, and saying so is more honest than inventing a name.
            Ok(None) => self.report(Level::Ok, ts!("connect.test_ok_unnamed"), cx),
            Err(error) => {
                // An unknown key is the one failure the user can clear from
                // here; a changed one deliberately gets no button.
                self.pending_host_key = HostKey::of(&error);
                let message = error.message();
                let hint = error_hint(&error);
                self.report(
                    Level::Error,
                    match hint {
                        Some(hint) => ts!("connect.test_failed_hint", error = message, hint = hint),
                        None => ts!("connect.test_failed", error = message),
                    },
                    cx,
                );
            }
        }
    }

    /// Puts a message under the form.
    fn report(&mut self, level: Level, message: SharedString, cx: &mut Context<Self>) {
        self.status = Some((level, message));
        cx.notify();
    }

    /// Selects `id`, keeping the edits to the profile being left.
    fn select(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if self.selected == Some(id) {
            return;
        }
        self.stash_form(cx);
        self.selected = Some(id);
        self.confirming = false;
        self.status = None;
        self.fill_form(cx);
    }

    /// Keeps the edits on the form in the list, for the profile the form is
    /// about to be filled from to replace it.
    ///
    /// Edits are kept in memory so that flicking between two profiles — or
    /// pressing New over a half-typed one — does not discard anything; only
    /// `save` writes the file.
    fn stash_form(&mut self, cx: &mut Context<Self>) {
        if self.selected.is_none() {
            return;
        }
        let edited = self.collect(cx);
        if !edited.name.trim().is_empty() {
            if self.store.get(edited.id) != Some(&edited) {
                self.edited.insert(edited.id);
                // Typed into, so no longer the blank the dialog made.
                if self.pristine_new == Some(edited.id) {
                    self.pristine_new = None;
                }
            }
            self.store.upsert(edited);
        }
    }

    /// Adds a blank profile and selects it.
    fn add_profile(&mut self, cx: &mut Context<Self>) {
        self.stash_form(cx);
        let driver_id = self
            .drivers
            .drivers()
            .first()
            .map(|driver| driver.id.clone())
            .unwrap_or_default();
        let profile = ConnectionProfile::new(
            ts!("connect.new_name").to_string(),
            driver_id,
            String::new(),
            String::new(),
        );
        let id = profile.id;
        self.store.upsert(profile);
        self.edited.insert(id);
        self.selected = Some(id);
        self.confirming = false;
        self.status = None;
        self.fill_form(cx);
        self.refresh_url(cx);
        // The assembled URL is the driver's default, not something typed.
        self.mark_clean(cx);
        self.pristine_new = Some(id);
        self.pending_focus = true;
        cx.notify();
    }

    /// Copies the selected profile under a new id and selects the copy.
    ///
    /// The password is *not* copied: it lives in the keychain under the original
    /// id, and duplicating a credential without being asked to is not something
    /// a connection editor should do quietly.
    fn duplicate_profile(&mut self, cx: &mut Context<Self>) {
        self.stash_form(cx);
        let mut profile = self.collect(cx);
        profile.id = Uuid::new_v4();
        profile.name = ts!("connect.copy_name", name = profile.name).to_string();
        let id = profile.id;
        self.store.upsert(profile);
        self.edited.insert(id);
        self.selected = Some(id);
        self.confirming = false;
        self.status = None;
        self.fill_form(cx);
        cx.notify();
    }

    /// Removes the selected profile and both of its keychain entries.
    ///
    /// Removed from `connections.json` as it is now, not by saving the list
    /// without it: see [`write_changes`]. When the file cannot be read or
    /// written the profile stays, in the list and in the keychain.
    fn delete_profile(&mut self, cx: &mut Context<Self>) {
        self.confirming = false;
        let Some(id) = self.selected else {
            return;
        };
        // Only a saved hop can have a secret: the form writes none before Save.
        let jumps = self.store.get(id).map(jump_ids).unwrap_or_default();
        let written = write_changes(
            || ConnectionStore::load().context(Unreadable),
            ConnectionStore::save,
            Vec::new(),
            Some(id),
        );
        let written = match written {
            Ok(written) => written,
            Err(error) => {
                log::error!("connections.json was not changed: {error:#}");
                self.report(Level::Error, store_failed(&error), cx);
                return;
            }
        };
        if let Err(error) = SecretStore::delete_all(id, jumps) {
            log::warn!("could not remove the secrets of {id}: {error:#}");
        }
        self.edited.remove(&id);
        if self.pristine_new == Some(id) {
            self.pristine_new = None;
        }
        self.store = keep_unsaved(written, &self.store, &self.edited);
        self.load_error = None;
        self.selected = self.store.connections().first().map(|profile| profile.id);
        if self.selected.is_none() {
            self.add_profile(cx);
        } else {
            self.fill_form(cx);
        }
        cx.notify();
    }

    /// Puts the driver manager in front of the form.
    fn open_driver_manager(&mut self, cx: &mut Context<Self>) {
        // Built from the form as it stands rather than from what is on disk:
        // the driver being edited is usually the one the half-finished profile
        // above is about to use, and a test against the saved URL would be a
        // test of a different database.
        let target = self.selected.is_some().then(|| {
            let profile = self.collect(cx);
            let driver_id = profile.driver_id.clone();
            TestTarget {
                session: self
                    .open_session
                    .as_ref()
                    .filter(|(id, _)| *id == driver_id)
                    .map(|(_, handle)| handle.clone()),
                driver_id,
                profile,
                password: Some(text(&self.password_input, cx)),
            }
        });
        let manager = cx.new(|cx| {
            let mut manager = DriverManager::new(cx);
            manager.set_test_target(target);
            manager
        });
        self.manager_events = Some(cx.subscribe(&manager, |dialog, _manager, event, cx| {
            match event {
                DriverManagerEvent::Changed => {
                    // The picker and the URL parts both follow `drivers.json`,
                    // so a driver gaining a JAR — or a template changing — has
                    // to reach the form while it is still open.
                    if let Ok(drivers) = DriverStore::load() {
                        dialog.drivers = drivers;
                    }
                    dialog.rebuild_url_parts(cx);
                    dialog.refresh_url(cx);
                    cx.notify();
                }
                DriverManagerEvent::Dismissed => {
                    dialog.manager = None;
                    dialog.manager_events = None;
                    dialog.pending_focus = true;
                    cx.notify();
                }
            }
        }));
        self.manager = Some(manager);
        self.driver_list_open = false;
        cx.notify();
    }

    /// `Escape`, one layer at a time.
    ///
    /// Public because the key never actually arrives here: gpui matches key
    /// bindings ahead of key events, so the shell's binding wins and calls this.
    pub fn escape(&mut self, cx: &mut Context<Self>) {
        if let Some(manager) = self.manager.clone() {
            manager.update(cx, |manager, cx| manager.escape(cx));
            return;
        }
        if self.driver_list_open {
            self.driver_list_open = false;
            cx.notify();
            return;
        }
        if self.discarding {
            self.keep_editing(cx);
            return;
        }
        if self.confirming {
            self.confirming = false;
            cx.notify();
            return;
        }
        self.request_close(cx);
    }

    /// What Cancel, `Escape` and a press on the backdrop all mean: close —
    /// once the user has said the edits may go, when there are any.
    fn request_close(&mut self, cx: &mut Context<Self>) {
        if self.is_dirty(cx) {
            self.discarding = true;
            cx.notify();
            return;
        }
        cx.emit(ConnectionDialogEvent::Dismissed);
        self.close(cx);
    }

    /// Takes "discard your edits?" down and goes back to the form.
    fn keep_editing(&mut self, cx: &mut Context<Self>) {
        self.discarding = false;
        cx.notify();
    }

    /// `Ctrl+N` inside the dialog: a new profile beside the others, as the
    /// New button makes one.
    fn new_profile_action(&mut self, _: &NewProfile, _window: &mut Window, cx: &mut Context<Self>) {
        if self.manager.is_some() || self.discarding || self.test.is_some() {
            return;
        }
        self.add_profile(cx);
    }

    /// `Ctrl+S` inside the dialog: saves whichever form is on screen.
    fn save_action(&mut self, _: &SaveDialog, _window: &mut Window, cx: &mut Context<Self>) {
        if self.discarding || self.test.is_some() {
            return;
        }
        match self.manager.clone() {
            Some(manager) => manager.update(cx, |manager, cx| manager.save_draft(cx)),
            None => self.save(cx),
        }
    }

    /// Moves focus into the name field when the dialog opens.
    fn apply_pending_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.discarding
            || self
                .manager
                .as_ref()
                .is_some_and(|manager| manager.read(cx).is_discarding())
        {
            return;
        }
        if !self.pending_focus || self.manager.is_some() {
            return;
        }
        self.pending_focus = false;
        let handle = self.name_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    /// The handle and bar state of one scrolling surface.
    fn surface(&mut self, surface: Surface) -> (&ScrollHandle, &mut ScrollbarState) {
        match surface {
            Surface::List => (&self.list_scroll, &mut self.list_scrollbar),
            Surface::Body => (&self.body_scroll, &mut self.body_scrollbar),
        }
    }

    /// The overlay bar of one surface, as it stands.
    fn scrollbar(&self, id: &'static str, surface: Surface) -> Scrollbar {
        let (handle, state) = match surface {
            Surface::List => (&self.list_scroll, &self.list_scrollbar),
            Surface::Body => (&self.body_scroll, &self.body_scrollbar),
        };
        Scrollbar::for_handle(id, ScrollbarAxis::Vertical, handle).fade(state.fade())
    }

    /// The same bar, listening for the pointer reaching the edge it rides.
    ///
    /// Only the bars that are drawn need it: the one the drag path builds is
    /// there to be measured, and never reaches an element tree.
    fn hovering_scrollbar(
        &self,
        id: &'static str,
        surface: Surface,
        cx: &mut Context<Self>,
    ) -> Scrollbar {
        self.scrollbar(id, surface).on_hover(cx.listener(
            move |dialog, hovered: &bool, _window, cx| {
                dialog.hover_scrollbar(surface, *hovered, cx);
            },
        ))
    }

    /// Puts each bar up whenever its surface has moved.
    fn watch_scroll(&mut self, cx: &mut Context<Self>) {
        for (_, surface) in SCROLLBARS {
            let (handle, state) = self.surface(surface);
            let moved = scrolled(handle, ScrollbarAxis::Vertical);
            if let Some(epoch) = state.moved(moved) {
                hide_later(epoch, cx, move |dialog: &mut Self| {
                    Some(dialog.surface(surface).1)
                });
            }
        }
    }

    /// Scrolls whichever surface's thumb is being dragged.
    fn drag_scrollbar(&mut self, event: &DragMoveEvent<DraggedThumb>, cx: &mut Context<Self>) {
        for (id, surface) in SCROLLBARS {
            let Some(progress) = self.scrollbar(id, surface).dragged(event, cx) else {
                continue;
            };
            let (handle, state) = self.surface(surface);
            state.hold();
            let handle = handle.clone();
            scroll_to(&handle, ScrollbarAxis::Vertical, progress);
            cx.notify();
            return;
        }
    }

    /// Lets go of whichever thumb was held.
    fn release_scrollbars(&mut self, cx: &mut Context<Self>) {
        for (_, surface) in SCROLLBARS {
            if let Some(epoch) = self.surface(surface).1.release() {
                hide_later(epoch, cx, move |dialog: &mut Self| {
                    Some(dialog.surface(surface).1)
                });
                cx.notify();
            }
        }
    }

    /// Puts one surface's bar up while the pointer rests on the edge it rides,
    /// and starts it going the moment the pointer leaves.
    ///
    /// Told which surface rather than asked to work it out: each strip knows
    /// only its own.
    fn hover_scrollbar(&mut self, surface: Surface, hovered: bool, cx: &mut Context<Self>) {
        let state = self.surface(surface).1;
        if hovered {
            if state.hover_enter() {
                cx.notify();
            }
            return;
        }

        let Some(epoch) = state.hover_leave() else {
            return;
        };
        hide_now(self, epoch, cx, move |dialog: &mut Self| {
            Some(dialog.surface(surface).1)
        });
    }

    /// Fold or unfold a folder without changing the current form.
    fn toggle_folder(&mut self, folder: &str, cx: &mut Context<Self>) {
        if !self.collapsed_folders.remove(folder) {
            self.collapsed_folders.insert(folder.to_owned());
        }
        cx.notify();
    }

    /// The saved profile list, grouped by folder.
    fn render_list(&self, chrome: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let folders_this = this.clone();
        let rows = profile_rows(
            self.store.connections(),
            self.selected,
            cx,
            // A second press of the same row connects to it, as the Connect
            // button would — the row is already selected by the first.
            move |id, clicks, _window, cx| {
                this.update(cx, |dialog, cx| {
                    dialog.select(id, cx);
                    if clicks >= 2 && dialog.test.is_none() {
                        dialog.connect(cx);
                    }
                });
            },
            // No menu here: the form beside the list is already open on the
            // selected profile, so every command a menu would carry is a
            // control the user can see.
            None,
            None,
            Some(ProfileFolderControls {
                collapsed: &self.collapsed_folders,
                on_toggle: std::rc::Rc::new(move |folder, cx| {
                    folders_this.update(cx, |dialog, cx| dialog.toggle_folder(folder, cx));
                }),
            }),
        );

        div()
            .relative()
            .flex()
            .flex_col()
            .flex_none()
            .w(rugpui::scaled(LIST_WIDTH, cx))
            .min_h_0()
            .child(
                div()
                    .id("connect-list")
                    .track_scroll(&self.list_scroll)
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .min_h_0()
                    .max_h(rugpui::scaled(BODY_MAX_HEIGHT, cx))
                    .overflow_y_scroll()
                    .smooth_scroll(&self.list_scroll)
                    .restrict_scroll_to_axis()
                    .children(rows),
            )
            .children(
                self.hovering_scrollbar(SCROLLBARS[0].0, Surface::List, cx)
                    .render(chrome),
            )
    }

    /// The color tag swatches.
    fn render_colors(&self, chrome: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let swatch = |index: usize, value: Option<&'static str>| {
            let selected = self.color.as_ref().map(SharedString::as_ref) == value;
            let fill = value
                .and_then(rugpui::parse_hex)
                .unwrap_or(chrome.surface_active);
            let this = this.clone();
            div()
                .id(("connect-color", index))
                .flex_none()
                .size(rugpui::scaled(18., cx))
                .rounded_full()
                .cursor_pointer()
                .bg(fill)
                .border_2()
                .border_color(if selected {
                    chrome.accent
                } else {
                    chrome.border
                })
                .tab_index(tab::COLOR + index as isize)
                .focus(|style| style.border_color(chrome.text))
                .on_click(move |_, _window, cx| {
                    this.update(cx, |dialog, cx| {
                        dialog.color = value.map(SharedString::from);
                        cx.notify();
                    });
                })
        };

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .child(swatch(0, None))
            .children(
                COLORS
                    .iter()
                    .enumerate()
                    .map(|(index, value)| swatch(index + 1, Some(value))),
            )
    }

    /// The driver picker and the button that opens the driver manager.
    fn render_driver(&self, chrome: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        // Each driver beside its product's logo, which picks a product out of
        // the list faster than its name does.
        let options: Vec<SelectOption> = self
            .drivers
            .drivers()
            .iter()
            .map(|driver| {
                SelectOption::new(driver.name.clone()).image(icons::driver_icon(driver, cx))
            })
            .collect();
        let selected = self
            .current_driver()
            .map(|driver| SharedString::from(driver.name.clone()));
        let ids: Vec<String> = self
            .drivers
            .drivers()
            .iter()
            .map(|driver| driver.id.clone())
            .collect();

        // A driver with no JAR cannot open anything; saying so beside the picker
        // is what turns "no suitable driver" into a sentence with a next step.
        let warning = self
            .current_driver()
            .filter(|driver| driver.jars.is_empty())
            .map(|_| {
                div()
                    .text_size(rugpui::TextSize::Xs.size(cx))
                    .text_color(chrome.danger)
                    .child(ts!("connect.driver_has_no_jar"))
            });

        let select = Select::new("connect-driver")
            .chevron_icon(icons::CHEVRON_DOWN)
            .options(options)
            .selected(selected)
            .placeholder(ts!("connect.pick_driver"))
            .open(self.driver_list_open)
            .tab_index(tab::DRIVER)
            .on_select({
                let this = this.clone();
                // By index: two drivers may legitimately share a display name,
                // and the id is what a profile stores.
                move |index, _label, _window, cx| {
                    let Some(id) = ids.get(index).cloned() else {
                        return;
                    };
                    this.update(cx, |dialog, cx| dialog.set_driver(id, cx));
                }
            })
            .on_open_change({
                let this = this.clone();
                move |open, _window, cx| {
                    this.update(cx, |dialog, cx| {
                        dialog.driver_list_open = open;
                        cx.notify();
                    });
                }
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
                    .child(div().flex_1().min_w_0().child(select))
                    .child(
                        Button::new("connect-manage-drivers", ts!("connect.manage_drivers"))
                            .variant(ButtonVariant::Secondary)
                            .tab_index(tab::MANAGE_DRIVERS)
                            .on_click(move |_, _window, cx| {
                                this.update(cx, |dialog, cx| dialog.open_driver_manager(cx));
                            }),
                    ),
            )
            .children(warning)
    }

    /// Points the profile at another driver and re-derives the URL fields.
    fn set_driver(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(selected) = self.selected else {
            return;
        };
        let Some(mut profile) = self.store.get(selected).cloned() else {
            return;
        };
        if profile.driver_id == id {
            return;
        }
        let previous_port = self
            .url_parts
            .get("port")
            .map(|input| text(input, cx))
            .unwrap_or_default();
        let use_default_port = previous_port.is_empty()
            || self
                .current_driver()
                .and_then(|driver| driver.default_port)
                .is_some_and(|port| previous_port == port.to_string());
        profile.driver_id = id;
        self.edited.insert(profile.id);
        self.store.upsert(profile);
        self.driver_list_open = false;
        self.rebuild_url_parts(cx);
        // Shared fields keep the host and database, but a default port belongs
        // to its driver. Apply it after URL decomposition so a matching old
        // template cannot restore the previous driver's port.
        if let Some(input) = self.url_parts.get("port") {
            let port = if use_default_port {
                self.current_driver()
                    .and_then(|driver| driver.default_port)
                    .map(|port| port.to_string())
                    .unwrap_or_default()
            } else {
                previous_port
            };
            set_text(input, port, cx);
        }
        // The template changed, so an override that was written for the old
        // driver's grammar is no longer an override of *this* template.
        self.url_overridden = false;
        self.refresh_url(cx);
        cx.notify();
    }

    /// One field per hole in the driver's URL template, plus the URL itself.
    fn render_url(&self, chrome: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let template = self
            .current_driver()
            .map(|driver| driver.url_template.clone())
            .unwrap_or_default();

        let parts: Vec<_> = placeholders_of(&template)
            .into_iter()
            .filter_map(|name| {
                let input = self.url_parts.get(&name)?.clone();
                Some(labeled_row(self.label_width, label_for(&name), input))
            })
            .collect();

        let overridden = self.url_overridden;
        let reset = overridden.then(|| {
            let this = this.clone();
            Button::new("connect-url-reset", ts!("connect.url_reset"))
                .variant(ButtonVariant::Secondary)
                .on_click(move |_, _window, cx| {
                    this.update(cx, |dialog, cx| {
                        dialog.url_overridden = false;
                        dialog.refresh_url(cx);
                    });
                })
        });

        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .children(parts)
            .child(labeled_row(
                self.label_width,
                ts!("connect.url"),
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
                            .child(div().flex_1().min_w_0().child(self.url_input.clone()))
                            .children(reset),
                    )
                    .child(
                        div()
                            .text_size(rugpui::TextSize::Xs.size(cx))
                            .text_color(chrome.text_muted)
                            .child(if overridden {
                                ts!("connect.url_overridden")
                            } else {
                                ts!("connect.url_hint")
                            }),
                    ),
            ))
    }

    /// The driver property rows.
    fn render_props(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let rows: Vec<_> = self
            .props
            .iter()
            .enumerate()
            .map(|(index, row)| {
                div()
                    .id(("connect-prop", index))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(div().flex_1().min_w_0().child(row.key.clone()))
                    .child(div().flex_1().min_w_0().child(row.value.clone()))
            })
            .collect();
        let this = cx.entity();

        div().flex().flex_col().gap(px(6.)).children(rows).child(
            Button::new("connect-add-prop", ts!("connect.add_prop"))
                .variant(ButtonVariant::Secondary)
                .on_click(move |_, _window, cx| {
                    this.update(cx, |dialog, cx| {
                        let row = dialog.new_prop_row(dialog.props.len(), cx);
                        dialog.props.push(row);
                        cx.notify();
                    });
                }),
        )
    }

    /// The jump hosts before the bastion, under the tunnel's own fields.
    ///
    /// The same questions the bastion is asked, a row each — host, port and
    /// user on one line with the row's "Remove", the method under them, then
    /// its key file and secret — the way rulogman's jump hosts are asked, and
    /// the way rudbman asks them. Below the bastion rather than above it: most
    /// tunnels have none, and the bastion is what every one of them has.
    fn render_jumps(&self, chrome: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let label_width = self.label_width;
        let rows: Vec<_> = self
            .jumps
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let base = tab::JUMPS + index as isize * tab::JUMP_STRIDE;
                let remove =
                    Button::new(("connect-jump-remove", index), ts!("connect.jump_remove"))
                        .variant(ButtonVariant::Ghost)
                        .tab_index(base + 3)
                        .on_click({
                            let this = this.clone();
                            move |_, _window, cx| {
                                this.update(cx, |dialog, cx| dialog.remove_jump(index, cx));
                            }
                        });
                let auth = Segmented::new(("connect-jump-auth", index))
                    .options([
                        ("agent", ts!("connect.tunnel_auth_agent")),
                        ("key", ts!("connect.tunnel_auth_key")),
                        ("password", ts!("connect.tunnel_auth_password")),
                    ])
                    .selected(match row.auth {
                        TunnelAuth::Agent => 0,
                        TunnelAuth::Key { .. } => 1,
                        TunnelAuth::Password => 2,
                    })
                    .tab_index(base + 4)
                    .on_select({
                        let this = this.clone();
                        move |selected, _window, cx| {
                            this.update(cx, |dialog, cx| {
                                if let Some(row) = dialog.jumps.get_mut(index) {
                                    row.auth = match selected {
                                        1 => TunnelAuth::Key {
                                            path: Default::default(),
                                        },
                                        2 => TunnelAuth::Password,
                                        _ => TunnelAuth::Agent,
                                    };
                                }
                                cx.notify();
                            });
                        }
                    });
                let key_row = matches!(row.auth, TunnelAuth::Key { .. })
                    .then(|| labeled_row(label_width, ts!("connect.tunnel_key"), row.key.clone()));
                let secret_row = row.auth.needs_secret().then(|| {
                    labeled_row(
                        label_width,
                        match row.auth {
                            TunnelAuth::Key { .. } => ts!("connect.tunnel_passphrase"),
                            _ => ts!("connect.jump_password"),
                        },
                        row.secret.clone(),
                    )
                });
                div()
                    .id(("connect-jump", index))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(labeled_row(
                        label_width,
                        ts!("connect.jump_host", number = index + 1),
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(div().flex_1().min_w_0().child(row.host.clone()))
                            .child(
                                div()
                                    .flex_none()
                                    .w(rugpui::scaled(72., cx))
                                    .child(row.port.clone()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .w(rugpui::scaled(112., cx))
                                    .child(row.user.clone()),
                            )
                            .child(div().flex_none().child(remove)),
                    ))
                    .child(labeled_row(label_width, ts!("connect.tunnel_auth"), auth))
                    .children(key_row)
                    .children(secret_row)
            })
            .collect();

        let add = Button::new("connect-jump-add", ts!("connect.jump_add"))
            .variant(ButtonVariant::Secondary)
            .disabled(self.jumps.len() >= MAX_JUMPS)
            .tab_index(tab::JUMP_ADD)
            .on_click(move |_, _window, cx| {
                this.update(cx, |dialog, cx| dialog.add_jump(cx));
            });

        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .pt(px(4.))
            .border_t_1()
            .border_color(chrome.border)
            .child(
                div()
                    .pt(px(4.))
                    .text_size(rugpui::TextSize::Sm.size(cx))
                    .text_color(chrome.text)
                    .child(ts!("connect.jumps")),
            )
            .child(
                div()
                    .text_size(rugpui::TextSize::Xs.size(cx))
                    .text_color(chrome.text_muted)
                    .child(ts!("connect.jumps_hint")),
            )
            .children(rows)
            .child(div().flex().flex_row().child(add))
    }

    /// The tunnel section: a checkbox in the header, and the settings behind it.
    ///
    /// A [`Collapsible`] rather than a card with a title, so the eight questions
    /// about a bastion can be folded away once they are answered. The checkbox
    /// is the header's `trailing` element and so a sibling of the disclosure:
    /// arming the tunnel and folding the section are two gestures, and one
    /// press must not do both.
    fn render_tunnel(&self, chrome: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let enabled = self.tunnel_enabled;

        let toggle = Checkbox::new("connect-tunnel", ts!("connect.tunnel_enabled"))
            .checked(enabled)
            .tab_index(tab::TUNNEL_ENABLED)
            .on_toggle({
                let this = this.clone();
                move |checked, _window, cx| {
                    this.update(cx, |dialog, cx| {
                        dialog.tunnel_enabled = checked;
                        dialog.tunnel_open = checked;
                        cx.notify();
                    });
                }
            });

        // Folded away when off, per §9.2: a profile without a bastion should not
        // be asked eight questions about one.
        let body = (enabled && self.tunnel_open).then(|| {
            let auth = Segmented::new("connect-tunnel-auth")
                .options([
                    ("agent", ts!("connect.tunnel_auth_agent")),
                    ("key", ts!("connect.tunnel_auth_key")),
                    ("password", ts!("connect.tunnel_auth_password")),
                ])
                .selected(match self.tunnel_auth {
                    TunnelAuth::Agent => 0,
                    TunnelAuth::Key { .. } => 1,
                    TunnelAuth::Password => 2,
                })
                .tab_index(tab::TUNNEL_AUTH)
                .on_select({
                    let this = this.clone();
                    move |index, _window, cx| {
                        this.update(cx, |dialog, cx| {
                            dialog.tunnel_auth = match index {
                                1 => TunnelAuth::Key {
                                    path: Default::default(),
                                },
                                2 => TunnelAuth::Password,
                                _ => TunnelAuth::Agent,
                            };
                            cx.notify();
                        });
                    }
                });

            let key_row = matches!(self.tunnel_auth, TunnelAuth::Key { .. }).then(|| {
                labeled_row(
                    self.label_width,
                    ts!("connect.tunnel_key"),
                    self.tunnel_key_input.clone(),
                )
            });
            // The agent holds its own credentials; asking for one would suggest
            // rudbgen does something with it.
            let secret_row = (!matches!(self.tunnel_auth, TunnelAuth::Agent)).then(|| {
                labeled_row(
                    self.label_width,
                    match self.tunnel_auth {
                        TunnelAuth::Key { .. } => ts!("connect.tunnel_passphrase"),
                        _ => ts!("connect.tunnel_password"),
                    },
                    self.tunnel_secret_input.clone(),
                )
            });

            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(labeled_row(
                    self.label_width,
                    ts!("connect.tunnel_host"),
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(self.tunnel_host_input.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .w(rugpui::scaled(72., cx))
                                .child(self.tunnel_port_input.clone()),
                        ),
                ))
                .child(labeled_row(
                    self.label_width,
                    ts!("connect.tunnel_user"),
                    self.tunnel_user_input.clone(),
                ))
                .child(labeled_row(
                    self.label_width,
                    ts!("connect.tunnel_auth"),
                    auth,
                ))
                .children(key_row)
                .children(secret_row)
                .child(labeled_row(
                    self.label_width,
                    ts!("connect.tunnel_remote"),
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(self.tunnel_remote_host_input.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .w(rugpui::scaled(72., cx))
                                .child(self.tunnel_remote_port_input.clone()),
                        ),
                ))
                .child(
                    div()
                        .text_size(rugpui::TextSize::Xs.size(cx))
                        .text_color(chrome.text_muted)
                        .child(ts!("connect.tunnel_hint")),
                )
                .child(self.render_jumps(chrome, cx))
        });

        Collapsible::new("connect-tunnel-section", ts!("connect.section.tunnel"))
            .open(enabled && self.tunnel_open)
            // Nothing to disclose while the tunnel is off, and the header says
            // so rather than folding to an empty body. The checkbox is the
            // host's own element and stays live, which is what turns it back on.
            .disabled(!enabled)
            .tab_index(tab::TUNNEL)
            // The same pair the explorer's tree discloses with: a form's
            // sections and a tree's branches should not disagree about which
            // way the triangle points.
            .arrow_icons(icons::CHEVRON_RIGHT, icons::CHEVRON_DOWN)
            .trailing(toggle)
            .on_toggle(cx.processor(|dialog, open, _window, cx| {
                dialog.tunnel_open = open;
                cx.notify();
            }))
            .children(body)
    }

    /// The keep-alive settings.
    ///
    /// The only behavior left to choose: rudbgen opens every session read-only
    /// and never writes, so the write-behavior switches its sibling app offers
    /// would have nothing to change here.
    fn render_behavior(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let keep_alive_toggle = Checkbox::new("connect-keep-alive", ts!("connect.keep_alive"))
            .checked(self.keep_alive_enabled)
            .tab_index(tab::KEEP_ALIVE)
            .on_toggle(move |checked, _window, cx| {
                this.update(cx, |dialog, cx| {
                    dialog.keep_alive_enabled = checked;
                    cx.notify();
                });
            });

        let keep_alive_body = self.keep_alive_enabled.then(|| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .flex_none()
                        .w(rugpui::scaled(72., cx))
                        .child(self.keep_alive_interval_input.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(self.keep_alive_query_input.clone()),
                )
        });

        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(keep_alive_toggle)
            .children(keep_alive_body)
    }

    /// The scrolling form for the selected profile.
    fn render_form(&self, chrome: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = self.render_colors(chrome, cx);
        let driver = self.render_driver(chrome, cx);
        let url = self.render_url(chrome, cx);
        let props = self.render_props(cx);
        let behavior = self.render_behavior(cx);
        let tunnel = self.render_tunnel(chrome, cx);
        let no_auth = self.current_driver().is_some_and(|driver| driver.no_auth);
        // Under the password, and for the tunnel's secret too: one profile,
        // one answer to whether its secrets live in the keychain. Off, nothing
        // is written there and the window asks for the password on connect.
        let remember = {
            let this = cx.entity();
            Checkbox::new("connect-remember", ts!("connect.remember_password"))
                .checked(self.remember_password)
                .tab_index(tab::REMEMBER)
                .on_toggle(move |checked, _window, cx| {
                    this.update(cx, |dialog, cx| {
                        dialog.remember_password = checked;
                        cx.notify();
                    });
                })
        };

        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(
                div()
                    .id("connect-body")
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
                        ts!("connect.name"),
                        self.name_input.clone(),
                    ))
                    .child(labeled_row(
                        self.label_width,
                        ts!("connect.folder"),
                        self.folder_input.clone(),
                    ))
                    .child(labeled_row(self.label_width, ts!("connect.color"), colors))
                    .child(labeled_row(self.label_width, ts!("connect.driver"), driver))
                    .child(url)
                    // A file-backed database — SQLite, an embedded H2 — has no
                    // user and no password to ask for, and jdbgen's `noAuth`
                    // is the driver saying so. The two rows go rather than
                    // being grayed: a disabled field is a question the user is
                    // not allowed to answer, where there is no question here.
                    .when(!no_auth, |body| {
                        body.child(labeled_row(
                            self.label_width,
                            ts!("connect.username"),
                            self.username_input.clone(),
                        ))
                        .child(labeled_row(
                            self.label_width,
                            ts!("connect.password"),
                            self.password_input.clone(),
                        ))
                        .child(labeled_row(
                            self.label_width,
                            SharedString::default(),
                            remember,
                        ))
                    })
                    .child(labeled_row(self.label_width, ts!("connect.props"), props))
                    .child(section(
                        ts!("connect.section.behavior"),
                        chrome,
                        behavior,
                        cx,
                    ))
                    .child(card(chrome, tunnel)),
            )
            .children(
                self.hovering_scrollbar(SCROLLBARS[1].0, Surface::Body, cx)
                    .render(chrome),
            )
    }

    /// The message strip and the buttons.
    fn render_footer(&self, chrome: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let testing = self.test.is_some();

        let status = self
            .status
            .clone()
            .or_else(|| {
                self.load_error
                    .clone()
                    .map(|message| (Level::Error, message))
            })
            .map(|(level, message)| {
                div()
                    .text_size(rugpui::TextSize::Xs.size(cx))
                    .text_color(match level {
                        Level::Ok => chrome.success,
                        Level::Error => chrome.danger,
                        Level::Busy => chrome.text_muted,
                    })
                    .child(message)
            });

        let confirm = self.confirming.then(|| {
            let name = self
                .current()
                .map(|profile| profile.name.clone())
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
                        .child(ts!("connect.delete_confirm", name = name)),
                )
                .child(
                    Button::new("connect-delete-cancel", ts!("common.cancel"))
                        .variant(ButtonVariant::Secondary)
                        .on_click(move |_, _window, cx| {
                            cancel.update(cx, |dialog, cx| {
                                dialog.confirming = false;
                                cx.notify();
                            });
                        }),
                )
                .child(
                    Button::new("connect-delete-confirm", ts!("connect.delete"))
                        .variant(ButtonVariant::Danger)
                        .on_click(move |_, _window, cx| {
                            delete.update(cx, |dialog, cx| dialog.delete_profile(cx));
                        }),
                )
        });

        let button = |id: &'static str,
                      label: SharedString,
                      variant: ButtonVariant,
                      index: isize,
                      action: fn(&mut Self, &mut Context<Self>)| {
            let this = this.clone();
            Button::new(id, label)
                .variant(variant)
                .disabled(testing)
                .tab_index(index)
                .on_click(move |_, _window, cx| {
                    this.update(cx, action);
                })
        };

        // A bastion whose key nothing has ever seen: the fingerprint is shown in
        // full — it is what the user has to compare against what the machine's
        // administrator told them — and trusting it writes `known_hosts` and
        // nothing else. The connection is not retried automatically; pressing
        // Test again is the user saying they are satisfied.
        let host_key = self.pending_host_key.as_ref().map(|pending| {
            let this = this.clone();
            let host = pending.host.clone();
            let port = pending.port;
            let algorithm = pending.algorithm.clone();
            let fingerprint = pending.fingerprint.clone();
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
                        .text_size(rugpui::TextSize::Xs.size(cx))
                        .text_color(chrome.text)
                        .child(ts!(
                            "connect.host_key_question",
                            host = host.clone(),
                            algorithm = algorithm.clone(),
                            fingerprint = fingerprint.clone()
                        )),
                )
                .child(
                    Button::new("connect-trust-host-key", ts!("connect.trust_host_key"))
                        .variant(ButtonVariant::Secondary)
                        .on_click(move |_, _window, cx| {
                            let outcome =
                                connection::trust_host_key(&host, port, &algorithm, &fingerprint);
                            this.update(cx, |dialog, cx| {
                                dialog.pending_host_key = None;
                                match outcome {
                                    Ok(()) => dialog.report(
                                        Level::Ok,
                                        ts!("connect.host_key_trusted"),
                                        cx,
                                    ),
                                    Err(error) => dialog.report(
                                        Level::Error,
                                        ts!("connect.save_failed", error = format!("{error:#}")),
                                        cx,
                                    ),
                                }
                            });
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
            .children(host_key)
            .children(confirm)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(button(
                        "connect-new",
                        ts!("connect.new"),
                        ButtonVariant::Secondary,
                        tab::NEW,
                        Self::add_profile,
                    ))
                    .child(button(
                        "connect-duplicate",
                        ts!("connect.duplicate"),
                        ButtonVariant::Secondary,
                        tab::DUPLICATE,
                        Self::duplicate_profile,
                    ))
                    .child(button(
                        "connect-delete",
                        ts!("connect.delete"),
                        ButtonVariant::Secondary,
                        tab::DELETE,
                        |dialog, cx| {
                            dialog.confirming = true;
                            cx.notify();
                        },
                    ))
                    .child(div().flex_1())
                    .child(button(
                        "connect-test",
                        ts!("connect.test"),
                        ButtonVariant::Secondary,
                        tab::TEST,
                        Self::test_connection,
                    ))
                    .child(button(
                        "connect-cancel",
                        ts!("common.cancel"),
                        ButtonVariant::Secondary,
                        tab::CANCEL,
                        Self::request_close,
                    ))
                    .child(button(
                        "connect-save",
                        ts!("common.save"),
                        ButtonVariant::Secondary,
                        tab::SAVE,
                        Self::save,
                    ))
                    .child(button(
                        "connect-connect",
                        ts!("connect.connect"),
                        ButtonVariant::Primary,
                        tab::CONNECT,
                        Self::connect,
                    )),
            )
    }
}

impl EventEmitter<ConnectionDialogEvent> for ConnectionDialog {}

impl Focusable for ConnectionDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ConnectionDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            return div().id("connection-dialog");
        }

        self.apply_pending_focus(window, cx);
        self.watch_scroll(cx);
        // Every label the form can show, the URL's holes for the driver on
        // screen included, so the column does not jump when the tunnel
        // section opens.
        let template = self
            .current_driver()
            .map(|driver| driver.url_template.clone())
            .unwrap_or_default();
        let labels: Vec<SharedString> = [
            ts!("connect.name"),
            ts!("connect.folder"),
            ts!("connect.color"),
            ts!("connect.driver"),
            ts!("connect.url"),
            ts!("connect.username"),
            ts!("connect.password"),
            ts!("connect.props"),
            ts!("connect.tunnel_host"),
            ts!("connect.tunnel_user"),
            ts!("connect.tunnel_auth"),
            ts!("connect.tunnel_key"),
            ts!("connect.tunnel_passphrase"),
            ts!("connect.tunnel_password"),
            ts!("connect.tunnel_remote"),
            ts!("connect.jump_host", number = MAX_JUMPS),
            ts!("connect.jump_password"),
        ]
        .into_iter()
        .chain(
            placeholders_of(&template)
                .iter()
                .map(|name| label_for(name)),
        )
        .collect();
        self.label_width = rugpui::fit_label_width(labels, window, cx);
        // The URL preview follows the part fields, and gpui gives no change
        // notification for a text field it does not own the model of; rebuilding
        // it here is what makes the preview live. It writes only when the text
        // actually differs, so it cannot loop.
        //
        // Which of the two fields moved is what focus answers: typing in a part
        // field leaves the caret there and the URL field unfocused, so the
        // preview is stale and gets rewritten; typing in the URL field puts the
        // caret *in* it, so the same divergence is the user overriding the
        // template — and overwriting that would undo the keystroke they just
        // made.
        if !self.url_overridden && self.manager.is_none() {
            let assembled = self.assembled_url(cx);
            let diverged = !assembled.is_empty() && assembled != text(&self.url_input, cx);
            if self.url_input.read(cx).focus_handle(cx).is_focused(window) {
                if diverged {
                    self.url_overridden = true;
                }
            } else if diverged {
                set_text(&self.url_input, assembled, cx);
            }
        }

        let chrome = theme(cx);

        // The driver manager replaces the form rather than covering it, so the
        // window's tab ring only ever holds controls that are on screen — the
        // same rule the settings dialog's color editor follows.
        let (title, body) = match self.manager.clone() {
            Some(manager) => (manager.read(cx).title(), manager.into_any_element()),
            None => {
                let list = self.render_list(&chrome, cx);
                let form = self.render_form(&chrome, cx);
                let footer = self.render_footer(&chrome, cx);
                (
                    ts!("connect.title"),
                    div()
                        .flex()
                        .flex_col()
                        .min_h_0()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .min_h_0()
                                .gap(px(12.))
                                .child(list)
                                .child(form),
                        )
                        .child(footer)
                        .into_any_element(),
                )
            }
        };

        let on_dismiss = {
            let this = cx.entity();
            move |_window: &mut Window, cx: &mut App| {
                this.update(cx, |dialog, cx| dialog.escape(cx));
            }
        };
        let dirty = self.is_dirty(cx)
            || self
                .manager
                .as_ref()
                .is_some_and(|manager| manager.read(cx).is_dirty(cx));
        let discard = if self.discarding {
            let (keep, gone) = (cx.entity(), cx.entity());
            Some(prompt::discard(
                "connect-discard",
                &self.prompt_focus,
                ts!("prompt.discard_connections"),
                move |_window, cx| keep.update(cx, |dialog, cx| dialog.keep_editing(cx)),
                move |_window, cx| {
                    gone.update(cx, |dialog, cx| {
                        cx.emit(ConnectionDialogEvent::Dismissed);
                        dialog.close(cx);
                    });
                },
                cx,
            ))
        } else {
            // The driver editor's question, drawn from here so that it covers
            // the window rather than only the panel the editor is inside.
            self.manager
                .clone()
                .filter(|manager| manager.read(cx).is_discarding())
                .map(|manager| {
                    let keep = manager.clone();
                    prompt::discard(
                        "driver-discard",
                        &self.prompt_focus,
                        ts!("prompt.discard_drivers"),
                        move |_window, cx| keep.update(cx, |manager, cx| manager.keep_editing(cx)),
                        move |_window, cx| manager.update(cx, |manager, cx| manager.discard(cx)),
                        cx,
                    )
                })
        };

        div()
            .id("connection-dialog")
            .key_context(KEY_CONTEXT)
            .absolute()
            .inset_0()
            .size_full()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::new_profile_action))
            .on_action(cx.listener(Self::save_action))
            .on_drag_move::<DraggedThumb>(cx.listener(
                |dialog, event: &DragMoveEvent<DraggedThumb>, _window, cx| {
                    dialog.drag_scrollbar(event, cx);
                },
            ))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|dialog, _: &MouseUpEvent, _window, cx| {
                    dialog.release_scrollbars(cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|dialog, _: &MouseUpEvent, _window, cx| {
                    dialog.release_scrollbars(cx);
                }),
            )
            .child(
                modal(
                    "connect-modal",
                    title,
                    rugpui::scaled(DIALOG_WIDTH, cx),
                    body,
                    on_dismiss,
                )
                // With edits on the form a press beside the dialog is no answer:
                // `Escape` and Cancel ask before the draft goes, a stray click
                // does nothing.
                .dismiss_guard(move |reason, _window, _cx| {
                    !(dirty && matches!(reason, rugpui::DismissReason::Backdrop))
                }),
            )
            .children(discard)
    }
}

/// What `Enter` in one of the form's fields does: connect, as the primary
/// button does.
///
/// Deferred for the settings dialog's reason: the field is still leased by
/// gpui while its own submit runs, and a connect reads every field back.
fn submit(dialog: gpui::WeakEntity<ConnectionDialog>) -> impl Fn(&str, &mut Window, &mut App) {
    move |_, _window, cx| {
        let dialog = dialog.clone();
        cx.defer(move |cx| {
            dialog
                .update(cx, |dialog, cx| {
                    if dialog.open
                        && dialog.manager.is_none()
                        && !dialog.discarding
                        && dialog.test.is_none()
                    {
                        dialog.connect(cx);
                    }
                })
                .ok();
        });
    }
}

/// Which saved profile a dialog opening over `wanted` should show.
///
/// `wanted` is the welcome list's "edit…" naming the row that was
/// right-clicked; `None` is the plain "new connection" door, which has no
/// opinion. Either way the answer falls back to the first saved profile, which
/// is what the dialog has always opened over — a profile can be deleted between
/// the welcome screen being drawn and its row being clicked, and a form opened
/// over nothing would be worse than a form opened over the wrong thing.
///
/// Separate from [`ConnectionDialog::open_showing`] because that one re-reads
/// the file first, and the rule itself is worth pinning down without one.
fn profile_to_show(store: &ConnectionStore, wanted: Option<Uuid>) -> Option<Uuid> {
    wanted
        .filter(|id| store.get(*id).is_some())
        .or_else(|| store.connections().first().map(|profile| profile.id))
}

/// The saved profiles as rows, grouped under the folder each is filed in.
///
/// Shared by this dialog's list and the welcome screen the shell draws while no
/// connection is open, so a profile is recognized the same way wherever it is
/// offered: filed under its folder, marked with its color, named by its name.
/// Groups keep the order the folders first appear in, which is the order the
/// user arranged the profiles in — sorting them would move a row the moment it
/// is renamed.
///
/// Only the rows. The box they scroll inside belongs to whoever draws them: the
/// dialog gives them a fixed column beside the form, the welcome screen a
/// centered one under a button, and neither shape suits the other.
///
/// `selected` marks the row the dialog is editing; a list with no selection to
/// show — the welcome screen's — passes `None`. `on_click` is handed the
/// profile's id and how many presses the click was, which is all either caller
/// needs: the dialog selects it and connects on a double click, the shell opens
/// a connection on it.
///
/// `on_context` is the right-click, and only the welcome screen passes one.
/// The dialog's own list gets no menu: everything such a menu would offer —
/// edit this profile, delete it — is the form standing beside the row, already
/// open on whatever is selected.
///
/// `trailing` is what a row carries after its name, and again only the welcome
/// screen has anything to put there: the driver a profile opens through, or —
/// for the one being opened — the spinner and the button that stops it. The
/// dialog's list is a column beside a form that already says both.
pub(crate) fn profile_rows(
    profiles: &[ConnectionProfile],
    selected: Option<Uuid>,
    cx: &App,
    on_click: impl Fn(Uuid, usize, &mut Window, &mut App) + Clone + 'static,
    on_context: Option<ProfileContextHandler>,
    trailing: Option<&ProfileTrailing<'_>>,
    folders: Option<ProfileFolderControls<'_>>,
) -> Vec<gpui::AnyElement> {
    let chrome = &theme(cx);
    let mut groups: Vec<(Option<String>, Vec<&ConnectionProfile>)> = Vec::new();
    for profile in profiles {
        let folder = profile.folder.clone().filter(|folder| !folder.is_empty());
        match groups.iter_mut().find(|(name, _)| *name == folder) {
            Some((_, members)) => members.push(profile),
            None => groups.push((folder, vec![profile])),
        }
    }

    let mut index = 0usize;
    let mut rows: Vec<gpui::AnyElement> = Vec::new();
    for (group_index, (folder, members)) in groups.into_iter().enumerate() {
        let collapsed = folder.as_ref().is_some_and(|folder| {
            folders
                .as_ref()
                .is_some_and(|controls| controls.collapsed.contains(folder))
        });
        if let Some(folder) = folder {
            let selector_folder = folder.clone();
            rows.push(
                div()
                    .id(("profile-folder", group_index))
                    .debug_selector(move || format!("profile-folder:{selector_folder}"))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .px(px(6.))
                    .py(px(5.))
                    .rounded_md()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .text_size(rugpui::TextSize::Xs.size(cx))
                    .text_color(chrome.text_muted)
                    .when_some(folders.as_ref(), |heading, controls| {
                        let on_toggle = controls.on_toggle.clone();
                        let folder = folder.clone();
                        heading
                            .tab_index((tab::LIST + index as isize).min(tab::LIST_LIMIT))
                            .cursor_pointer()
                            .hover(|style| style.bg(chrome.surface_hover))
                            .focus(|style| style.border_color(chrome.accent))
                            .child(
                                gpui::svg()
                                    .size(rugpui::scaled(12., cx))
                                    .flex_none()
                                    .text_color(chrome.text_muted)
                                    .path(if collapsed {
                                        icons::CHEVRON_RIGHT
                                    } else {
                                        icons::CHEVRON_DOWN
                                    }),
                            )
                            .on_click(move |_, _, cx| on_toggle(&folder, cx))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(SharedString::from(folder)),
                    )
                    .into_any_element(),
            );
            if folders.is_some() {
                index += 1;
            }
        }
        if collapsed {
            continue;
        }
        for profile in members {
            let id = profile.id;
            let selected = selected == Some(id);
            let name = if profile.name.trim().is_empty() {
                ts!("connect.unnamed")
            } else {
                SharedString::from(profile.name.clone())
            };
            let tag = profile
                .color
                .as_deref()
                .and_then(rugpui::parse_hex)
                .map(|color| {
                    div()
                        .flex_none()
                        .w(px(3.))
                        .h(rugpui::scaled(16., cx))
                        .rounded_full()
                        .bg(color)
                });
            let on_click = on_click.clone();
            let on_context = on_context.clone();
            let after = trailing.and_then(|trailing| trailing(profile));
            rows.push(
                div()
                    .id(("profile-row", index))
                    // Compiled away outside a test build. The row is the whole
                    // hit area, so this is the one box a test has to press on,
                    // and it saves working the position out from the row height
                    // and however many folder headings sit above it.
                    .debug_selector(move || format!("{ROW_SELECTOR}{id}"))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .px(px(6.))
                    .py(px(5.))
                    .rounded_md()
                    .cursor_pointer()
                    // The same range in both lists, because neither puts
                    // anything else between the tab ring's start and the rows.
                    .tab_index((tab::LIST + index as isize).min(tab::LIST_LIMIT))
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .focus(|style| style.border_color(chrome.accent))
                    .when(selected, |row| row.bg(chrome.surface_active))
                    .when(!selected, |row| {
                        row.hover(|row| row.bg(chrome.surface_hover))
                    })
                    .children(tag)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(rugpui::TextSize::Sm.size(cx))
                            .text_color(chrome.text)
                            .child(name),
                    )
                    .children(after)
                    .on_click(move |event: &gpui::ClickEvent, window, cx| {
                        on_click(id, event.click_count(), window, cx)
                    })
                    // Taken on the press, as every right-click in the shell is:
                    // a menu that waited for the release would lag the gesture
                    // here and nowhere else. The press is swallowed so that it
                    // belongs to the menu about to open rather than to the
                    // screen behind it.
                    .when_some(on_context, |row, on_context| {
                        // The row's box, for the menu the keyboard asks for to
                        // hang under; recorded as the row is drawn.
                        let bounds =
                            std::rc::Rc::new(std::cell::Cell::new(gpui::Bounds::default()));
                        let drawn = bounds.clone();
                        let keyboard = on_context.clone();
                        row.relative()
                            .child(
                                gpui::canvas(move |box_, _, _| drawn.set(box_), |_, _, _, _| {})
                                    .absolute()
                                    .size_full(),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                move |event: &MouseDownEvent, window, cx| {
                                    cx.stop_propagation();
                                    on_context(id, event.position, false, window, cx);
                                },
                            )
                            .on_action(move |_: &rugpui::OpenContextMenu, window, cx| {
                                keyboard(id, bounds.get().bottom_left(), true, window, cx);
                            })
                    })
                    .into_any_element(),
            );
            index += 1;
        }
    }
    rows
}

/// Wraps `body` in a titled card.
fn section<E: IntoElement>(
    title: SharedString,
    chrome: &Theme,
    body: E,
    cx: &App,
) -> impl IntoElement + use<E> {
    card(
        chrome,
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .text_size(rugpui::TextSize::Xs.size(cx))
                    .text_color(chrome.text_muted)
                    .child(title),
            )
            .child(body),
    )
}

/// The frame a [`section`] is drawn in, without the title.
///
/// For a body that titles itself — a [`Collapsible`], whose header *is* the
/// title and has to answer a press — where a second heading above it would read
/// as the section being named twice.
fn card<E: IntoElement>(chrome: &Theme, body: E) -> impl IntoElement + use<E> {
    div()
        .flex()
        .flex_col()
        .p(px(12.))
        .rounded_lg()
        .border_1()
        .border_color(chrome.border)
        .bg(chrome.surface)
        .child(body)
}

/// The label of one URL part field.
///
/// The four catalog spellings share one label — what a product calls the thing
/// you connect to differs, but the question does not — while anything a
/// hand-written template invents is shown under its own name.
fn label_for(placeholder: &str) -> SharedString {
    match placeholder {
        "host" => ts!("connect.host"),
        "port" => ts!("connect.port"),
        name if CATALOG_PLACEHOLDERS.contains(&name) => ts!("connect.database"),
        other => SharedString::from(other.to_owned()),
    }
}

/// The sample value shown in an empty URL part field.
fn placeholder_for(name: &str) -> SharedString {
    match name {
        "host" => SharedString::new_static("db.example.com"),
        "port" => SharedString::new_static("5432"),
        "file" => SharedString::new_static("/var/lib/app.sqlite"),
        _ => SharedString::new_static("app"),
    }
}

/// Reads a URL back into the values its template's holes were filled with.
///
/// The template is split on its `{holes}` and the URL matched against the
/// literal pieces between them; a URL that does not fit — because it was
/// overridden, or written for another driver — yields `None`, which is what
/// makes the form show it as an override rather than shredding it into fields
/// it does not belong in.
fn decompose(template: &str, url: &str) -> Option<Vec<(String, String)>> {
    let names = placeholders_of(template);
    if names.is_empty() {
        return None;
    }

    let mut values = Vec::new();
    let mut rest_template = template;
    let mut rest_url = url;

    while let Some(open) = rest_template.find('{') {
        let close = rest_template[open..].find('}').map(|index| open + index)?;
        let literal = &rest_template[..open];
        if !rest_url.starts_with(literal) {
            return None;
        }
        rest_url = &rest_url[literal.len()..];
        let name = rest_template[open + 1..close].to_string();
        rest_template = &rest_template[close + 1..];

        // The value runs up to the next literal, or to the end of the URL when
        // the hole is the last thing in the template.
        let next_literal_end = rest_template.find('{').unwrap_or(rest_template.len());
        let next_literal = &rest_template[..next_literal_end];
        let value_end = if next_literal.is_empty() {
            rest_url.len()
        } else {
            rest_url.find(next_literal)?
        };
        values.push((name, rest_url[..value_end].to_string()));
        rest_url = &rest_url[value_end..];
    }

    if rest_url != rest_template {
        return None;
    }
    Some(values)
}

/// A one-line suggestion for a failure the `SQLSTATE` class can classify.
///
/// Only the classes worth a hint get one: `28` is the user's password, `08` is
/// the address, and a driver failure is the JAR. Everything else is left to the
/// driver's own message, which is usually better than anything invented here.
pub(crate) fn error_hint(error: &ConnectError) -> Option<SharedString> {
    if error.is_authentication() {
        return Some(ts!("connect.hint_auth"));
    }
    if error.is_driver() {
        return Some(ts!("connect.hint_driver"));
    }
    match error {
        ConnectError::JvmStart(_) => Some(ts!("connect.hint_jvm")),
        ConnectError::HostKeyUnknown { .. } | ConnectError::HostKeyMismatch { .. } => {
            Some(ts!("connect.hint_host_key"))
        }
        _ if error.sql_state_class() == Some("08") => Some(ts!("connect.hint_network")),
        _ => None,
    }
}

/// Trimmed content of `input`.
fn text(input: &Entity<TextInput>, cx: &App) -> String {
    input.read(cx).content().trim().to_owned()
}

/// Replaces the contents of `input`.
fn set_text(input: &Entity<TextInput>, value: impl Into<SharedString>, cx: &mut App) {
    input.update(cx, |input, cx| input.set_content(value, cx));
}

/// Parses `input`, falling back to `default` when it is blank or malformed.
fn parse_or<T: std::str::FromStr>(input: &Entity<TextInput>, default: T, cx: &App) -> T {
    text(input, cx).parse::<T>().unwrap_or(default)
}

type SaveError = rudbkit_core::save::SaveError<anyhow::Error>;

/// Marks a change that stopped because `connections.json` could not be read.
///
/// Put on the read's error as context, so [`store_failed`] can tell it from a
/// failed write.
#[derive(Debug)]
struct Unreadable;

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("connections.json could not be read")
    }
}

/// What the form says about a change to `connections.json` that failed.
fn store_failed(error: &anyhow::Error) -> SharedString {
    if error.downcast_ref::<Unreadable>().is_some() {
        // The marker's own words are the log's; the message has its own.
        let cause: Vec<String> = error.chain().skip(1).map(ToString::to_string).collect();
        ts!("connect.load_failed", error = cause.join(": "))
    } else {
        ts!("connect.save_failed", error = format!("{error:#}"))
    }
}

/// Re-reads the connections file, applies this dialog's changes to that copy,
/// and writes it back.
///
/// The dialog's list was read when it opened, and the import wizard, the
/// Generate tab or another window may have written the file since; saving the
/// list would undo them, and saving it after the read failed would replace
/// every connection with the ones on screen. So only what the dialog changed —
/// `changes` upserted, `removed` dropped — is applied, to the file as it is now.
///
/// # Errors
///
/// A file that cannot be read is left exactly as it is: nothing is applied and
/// nothing is written. A failed write is the other error.
fn write_changes(
    load: impl FnOnce() -> anyhow::Result<ConnectionStore>,
    save: impl FnOnce(&ConnectionStore) -> anyhow::Result<()>,
    changes: Vec<ConnectionProfile>,
    removed: Option<Uuid>,
) -> anyhow::Result<ConnectionStore> {
    read_modify_write(
        load,
        |store| {
            for profile in changes {
                store.upsert(profile);
            }
            if let Some(id) = removed {
                store.remove(id);
            }
        },
        save,
    )
}

/// What a save of `selected` writes: it and every other profile in `store`
/// that `edited` names, in list order.
fn changes_to_save(
    store: &ConnectionStore,
    edited: &HashSet<Uuid>,
    selected: &ConnectionProfile,
) -> Vec<ConnectionProfile> {
    let mut changes: Vec<ConnectionProfile> = store
        .connections()
        .iter()
        .filter(|profile| profile.id == selected.id || edited.contains(&profile.id))
        .map(|profile| {
            if profile.id == selected.id {
                selected.clone()
            } else {
                profile.clone()
            }
        })
        .collect();
    if store.get(selected.id).is_none() {
        changes.push(selected.clone());
    }
    changes
}

/// The list to show after a write that left some edits unsaved: `written`,
/// with the profiles `edited` names put back as `shown` has them.
fn keep_unsaved(
    written: ConnectionStore,
    shown: &ConnectionStore,
    edited: &HashSet<Uuid>,
) -> ConnectionStore {
    let mut store = written;
    for profile in shown.connections() {
        if edited.contains(&profile.id) {
            store.upsert(profile.clone());
        }
    }
    store
}

fn write_secret(id: Uuid, slot: SecretSlot, secret: &str) -> anyhow::Result<()> {
    if secret.is_empty() {
        SecretStore::delete(id, slot)
    } else {
        SecretStore::set(id, slot, secret)
    }
}

/// A labeled form row with the label column at `width` — the widest label of
/// the form, measured in the language on screen (see
/// [`rugpui::fit_label_width`]), so that "Authentifizierung" is not broken in
/// the middle of a word and every row of the form lines up with every other.
/// The ids of `profile`'s jump hosts, which name their keychain slots.
pub(crate) fn jump_ids(profile: &ConnectionProfile) -> Vec<Uuid> {
    profile
        .tunnel
        .iter()
        .flat_map(|tunnel| tunnel.jumps.iter().map(|hop| hop.id))
        .collect()
}

/// What a save writes into the jump host slots of a profile that remembers
/// its secrets: every hop it keeps, with what its row typed while the hop asks
/// for a secret, then every hop of `had` it no longer has, emptied — which is
/// the delete.
fn jump_writes<'a>(
    profile: &ConnectionProfile,
    secrets: &'a HashMap<Uuid, String>,
    had: &[Uuid],
) -> Vec<(Uuid, &'a str)> {
    let hops = profile
        .tunnel
        .as_ref()
        .map(|tunnel| tunnel.jumps.as_slice())
        .unwrap_or_default();
    let mut writes: Vec<(Uuid, &str)> = hops
        .iter()
        .map(|hop| {
            let secret = match secrets.get(&hop.id) {
                Some(secret) if hop.auth.needs_secret() => secret.as_str(),
                _ => "",
            };
            (hop.id, secret)
        })
        .collect();
    for gone in had {
        if !hops.iter().any(|hop| hop.id == *gone) && !writes.iter().any(|(id, _)| id == gone) {
            writes.push((*gone, ""));
        }
    }
    writes
}

fn labeled_row(
    width: gpui::Pixels,
    label: impl Into<SharedString>,
    control: impl IntoElement,
) -> rugpui::FormRow {
    form_row(label, control).label_width(width)
}

#[cfg(test)]
mod tests {
    #[gpui::test]
    fn successful_save_replaces_an_earlier_validation_error(cx: &mut gpui::TestAppContext) {
        let dialog = cx.new(ConnectionDialog::new);
        dialog.update(cx, |dialog, cx| {
            dialog.saved(Err(SaveError::Name), false, cx);
            assert_eq!(
                dialog.status.as_ref().map(|(level, _)| *level),
                Some(Level::Error)
            );
            dialog.saved(Ok(ConnectionProfile::default()), false, cx);
            assert_eq!(
                dialog.status.as_ref().map(|(level, _)| *level),
                Some(Level::Ok)
            );
        });
    }

    #[gpui::test]
    fn successful_retry_connects_despite_an_earlier_error(cx: &mut gpui::TestAppContext) {
        use std::{cell::Cell, rc::Rc};
        let connected = Rc::new(Cell::new(false));
        let dialog = cx.new(ConnectionDialog::new);
        let subscription = cx.update(|cx| {
            let connected = connected.clone();
            cx.subscribe(&dialog, move |_, event, _| {
                if matches!(event, ConnectionDialogEvent::Connect(_)) {
                    connected.set(true);
                }
            })
        });
        dialog.update(cx, |dialog, cx| {
            dialog.open = true;
            dialog.saved(Err(SaveError::Url), true, cx);
            dialog.saved(Ok(ConnectionProfile::default()), true, cx);
            assert!(!dialog.open);
        });
        assert!(connected.get());
        drop(subscription);
    }

    #[gpui::test]
    fn a_current_save_failure_keeps_the_dialog_open(cx: &mut gpui::TestAppContext) {
        let dialog = cx.new(ConnectionDialog::new);
        dialog.update(cx, |dialog, cx| {
            dialog.open = true;
            dialog.saved(Err(SaveError::Secret(anyhow::anyhow!("locked"))), true, cx);
            assert!(dialog.open);
            assert_eq!(
                dialog.status.as_ref().map(|(level, _)| *level),
                Some(Level::Error)
            );
        });
    }

    use std::ops::Deref;

    use gpui::VisualTestContext;

    use super::*;

    /// The blank profile the dialog makes for itself is no reason to ask
    /// anything; one typed into is, and the question keeps the draft.
    #[gpui::test]
    fn only_a_changed_draft_asks_before_it_goes(cx: &mut gpui::TestAppContext) {
        let dialog = cx.new(ConnectionDialog::new);
        dialog.update(cx, |dialog, cx| {
            dialog.open = true;
            dialog.add_profile(cx);
            assert!(!dialog.is_dirty(cx), "a blank profile reads as edited");
            dialog.request_close(cx);
            assert!(!dialog.open, "an untouched form did not close");
        });
        let dialog = cx.new(ConnectionDialog::new);
        dialog.update(cx, |dialog, cx| {
            dialog.open = true;
            dialog.add_profile(cx);
            set_text(&dialog.name_input, "staging", cx);
            assert!(dialog.is_dirty(cx));
            dialog.escape(cx);
            assert!(dialog.open, "Escape threw the draft away");
            assert!(dialog.discarding);
            // The second Escape takes the question back, not the form.
            dialog.escape(cx);
            assert!(dialog.open);
            assert!(!dialog.discarding);
            assert_eq!(text(&dialog.name_input, cx), "staging");
            // An edit undone is no edit.
            set_text(&dialog.name_input, ts!("connect.new_name"), cx);
            assert!(!dialog.is_dirty(cx));
        });
    }

    /// A keychain that will not take the password does not keep Connect from
    /// connecting: the profile is on disk by then, the password is on the
    /// form, and the shell is handed both with a warning to show.
    #[gpui::test]
    fn a_keychain_that_refuses_the_password_still_connects(cx: &mut gpui::TestAppContext) {
        use std::{cell::Cell, rc::Rc};
        let connected = Rc::new(Cell::new(false));
        let dialog = cx.new(ConnectionDialog::new);
        let subscription = cx.update(|cx| {
            let connected = connected.clone();
            cx.subscribe(&dialog, move |_, event, _| {
                if matches!(event, ConnectionDialogEvent::Connect(_)) {
                    connected.set(true);
                }
            })
        });
        dialog.update(cx, |dialog, cx| {
            dialog.open = true;
            dialog.add_profile(cx);
            set_text(&dialog.password_input, "hunter2", cx);
            let credentials = dialog.typed_credentials(cx);
            dialog.connect_after(
                Err(SaveError::Secret(anyhow::anyhow!("locked"))),
                credentials,
                cx,
            );
            assert!(!dialog.open, "the dialog stayed up over a saved profile");
            let handoff = dialog.take_handoff().expect("the secrets were handed on");
            assert_eq!(handoff.credentials.password.as_deref(), Some("hunter2"));
            assert!(handoff.warning.is_some(), "the refusal went unsaid");
        });
        assert!(connected.get());
        drop(subscription);
    }

    /// *Remember password* is the profile's: off, it is saved off.
    #[gpui::test]
    fn remember_password_is_saved_with_the_profile(cx: &mut gpui::TestAppContext) {
        let dialog = cx.new(ConnectionDialog::new);
        dialog.update(cx, |dialog, cx| {
            dialog.add_profile(cx);
            assert!(
                dialog.collect(cx).save_secret,
                "a new profile forgets by default"
            );
            dialog.remember_password = false;
            assert!(!dialog.collect(cx).save_secret);
            assert!(dialog.form_changed(cx));
        });
    }

    /// The names in `store`, in list order.
    fn names(store: &ConnectionStore) -> Vec<&str> {
        store
            .connections()
            .iter()
            .map(|profile| profile.name.as_str())
            .collect()
    }

    #[test]
    fn a_connections_file_that_cannot_be_read_is_not_saved_over() {
        // The dialog shows an empty list in its place; saving or deleting from
        // that list would replace every connection with the one on screen.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("connections.json");
        let damaged = b"{ \"connections\": [ not json";
        std::fs::write(&path, damaged).unwrap();
        let load = || ConnectionStore::load_from(&path).context(Unreadable);
        let save = |store: &ConnectionStore| store.save_to(&path);
        let mine = ConnectionProfile::new("mine", "h2", "jdbc:h2:mem:a", "sa");

        let saved = write_changes(load, save, vec![mine.clone()], None);
        let error = saved.expect_err("a save over an unreadable file must refuse");
        assert!(error.downcast_ref::<Unreadable>().is_some());
        let deleted = write_changes(load, save, Vec::new(), Some(mine.id));
        assert!(deleted.is_err(), "a delete must refuse as well");

        assert_eq!(std::fs::read(&path).unwrap(), damaged);
    }

    #[test]
    fn a_save_starts_from_the_file_rather_than_the_list_read_at_open() {
        // The dialog opened over an empty list; the import wizard has written
        // a connection since. Saving one of the dialog's own must keep it.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("connections.json");
        let mut meanwhile = ConnectionStore::default();
        meanwhile.upsert(ConnectionProfile::new(
            "imported",
            "h2",
            "jdbc:h2:mem:i",
            "sa",
        ));
        meanwhile.save_to(&path).unwrap();

        let mine = ConnectionProfile::new("mine", "h2", "jdbc:h2:mem:a", "sa");
        let mut shown = ConnectionStore::default();
        shown.upsert(mine.clone());
        let edited = HashSet::from([mine.id]);

        let written = write_changes(
            || ConnectionStore::load_from(&path),
            |store| store.save_to(&path),
            changes_to_save(&shown, &edited, &mine),
            None,
        )
        .expect("the file reads and writes");

        assert_eq!(names(&written), ["imported", "mine"]);
        assert_eq!(
            names(&ConnectionStore::load_from(&path).unwrap()),
            ["imported", "mine"]
        );
    }

    #[test]
    fn a_save_takes_the_edits_left_on_other_profiles_and_nothing_else() {
        let mut shown = ConnectionStore::default();
        let mut left = ConnectionProfile::new("left", "h2", "jdbc:h2:mem:a", "sa");
        let untouched = ConnectionProfile::new("untouched", "h2", "jdbc:h2:mem:b", "sa");
        let selected = ConnectionProfile::new("selected", "h2", "jdbc:h2:mem:c", "sa");
        left.name = "left, renamed".to_owned();
        shown.upsert(left.clone());
        shown.upsert(untouched);
        shown.upsert(selected.clone());
        let edited = HashSet::from([left.id]);

        let mut form = selected.clone();
        form.username = "app".to_owned();
        let changes = changes_to_save(&shown, &edited, &form);

        // A stale copy of a profile the user never touched is not written: it
        // would undo whatever another window changed in it.
        assert_eq!(changes, [left, form]);
    }

    #[test]
    fn a_delete_removes_only_that_profile_and_keeps_unsaved_edits_on_screen() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("connections.json");
        let doomed = ConnectionProfile::new("doomed", "h2", "jdbc:h2:mem:a", "sa");
        let kept = ConnectionProfile::new("kept", "h2", "jdbc:h2:mem:b", "sa");
        let elsewhere = ConnectionProfile::new("elsewhere", "h2", "jdbc:h2:mem:c", "sa");
        let mut on_disk = ConnectionStore::default();
        on_disk.upsert(doomed.clone());
        on_disk.upsert(kept.clone());
        on_disk.upsert(elsewhere);
        on_disk.save_to(&path).unwrap();

        // Opened before `elsewhere` was written, with `kept` renamed and a new
        // profile added, neither of them saved.
        let mut renamed = kept.clone();
        renamed.name = "kept, renamed".to_owned();
        let added = ConnectionProfile::new("added", "h2", "jdbc:h2:mem:d", "sa");
        let mut shown = ConnectionStore::default();
        shown.upsert(doomed.clone());
        shown.upsert(renamed);
        shown.upsert(added);
        let mut edited = HashSet::from([shown.connections()[1].id, shown.connections()[2].id]);

        let written = write_changes(
            || ConnectionStore::load_from(&path),
            |store| store.save_to(&path),
            Vec::new(),
            Some(doomed.id),
        )
        .expect("the file reads and writes");
        edited.remove(&doomed.id);

        assert_eq!(
            names(&ConnectionStore::load_from(&path).unwrap()),
            ["kept", "elsewhere"]
        );
        assert_eq!(
            names(&keep_unsaved(written, &shown, &edited)),
            ["kept, renamed", "elsewhere", "added"]
        );
    }

    #[test]
    fn a_dialog_opens_over_the_profile_it_was_asked_for() {
        let mut store = ConnectionStore::default();
        let first = ConnectionProfile::new("first", "h2", "jdbc:h2:mem:a", "sa");
        let second = ConnectionProfile::new("second", "h2", "jdbc:h2:mem:b", "sa");
        store.upsert(first.clone());
        store.upsert(second.clone());

        // The welcome list's "edit…" names a row, and that is the one the form
        // opens over — not whichever profile happens to be first.
        assert_eq!(profile_to_show(&store, Some(second.id)), Some(second.id));
        // The plain door has no opinion and takes the first, as it always has.
        assert_eq!(profile_to_show(&store, None), Some(first.id));
        // A profile deleted between the screen being drawn and the row being
        // clicked falls back rather than opening a form over nothing.
        assert_eq!(
            profile_to_show(&store, Some(Uuid::new_v4())),
            Some(first.id)
        );
        // And with nothing saved there is nothing to show, which is what makes
        // the dialog start a new profile instead.
        assert_eq!(
            profile_to_show(&ConnectionStore::default(), Some(first.id)),
            None
        );
    }

    #[test]
    fn a_url_is_taken_apart_by_the_template_that_built_it() {
        let parts = decompose(
            "jdbc:postgresql://{host}:{port}/{database}",
            "jdbc:postgresql://db.example.com:5432/app",
        )
        .expect("the URL fits the template");
        assert_eq!(
            parts,
            vec![
                ("host".to_string(), "db.example.com".to_string()),
                ("port".to_string(), "5432".to_string()),
                ("database".to_string(), "app".to_string()),
            ]
        );

        // A hole at the very end of a template runs to the end of the URL.
        assert_eq!(
            decompose("jdbc:sqlite:{file}", "jdbc:sqlite:/var/lib/app.db"),
            Some(vec![("file".to_string(), "/var/lib/app.db".to_string())])
        );
        // SQL Server's semicolon grammar comes apart the same way.
        assert_eq!(
            decompose(
                "jdbc:sqlserver://{host}:{port};databaseName={database}",
                "jdbc:sqlserver://sql:1433;databaseName=app"
            ),
            Some(vec![
                ("host".to_string(), "sql".to_string()),
                ("port".to_string(), "1433".to_string()),
                ("database".to_string(), "app".to_string()),
            ])
        );
    }

    #[test]
    fn a_url_that_does_not_fit_its_template_is_left_whole() {
        // An embedded H2 file against the server template: the user typed a URL
        // the template cannot express, and shredding it into fields would lose
        // it. `None` is what makes the form call it an override.
        assert_eq!(
            decompose("jdbc:h2:tcp://{host}:{port}/{database}", "jdbc:h2:mem:test"),
            None
        );
        // A URL for another driver entirely.
        assert_eq!(
            decompose(
                "jdbc:postgresql://{host}:{port}/{database}",
                "jdbc:mysql://h:3306/app"
            ),
            None
        );
        // A template with no holes has nothing to take apart.
        assert_eq!(decompose("jdbc:h2:mem:test", "jdbc:h2:mem:test"), None);
    }

    #[test]
    fn a_trailing_hole_takes_everything_that_follows_it() {
        // `{database}` is the last thing in the template, so a query string
        // lands in the database field rather than being dropped. It reads a
        // little oddly, and it is the right trade: the round trip stays exact,
        // so the URL the driver is handed is the one the user typed. Losing the
        // parameters — or refusing the whole URL over them — would be worse.
        let parts = decompose(
            "jdbc:postgresql://{host}:{port}/{database}",
            "jdbc:postgresql://h:5432/app?ssl=true",
        )
        .expect("the literal parts still line up");
        assert_eq!(
            parts.last(),
            Some(&("database".to_string(), "app?ssl=true".to_string()))
        );
        let values: HashMap<String, String> = parts.into_iter().collect();
        assert_eq!(
            substitute("jdbc:postgresql://{host}:{port}/{database}", &values),
            "jdbc:postgresql://h:5432/app?ssl=true"
        );
    }

    #[test]
    fn taking_a_url_apart_and_putting_it_back_is_the_identity() {
        // The two halves of the URL editor have to agree, or opening a saved
        // profile would rewrite its URL the moment the form was drawn.
        for (template, url) in [
            (
                "jdbc:postgresql://{host}:{port}/{database}",
                "jdbc:postgresql://db:5432/app",
            ),
            (
                "jdbc:oracle:thin:@//{host}:{port}/{service}",
                "jdbc:oracle:thin:@//ora:1521/ORCLPDB",
            ),
            (
                "jdbc:sqlserver://{host}:{port};databaseName={database}",
                "jdbc:sqlserver://sql:1433;databaseName=app",
            ),
            ("jdbc:sqlite:{file}", "jdbc:sqlite:/tmp/a.db"),
        ] {
            let parts: HashMap<String, String> = decompose(template, url)
                .expect(template)
                .into_iter()
                .collect();
            assert_eq!(substitute(template, &parts), url, "{template}");
        }
    }

    #[test]
    fn every_url_hole_of_every_built_in_driver_has_a_label() {
        // A driver whose template names something the form has no label for
        // would draw a field headed `{service}`. The four catalog spellings
        // share one label; `host` and `port` have their own.
        for driver in DriverDef::builtins() {
            for name in placeholders_of(&driver.url_template) {
                let label = label_for(&name);
                assert!(!label.is_empty(), "{} / {name}", driver.id);
                assert_ne!(
                    label.as_ref(),
                    name.as_str(),
                    "{} has no label for {name}",
                    driver.id
                );
                assert!(
                    !label.starts_with("connect."),
                    "untranslated label for {name}: {label:?}"
                );
            }
        }
    }

    #[test]
    fn every_label_the_dialog_draws_has_a_translation() {
        for label in [
            ts!("connect.title"),
            ts!("connect.name"),
            ts!("connect.folder"),
            ts!("connect.color"),
            ts!("connect.driver"),
            ts!("connect.pick_driver"),
            ts!("connect.manage_drivers"),
            ts!("connect.driver_has_no_jar"),
            ts!("connect.host"),
            ts!("connect.port"),
            ts!("connect.database"),
            ts!("connect.url"),
            ts!("connect.url_hint"),
            ts!("connect.url_overridden"),
            ts!("connect.url_reset"),
            ts!("connect.username"),
            ts!("connect.password"),
            ts!("connect.props"),
            ts!("connect.prop_key"),
            ts!("connect.prop_value"),
            ts!("connect.add_prop"),
            ts!("connect.section.behavior"),
            ts!("connect.section.tunnel"),
            ts!("connect.keep_alive"),
            ts!("connect.tunnel_enabled"),
            ts!("connect.tunnel_host"),
            ts!("connect.tunnel_user"),
            ts!("connect.tunnel_auth"),
            ts!("connect.tunnel_auth_agent"),
            ts!("connect.tunnel_auth_key"),
            ts!("connect.tunnel_auth_password"),
            ts!("connect.tunnel_key"),
            ts!("connect.tunnel_password"),
            ts!("connect.tunnel_passphrase"),
            ts!("connect.tunnel_remote"),
            ts!("connect.tunnel_hint"),
            ts!("connect.jumps"),
            ts!("connect.jumps_hint"),
            ts!("connect.jump_host", number = 1),
            ts!("connect.jump_password"),
            ts!("connect.jump_remove"),
            ts!("connect.jump_add"),
            ts!("connect.new"),
            ts!("connect.new_name"),
            ts!("connect.duplicate"),
            ts!("connect.delete"),
            ts!("connect.delete_confirm", name = "X"),
            ts!("connect.test"),
            ts!("connect.testing"),
            ts!("connect.test_ok", product = "H2 2.3.232"),
            ts!("connect.test_ok_unnamed"),
            ts!("connect.test_failed", error = "e"),
            ts!("connect.test_failed_hint", error = "e", hint = "h"),
            ts!("connect.connect"),
            ts!("connect.saved"),
            ts!("connect.unnamed"),
            ts!("connect.copy_name", name = "X"),
            ts!("connect.name_required"),
            ts!("connect.url_required"),
            ts!("connect.no_driver", driver = "x"),
            ts!("connect.load_failed", error = "e"),
            ts!("connect.save_failed", error = "e"),
            ts!("connect.keychain_failed", error = "e"),
            ts!("connect.hint_auth"),
            ts!("connect.hint_driver"),
            ts!("connect.hint_jvm"),
            ts!("connect.hint_network"),
            ts!("connect.hint_host_key"),
        ] {
            assert!(!label.is_empty(), "empty label");
            assert!(
                !label.starts_with("connect."),
                "untranslated label {label:?}"
            );
        }

        // The copy's name has to carry the original's, or duplicating twice
        // would produce two profiles that read identically.
        let copy = ts!("connect.copy_name", name = "staging");
        assert!(copy.contains("staging"), "{copy:?}");
        assert_ne!(copy, "staging");
    }

    #[test]
    fn the_color_tags_are_all_parseable() {
        // A swatch whose value the theme layer cannot read would draw as the
        // fallback and two tags would look the same.
        for color in COLORS {
            assert!(rugpui::parse_hex(color).is_some(), "{color}");
        }
        let mut unique = COLORS.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), COLORS.len(), "two tags share a color");
    }

    #[test]
    fn an_authentication_failure_gets_the_password_hint() {
        let auth = ConnectError::Database(
            serde_json::from_str(
                r#"{"kind":"sql","sql_state":"28000","vendor_code":0,
                    "message":"nope","causes":[],"stack":null}"#,
            )
            .expect("envelope"),
        );
        assert_eq!(error_hint(&auth), Some(ts!("connect.hint_auth")));

        let network = ConnectError::Database(
            serde_json::from_str(
                r#"{"kind":"sql","sql_state":"08001","vendor_code":0,
                    "message":"nope","causes":[],"stack":null}"#,
            )
            .expect("envelope"),
        );
        assert_eq!(error_hint(&network), Some(ts!("connect.hint_network")));

        assert_eq!(
            error_hint(&ConnectError::NoDriverJar("H2".into())),
            Some(ts!("connect.hint_driver"))
        );
        assert_eq!(
            error_hint(&ConnectError::JvmStart("no runtime".into())),
            Some(ts!("connect.hint_jvm"))
        );
        // A failure nothing can be said about gets no hint rather than a
        // platitude.
        assert_eq!(error_hint(&ConnectError::Tunnel("nope".into())), None);
    }

    /// The dialog open over a saved PostgreSQL profile, drawn in a window so
    /// that `render` — where the URL preview is kept in step — actually runs.
    ///
    /// Seeded by hand rather than through [`ConnectionDialog::open`], which
    /// would read `connections.json` and the keychain off whichever machine is
    /// running the test.
    fn open_over_a_profile(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<ConnectionDialog>, VisualTestContext) {
        cx.update(|cx| {
            app_settings::init(cx);
            rugpui::init(cx);
        });

        let window = cx.add_window(|_, cx| ConnectionDialog::new(cx));
        let dialog = window
            .update(cx, |_, _, cx| cx.entity())
            .expect("the window is open");
        cx.update(|cx| {
            dialog.update(cx, |dialog, cx| {
                let profile = ConnectionProfile::new("staging", "postgresql", "", "app");
                dialog.selected = Some(profile.id);
                dialog.store.upsert(profile);
                dialog.rebuild_url_parts(cx);
                set_text(&dialog.url_parts["host"], "db", cx);
                set_text(&dialog.url_parts["database"], "app", cx);
                dialog.open = true;
            });
        });

        let mut cx = VisualTestContext::from_window(*window.deref(), cx);
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        (dialog, cx)
    }

    /// An unknown key is offered on the port of the host that presented it —
    /// a jump host's, not the bastion's — and a changed one is not offered.
    #[test]
    fn an_unknown_jump_host_key_is_offered_on_its_own_port() {
        let offer = HostKey::of(&ConnectError::HostKeyUnknown {
            host: "jump.example".into(),
            port: 2201,
            fingerprint: "SHA256:abc".into(),
            algorithm: "ssh-ed25519".into(),
        })
        .expect("an unknown key is offered");
        assert_eq!((offer.host.as_str(), offer.port), ("jump.example", 2201));
        assert!(
            HostKey::of(&ConnectError::HostKeyMismatch {
                host: "jump.example".into(),
                port: 2201,
                presented: "SHA256:new".into(),
                algorithm: "ssh-ed25519".into(),
                stored: "SHA256:old".into(),
                stored_algorithm: "ssh-ed25519".into(),
            })
            .is_none()
        );
    }

    /// Each jump host's slot holds what its row typed while the hop asks for a
    /// secret, and is emptied — deleted — once the hop uses the agent or is
    /// gone from the profile.
    #[test]
    fn each_jump_host_keeps_its_own_secret_and_a_removed_one_loses_it() {
        let hop = |host: &str, auth| JumpHost {
            host: host.into(),
            username: "ops".into(),
            auth,
            ..JumpHost::new()
        };
        let edge = hop("edge", TunnelAuth::Password);
        let inner = hop("inner", TunnelAuth::Key { path: "/k".into() });
        let agent = hop("agent", TunnelAuth::Agent);
        let removed = Uuid::new_v4();
        let mut profile = ConnectionProfile::new("p", "h2", "jdbc:h2:mem:a", "sa");
        profile.tunnel = Some(TunnelConfig {
            host: "bastion".into(),
            jumps: vec![edge.clone(), inner.clone(), agent.clone()],
            ..TunnelConfig::default()
        });
        let secrets = HashMap::from([
            (edge.id, "edge-pw".to_owned()),
            (inner.id, "inner-passphrase".to_owned()),
            (agent.id, "left over".to_owned()),
        ]);
        // A hop seen twice — on disk and in the edit — is emptied once.
        let writes = jump_writes(&profile, &secrets, &[edge.id, removed, removed]);
        assert_eq!(
            writes,
            vec![
                (edge.id, "edge-pw"),
                (inner.id, "inner-passphrase"),
                (agent.id, ""),
                (removed, ""),
            ]
        );
        assert!(jump_writes(&ConnectionProfile::default(), &secrets, &[]).is_empty());
    }

    /// The jump host rows fill from the profile and read back into it in
    /// order, ids and all; a row left blank is no hop; removing a row keeps
    /// every other row's id, so its keychain slot stays its own; and no more
    /// than [`MAX_JUMPS`] rows can be added.
    #[gpui::test]
    fn jump_host_rows_round_trip_and_keep_their_ids(cx: &mut gpui::TestAppContext) {
        let (dialog, mut cx) = open_over_a_profile(cx);
        cx.update(|_, cx| {
            dialog.update(cx, |dialog, cx| {
                let hop = |host: &str, port, auth| JumpHost {
                    host: host.into(),
                    port,
                    username: "ops".into(),
                    auth,
                    ..JumpHost::new()
                };
                let hops = vec![
                    hop("edge", 2201, TunnelAuth::Password),
                    hop(
                        "inner",
                        22,
                        TunnelAuth::Key {
                            path: "~/.ssh/inner".into(),
                        },
                    ),
                    hop("last", 22, TunnelAuth::Agent),
                ];
                let mut profile = dialog.collect(cx);
                // Kept nowhere, so filling the form reads no keychain.
                profile.save_secret = false;
                profile.tunnel = Some(TunnelConfig {
                    host: "bastion".into(),
                    remote_host: "db".into(),
                    remote_port: 5432,
                    jumps: hops.clone(),
                    ..TunnelConfig::default()
                });
                dialog.store.upsert(profile.clone());
                dialog.fill_form(cx);
                assert!(dialog.tunnel_enabled);
                assert_eq!(dialog.jumps.len(), 3);
                assert_eq!(text(&dialog.jumps[0].port, cx), "2201");
                assert_eq!(dialog.collect(cx).tunnel.unwrap().jumps, hops);
                assert!(!dialog.form_changed(cx), "nothing was edited");
            });
        });
        // Drawn with the rows in it: a key row, a password row, an agent row.
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        cx.update(|_, cx| {
            dialog.update(cx, |dialog, cx| {
                let hops = dialog.collect(cx).tunnel.unwrap().jumps;
                dialog.add_jump(cx);
                assert_eq!(dialog.jumps.len(), 4);
                assert_eq!(dialog.collect(cx).tunnel.unwrap().jumps, hops);

                // A secret typed into a row is an edit, as the password is.
                set_text(&dialog.jumps[0].secret, "typed".to_owned(), cx);
                assert!(dialog.form_changed(cx));
                assert_eq!(
                    dialog.typed_credentials(cx).tunnel.jump(hops[0].id),
                    Some("typed")
                );

                dialog.remove_jump(1, cx);
                let kept = dialog.collect(cx).tunnel.unwrap().jumps;
                assert_eq!(kept, vec![hops[0].clone(), hops[2].clone()]);
                // The rows after the removed one keep their secret too.
                assert_eq!(text(&dialog.jumps[0].secret, cx), "typed");

                for _ in 0..MAX_JUMPS + 2 {
                    dialog.add_jump(cx);
                }
                assert_eq!(dialog.jumps.len(), MAX_JUMPS);
            });
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn folder_disclosures_hide_rows_and_preserve_unsaved_edits(cx: &mut gpui::TestAppContext) {
        let (dialog, mut cx) = open_over_a_profile(cx);
        let selected = dialog.update(&mut cx, |dialog, cx| {
            let mut first = dialog.current().unwrap().clone();
            first.folder = Some("production".to_owned());
            let selected = first.id;
            dialog.store.upsert(first);
            let mut second = ConnectionProfile::new("second", "postgresql", "", "app");
            second.folder = Some("production".to_owned());
            dialog.store.upsert(second);
            let mut third = ConnectionProfile::new("third", "postgresql", "", "app");
            third.folder = Some("staging".to_owned());
            dialog.store.upsert(third);
            dialog
                .store
                .upsert(ConnectionProfile::new("unfiled", "postgresql", "", "app"));
            set_text(&dialog.name_input, "unsaved name", cx);
            cx.notify();
            selected
        });
        cx.run_until_parked();
        let staging_y = cx.debug_bounds("profile-folder:staging").unwrap().origin.y;
        let header = cx.debug_bounds("profile-folder:production").unwrap();
        cx.simulate_click(header.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("profile-folder:staging").unwrap().origin.y < staging_y);
        dialog.update(&mut cx, |dialog, cx| {
            assert!(dialog.collapsed_folders.contains("production"));
            assert!(!dialog.collapsed_folders.contains("staging"));
            assert_eq!(dialog.selected, Some(selected));
            assert_eq!(text(&dialog.name_input, cx), "unsaved name");
        });

        // Tab skips the hidden connections and lands on the next folder.
        cx.simulate_keystrokes("tab");
        let key = gpui::Keystroke::parse("space").unwrap();
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: key.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(gpui::KeyUpEvent { keystroke: key });
        cx.run_until_parked();
        dialog.update(&mut cx, |dialog, _| {
            assert!(dialog.collapsed_folders.contains("staging"));
        });
        cx.simulate_keystrokes("shift-tab");
        let key = gpui::Keystroke::parse("enter").unwrap();
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: key.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(gpui::KeyUpEvent { keystroke: key });
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("profile-folder:staging").unwrap().origin.y,
            staging_y
        );
        dialog.update(&mut cx, |dialog, cx| {
            assert!(!dialog.collapsed_folders.contains("production"));
            assert!(dialog.collapsed_folders.contains("staging"));
            dialog.close(cx);
            assert!(dialog.collapsed_folders.contains("staging"));
        });
    }

    #[gpui::test]
    fn switching_drivers_updates_default_ports_and_preserves_custom_ports(
        cx: &mut gpui::TestAppContext,
    ) {
        for (old_port, new_port) in [("5432", "3306"), ("", "3306"), ("15432", "15432")] {
            let dialog = cx.new(ConnectionDialog::new);
            dialog.update(cx, |dialog, cx| {
                let profile = ConnectionProfile::new("staging", "postgresql", "", "app");
                dialog.selected = Some(profile.id);
                dialog.store.upsert(profile);
                dialog.rebuild_url_parts(cx);
                set_text(&dialog.url_parts["host"], "db.example.com", cx);
                set_text(&dialog.url_parts["database"], "app", cx);
                set_text(&dialog.url_parts["port"], old_port, cx);
                dialog.refresh_url(cx);

                dialog.set_driver("mysql".to_owned(), cx);
                assert_eq!(text(&dialog.url_parts["port"], cx), new_port);
                assert_eq!(
                    text(&dialog.url_input, cx),
                    format!("jdbc:mysql://db.example.com:{new_port}/app")
                );

                dialog.set_driver("postgresql".to_owned(), cx);
                let restored = if old_port == "15432" { "15432" } else { "5432" };
                assert_eq!(text(&dialog.url_parts["port"], cx), restored);
                assert_eq!(
                    text(&dialog.url_input, cx),
                    format!("jdbc:postgresql://db.example.com:{restored}/app")
                );
            });
        }
    }

    #[gpui::test]
    fn switching_drivers_with_the_same_url_template_uses_the_new_default(
        cx: &mut gpui::TestAppContext,
    ) {
        for (old_port, default_port, expected) in [
            ("5432", Some(6432), "6432"),
            ("5432", None, ""),
            ("15432", Some(6432), "15432"),
        ] {
            let dialog = cx.new(ConnectionDialog::new);
            dialog.update(cx, |dialog, cx| {
                let mut driver = dialog.drivers.get("postgresql").unwrap().clone();
                driver.id = "custom-postgresql".to_owned();
                driver.default_port = default_port;
                dialog.drivers.upsert(driver);
                let profile = ConnectionProfile::new("staging", "postgresql", "", "app");
                dialog.selected = Some(profile.id);
                dialog.store.upsert(profile);
                dialog.rebuild_url_parts(cx);
                set_text(&dialog.url_parts["host"], "db.example.com", cx);
                set_text(&dialog.url_parts["database"], "app", cx);
                set_text(&dialog.url_parts["port"], old_port, cx);
                dialog.refresh_url(cx);

                dialog.set_driver("custom-postgresql".to_owned(), cx);
                assert_eq!(text(&dialog.url_parts["port"], cx), expected);
                assert_eq!(
                    text(&dialog.url_input, cx),
                    format!("jdbc:postgresql://db.example.com:{expected}/app")
                );
            });
        }
    }

    #[gpui::test]
    fn a_new_profile_clears_the_previous_connections_inputs(cx: &mut gpui::TestAppContext) {
        let (dialog, mut cx) = open_over_a_profile(cx);
        cx.update(|_, cx| {
            dialog.update(cx, |dialog, cx| {
                // Use the same driver as a fresh connection so every URL field
                // could otherwise be reused, including a non-default port.
                let driver = dialog.drivers.drivers()[0].id.clone();
                dialog.set_driver(driver, cx);
                for (name, input) in &dialog.url_parts {
                    set_text(input, format!("previous-{name}"), cx);
                }
                set_text(&dialog.name_input, "previous connection", cx);
                set_text(&dialog.folder_input, "previous folder", cx);
                set_text(&dialog.username_input, "previous user", cx);
                set_text(&dialog.password_input, "previous password", cx);
                set_text(&dialog.url_input, "jdbc:previous:custom", cx);
                set_text(&dialog.tunnel_host_input, "previous tunnel", cx);
                set_text(&dialog.tunnel_secret_input, "previous secret", cx);
                dialog.url_overridden = true;
                dialog.keep_alive_enabled = true;
                dialog.tunnel_enabled = true;
                let previous = dialog.selected;

                dialog.add_profile(cx);

                assert_ne!(dialog.selected, previous);
                assert_eq!(text(&dialog.name_input, cx), ts!("connect.new_name"));
                for input in [
                    &dialog.folder_input,
                    &dialog.username_input,
                    &dialog.password_input,
                    &dialog.tunnel_host_input,
                    &dialog.tunnel_secret_input,
                ] {
                    assert!(text(input, cx).is_empty());
                }
                assert!(!dialog.url_overridden);
                assert!(!dialog.keep_alive_enabled);
                assert!(!dialog.tunnel_enabled);
            });
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        cx.update(|_, cx| {
            let dialog = dialog.read(cx);
            let port = dialog.current_driver().unwrap().default_port;
            for (name, input) in &dialog.url_parts {
                let expected = if name == "port" {
                    port.map(|port| port.to_string()).unwrap_or_default()
                } else {
                    String::new()
                };
                assert_eq!(text(input, cx), expected, "stale URL field: {name}");
            }
            assert_eq!(text(&dialog.url_input, cx), dialog.assembled_url(cx));
            assert!(!text(&dialog.url_input, cx).contains("previous"));
        });
    }

    /// The hint under the field says the URL can be typed over, so it has to
    /// survive the next frame: the sync that keeps the preview live must not
    /// take the user's own URL back.
    #[gpui::test]
    fn a_url_typed_over_the_assembled_one_becomes_an_override(cx: &mut gpui::TestAppContext) {
        let (dialog, mut cx) = open_over_a_profile(cx);
        cx.update(|_, cx| {
            let dialog = dialog.read(cx);
            assert_eq!(text(&dialog.url_input, cx), "jdbc:postgresql://db:5432/app");
            assert!(!dialog.url_overridden);
        });

        // What typing into the field amounts to: the caret in it, and content
        // the template cannot produce.
        cx.update(|window, cx| {
            let input = dialog.read(cx).url_input.clone();
            let handle = input.read(cx).focus_handle(cx);
            handle.focus(window, cx);
            set_text(&input, "jdbc:postgresql://db:5432/app?ssl=true", cx);
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        cx.update(|_, cx| {
            let dialog = dialog.read(cx);
            assert_eq!(
                text(&dialog.url_input, cx),
                "jdbc:postgresql://db:5432/app?ssl=true",
                "the field was written back over the user's URL"
            );
            assert!(
                dialog.url_overridden,
                "an edited URL field is an override, badge and reset button and all"
            );
        });

        // And having said so, the part fields leave it alone from here.
        cx.update(|_, cx| {
            let host = dialog.read(cx).url_parts["host"].clone();
            set_text(&host, "replica", cx);
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert_eq!(
                text(&dialog.read(cx).url_input, cx),
                "jdbc:postgresql://db:5432/app?ssl=true"
            );
        });
    }

    /// The other half of the same rule: with the caret in a part field, the URL
    /// is the preview it has always been.
    #[gpui::test]
    fn a_part_field_still_rewrites_the_url_it_is_not_typing_into(cx: &mut gpui::TestAppContext) {
        let (dialog, mut cx) = open_over_a_profile(cx);

        cx.update(|window, cx| {
            let host = dialog.read(cx).url_parts["host"].clone();
            let handle = host.read(cx).focus_handle(cx);
            handle.focus(window, cx);
            set_text(&host, "replica", cx);
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        cx.update(|_, cx| {
            let dialog = dialog.read(cx);
            assert_eq!(
                text(&dialog.url_input, cx),
                "jdbc:postgresql://replica:5432/app"
            );
            assert!(
                !dialog.url_overridden,
                "the preview following its fields is not an override"
            );
        });
    }
}
