//! The connection form: one view that adds a connection or edits the keys of an existing one.
//!
//! The form only reads its controls back into a `ConnectionSpec` and emits events; the shell
//! owns saving, testing and the dialog around it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use dbento_core::{
    AuthLevel, Color, ConnectionConfig, ConnectionSpec, ConnectionUrlError, Databases, Engine,
    FieldKind, Folder, FolderPath, FormField, PasteInto, ProxyKind, Secret, SecretSource, TlsMode,
    UrlConnection, UrlNote, inherited_color, proxy_engine, read_pasted_connection, secret_env_var,
    valid_database_name,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, EventEmitter, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Pixels,
    Render, SharedString, StatefulInteractiveElement as _, Styled, Subscription,
    TestSupportExt as _, Window, div, px,
};

use crate::confirm::{self, ChoiceStyle, with_keys};
use crate::keymap::{SaveConnection, chip_keys, keys_for};
use crate::proxy_form::{
    PROXY_NOTE, PROXY_PASSWORD_AGAIN, PROXY_SSH_NOTE, PROXY_USER_NEEDED, ProxyField, ProxyTyped,
    password_again, proxy_shown, proxy_spec,
};
use crate::scroll::ScrollArea as _;
use crate::sidebar::{color_name, engine_icon, tag_color};
use crate::ssh_form::{
    SSH_PLAINTEXT_NOTE, SshAuthChoice, SshField, SshTyped, identity_warning, shows_passphrase,
    shows_password, ssh_host_note, ssh_shown, ssh_spec, takes_ssh,
};
use crate::theme;
use crate::ui::{self, Icons};

/// The colour tags offered, in the order the swatches show them.
pub const SWATCHES: [Color; 8] = [
    Color::Red,
    Color::Orange,
    Color::Yellow,
    Color::Green,
    Color::Teal,
    Color::Blue,
    Color::Purple,
    Color::Gray,
];

/// A text field of the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    /// The connection's name.
    Name,
    /// The SQLite file.
    Path,
    /// The Postgres host.
    Host,
    /// The Postgres port.
    Port,
    /// The MongoDB connection string.
    Uri,
    /// The libsql server's URL.
    Url,
    /// The SurrealDB namespace.
    Namespace,
    /// The Postgres database.
    Database,
    /// The Postgres user.
    User,
    /// The password, which goes only to the keychain.
    Password,
    /// The environment variable holding the secret.
    EnvVar,
    /// The extra root certificate file (`tls_ca`).
    TlsCa,
    /// The client certificate file (`tls_cert`).
    TlsCert,
    /// The client key file (`tls_key`).
    TlsKey,
    /// The client key's passphrase, which goes only to the keychain.
    KeyPassphrase,
    /// The SQL Server reader principal (`read_only_user`).
    ReadOnlyUser,
    /// The SurrealDB login's level (`auth_level`).
    AuthLevel,
    /// The DynamoDB region.
    Region,
    /// The DynamoDB endpoint override.
    Endpoint,
    /// The AWS profile from `~/.aws/config`, exclusive with the access key ID.
    Profile,
    /// The DynamoDB access key ID.
    AccessKeyId,
    /// The S3 buckets to list, comma or space separated.
    Buckets,
    /// The statement timeout.
    Timeout,
    /// The sidebar folder.
    Folder,
    /// The SSH server's host or `~/.ssh/config` alias.
    SshHost,
    /// The SSH server's port.
    SshPort,
    /// The SSH login user.
    SshUser,
    /// The SSH identity (private key) file.
    SshIdentity,
    /// The SSH password, which goes only to the keychain.
    SshPassword,
    /// The SSH key's passphrase, which goes only to the keychain.
    SshKeyPassphrase,
    /// The proxy's host.
    ProxyHost,
    /// The proxy's port.
    ProxyPort,
    /// The proxy login user.
    ProxyUser,
    /// The proxy password, which goes only to the keychain.
    ProxyPassword,
}

/// The example a field shows while empty; the password has none.
pub fn placeholder(field: Field) -> Option<&'static str> {
    match field {
        Field::Name => Some("e.g. shop-prod"),
        Field::Path => Some("path/to/database.sqlite"),
        Field::Host => Some("e.g. localhost"),
        Field::Port => Some("5432"),
        Field::Database => Some("e.g. postgres"),
        Field::User => Some("e.g. postgres"),
        Field::Password => None,
        Field::EnvVar => Some("e.g. DBENTO_SECRET_SHOP"),
        Field::TlsCa => Some("e.g. certs/ca.pem"),
        Field::TlsCert => Some("e.g. certs/client.crt"),
        Field::TlsKey => Some("e.g. certs/client.key"),
        Field::KeyPassphrase => Some("only for an encrypted key"),
        Field::ReadOnlyUser => Some("e.g. dbento_reader"),
        Field::Uri => Some("e.g. mongodb://user@host:27017/database"),
        Field::Url => Some("e.g. libsql://<database>-<org>.turso.io"),
        Field::Namespace => Some("e.g. app"),
        Field::AuthLevel => Some("root, namespace or database"),
        Field::Region => Some("e.g. eu-west-1"),
        Field::Endpoint => Some("optional"),
        Field::Profile | Field::AccessKeyId => Some("optional"),
        Field::Buckets => Some("e.g. logs, media"),
        Field::Timeout => Some("e.g. 30s"),
        Field::Folder => Some("e.g. Production"),
        Field::SshHost => Some("e.g. bastion or a ~/.ssh/config alias"),
        Field::SshPort => Some("22"),
        Field::SshUser => Some("default: from ~/.ssh/config"),
        Field::SshIdentity => Some("e.g. ~/.ssh/id_ed25519"),
        Field::SshPassword => None,
        Field::SshKeyPassphrase => Some("only for an encrypted key"),
        Field::ProxyHost => Some("e.g. proxy.corp"),
        Field::ProxyPort => Some("e.g. 1080"),
        Field::ProxyUser => Some("optional"),
        Field::ProxyPassword => None,
    }
}

/// Where the secret comes from, in the radio order of `conn-secret`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretChoice {
    /// The OS keychain (also what an absent `secret` means).
    Keychain,
    /// An environment variable.
    Env,
    /// No secret.
    None,
}

/// The TLS mode, in the radio order of `conn-tls`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsChoice {
    /// No `tls` key: the engine's default.
    Default,
    /// `tls = "verify"`.
    Verify,
    /// `tls = "off"`.
    Off,
}

/// Which of the server's databases become child connections, in the radio order of
/// `conn-databases`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabasesChoice {
    /// No `databases` key: only the connection's own database.
    Only,
    /// `databases = "all"`.
    All,
    /// `databases = [...]`, the ticked names.
    Choose,
}

const DATABASES_CHOICES: [DatabasesChoice; 3] = [
    DatabasesChoice::Only,
    DatabasesChoice::All,
    DatabasesChoice::Choose,
];

/// The database a Postgres parent lists the others from when the form names none: every
/// server has it, and an empty-Database Test opens it too.
pub const POSTGRES_DATABASE: &str = "postgres";

/// Shown while the edit points a saved keychain password at another server.
pub const PIN_NOTE: &str =
    "The saved password is not sent to the changed server; type it again to save it for this one.";

// Database's help while a parent lists its databases (All or Choose).
const PG_PARENT_DATABASE_HELP: &str = "The database the others are listed from.";
const MSSQL_PARENT_DATABASE_HELP: &str =
    "The database the others are listed from. Leave empty to use the login's default.";

// The tooltip on a database that cannot be a child connection's name.
const BAD_DATABASE_NAME: &str =
    "Only a database named in letters, digits, - and _ can be opened as a connection.";

/// What the form asks of its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionFormEvent {
    /// The user pressed Save.
    Save,
    /// The user pressed Cancel.
    Cancel,
    /// The user asked to reload a `dbento.toml` changed since load.
    Reload,
    /// The user pressed Test.
    Test,
    /// The user pressed Delete on an existing connection.
    Delete,
    /// A field changed, so a running Test no longer answers for the form.
    Edited,
}

/// Where a refusal shows when it is about one control: under that field, or under the
/// Databases choice. A refusal about none shows over the footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorAt {
    Field(Field),
    Databases,
}

/// A refusal of the typed values, and the control it is about.
pub(crate) struct Refusal {
    pub(crate) at: Option<ErrorAt>,
    pub(crate) says: String,
}

/// The saved route's jump hosts as Edit connection shows them, resolved off the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JumpHosts {
    /// Resolution is running; nothing shows yet.
    Loading,
    /// The route's hop logins and ProxyCommand; a direct route shows nothing.
    Hops(crate::ssh::SshRoute),
    /// Why the route did not resolve, shown as one dim line.
    Failed(String),
}

/// Which of a jump host's two secret fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JumpSecret {
    /// The hop's SSH password.
    Password,
    /// The passphrase of the hop's encrypted key.
    KeyPassphrase,
}

/// One shown hop's two masked inputs, created empty.
struct JumpInputs {
    password: Entity<InputState>,
    passphrase: Entity<InputState>,
}

/// The masked inputs of one group. Only [`Self::add`] makes one, so none is ever missed when
/// they are emptied, asked for typed text or given an eye.
#[derive(Default)]
struct SecretInputs(Vec<Entity<InputState>>);

impl SecretInputs {
    /// A new masked, empty input showing `hint`.
    fn add(&mut self, hint: &'static str, window: &mut Window, cx: &mut App) -> Entity<InputState> {
        let input = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(hint));
        self.0.push(input.clone());
        input
    }

    fn holds(&self, input: &Entity<InputState>) -> bool {
        self.0.contains(input)
    }

    fn any_typed(&self, cx: &App) -> bool {
        self.0
            .iter()
            .any(|input| !input.read(cx).value().is_empty())
    }

    /// Empties every input and its undo history.
    fn clear(&self, window: &mut Window, cx: &mut App) {
        for input in &self.0 {
            input.update(cx, |s, cx| s.set_value("", window, cx));
        }
    }
}

/// Where Test connection stands, shown in `conn-test-result`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestState {
    /// Not tested since the form opened.
    Idle,
    /// A test is connecting.
    Testing,
    /// The last test opened a session.
    Connected,
    /// The last test failed with this message.
    Failed(String),
}

/// The connection form view.
pub struct ConnectionForm {
    previous: Option<String>,
    // The connection a duplicate was copied from, whose unmodelled keys the save carries over.
    copied_from: Option<String>,
    // The name the form first showed, so a copy's prefilled name is no change.
    first_name: String,
    loaded: ConnectionSpec,
    engine: Engine,
    name: Entity<InputState>,
    path: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    uri: Entity<InputState>,
    url: Entity<InputState>,
    namespace: Entity<InputState>,
    database: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    env_var: Entity<InputState>,
    tls_ca: Entity<InputState>,
    tls_cert: Entity<InputState>,
    tls_key: Entity<InputState>,
    key_passphrase: Entity<InputState>,
    read_only_user: Entity<InputState>,
    auth_level: Entity<InputState>,
    region: Entity<InputState>,
    endpoint: Entity<InputState>,
    profile: Entity<InputState>,
    access_key_id: Entity<InputState>,
    buckets: Entity<InputState>,
    timeout: Entity<InputState>,
    folder: Entity<InputState>,
    ssh_host: Entity<InputState>,
    ssh_port: Entity<InputState>,
    ssh_user: Entity<InputState>,
    ssh_identity: Entity<InputState>,
    ssh_password: Entity<InputState>,
    ssh_key_passphrase: Entity<InputState>,
    // The SSH tick, auth segment and keepalive tick; the text rows are the inputs above.
    ssh_on: bool,
    ssh_auth: SshAuthChoice,
    ssh_keepalive: bool,
    // The home folder an absolute identity file is checked against.
    ssh_home: Option<PathBuf>,
    proxy_host: Entity<InputState>,
    proxy_port: Entity<InputState>,
    proxy_user: Entity<InputState>,
    proxy_password: Entity<InputState>,
    // The proxy tick and kind segment; the text rows are the inputs above.
    proxy_on: bool,
    proxy_kind: ProxyKind,
    // The saved route's hops and, parallel to them, their typed secrets.
    jump_hosts: JumpHosts,
    jump_inputs: Vec<JumpInputs>,
    // Every masked input: the form's own, and those of the shown hops.
    secrets: SecretInputs,
    jump_secrets: SecretInputs,
    _jump_changes: Vec<Subscription>,
    secret: SecretChoice,
    tls: TlsChoice,
    read_only: bool,
    // `confirm_writes` as it will be written: None follows the colour, so red asks.
    confirm_writes: Option<bool>,
    // Each flag key's checkbox state, by descriptor key.
    flags: Flags,
    // The Databases choice and, under Choose, the ticked names in the order they show.
    databases_choice: DatabasesChoice,
    chosen: Vec<String>,
    color: Option<Color>,
    error: Option<String>,
    error_at: Option<ErrorAt>,
    // The last error anchored to a control and its text: an edit clears the error, but its
    // line stays blank until the next refusal, so the form does not move under the pointer.
    error_room: Option<(ErrorAt, String)>,
    stale: bool,
    folders: Vec<Folder>,
    suggestions: Vec<FolderPath>,
    // The server's databases from the last Test that connected, kept until a field that
    // shapes the server or the login changes, and those offered under Database right now.
    databases: Vec<String>,
    database_suggestions: Vec<String>,
    base_dir: Option<PathBuf>,
    secrets_in_memory: bool,
    env_fallback: bool,
    pin_moved: bool,
    test: TestState,
    // One snapshot per URL fill, the latest last, and what the dialog says about that one.
    url_fills: Vec<BeforeUrl>,
    url_notes: Vec<String>,
    url_error: Option<String>,
    // Held by the form's root so Ctrl+S reaches SaveConnection while no field has focus.
    focus: FocusHandle,
    _folder_changes: Subscription,
    _field_changes: Vec<Subscription>,
}

/// What a URL fill can change, as it was before one. Every text is a [`Secret`], since the
/// typed password and passphrase are among them.
struct BeforeUrl {
    texts: Vec<(Field, Secret)>,
    engine: Engine,
    secret: SecretChoice,
    tls: TlsChoice,
    read_only: bool,
    flags: Flags,
    databases_choice: DatabasesChoice,
    chosen: Vec<String>,
    notes: Vec<String>,
}

/// Every input that a URL fill, or the engine change it may cause, can write.
const URL_FIELDS: [Field; 22] = [
    Field::Name,
    Field::Path,
    Field::Host,
    Field::Port,
    Field::Uri,
    Field::Url,
    Field::Namespace,
    Field::Database,
    Field::User,
    Field::Password,
    Field::EnvVar,
    Field::TlsCa,
    Field::TlsCert,
    Field::TlsKey,
    Field::KeyPassphrase,
    Field::ReadOnlyUser,
    Field::AuthLevel,
    Field::Region,
    Field::Endpoint,
    Field::Profile,
    Field::AccessKeyId,
    Field::Buckets,
];

/// Shown under a field that takes no connection when a pasted text looks like one.
const PASTE_LEFT_OUT: &str =
    "The pasted text may hold a password, so it was left out. Type the fields by hand.";

/// Shown under `field`, which names a server or file, when Save or Test finds what looks like a
/// connection typed there. It never advises Paste URL, which can refuse the same text.
fn login_in(field: Field) -> &'static str {
    if field == Field::SshHost {
        // Its password row shows for some sign-in choices only, so just the user is sure.
        "This looks like a login and may hold a password. Type only the host here; the user has its own field."
    } else if matches!(field, Field::Host | Field::ProxyHost) {
        "This looks like a login and may hold a password. Type only the host here; the user and password have their own fields."
    } else if field == Field::Endpoint {
        "This looks like a login and may hold a password. Type the address alone."
    } else {
        "This looks like a whole connection and may hold a password. Type only the file's path here."
    }
}

const TLS_BACK_TO_DEFAULT: &str = "TLS was off and is now the default for the new server.";

/// The most folder suggestions offered, and the database rows shown before the list scrolls.
const MAX_SUGGESTIONS: usize = 8;

/// One suggestion row's height.
const SUGGESTION_HEIGHT: f32 = 22.;

impl EventEmitter<ConnectionFormEvent> for ConnectionForm {}

impl Focusable for ConnectionForm {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ConnectionForm {
    /// A form for a new connection (`existing` None, engine Postgres) or over `existing`'s keys as written.
    pub fn new(
        existing: Option<(String, ConnectionSpec)>,
        folders: Vec<Folder>,
        secrets_in_memory: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (previous, loaded) = match existing {
            Some((name, spec)) => (Some(name), spec),
            None => (None, ConnectionSpec::new(Engine::Postgres)),
        };
        let shown = Shown::of(&loaded);
        let mut text = |field: Field, value: &str| {
            let (value, hint) = (value.to_owned(), placeholder(field).unwrap_or(""));
            cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(value)
                    .placeholder(hint)
            })
        };
        let name = text(Field::Name, previous.as_deref().unwrap_or(""));
        let path = text(Field::Path, &shown.path);
        let host = text(Field::Host, &shown.host);
        let port = text(Field::Port, &shown.port);
        let uri = text(Field::Uri, &shown.uri);
        let url = text(Field::Url, &shown.url);
        let namespace = text(Field::Namespace, &shown.namespace);
        let database = text(Field::Database, &shown.database);
        let user = text(Field::User, &shown.user);
        let env_var = text(Field::EnvVar, &shown.env_var);
        let tls_ca = text(Field::TlsCa, &shown.tls_ca);
        let tls_cert = text(Field::TlsCert, &shown.tls_cert);
        let tls_key = text(Field::TlsKey, &shown.tls_key);
        let read_only_user = text(Field::ReadOnlyUser, &shown.read_only_user);
        let auth_level = text(Field::AuthLevel, &shown.auth_level);
        let region = text(Field::Region, &shown.region);
        let endpoint = text(Field::Endpoint, &shown.endpoint);
        let profile = text(Field::Profile, &shown.profile);
        let access_key_id = text(Field::AccessKeyId, &shown.access_key_id);
        let buckets = text(Field::Buckets, &shown.buckets);
        let timeout = text(Field::Timeout, &shown.timeout);
        let folder = text(Field::Folder, &shown.folder);
        let ssh_host = text(Field::SshHost, &shown.ssh.host);
        let ssh_port = text(Field::SshPort, &shown.ssh.port);
        let ssh_user = text(Field::SshUser, &shown.ssh.user);
        let ssh_identity = text(Field::SshIdentity, &shown.ssh.identity_file);
        let proxy_host = text(Field::ProxyHost, &shown.proxy.host);
        let proxy_port = text(Field::ProxyPort, &shown.proxy.port);
        let proxy_user = text(Field::ProxyUser, &shown.proxy.user);
        // Secrets are masked and never prefilled: the file holds none to show.
        let mut secrets = SecretInputs::default();
        let mut masked = |field: Field| secrets.add(placeholder(field).unwrap_or(""), window, cx);
        let password = masked(Field::Password);
        let key_passphrase = masked(Field::KeyPassphrase);
        let ssh_password = masked(Field::SshPassword);
        let ssh_key_passphrase = masked(Field::SshKeyPassphrase);
        let proxy_password = masked(Field::ProxyPassword);
        let folder_changes = cx.subscribe_in(&folder, window, |this, _, e: &InputEvent, _, cx| {
            if matches!(e, InputEvent::Change) {
                this.suggest(cx);
            }
        });
        // Typing in any field that shapes the session makes the last Test answer stale; one
        // that shapes the server or the login also drops the databases that Test listed.
        let server_inputs = [
            &path,
            &host,
            &port,
            &uri,
            &url,
            &namespace,
            &user,
            &password,
            &env_var,
            &tls_ca,
            &tls_cert,
            &tls_key,
            &key_passphrase,
            &region,
            &endpoint,
            &profile,
            &access_key_id,
            &ssh_host,
            &ssh_port,
            &ssh_user,
            &ssh_identity,
            &ssh_password,
            &ssh_key_passphrase,
            &proxy_host,
            &proxy_port,
            &proxy_user,
            &proxy_password,
        ];
        let session_inputs = [&name, &read_only_user, &auth_level, &timeout, &buckets];
        let mut field_changes: Vec<Subscription> = server_inputs
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, e: &InputEvent, _, cx| {
                    if matches!(e, InputEvent::Change) {
                        this.touched(cx);
                    }
                })
            })
            .collect();
        field_changes.extend(session_inputs.into_iter().map(|input| {
            cx.subscribe_in(input, window, |this, _, e: &InputEvent, _, cx| {
                if matches!(e, InputEvent::Change) {
                    this.untested(cx);
                }
            })
        }));
        // The database typed so far narrows the listed ones; the list itself stays.
        field_changes.push(
            cx.subscribe_in(&database, window, |this, _, e: &InputEvent, _, cx| {
                if matches!(e, InputEvent::Change) {
                    this.untested(cx);
                    this.suggest_databases(cx);
                }
            }),
        );
        let form = ConnectionForm {
            first_name: previous.clone().unwrap_or_default(),
            previous,
            copied_from: None,
            engine: loaded.engine,
            name,
            path,
            host,
            port,
            uri,
            url,
            namespace,
            database,
            user,
            password,
            env_var,
            tls_ca,
            tls_cert,
            tls_key,
            key_passphrase,
            read_only_user,
            auth_level,
            region,
            endpoint,
            profile,
            access_key_id,
            buckets,
            timeout,
            folder,
            ssh_host,
            ssh_port,
            ssh_user,
            ssh_identity,
            ssh_password,
            ssh_key_passphrase,
            ssh_on: shown.ssh.on,
            ssh_auth: shown.ssh.auth,
            ssh_keepalive: shown.ssh.keepalive,
            ssh_home: None,
            proxy_host,
            proxy_port,
            proxy_user,
            proxy_password,
            proxy_on: shown.proxy.on,
            proxy_kind: shown.proxy.kind,
            jump_hosts: JumpHosts::Hops(crate::ssh::SshRoute::default()),
            jump_inputs: Vec::new(),
            secrets,
            jump_secrets: SecretInputs::default(),
            _jump_changes: Vec::new(),
            secret: shown.secret,
            tls: shown.tls,
            read_only: shown.read_only,
            flags: shown.flags,
            databases_choice: shown.databases_choice,
            chosen: shown.chosen,
            color: loaded.color,
            confirm_writes: loaded.confirm_writes,
            loaded,
            error: None,
            error_at: None,
            error_room: None,
            stale: false,
            folders,
            suggestions: Vec::new(),
            databases: Vec::new(),
            database_suggestions: Vec::new(),
            base_dir: None,
            secrets_in_memory,
            env_fallback: false,
            pin_moved: false,
            test: TestState::Idle,
            url_fills: Vec::new(),
            url_notes: Vec::new(),
            url_error: None,
            focus: cx.focus_handle(),
            _folder_changes: folder_changes,
            _field_changes: field_changes,
        };
        form.show_placeholders(window, cx);
        form
    }

    // The engine's descriptor names each of its fields' examples; fields it lacks keep theirs.
    fn show_placeholders(&self, window: &mut Window, cx: &mut Context<Self>) {
        for f in descriptor_fields(self.engine) {
            if let Some((field, _)) = field_of(f.key) {
                self.input(field)
                    .clone()
                    .update(cx, |s, cx| s.set_placeholder(f.placeholder, window, cx));
            }
        }
    }

    /// A new-connection form prefilled from `from`'s `spec` and named `name`: `previous` is None
    /// and the password empty, so Save adds a copy of `from` and no secret is copied.
    pub fn copy_of(
        from: &str,
        name: &str,
        spec: ConnectionSpec,
        folders: Vec<Folder>,
        secrets_in_memory: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut form = Self::new(
            Some((name.to_owned(), spec)),
            folders,
            secrets_in_memory,
            window,
            cx,
        );
        form.previous = None;
        form.copied_from = Some(from.to_owned());
        form
    }

    /// Shows a picked file under `dir` relative to it, as `dbento.toml` resolves paths.
    pub fn with_base_dir(mut self, dir: PathBuf) -> Self {
        self.base_dir = Some(dir);
        self
    }

    /// Marks the old name's `DBENTO_SECRET_<NAME>` as set, so a rename notes the new variable.
    pub fn with_env_fallback(mut self, set: bool) -> Self {
        self.env_fallback = set;
        self
    }

    /// Sets the home folder an absolute SSH identity file is checked against; without one
    /// every absolute path warns.
    pub fn with_ssh_home(mut self, home: Option<PathBuf>) -> Self {
        self.ssh_home = home;
        self
    }

    /// Moves the form onto `loaded`, the edited connection's keys after a reload: a control
    /// the user left as first shown takes the new value, a changed one keeps the user's input.
    /// `None` keeps the form as it is and leaves Save to report the missing connection. Either
    /// way the URL fills can no longer be undone, since that would bring back older values.
    pub fn rebase(
        &mut self,
        loaded: Option<ConnectionSpec>,
        folders: Vec<Folder>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.forget_url_fills();
        self.folders = folders;
        self.suggestions.clear();
        // A reload may move the server under the form, so a Test lists the databases again.
        self.forget_databases();
        let Some(loaded) = loaded else {
            cx.notify();
            return;
        };
        let (was, now) = (Shown::of(&self.loaded), Shown::of(&loaded));
        for (field, was, now) in [
            (Field::Path, was.path, now.path),
            (Field::Host, was.host, now.host),
            (Field::Port, was.port, now.port),
            (Field::Uri, was.uri, now.uri),
            (Field::Url, was.url, now.url),
            (Field::Namespace, was.namespace, now.namespace),
            (Field::Database, was.database, now.database),
            (Field::User, was.user, now.user),
            (Field::EnvVar, was.env_var, now.env_var),
            (Field::TlsCa, was.tls_ca, now.tls_ca),
            (Field::TlsCert, was.tls_cert, now.tls_cert),
            (Field::TlsKey, was.tls_key, now.tls_key),
            (Field::ReadOnlyUser, was.read_only_user, now.read_only_user),
            (Field::AuthLevel, was.auth_level, now.auth_level),
            (Field::Region, was.region, now.region),
            (Field::Endpoint, was.endpoint, now.endpoint),
            (Field::Profile, was.profile, now.profile),
            (Field::AccessKeyId, was.access_key_id, now.access_key_id),
            (Field::Buckets, was.buckets, now.buckets),
            (Field::Timeout, was.timeout, now.timeout),
            (Field::Folder, was.folder, now.folder),
            (Field::SshHost, was.ssh.host, now.ssh.host),
            (Field::SshPort, was.ssh.port, now.ssh.port),
            (Field::SshUser, was.ssh.user, now.ssh.user),
            (
                Field::SshIdentity,
                was.ssh.identity_file,
                now.ssh.identity_file,
            ),
            (Field::ProxyHost, was.proxy.host, now.proxy.host),
            (Field::ProxyPort, was.proxy.port, now.proxy.port),
            (Field::ProxyUser, was.proxy.user, now.proxy.user),
        ] {
            let input = self.input(field).clone();
            if input.read(cx).value().trim() == was.trim() {
                input.update(cx, |s, cx| s.set_value(now, window, cx));
            }
        }
        if self.engine == self.loaded.engine {
            self.engine = loaded.engine;
            self.show_placeholders(window, cx);
        }
        if self.secret == was.secret {
            self.secret = now.secret;
        }
        if self.tls == was.tls {
            self.tls = now.tls;
        }
        if self.read_only == was.read_only {
            self.read_only = now.read_only;
        }
        if self.ssh_on == was.ssh.on {
            self.ssh_on = now.ssh.on;
        }
        if self.ssh_auth == was.ssh.auth {
            self.ssh_auth = now.ssh.auth;
        }
        if self.ssh_keepalive == was.ssh.keepalive {
            self.ssh_keepalive = now.ssh.keepalive;
        }
        if self.proxy_on == was.proxy.on {
            self.proxy_on = now.proxy.on;
        }
        if self.proxy_kind == was.proxy.kind {
            self.proxy_kind = now.proxy.kind;
        }
        for key in FLAG_FIELDS {
            if flag(&self.flags, key) == flag(&was.flags, key) {
                self.flags.insert(key, flag(&now.flags, key));
            }
        }
        if self.databases_choice == was.databases_choice && self.chosen == was.chosen {
            self.databases_choice = now.databases_choice;
            self.chosen = now.chosen;
        }
        if self.color == self.loaded.color {
            self.color = loaded.color;
        }
        if self.confirm_writes == self.loaded.confirm_writes {
            self.confirm_writes = loaded.confirm_writes;
        }
        self.loaded = loaded;
        cx.notify();
    }

    /// The folder paths offered under `conn-folder` for the text typed so far.
    pub fn suggestions(&self) -> &[FolderPath] {
        &self.suggestions
    }

    // Offers the existing folders that extend the typed text; nothing typed offers nothing,
    // so the list only appears while the user is choosing a folder.
    fn suggest(&mut self, cx: &mut Context<Self>) {
        let typed = self.folder.read(cx).value().trim().to_owned();
        self.suggestions = if typed.is_empty() {
            Vec::new()
        } else {
            self.folders
                .iter()
                .map(Folder::path)
                .filter(|f| f.as_str().starts_with(&typed) && f.as_str() != typed)
                .take(MAX_SUGGESTIONS)
                .cloned()
                .collect()
        };
        cx.notify();
    }

    // Asks for one file for `field`; a file inside the workspace folder is shown relative
    // to it, as `dbento.toml` resolves paths, and one outside stays absolute.
    fn pick_file(
        &mut self,
        field: Field,
        prompt: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let reply = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        let base = self.base_dir.clone();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = reply.await else {
                return;
            };
            let Some(file) = paths.into_iter().next() else {
                return;
            };
            let shown = base
                .and_then(|b| file.strip_prefix(b).ok().map(PathBuf::from))
                .unwrap_or(file);
            let _ = this.update_in(cx, |form, window, cx| {
                form.input(field).clone().update(cx, |s, cx| {
                    s.set_value(shown.to_string_lossy().into_owned(), window, cx)
                });
                // set_value emits no Change, so a picked file resets the answer here.
                form.touched(cx);
            });
        })
        .detach();
    }

    /// Whether Ask before writes shows ticked: the choice made, else whether the colour, or
    /// the typed folder's inherited one, is red.
    pub fn asks_before_writes(&self, cx: &App) -> bool {
        self.confirm_writes.unwrap_or_else(|| self.red_now(cx))
    }

    // Production as the form stands; a folder that does not parse inherits nothing.
    fn red_now(&self, cx: &App) -> bool {
        let folder = self
            .folder
            .read(cx)
            .value()
            .trim()
            .parse::<FolderPath>()
            .ok();
        let inherited = || folder.and_then(|p| inherited_color(&self.folders, &p));
        self.color.or_else(inherited) == Some(Color::Red)
    }

    /// The name the edited connection had when the form opened; None for a new one.
    pub fn previous(&self) -> Option<&str> {
        self.previous.as_deref()
    }

    /// The connection this form duplicates; None unless it opened as a copy.
    pub fn copied_from(&self) -> Option<&str> {
        self.copied_from.as_deref()
    }

    /// The input behind a text field.
    pub fn input(&self, field: Field) -> &Entity<InputState> {
        match field {
            Field::Name => &self.name,
            Field::Path => &self.path,
            Field::Host => &self.host,
            Field::Port => &self.port,
            Field::Uri => &self.uri,
            Field::Url => &self.url,
            Field::Namespace => &self.namespace,
            Field::Database => &self.database,
            Field::User => &self.user,
            Field::Password => &self.password,
            Field::EnvVar => &self.env_var,
            Field::TlsCa => &self.tls_ca,
            Field::TlsCert => &self.tls_cert,
            Field::TlsKey => &self.tls_key,
            Field::KeyPassphrase => &self.key_passphrase,
            Field::ReadOnlyUser => &self.read_only_user,
            Field::AuthLevel => &self.auth_level,
            Field::Region => &self.region,
            Field::Endpoint => &self.endpoint,
            Field::Profile => &self.profile,
            Field::AccessKeyId => &self.access_key_id,
            Field::Buckets => &self.buckets,
            Field::Timeout => &self.timeout,
            Field::Folder => &self.folder,
            Field::SshHost => &self.ssh_host,
            Field::SshPort => &self.ssh_port,
            Field::SshUser => &self.ssh_user,
            Field::SshIdentity => &self.ssh_identity,
            Field::SshPassword => &self.ssh_password,
            Field::SshKeyPassphrase => &self.ssh_key_passphrase,
            Field::ProxyHost => &self.proxy_host,
            Field::ProxyPort => &self.proxy_port,
            Field::ProxyUser => &self.proxy_user,
            Field::ProxyPassword => &self.proxy_password,
        }
    }

    /// The typed password, when non-empty and its row is shown. Never prefilled.
    pub fn password(&self, cx: &App) -> Option<Secret> {
        if self.secret_waits(cx) {
            return None;
        }
        let typed = self.password.read(cx).value();
        (!typed.is_empty()).then(|| Secret::new(typed.to_string()))
    }

    /// The typed client key passphrase, when non-empty and the engine takes a client key.
    /// Never prefilled.
    pub fn key_passphrase(&self, cx: &App) -> Option<Secret> {
        if !client_cert(self.engine) {
            return None;
        }
        let typed = self.key_passphrase.read(cx).value();
        (!typed.is_empty()).then(|| Secret::new(typed.to_string()))
    }

    /// The typed SSH password, when non-empty, SSH is ticked and the auth shows its row.
    /// Never prefilled.
    pub fn ssh_password(&self, cx: &App) -> Option<Secret> {
        let shown = shows_password(self.ssh_auth);
        self.ssh_secret(&self.ssh_password, shown, cx)
    }

    /// The typed SSH key passphrase, by the same rule as [`Self::ssh_password`].
    pub fn ssh_key_passphrase(&self, cx: &App) -> Option<Secret> {
        let shown = shows_passphrase(self.ssh_auth);
        self.ssh_secret(&self.ssh_key_passphrase, shown, cx)
    }

    fn ssh_secret(&self, input: &Entity<InputState>, row: bool, cx: &App) -> Option<Secret> {
        if !(self.ssh_open() && row) {
            return None;
        }
        let typed = input.read(cx).value();
        (!typed.is_empty()).then(|| Secret::new(typed.to_string()))
    }

    /// Replaces the shown hops, emptying their inputs; each new hop gets two fresh masked ones.
    pub fn set_jump_hosts(
        &mut self,
        hosts: JumpHosts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = match &hosts {
            JumpHosts::Hops(r) => r.hops.len(),
            JumpHosts::Loading | JumpHosts::Failed(_) => 0,
        };
        self.jump_secrets.clear(window, cx);
        let mut secrets = SecretInputs::default();
        self.jump_inputs = (0..count)
            .map(|_| JumpInputs {
                password: secrets.add("", window, cx),
                passphrase: secrets.add("only for an encrypted key", window, cx),
            })
            .collect();
        self.jump_secrets = secrets;
        // A typed hop secret changes the login Test tries, as the SSH password does.
        self._jump_changes = self
            .jump_inputs
            .iter()
            .flat_map(|h| [&h.password, &h.passphrase])
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, e: &InputEvent, _, cx| {
                    if matches!(e, InputEvent::Change) {
                        this.touched(cx);
                    }
                })
            })
            .collect();
        self.jump_hosts = hosts;
        cx.notify();
    }

    /// The jump hosts shown, or why none are.
    pub fn jump_hosts(&self) -> &JumpHosts {
        &self.jump_hosts
    }

    /// Hop `n`'s input (1-based), None past the list.
    pub fn jump_input(&self, n: usize, which: JumpSecret) -> Option<Entity<InputState>> {
        let hop = self.jump_inputs.get(n.checked_sub(1)?)?;
        Some(match which {
            JumpSecret::Password => hop.password.clone(),
            JumpSecret::KeyPassphrase => hop.passphrase.clone(),
        })
    }

    /// Each shown hop's login with what was typed (empty is None), in route order;
    /// empty when the SSH tick is off or no hops are shown.
    pub fn typed_jump_secrets(&self, cx: &App) -> Vec<crate::ssh::TypedHop> {
        let JumpHosts::Hops(route) = &self.jump_hosts else {
            return Vec::new();
        };
        if !self.ssh_open() {
            return Vec::new();
        }
        let typed = |input: &Entity<InputState>| {
            let value = input.read(cx).value();
            (!value.is_empty()).then(|| Secret::new(value.to_string()))
        };
        route
            .hops
            .iter()
            .zip(&self.jump_inputs)
            .map(|(login, h)| (login.clone(), typed(&h.password), typed(&h.passphrase)))
            .collect()
    }

    // Whether the SSH rows show: ticked, on an engine this build tunnels.
    fn ssh_open(&self) -> bool {
        self.ssh_on && takes_ssh(self.engine)
    }

    // What the SSH controls hold, untrimmed, as `ssh_spec` compares them with the loaded table.
    fn ssh_typed(&self, cx: &App) -> SshTyped {
        let text = |input: &Entity<InputState>| input.read(cx).value().to_string();
        SshTyped {
            on: self.ssh_on,
            host: text(&self.ssh_host),
            port: text(&self.ssh_port),
            user: text(&self.ssh_user),
            auth: self.ssh_auth,
            identity_file: text(&self.ssh_identity),
            keepalive: self.ssh_keepalive,
        }
    }

    /// The typed proxy password when non-empty and the tick is on. Never prefilled.
    pub fn proxy_password(&self, cx: &App) -> Option<Secret> {
        if !self.proxy_on {
            return None;
        }
        let typed = self.proxy_password.read(cx).value();
        (!typed.is_empty()).then(|| Secret::new(typed.to_string()))
    }

    /// Sets the "Connect through a proxy" tick, as a click on it does.
    pub fn set_proxy_on(&mut self, on: bool, cx: &mut Context<Self>) {
        self.proxy_on = on;
        self.touched(cx);
    }

    /// Sets the SOCKS5 / HTTP choice, as a click on its segment does.
    pub fn set_proxy_kind(&mut self, kind: ProxyKind, cx: &mut Context<Self>) {
        self.proxy_kind = kind;
        self.touched(cx);
    }

    // What the proxy controls hold, untrimmed, as `proxy_spec` compares them with the loaded table.
    fn proxy_typed(&self, cx: &App) -> ProxyTyped {
        let text = |input: &Entity<InputState>| input.read(cx).value().to_string();
        ProxyTyped {
            on: self.proxy_on,
            kind: self.proxy_kind,
            host: text(&self.proxy_host),
            port: text(&self.proxy_port),
            user: text(&self.proxy_user),
        }
    }

    /// The databases offered under `conn-database` for the text typed so far.
    pub fn database_suggestions(&self) -> &[String] {
        &self.database_suggestions
    }

    /// The Databases choice shown under Database.
    pub fn databases_choice(&self) -> DatabasesChoice {
        self.databases_choice
    }

    /// The databases ticked under Choose, in the order the list shows them.
    pub fn chosen_databases(&self) -> &[String] {
        &self.chosen
    }

    /// The rows of the Choose list: the last Test's databases in the server's order, then
    /// the stored and ticked names the server did not return.
    pub fn database_items(&self) -> Vec<String> {
        let stored = Shown::of(&self.loaded).chosen;
        let mut items = self.databases.clone();
        for name in stored.iter().chain(&self.chosen) {
            if !items.iter().any(|d| self.same_database(d, name)) {
                items.push(name.clone());
            }
        }
        items
    }

    // Whether two names are one database: SQL Server compares them ignoring case, so a stored
    // `Sales` is the server's `sales`.
    fn same_database(&self, a: &str, b: &str) -> bool {
        if self.engine == Engine::Mssql {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    }

    // Whether the Choose list's row `item` is ticked, by a name spelled either way on SQL Server.
    fn is_chosen(&self, item: &str) -> bool {
        self.chosen.iter().any(|d| self.same_database(d, item))
    }

    // A parent on Postgres lists its databases from the one it names, so picking All or Choose
    // with Database empty fills in `postgres`, in sight, rather than writing it at save.
    fn choose_databases(
        &mut self,
        choice: DatabasesChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.databases_choice = choice;
        let empty = self.database.read(cx).value().trim().is_empty();
        if choice != DatabasesChoice::Only && self.engine == Engine::Postgres && empty {
            self.database
                .update(cx, |s, cx| s.set_value(POSTGRES_DATABASE, window, cx));
            self.database_suggestions.retain(|d| d != POSTGRES_DATABASE);
            self.untested(cx);
        }
        cx.notify();
    }

    // Ticking keeps the list's order, so the file lists them as the dialog shows them.
    fn tick_database(&mut self, name: &str, on: bool, cx: &mut Context<Self>) {
        // A ticked name keeps the spelling it was stored with, so ticking another row never
        // rewrites it to the server's.
        let ticked = |item: &String| {
            let kept = self.chosen.iter().find(|d| self.same_database(d, item));
            match kept {
                Some(d) => Some(d.clone()),
                None => self.same_database(item, name).then(|| item.clone()),
            }
        };
        self.chosen = if on {
            // Two rows that are one database on SQL Server tick as one name.
            let mut chosen: Vec<String> = Vec::new();
            for name in self.database_items().iter().filter_map(ticked) {
                if !chosen.iter().any(|d| self.same_database(d, &name)) {
                    chosen.push(name);
                }
            }
            chosen
        } else {
            let unticked = |d: &String| self.same_database(d, name);
            self.chosen
                .iter()
                .filter(|d| !unticked(d))
                .cloned()
                .collect()
        };
        cx.notify();
    }

    /// Takes the databases a Test listed on the server and offers all but the one Database
    /// names: Postgres needs a database to test with, so the field is rarely empty here.
    /// An empty list offers none.
    pub fn set_databases(&mut self, databases: Vec<String>, cx: &mut Context<Self>) {
        self.databases = databases;
        let named = self.database.read(cx).value().trim().to_owned();
        self.database_suggestions = self
            .databases
            .iter()
            .filter(|d| **d != named)
            .cloned()
            .collect();
        cx.notify();
    }

    // While the user types in Database, offers the listed databases that extend the text;
    // a name typed in full offers nothing more for it.
    fn suggest_databases(&mut self, cx: &mut Context<Self>) {
        let typed = self.database.read(cx).value().trim().to_owned();
        self.database_suggestions = self
            .databases
            .iter()
            .filter(|d| d.starts_with(&typed) && **d != typed)
            .cloned()
            .collect();
        cx.notify();
    }

    // A picked database closes the list and, like typing it, drops the last Test answer: that
    // answer was for the database the form named then.
    fn database_picked(&mut self, cx: &mut Context<Self>) {
        self.database_suggestions.clear();
        self.untested(cx);
    }

    fn forget_databases(&mut self) {
        self.databases.clear();
        self.database_suggestions.clear();
    }

    // A change to what reaches the server or signs in: the listed databases may not be this
    // server's, so they go with the last Test answer.
    fn touched(&mut self, cx: &mut Context<Self>) {
        self.forget_databases();
        self.untested(cx);
    }

    // A change drops the last Test answer and any inline error, except the stale-file one,
    // which only Reload resolves.
    fn untested(&mut self, cx: &mut Context<Self>) {
        self.test = TestState::Idle;
        self.url_error = None;
        if !self.stale {
            self.error = None;
            self.error_at = None;
        }
        cx.emit(ConnectionFormEvent::Edited);
        cx.notify();
    }

    /// Shows or hides the pin note; set by the shell, which knows the saved target.
    pub fn set_pin_moved(&mut self, moved: bool, cx: &mut Context<Self>) {
        if self.pin_moved != moved {
            self.pin_moved = moved;
            cx.notify();
        }
    }

    /// Shows a Test connection state under the fields.
    pub fn set_test(&mut self, state: TestState, cx: &mut Context<Self>) {
        self.test = state;
        cx.notify();
    }

    /// Where Test connection stands.
    pub fn test_state(&self) -> &TestState {
        &self.test
    }

    /// Whether closing the form now would lose something the user typed: a secret, a new
    /// name, a field Save cannot read, or any key that differs from the loaded connection.
    pub fn unsaved(&self, cx: &App) -> bool {
        let typed = self.secrets.any_typed(cx) || self.jump_secrets.any_typed(cx);
        let renamed = self.name.read(cx).value().trim() != self.first_name;
        typed
            || renamed
            || self
                .spec(cx, true)
                .map_or(true, |(_, spec)| spec != self.loaded)
    }

    /// The engine currently chosen.
    pub fn engine(&self) -> Engine {
        self.engine
    }

    /// The name and the loaded spec with only the controls the user changed applied, checked
    /// as Save writes it.
    pub fn edit(&self, cx: &App) -> Result<(String, ConnectionSpec), String> {
        self.checked_edit(cx).map_err(|r| r.says)
    }

    /// As [`Self::edit`], with the control a refusal is about.
    pub(crate) fn checked_edit(&self, cx: &App) -> Result<(String, ConnectionSpec), Refusal> {
        if self.name.read(cx).value().trim().is_empty() {
            return Err(Refusal {
                at: Some(ErrorAt::Field(Field::Name)),
                says: "Enter a name".into(),
            });
        }
        self.spec(cx, true)
    }

    /// As [`Self::edit`] for Test, which connects the connection itself: which databases become
    /// children doesn't change that, and a Test is how the Choose list fills, so the Databases
    /// checks wait for Save and the spec carries no `databases`. A Test needs no name, so the
    /// name may be empty.
    pub fn test_edit(&self, cx: &App) -> Result<(String, ConnectionSpec), String> {
        self.spec(cx, false).map_err(|r| r.says)
    }

    fn spec(&self, cx: &App, saving: bool) -> Result<(String, ConnectionSpec), Refusal> {
        let text = |field: Field| self.input(field).read(cx).value().trim().to_owned();
        let at = |field: Field| {
            move |says: String| Refusal {
                at: Some(ErrorAt::Field(field)),
                says,
            }
        };
        let name = text(Field::Name);
        // Compare each control with what the loaded spec showed, so an untouched control never
        // writes a key: a default stays absent and a value keeps its spelling in the file.
        let mut spec = self.loaded.clone();
        if spec.engine != self.engine {
            spec.engine = self.engine;
            clear_other_engine(&mut spec);
        }
        let shown = Shown::of(&spec);
        // Inputs are read trimmed, so the loaded value is too: untouched padding is no change.
        let changed = |field: Field, was: &str| {
            let now = text(field);
            (now != was.trim()).then(|| (!now.is_empty()).then_some(now))
        };
        // Typed text passes no paste check. The file would show a password in it, and a Test
        // would send it to a name server as the host.
        let no_login = |field: Field, typed: &str| match read_pasted_connection(
            typed,
            self.engine,
            paste_into(field),
        ) {
            Some(_) => Err(at(field)(login_in(field).to_owned())),
            None => Ok(()),
        };
        for f in descriptor_fields(self.engine) {
            match f.kind {
                FieldKind::Port { .. } => {
                    if let Some(v) = changed(Field::Port, &shown.port) {
                        spec.port = v
                            .map(|p| parse_port(&p))
                            .transpose()
                            .map_err(at(Field::Port))?;
                    }
                }
                // An AWS secret only pairs with an access key; without one the environment
                // supplies every credential, so whatever the hidden rows held is not written.
                FieldKind::Secret if self.secret_waits(cx) => spec.secret = None,
                FieldKind::Secret => {
                    let env = text(Field::EnvVar);
                    let secret = self.secret_choice();
                    if secret != shown.secret
                        || (secret == SecretChoice::Env && env != shown.env_var.trim())
                    {
                        spec.secret = Some(match secret {
                            SecretChoice::Keychain => SecretSource::Keychain,
                            SecretChoice::None => SecretSource::None,
                            SecretChoice::Env if env.is_empty() => {
                                return Err(at(Field::EnvVar)(
                                    "Enter an environment variable name".into(),
                                ));
                            }
                            // Only a newly typed name is checked; the message leaves out
                            // what was typed, since a pasted password can land here.
                            SecretChoice::Env if !dbento_core::is_env_secret_name(&env) => {
                                return Err(at(Field::EnvVar)(
                                    "Use a variable named DBENTO_SECRET_..., such as DBENTO_SECRET_SHOP"
                                        .into(),
                                ));
                            }
                            SecretChoice::Env => SecretSource::Env(env),
                        });
                    }
                }
                FieldKind::Tls => {
                    let pairs = if client_cert(self.engine) { 3 } else { 1 };
                    for (field, was, key) in [
                        (Field::TlsCa, &shown.tls_ca, &mut spec.tls_ca),
                        (Field::TlsCert, &shown.tls_cert, &mut spec.tls_cert),
                        (Field::TlsKey, &shown.tls_key, &mut spec.tls_key),
                    ]
                    .into_iter()
                    .take(pairs)
                    {
                        if let Some(v) = changed(field, was) {
                            *key = v;
                        }
                    }
                    if self.tls != shown.tls {
                        spec.tls = match self.tls {
                            TlsChoice::Default => None,
                            TlsChoice::Verify => Some(TlsMode::Verify),
                            TlsChoice::Off => Some(TlsMode::Off),
                        };
                    }
                }
                FieldKind::Databases if !saving => spec.databases = None,
                FieldKind::Databases => {
                    let now = self.databases_value().map_err(|says| Refusal {
                        at: Some(ErrorAt::Databases),
                        says,
                    })?;
                    if now != spec.databases {
                        spec.databases = now;
                    }
                    if self.databases_choice != DatabasesChoice::Only
                        && self.engine == Engine::Postgres
                        && text(Field::Database).is_empty()
                    {
                        return Err(at(Field::Database)(format!(
                            "Enter a database to list the others from, such as {POSTGRES_DATABASE}"
                        )));
                    }
                }
                // Each flag writes its own key: ticked writes true, unticked drops the key.
                FieldKind::Flag => {
                    let now = flag(&self.flags, f.key);
                    if now != flag(&shown.flags, f.key) {
                        let Some(slot) = flag_slot(&mut spec, f.key) else {
                            continue;
                        };
                        *slot = now.then_some(true);
                    }
                }
                // A names list reads comma or space separated; an empty one drops the key.
                FieldKind::Names => {
                    let Some((field, _)) = field_of(f.key) else {
                        continue;
                    };
                    let now = text(field);
                    if field == Field::Buckets && now != shown.buckets.trim() {
                        spec.buckets = names(&now);
                    }
                }
                FieldKind::Text | FieldKind::Path | FieldKind::Uri | _ => {
                    let Some((field, _)) = field_of(f.key) else {
                        continue;
                    };
                    if field == Field::AuthLevel {
                        if let Some(v) = changed(field, &shown.auth_level) {
                            spec.auth_level = v
                                .map(|t| parse_auth_level(&t))
                                .transpose()
                                .map_err(at(Field::AuthLevel))?;
                        }
                        continue;
                    }
                    let (was, key) = match field {
                        Field::Path => (&shown.path, &mut spec.path),
                        Field::Host => (&shown.host, &mut spec.host),
                        Field::Uri => (&shown.uri, &mut spec.uri),
                        Field::Url => (&shown.url, &mut spec.url),
                        Field::TlsCa => (&shown.tls_ca, &mut spec.tls_ca),
                        Field::Namespace => (&shown.namespace, &mut spec.namespace),
                        Field::Database => (&shown.database, &mut spec.database),
                        Field::User => (&shown.user, &mut spec.user),
                        Field::ReadOnlyUser => (&shown.read_only_user, &mut spec.read_only_user),
                        Field::Region => (&shown.region, &mut spec.region),
                        Field::Endpoint => (&shown.endpoint, &mut spec.endpoint),
                        Field::Profile => (&shown.profile, &mut spec.profile),
                        Field::AccessKeyId => (&shown.access_key_id, &mut spec.access_key_id),
                        Field::Name
                        | Field::Buckets
                        | Field::Port
                        | Field::Password
                        | Field::EnvVar
                        | Field::TlsCert
                        | Field::TlsKey
                        | Field::KeyPassphrase
                        | Field::AuthLevel
                        | Field::Timeout
                        | Field::Folder
                        | Field::SshHost
                        | Field::SshPort
                        | Field::SshUser
                        | Field::SshIdentity
                        | Field::SshPassword
                        | Field::SshKeyPassphrase
                        | Field::ProxyHost
                        | Field::ProxyPort
                        | Field::ProxyUser
                        | Field::ProxyPassword => continue,
                    };
                    if let Some(v) = changed(field, was) {
                        if matches!(field, Field::Host | Field::Path | Field::Endpoint)
                            && let Some(typed) = &v
                        {
                            no_login(field, typed)?;
                        }
                        *key = v;
                    }
                }
            }
        }
        if takes_ssh(self.engine) {
            spec.ssh = ssh_spec(self.loaded.ssh.as_ref(), &self.ssh_typed(cx))
                .map_err(|(f, says)| at(ssh_field(f))(says))?;
            let was = self.loaded.ssh.as_ref().map(|s| s.host.trim());
            if let Some(ssh) = &spec.ssh
                && was != Some(ssh.host.trim())
            {
                no_login(Field::SshHost, &ssh.host)?;
            }
        }
        // Every engine carries the table; the loader refuses it where no proxy applies.
        spec.proxy = proxy_spec(self.loaded.proxy.as_ref(), &self.proxy_typed(cx))
            .map_err(|(f, says)| at(proxy_field(f))(says))?;
        let was = self.loaded.proxy.as_ref().map(|p| p.host.trim());
        if let Some(proxy) = &spec.proxy
            && was != Some(proxy.host.trim())
        {
            no_login(Field::ProxyHost, &proxy.host)?;
        }
        // A proxy password is keyed by the proxy login, so without a user it has nowhere to go.
        let no_user = spec.proxy.as_ref().is_some_and(|p| p.user.is_none());
        if no_user && self.proxy_password(cx).is_some() {
            return Err(at(Field::ProxyUser)(PROXY_USER_NEEDED.to_owned()));
        }
        if self.read_only != shown.read_only {
            spec.read_only = Some(self.read_only);
        }
        if let Some(v) = changed(Field::Timeout, &shown.timeout) {
            spec.statement_timeout = v;
        }
        if self.color != spec.color {
            spec.color = self.color;
        }
        spec.confirm_writes = self.confirm_writes;
        if let Some(v) = changed(Field::Folder, &shown.folder) {
            spec.folder = v
                .map(|f| f.parse::<FolderPath>())
                .transpose()
                .map_err(|e| at(Field::Folder)(e.to_string()))?;
        }
        Ok((name, spec))
    }

    // The `databases` value the Databases controls stand for; a list the workspace would refuse
    // is refused here, with what to change.
    fn databases_value(&self) -> Result<Option<Databases>, String> {
        Ok(match self.databases_choice {
            DatabasesChoice::Only => None,
            DatabasesChoice::All => Some(Databases::All),
            DatabasesChoice::Choose => {
                if self.chosen.is_empty() {
                    return Err(
                        "Tick at least one database, or pick another Databases option".into(),
                    );
                }
                if let Some(bad) = self.chosen.iter().find(|d| !valid_database_name(d)) {
                    return Err(format!("{bad} can't be a connection name; untick it"));
                }
                if self.engine == Engine::Mssql {
                    for (i, name) in self.chosen.iter().enumerate() {
                        if let Some(same) = self.chosen[..i]
                            .iter()
                            .find(|d| d.eq_ignore_ascii_case(name))
                        {
                            return Err(format!(
                                "{same} and {name} are one database on SQL Server; untick one"
                            ));
                        }
                    }
                }
                Some(Databases::Listed(self.chosen.clone()))
            }
        })
    }

    /// Shows `error` over the footer; `stale` adds the Reload button for a file changed since load.
    pub fn set_error(&mut self, error: Option<String>, stale: bool, cx: &mut Context<Self>) {
        self.set_error_at(None, error, stale, cx);
    }

    /// As [`Self::set_error`], with the error under the control `at` names and marking it.
    pub(crate) fn set_error_at(
        &mut self,
        at: Option<ErrorAt>,
        error: Option<String>,
        stale: bool,
        cx: &mut Context<Self>,
    ) {
        self.error_at = error.is_some().then_some(at).flatten();
        if self.error_at.is_some() {
            self.url_error = None;
        }
        self.error_room = at.zip(error.clone());
        self.error = error;
        self.stale = stale;
        cx.notify();
    }

    /// The error line's text, if any.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The field the error line sits under and marks, if it is about one.
    pub fn error_field(&self) -> Option<Field> {
        match self.error_at? {
            ErrorAt::Field(field) => Some(field),
            ErrorAt::Databases => None,
        }
    }

    /// Switching engine empties the fields only the other engine has, so the result validates;
    /// switching back to the loaded engine shows its loaded values again.
    fn set_engine(&mut self, engine: Engine, window: &mut Window, cx: &mut Context<Self>) {
        if engine == self.engine {
            return;
        }
        let old = std::mem::replace(&mut self.engine, engine);
        self.error_room = None;
        self.show_placeholders(window, cx);
        // The TLS rows both engines show own the passphrase, but this engine has no row for it.
        if !client_cert(engine) {
            self.write(Field::KeyPassphrase, "", window, cx);
        }
        let (was, now) = (descriptor_fields(old), descriptor_fields(engine));
        let port_default = |fields: &[FormField]| {
            fields.iter().find_map(|f| match f.kind {
                FieldKind::Port { default } => Some(default.to_string()),
                FieldKind::Text
                | FieldKind::Path
                | FieldKind::Secret
                | FieldKind::Tls
                | FieldKind::Uri
                | FieldKind::Flag
                | FieldKind::Databases
                | FieldKind::Names
                | _ => None,
            })
        };
        if engine == self.loaded.engine {
            // Back on the loaded engine, only what the engine left behind had cleared returns;
            // a key both engines show keeps what was typed while away.
            let shown = Shown::of(&self.loaded);
            let had = |key: &str| was.iter().any(|f| f.key == key);
            let mut back: Vec<Field> = now
                .iter()
                .filter(|f| !had(f.key))
                .flat_map(fields_owned)
                .collect();
            if self.port.read(cx).value().trim().is_empty()
                && port_default(&now).is_some_and(|p| shown.port.trim() == p)
            {
                back.push(Field::Port);
            }
            for field in back {
                let value = shown.value(field);
                self.input(field)
                    .clone()
                    .update(cx, |s, cx| s.set_value(value, window, cx));
            }
            if !was.iter().any(|f| f.kind == FieldKind::Secret) {
                self.secret = shown.secret;
            }
            if !was.iter().any(|f| f.kind == FieldKind::Tls) {
                self.tls = shown.tls;
            }
            for key in FLAG_FIELDS.into_iter().filter(|k| !had(k)) {
                self.flags.insert(key, flag(&shown.flags, key));
            }
            if !had("databases") {
                self.databases_choice = shown.databases_choice;
                self.chosen = shown.chosen;
            }
            cx.notify();
            return;
        }
        // Keys both engines show keep their text; a port left at the old default would
        // otherwise pin the new engine to the wrong one, so it clears too.
        let has = |key: &str| now.iter().any(|f| f.key == key);
        let mut leaving: Vec<Field> = was
            .iter()
            .filter(|f| !has(f.key))
            .flat_map(fields_owned)
            .collect();
        if port_default(&was).is_some_and(|p| self.port.read(cx).value().trim() == p) {
            leaving.push(Field::Port);
        }
        for field in leaving {
            self.input(field)
                .clone()
                .update(cx, |s, cx| s.set_value("", window, cx));
        }
        if !now.iter().any(|f| f.kind == FieldKind::Secret) {
            self.secret = SecretChoice::Keychain;
        }
        if !now.iter().any(|f| f.kind == FieldKind::Tls) {
            self.tls = TlsChoice::Default;
        }
        for key in FLAG_FIELDS.into_iter().filter(|k| !has(k)) {
            self.flags.insert(key, false);
        }
        if !has("databases") {
            self.databases_choice = DatabasesChoice::Only;
            self.chosen.clear();
        }
        cx.notify();
    }

    /// Fills the controls from a connection URL; a refused one changes nothing and shows why.
    pub fn fill_from_url(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let read = read_pasted_connection(text, self.engine, PasteInto::Server);
        self.fill_from(read.unwrap_or(Err(ConnectionUrlError::NotAUrl)), window, cx);
    }

    fn fill_from(
        &mut self,
        read: Result<UrlConnection, ConnectionUrlError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = match read {
            Ok(url) => url,
            Err(why) => {
                // The newest refusal is the one to read; an error about no field stays.
                if self.error_at.is_some() {
                    self.error = None;
                    self.error_at = None;
                }
                self.url_error = Some(why.to_string());
                cx.notify();
                return;
            }
        };
        let before = self.before_url(cx);
        self.url_fills.push(before);
        self.set_engine(url.spec.engine, window, cx);

        // A part the URL lacks is emptied, so an old user or password never meets a new host.
        let shown = Shown::of(&url.spec);
        for field in [
            Field::Path,
            Field::Host,
            Field::Port,
            Field::Uri,
            Field::Url,
            Field::Database,
            Field::User,
        ] {
            self.write(field, shown.value(field), window, cx);
        }
        let password = url.password.as_ref().map_or("", Secret::expose);
        self.write(Field::Password, password, window, cx);
        if url.password.is_some() {
            self.secret = SecretChoice::Keychain;
        }
        if let Some(name) = &url.suggested_name
            && self.name.read(cx).value().trim().is_empty()
        {
            self.write(Field::Name, name.clone(), window, cx);
        }
        self.read_only |= shown.read_only;

        // Files the URL does not name stay, in sight. A new pair has a passphrase of its own.
        if url.spec.tls_ca.is_some() {
            self.write(Field::TlsCa, shown.tls_ca.clone(), window, cx);
        }
        if url.spec.tls_cert.is_some() {
            self.write(Field::TlsCert, shown.tls_cert.clone(), window, cx);
            self.write(Field::TlsKey, shown.tls_key.clone(), window, cx);
            self.write(Field::KeyPassphrase, "", window, cx);
        }
        let mut notes: Vec<String> = url.notes.iter().map(UrlNote::to_string).collect();
        if descriptor_fields(self.engine)
            .iter()
            .any(|f| f.kind == FieldKind::Tls)
        {
            let optional = url.notes.iter().any(|note| {
                matches!(
                    note,
                    UrlNote::TlsOptional { .. } | UrlNote::TlsStricter { .. }
                )
            });
            if url.spec.tls.is_some() || optional {
                self.tls = shown.tls;
            } else if self.tls == TlsChoice::Off {
                // Plaintext was chosen for the old server, so a silent URL does not inherit it.
                self.tls = TlsChoice::Default;
                notes.push(TLS_BACK_TO_DEFAULT.to_owned());
            }
            let verifies = match self.tls {
                TlsChoice::Verify => true,
                TlsChoice::Default => !url.on_this_machine(),
                TlsChoice::Off => false,
            };
            if client_cert(self.engine) && !verifies {
                notes.extend(self.drop_client_files(window, cx));
            }
        }
        self.url_notes = notes;
        // `set_value` emits no Change, so the last Test answer is dropped here, once.
        self.touched(cx);
    }

    // The loader refuses a client certificate without verified TLS. The note is for a pair
    // that was really there.
    fn drop_client_files(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<String> {
        let held = [Field::TlsCert, Field::TlsKey]
            .into_iter()
            .any(|field| !self.input(field).read(cx).value().trim().is_empty());
        for field in [Field::TlsCert, Field::TlsKey, Field::KeyPassphrase] {
            self.write(field, "", window, cx);
        }
        held.then(|| UrlNote::ClientFilesDropped.to_string())
    }

    fn before_url(&self, cx: &App) -> BeforeUrl {
        let text = |field| Secret::new(self.input(field).read(cx).value().to_string());
        BeforeUrl {
            texts: URL_FIELDS.map(|field| (field, text(field))).into(),
            engine: self.engine,
            secret: self.secret,
            tls: self.tls,
            read_only: self.read_only,
            flags: self.flags.clone(),
            databases_choice: self.databases_choice,
            chosen: self.chosen.clone(),
            notes: self.url_notes.clone(),
        }
    }

    /// Puts back what the last fill changed, later edits to those controls included.
    pub fn undo_url_fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(before) = self.url_fills.pop() else {
            return;
        };
        // Not `set_engine`, which would empty or reload fields that are written back below.
        if self.engine != before.engine {
            self.engine = before.engine;
            self.error_room = None;
            self.show_placeholders(window, cx);
        }
        for (field, text) in &before.texts {
            self.write(*field, text.expose(), window, cx);
        }
        self.secret = before.secret;
        self.tls = before.tls;
        self.read_only = before.read_only;
        self.flags = before.flags;
        self.databases_choice = before.databases_choice;
        self.chosen = before.chosen;
        self.url_notes = before.notes;
        self.touched(cx);
    }

    /// Whether a fill can be undone.
    pub fn filled_from_url(&self) -> bool {
        !self.url_fills.is_empty()
    }

    /// The sentences about the fill in effect.
    pub fn url_notes(&self) -> &[String] {
        &self.url_notes
    }

    /// Why the last pasted text was refused; None after an edit.
    pub fn url_error(&self) -> Option<&str> {
        self.url_error.as_deref()
    }

    /// Empties every masked input, jump hosts included, and drops the URL fills, so no typed
    /// secret outlives the dialog.
    pub(crate) fn forget_secrets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.secrets.clear(window, cx);
        self.jump_secrets.clear(window, cx);
        self.forget_url_fills();
    }

    // Drops every snapshot, note and error; a snapshot holds the secrets typed before a fill.
    fn forget_url_fills(&mut self) {
        self.url_fills.clear();
        self.url_notes.clear();
        self.url_error = None;
    }

    // Sets an input's text; its own undo history goes with it, so Ctrl+Z reveals no old text.
    // The password is masked again, since an eye opened for another one must not show it.
    fn write(
        &self,
        field: Field,
        text: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = text.into();
        self.input(field).clone().update(cx, |s, cx| {
            s.set_value(text, window, cx);
            if field == Field::Password {
                s.set_masked(true, window, cx);
            }
        });
    }

    fn row(label: &'static str, control: impl IntoElement, cx: &App) -> AnyElement {
        h_flex()
            .gap_3()
            .min_h(px(32.))
            .child(
                div()
                    .w(px(LABEL_WIDTH))
                    .flex_none()
                    .text_sm()
                    .text_color(theme::dim(cx))
                    .child(label),
            )
            .child(div().flex_1().min_w_0().child(control))
            .into_any_element()
    }

    fn text_row(
        &self,
        label: &'static str,
        id: &'static str,
        field: Field,
        cx: &Context<Self>,
    ) -> AnyElement {
        let input = Self::styled(Input::new(self.input(field)), field != Field::Name, cx);
        let input = Self::guards_paste(self.marked(input, field, cx), field, cx);
        let input = if self.secrets.holds(self.input(field)) {
            input.mask_toggle()
        } else {
            input
        };
        Self::row(label, div().id(id).test_support().child(input), cx)
    }

    // A connection pasted into a field that names the server or the file fills the form instead.
    // A refused one stays out of the field too, since it may hold a password that would then be
    // in sight. The SSH, proxy and endpoint fields name another server, so there it fills nothing.
    fn guards_paste(input: Input, field: Field, cx: &Context<Self>) -> Input {
        let fills = matches!(field, Field::Host | Field::Uri | Field::Url | Field::Path);
        if !(fills || matches!(field, Field::SshHost | Field::ProxyHost | Field::Endpoint)) {
            return input;
        }
        let into = paste_into(field);
        let form = cx.weak_entity();
        input.on_paste(move |item, window, cx| {
            let text = item.text().unwrap_or_default();
            let kept_out = form.update(cx, |form, cx| {
                let Some(read) = read_pasted_connection(&text, form.engine, into) else {
                    return false;
                };
                if fills {
                    form.fill_from(read, window, cx);
                } else {
                    let at = Some(ErrorAt::Field(field));
                    form.set_error_at(at, Some(PASTE_LEFT_OUT.to_owned()), false, cx);
                }
                true
            });
            kept_out.unwrap_or(true)
        })
    }

    // The Paste URL button with its help and, below, what the last paste did. The button comes
    // first, so it stays under the pointer when those lines come and go.
    fn url_rows(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let paste = ui::secondary(Button::new("conn-paste-url"))
            .small()
            .label("Paste URL")
            .on_click(cx.listener(|this, _, window, cx| {
                let copied = cx.read_from_clipboard().and_then(|item| item.text());
                this.fill_from_url(&copied.unwrap_or_default(), window, cx);
            }));
        let help = Self::dim_line(
            "conn-paste-url-help".into(),
            "Fills the form from a copied connection URL.".into(),
            cx,
        );
        let line = h_flex().flex_wrap().gap_2().child(paste).child(help);
        let mut rows = vec![Self::row("URL", line, cx)];
        let refused = self.url_error.clone().map(|says| {
            div()
                .id("conn-url-error")
                .aria_label(SharedString::from(says.clone()))
                .test_support()
                .flex_1()
                .min_w_0()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(says)
        });
        let below = h_flex().gap_2().pl(px(LABEL_WIDTH + 12.));
        // A refused paste changed nothing, so an earlier fill can still be undone beside it.
        if self.filled_from_url() {
            let undo = ui::secondary(Button::new("conn-url-undo"))
                .small()
                .label("Undo")
                .on_click(cx.listener(|this, _, window, cx| this.undo_url_fill(window, cx)));
            let line = match refused {
                Some(refused) => below.child(refused),
                None => {
                    let says = "Filled from the URL.".into();
                    let says = Self::dim_line("conn-url-filled".into(), says, cx);
                    below.child(says.flex_1().min_w_0())
                }
            };
            rows.push(line.child(undo).into_any_element());
        } else if let Some(refused) = refused {
            rows.push(below.child(refused).into_any_element());
        }
        // Below a refusal they would read as being about the refused text.
        if self.url_error.is_none() && !self.url_notes.is_empty() {
            let lines = self.url_notes.iter().enumerate().map(|(ix, says)| {
                Self::dim_line(("conn-url-note", ix).into(), says.clone().into(), cx)
            });
            let block = v_flex()
                .id("conn-url-notes")
                .aria_label(SharedString::from(self.url_notes.join(" ")))
                .test_support()
                .gap_1()
                .pl(px(LABEL_WIDTH + 12.))
                .children(lines);
            rows.push(block.into_any_element());
        }
        rows
    }

    // A path field with a picker button after it, the button's id being the field's plus `-pick`.
    fn file_row(
        &self,
        label: &'static str,
        id: &'static str,
        field: Field,
        prompt: &'static str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pick = Button::new(SharedString::from(format!("{id}-pick")))
            .small()
            .ghost()
            .icon(Icons::FolderOpen)
            .tooltip("Choose file")
            .on_click(
                cx.listener(move |this, _, window, cx| this.pick_file(field, prompt, window, cx)),
            );
        let input = Self::styled(Input::new(self.input(field)), true, cx);
        let input = Self::guards_paste(self.marked(input, field, cx), field, cx);
        let file = h_flex()
            .gap_1()
            .child(div().id(id).test_support().flex_1().min_w_0().child(input))
            .child(pick);
        Self::row(label, file, cx)
    }

    // A field and a port share one row: the field fills it and the port, at most five digits,
    // keeps a fixed 96 px box after its own label.
    fn host_port_row(
        &self,
        label: &'static str,
        (id, field): (&'static str, Field),
        (port_id, port_field): (&'static str, Field),
        cx: &Context<Self>,
    ) -> AnyElement {
        let host = self.marked(
            Self::styled(Input::new(self.input(field)), true, cx),
            field,
            cx,
        );
        let host = Self::guards_paste(host, field, cx);
        let port = Self::styled(Input::new(self.input(port_field)), true, cx).w(px(PORT_WIDTH));
        let port = self.marked(port, port_field, cx);
        let line = h_flex()
            .gap_3()
            .child(div().id(id).test_support().flex_1().min_w_0().child(host))
            .child(
                div()
                    .flex_none()
                    .text_sm()
                    .text_color(theme::dim(cx))
                    .child("Port"),
            )
            .child(
                div()
                    .id(port_id)
                    .test_support()
                    .flex_none()
                    .w(px(PORT_WIDTH))
                    .child(port),
            );
        Self::row(label, line, cx)
    }

    // A masked secret row over an input the form holds outside `Field`, as hop secrets are.
    fn secret_row(
        label: &'static str,
        id: SharedString,
        input: &Entity<InputState>,
        cx: &App,
    ) -> AnyElement {
        let input = Self::styled(Input::new(input), true, cx).mask_toggle();
        Self::row(label, div().id(id).test_support().child(input), cx)
    }

    // The saved route's ProxyCommand as one read-only line, then its hops, each by login with
    // its two secret rows; or one dim line saying why the route did not resolve. Nothing while
    // loading or for a direct route.
    fn jump_rows(&self, cx: &App) -> Vec<AnyElement> {
        let route = match &self.jump_hosts {
            JumpHosts::Loading => return Vec::new(),
            JumpHosts::Failed(why) => {
                let says = SharedString::from(format!("The SSH route cannot be shown: {why}"));
                let line = div()
                    .id("conn-jump-error")
                    .aria_label(says.clone())
                    .test_support()
                    .pl(px(LABEL_WIDTH + 12.))
                    .text_xs()
                    .text_color(theme::dim(cx))
                    .child(says);
                return vec![line.into_any_element()];
            }
            JumpHosts::Hops(route) => route,
        };
        let mut rows = Vec::new();
        if let Some(command) = &route.proxy_command {
            // One truncated line keeps the row's height; hovering shows the whole command. The
            // app's own tooltips hide under a dialog, so this one is the kit's.
            let command = SharedString::from(command.clone());
            let tip = command.clone();
            let line = div()
                .id("conn-proxy-command")
                .aria_label(command.clone())
                .test_support()
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(theme::dim(cx))
                .child(command)
                .tooltip(move |window, cx| {
                    let tip = tip.clone();
                    Tooltip::element(move |_, _| {
                        div()
                            .id("conn-proxy-command-tip")
                            .aria_label(tip.clone())
                            .test_support()
                            .max_w(px(344.))
                            .child(tip.clone())
                    })
                    .max_w(px(360.))
                    .build(window, cx)
                });
            rows.push(Self::row("Proxy command", line, cx));
        }
        if route.hops.is_empty() {
            return rows;
        }
        let heading = div()
            .text_sm()
            .text_color(theme::dim(cx))
            .child("Jump hosts");
        let mut section = v_flex()
            .id("conn-jump-hosts")
            .aria_label("Jump hosts")
            .test_support()
            .gap_2()
            .child(heading);
        for (n, (login, h)) in (1..).zip(route.hops.iter().zip(&self.jump_inputs)) {
            let login = SharedString::from(login.clone());
            let name = div()
                .id(SharedString::from(format!("conn-jump-{n}-login")))
                .aria_label(login.clone())
                .test_support()
                .text_sm()
                .child(login);
            let pw = SharedString::from(format!("conn-jump-{n}-password"));
            let pp = SharedString::from(format!("conn-jump-{n}-key-passphrase"));
            section = section
                .child(Self::row("Jump host", name, cx))
                .child(Self::secret_row("Password", pw, &h.password, cx))
                .child(Self::secret_row("Key passphrase", pp, &h.passphrase, cx));
        }
        rows.push(section.into_any_element());
        rows
    }

    // A dim line under a row, aligned with the controls, as the notes are.
    fn help_line(id: SharedString, says: &'static str, cx: &App) -> AnyElement {
        Self::dim_line(id.into(), says.into(), cx)
            .pl(px(LABEL_WIDTH + 12.))
            .into_any_element()
    }

    fn dim_line(id: ElementId, says: SharedString, cx: &App) -> impl IntoElement + Styled + use<> {
        div()
            .id(id)
            .aria_label(says.clone())
            .test_support()
            .text_xs()
            .text_color(theme::dim(cx))
            .child(says)
    }

    // A parent lists its databases through Database, so in All or Choose its help says so
    // instead of reading as a duplicate of the Databases row.
    fn field_help(&self, f: &FormField) -> Option<&'static str> {
        if f.key != "database" || self.databases_choice == DatabasesChoice::Only {
            return f.help;
        }
        match self.engine {
            Engine::Postgres => Some(PG_PARENT_DATABASE_HELP),
            Engine::Mssql => Some(MSSQL_PARENT_DATABASE_HELP),
            Engine::Sqlite
            | Engine::Mysql
            | Engine::Duckdb
            | Engine::Mongodb
            | Engine::Surrealdb
            | Engine::Redis
            | Engine::Dynamodb
            | Engine::S3
            | Engine::Libsql => f.help,
        }
    }

    // The field an error is about takes the danger border the kit gives an invalid control.
    fn marked(&self, input: Input, field: Field, cx: &App) -> Input {
        if self.error_at == Some(ErrorAt::Field(field)) {
            input.border_color(cx.theme().danger)
        } else {
            input
        }
    }

    // The error line, when the error is about `at`: under that control and aligned with it,
    // or below the form for an error about none, where a stale file also offers Reload. A
    // cleared error about `at` keeps its line as invisible text, the same height, unnamed.
    fn error_line(&self, at: Option<ErrorAt>, cx: &mut Context<Self>) -> Option<AnyElement> {
        let line = if let Some(says) = self.error.clone().filter(|_| self.error_at == at) {
            div()
                .id("conn-error")
                .aria_label(SharedString::from(says.clone()))
                .test_support()
                .flex_1()
                .min_w_0()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(says)
                .into_any_element()
        } else {
            let (_, said) = self
                .error_room
                .clone()
                .filter(|(room, _)| Some(*room) == at)?;
            div()
                .flex_1()
                .min_w_0()
                .text_sm()
                .text_color(gpui_kit::transparent_black())
                .child(said)
                .into_any_element()
        };
        let row = h_flex()
            .gap_2()
            .when(at.is_some(), |row| row.pl(px(LABEL_WIDTH + 12.)))
            .when(at.is_none(), |row| row.items_start())
            .child(line)
            .when(at.is_none() && self.stale, |row| {
                row.child(
                    ui::secondary(Button::new("conn-reload"))
                        .small()
                        .label("Reload")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(ConnectionFormEvent::Reload))),
                )
            });
        Some(row.into_any_element())
    }

    // True while a DynamoDB or S3 form has no access key ID, so the secret rows give way to a hint.
    fn secret_waits(&self, cx: &App) -> bool {
        matches!(self.engine, Engine::Dynamodb | Engine::S3)
            && self.access_key_id.read(cx).value().trim().is_empty()
    }

    // The source in effect: an access key ID needs its secret somewhere, so a None carried into
    // an AWS form reads as the keychain, the dialog's default.
    fn secret_choice(&self) -> SecretChoice {
        if matches!(self.engine, Engine::Dynamodb | Engine::S3) && self.secret == SecretChoice::None
        {
            SecretChoice::Keychain
        } else {
            self.secret
        }
    }

    // The Password row and the rows that say where the secret comes from.
    fn secret_rows(
        &self,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        if self.secret_waits(cx) {
            return vec![Self::help_line(
                "conn-secret-from-env".into(),
                "No secret needed: credentials come from the profile or the AWS default chain.",
                cx,
            )];
        }
        let mut rows = vec![self.text_row(label, "conn-password", Field::Password, cx)];
        let choice = self.secret_choice();
        let options: &[&str] = if matches!(self.engine, Engine::Dynamodb | Engine::S3) {
            &["Keychain", "Environment variable"]
        } else {
            &["Keychain", "Environment variable", "None"]
        };
        let secret = ui::segmented(
            "conn-secret",
            options,
            choice as usize,
            cx.listener(|this, ix: &usize, _, cx| {
                this.secret = [
                    SecretChoice::Keychain,
                    SecretChoice::Env,
                    SecretChoice::None,
                ][*ix];
                this.touched(cx);
            }),
            window,
            cx,
        );
        rows.push(Self::row("Secret", h_flex().child(secret), cx));
        if choice == SecretChoice::Env {
            rows.push(self.text_row("Variable", "conn-env", Field::EnvVar, cx));
            rows.extend(self.error_line(Some(ErrorAt::Field(Field::EnvVar)), cx));
        }
        if self.secrets_in_memory && choice == SecretChoice::Keychain {
            rows.push(self.keychain_note(cx));
        }
        if choice == SecretChoice::Keychain {
            rows.extend(self.env_note(cx));
            rows.extend(self.pin_note(cx));
        }
        rows
    }

    // The TLS mode and, unless TLS is off, the certificate rows.
    fn tls_rows(
        &self,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let tls = ui::segmented(
            "conn-tls",
            &["Default", "Verify", "Off"],
            self.tls as usize,
            cx.listener(|this, ix: &usize, _, cx| {
                this.tls = [TlsChoice::Default, TlsChoice::Verify, TlsChoice::Off][*ix];
                this.touched(cx);
                cx.notify();
            }),
            window,
            cx,
        );
        let mut rows = vec![Self::row(label, h_flex().child(tls), cx)];
        // A client certificate only travels inside TLS, so its rows go with TLS off, and an
        // engine that takes no client certificate shows only the CA row.
        if self.tls != TlsChoice::Off {
            let files = if client_cert(self.engine) { 3 } else { 1 };
            for (label, id, field, prompt) in [
                (
                    "CA cert",
                    "conn-tls-ca",
                    Field::TlsCa,
                    "Choose CA certificate",
                ),
                (
                    "Client cert",
                    "conn-tls-cert",
                    Field::TlsCert,
                    "Choose client certificate",
                ),
                (
                    "Client key",
                    "conn-tls-key",
                    Field::TlsKey,
                    "Choose client key",
                ),
            ]
            .into_iter()
            .take(files)
            {
                rows.push(self.file_row(label, id, field, prompt, cx));
            }
            if client_cert(self.engine) {
                rows.push(self.text_row(
                    "Passphrase",
                    "conn-tls-key-passphrase",
                    Field::KeyPassphrase,
                    cx,
                ));
            }
        }
        rows
    }

    // A flag key as a checkbox labelled by its descriptor, `conn-<key with dashes>`, ticked
    // from and writing to that key's own state in the form.
    fn flag_row(&self, f: &FormField, cx: &mut Context<Self>) -> AnyElement {
        let id = SharedString::from(format!("conn-{}", f.key.replace('_', "-")));
        let key = f.key;
        let flag = Checkbox::new(id)
            .small()
            .label(f.label)
            .checked(flag(&self.flags, key))
            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                this.flags.insert(key, *checked);
                this.touched(cx);
                cx.notify();
            }));
        Self::row("", flag, cx)
    }

    // The Databases choice and, under Choose, a checklist of the Test's databases and the
    // stored ones: a stored name the server did not return says so, and a name that can't be
    // a connection is disabled.
    fn databases_rows(
        &self,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let choice = ui::segmented(
            "conn-databases",
            &["Only this one", "All on the server", "Choose\u{2026}"],
            self.databases_choice as usize,
            cx.listener(|this, ix: &usize, window, cx| {
                this.choose_databases(DATABASES_CHOICES[*ix], window, cx);
            }),
            window,
            cx,
        );
        let mut rows = vec![Self::row(label, h_flex().child(choice), cx)];
        if self.databases_choice != DatabasesChoice::Choose {
            return rows;
        }
        let listed = !self.databases.is_empty();
        if !listed {
            rows.push(Self::help_line(
                "conn-databases-untested".into(),
                "Test the connection to list the server's databases.",
                cx,
            ));
        }
        let items = self.database_items();
        if items.is_empty() {
            return rows;
        }
        let dim = theme::dim(cx);
        let theme = cx.theme();
        let (border, radius) = (theme.border, theme.radius);
        let checks: Vec<AnyElement> = items
            .into_iter()
            .enumerate()
            .map(|(ix, name)| {
                let valid = valid_database_name(&name);
                let gone = listed && !self.databases.iter().any(|d| self.same_database(d, &name));
                let mut check = Checkbox::new(("conn-databases-item", ix))
                    .small()
                    .label(SharedString::from(name.clone()))
                    .checked(self.is_chosen(&name))
                    .disabled(!valid);
                if !valid {
                    check = check.tooltip(BAD_DATABASE_NAME);
                }
                let check = check.on_click(cx.listener(move |this, on: &bool, _, cx| {
                    this.tick_database(&name, *on, cx);
                }));
                h_flex()
                    .h(px(SUGGESTION_HEIGHT))
                    .flex_none()
                    .px_2()
                    .gap_2()
                    .child(check)
                    .when(gone, |row| {
                        row.child(
                            div()
                                .id(("conn-databases-gone", ix))
                                .test_support()
                                .text_xs()
                                .text_color(dim)
                                .child("not on the server"),
                        )
                    })
                    .into_any_element()
            })
            .collect();
        rows.push(
            div()
                .pl(px(LABEL_WIDTH + 12.))
                .child(
                    v_flex()
                        .id("conn-databases-items")
                        .test_support()
                        .py_0p5()
                        .border_1()
                        .border_color(border)
                        .rounded(radius)
                        .max_h(px(SUGGESTION_HEIGHT * MAX_SUGGESTIONS as f32 + 4.))
                        .children(checks)
                        .scrolls(ScrollbarAxis::Vertical),
                )
                .into_any_element(),
        );
        rows
    }

    // The rows of one descriptor section, in order; a Port joins the field before it.
    fn section_rows(
        &self,
        fields: &[FormField],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = Vec::new();
        let mut ix = 0;
        while ix < fields.len() {
            let f = &fields[ix];
            let next_is_port = fields
                .get(ix + 1)
                .is_some_and(|n| matches!(n.kind, FieldKind::Port { .. }));
            let mut shown = vec![f];
            match (f.kind, field_of(f.key)) {
                (FieldKind::Secret, _) => rows.extend(self.secret_rows(f.label, window, cx)),
                (FieldKind::Tls, _) => rows.extend(self.tls_rows(f.label, window, cx)),
                (FieldKind::Flag, _) => rows.push(self.flag_row(f, cx)),
                (FieldKind::Databases, _) => {
                    rows.extend(self.databases_rows(f.label, window, cx));
                    rows.extend(self.error_line(Some(ErrorAt::Databases), cx));
                }
                (FieldKind::Text, Some((field, id))) if next_is_port => {
                    let port = ("conn-port", Field::Port);
                    rows.push(self.host_port_row(f.label, (id, field), port, cx));
                    shown.push(&fields[ix + 1]);
                    ix += 1;
                }
                (FieldKind::Path, Some((field, id))) => {
                    let prompt = match self.engine {
                        Engine::Duckdb => "Choose DuckDB file",
                        Engine::Libsql => "Choose CA certificate",
                        Engine::Postgres
                        | Engine::Sqlite
                        | Engine::Mysql
                        | Engine::Mssql
                        | Engine::Mongodb
                        | Engine::Surrealdb
                        | Engine::Redis
                        | Engine::Dynamodb
                        | Engine::S3 => "Choose SQLite file",
                    };
                    rows.push(self.file_row(f.label, id, field, prompt, cx));
                }
                (_, Some((field, id))) => {
                    rows.push(self.text_row(f.label, id, field, cx));
                    // A parent picks its databases under Databases, so Database offers none:
                    // there it only names the database the others are listed from.
                    if field == Field::Database
                        && !self.database_suggestions.is_empty()
                        && self.databases_choice == DatabasesChoice::Only
                    {
                        let items = self.database_suggestions.clone();
                        let list = self.suggestion_list(
                            "conn-database-suggestion",
                            Field::Database,
                            items,
                            Self::database_picked,
                            cx,
                        );
                        rows.push(list.into_any_element());
                    }
                }
                _ => {}
            }
            for (field, _) in shown.iter().filter_map(|f| field_of(f.key)) {
                rows.extend(self.error_line(Some(ErrorAt::Field(field)), cx));
            }
            for f in shown {
                if let Some(says) = self.field_help(f) {
                    let id = SharedString::from(format!("conn-{}-help", f.key.replace('_', "-")));
                    rows.push(Self::help_line(id, says, cx));
                }
            }
            ix += 1;
        }
        rows
    }

    // Values are code-like (hosts, paths, variables), so every input but Name reads in mono.
    fn styled(input: Input, mono: bool, cx: &App) -> Input {
        let input = input.small().min_h(px(32.)).bg(theme::editor_fill(cx));
        if mono {
            input.font_family(cx.theme().mono_font_family.clone())
        } else {
            input
        }
    }

    // A list under `field`'s input, aligned with it, that scrolls past MAX_SUGGESTIONS rows;
    // a click takes the row's text and closes the list (`set_value` emits no change, so
    // `picked` does what typing would have).
    fn suggestion_list(
        &self,
        id: &'static str,
        field: Field,
        items: Vec<String>,
        picked: fn(&mut Self, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let (border, bg, hover, radius) =
            (theme.border, theme.popover, theme.list_hover, theme.radius);
        let rows = items.into_iter().enumerate().map(|(ix, text)| {
            div()
                .id((id, ix))
                .aria_label(SharedString::from(text.clone()))
                .test_support()
                .h(px(SUGGESTION_HEIGHT))
                .flex_none()
                .px_2()
                .flex()
                .items_center()
                .truncate()
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .child(text.clone())
                .on_click(cx.listener(move |this, _, window, cx| {
                    let input = this.input(field).clone();
                    input.update(cx, |s, cx| s.set_value(text.clone(), window, cx));
                    picked(this, cx);
                    cx.notify();
                }))
        });
        div().pl(px(LABEL_WIDTH + 12.)).child(
            v_flex()
                .id(SharedString::from(format!("{id}s")))
                .test_support()
                .py_0p5()
                .border_1()
                .border_color(border)
                .rounded(radius)
                .bg(bg)
                .max_h(px(SUGGESTION_HEIGHT * MAX_SUGGESTIONS as f32 + 4.))
                .children(rows)
                .scrolls(ScrollbarAxis::Vertical),
        )
    }

    // Without a keychain the password lasts only this run; the note names the variable that
    // would keep it, as the typed name currently spells it.
    fn keychain_note(&self, cx: &App) -> AnyElement {
        // Until a name is typed, the variable shows where the name goes.
        let name = self.name.read(cx).value().trim().to_owned();
        let name = if name.is_empty() {
            "<name>".into()
        } else {
            name
        };
        let says = format!(
            "No keychain: the password is kept until Dbento quits. Set {} to keep it.",
            secret_env_var(&name)
        );
        div()
            .id("conn-keychain-note")
            .aria_label(SharedString::from(says.clone()))
            .test_support()
            .pl(px(LABEL_WIDTH + 12.))
            .text_xs()
            .text_color(theme::dim(cx))
            .child(says)
            .into_any_element()
    }

    // A keychain connection also reads DBENTO_SECRET_<NAME>; while a rename is typed and the
    // old variable is set, the note names the variable the new name will read instead.
    fn env_note(&self, cx: &App) -> Option<AnyElement> {
        let old = self.previous.as_deref()?;
        let new = self.name.read(cx).value().trim().to_owned();
        if !self.env_fallback || new.is_empty() || new == old {
            return None;
        }
        let says = format!(
            "The environment fallback changes from {} to {}.",
            secret_env_var(old),
            secret_env_var(&new)
        );
        let note = div()
            .id("conn-env-note")
            .aria_label(SharedString::from(says.clone()))
            .test_support()
            .pl(px(LABEL_WIDTH + 12.))
            .text_xs()
            .text_color(theme::dim(cx))
            .child(says);
        Some(note.into_any_element())
    }

    // The saved password stays with the server it was saved for, so an edit that points the
    // connection elsewhere says the password must be typed again.
    fn pin_note(&self, cx: &App) -> Option<AnyElement> {
        if !self.pin_moved {
            return None;
        }
        let note = div()
            .id("conn-pin-note")
            .aria_label(SharedString::from(PIN_NOTE))
            .test_support()
            .pl(px(LABEL_WIDTH + 12.))
            .text_xs()
            .text_color(theme::dim(cx))
            .child(PIN_NOTE);
        Some(note.into_any_element())
    }

    // The SSH tick and, once ticked, the server, login and auth rows with their notes. A row
    // the auth does not use is hidden; an error about a hidden identity shows under Auth.
    fn ssh_rows(&self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let tick = Checkbox::new("conn-ssh")
            .small()
            .label("Connect through an SSH server")
            .checked(self.ssh_on)
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                this.ssh_on = *checked;
                this.touched(cx);
            }));
        let mut rows = vec![Self::row("", tick, cx)];
        if !self.ssh_on {
            return rows;
        }
        let (host, port) = (
            ("conn-ssh-host", Field::SshHost),
            ("conn-ssh-port", Field::SshPort),
        );
        rows.push(self.host_port_row("SSH host", host, port, cx));
        rows.extend(self.error_line(Some(ErrorAt::Field(Field::SshHost)), cx));
        rows.extend(self.error_line(Some(ErrorAt::Field(Field::SshPort)), cx));
        rows.push(self.text_row("SSH user", "conn-ssh-user", Field::SshUser, cx));
        let auth = ui::segmented(
            "conn-ssh-auth",
            &["Default", "Agent", "Key", "Password"],
            self.ssh_auth as usize,
            cx.listener(|this, ix: &usize, _, cx| {
                this.ssh_auth = [
                    SshAuthChoice::Default,
                    SshAuthChoice::Agent,
                    SshAuthChoice::Key,
                    SshAuthChoice::Password,
                ][*ix];
                this.touched(cx);
            }),
            window,
            cx,
        );
        rows.push(Self::row("Auth", h_flex().child(auth), cx));
        let identity = Field::SshIdentity;
        if matches!(self.ssh_auth, SshAuthChoice::Default | SshAuthChoice::Key) {
            let prompt = "Choose identity file";
            rows.push(self.file_row("Identity", "conn-ssh-identity", identity, prompt, cx));
            rows.extend(self.error_line(Some(ErrorAt::Field(identity)), cx));
            let typed = self.ssh_identity.read(cx).value().to_string();
            if let Some(says) = identity_warning(&typed, self.ssh_home.as_deref()) {
                rows.push(Self::help_line(
                    "conn-ssh-identity-warning".into(),
                    says,
                    cx,
                ));
            }
        } else {
            rows.extend(self.error_line(Some(ErrorAt::Field(identity)), cx));
        }
        if shows_password(self.ssh_auth) {
            let field = Field::SshPassword;
            rows.push(self.text_row("SSH password", "conn-ssh-password", field, cx));
        }
        if shows_passphrase(self.ssh_auth) {
            let (id, field) = ("conn-ssh-key-passphrase", Field::SshKeyPassphrase);
            rows.push(self.text_row("Key passphrase", id, field, cx));
        }
        let keepalive = Checkbox::new("conn-ssh-keepalive")
            .small()
            .label("Send keepalives")
            .checked(self.ssh_keepalive)
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                this.ssh_keepalive = *checked;
                this.untested(cx);
            }));
        rows.push(Self::row("", keepalive, cx));
        rows.extend(self.jump_rows(cx));
        let note = ssh_host_note(self.engine);
        rows.push(Self::help_line("conn-ssh-note".into(), note, cx));
        // MongoDB's TLS lives in its uri, so the form's TLS choice says nothing about it.
        if self.tls == TlsChoice::Off && self.engine != Engine::Mongodb {
            let id = "conn-ssh-plaintext".into();
            rows.push(Self::help_line(id, SSH_PLAINTEXT_NOTE, cx));
        }
        rows
    }

    // The proxy tick and, once ticked, its kind, server, login and password rows with the note
    // that the proxy resolves the database host. A changed login asks for its password again.
    fn proxy_rows(&self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let tick = Checkbox::new("conn-proxy")
            .small()
            .label("Connect through a proxy")
            .checked(self.proxy_on)
            .on_click(cx.listener(|this, checked: &bool, _, cx| this.set_proxy_on(*checked, cx)));
        let mut rows = vec![Self::row("", tick, cx)];
        if !self.proxy_on {
            return rows;
        }
        let kind = ui::segmented(
            "conn-proxy-type",
            &["SOCKS5", "HTTP"],
            usize::from(self.proxy_kind == ProxyKind::HttpConnect),
            cx.listener(|this, ix: &usize, _, cx| {
                let kind = [ProxyKind::Socks5, ProxyKind::HttpConnect][*ix];
                this.set_proxy_kind(kind, cx);
            }),
            window,
            cx,
        );
        rows.push(Self::row("Type", h_flex().child(kind), cx));
        let (host, port) = (
            ("conn-proxy-host", Field::ProxyHost),
            ("conn-proxy-port", Field::ProxyPort),
        );
        rows.push(self.host_port_row("Proxy host", host, port, cx));
        rows.extend(self.error_line(Some(ErrorAt::Field(Field::ProxyHost)), cx));
        rows.extend(self.error_line(Some(ErrorAt::Field(Field::ProxyPort)), cx));
        rows.push(self.text_row("Proxy user", "conn-proxy-user", Field::ProxyUser, cx));
        rows.extend(self.error_line(Some(ErrorAt::Field(Field::ProxyUser)), cx));
        let field = Field::ProxyPassword;
        rows.push(self.text_row("Proxy password", "conn-proxy-password", field, cx));
        let now = proxy_spec(self.loaded.proxy.as_ref(), &self.proxy_typed(cx))
            .ok()
            .flatten();
        let typed = self.proxy_password(cx).is_some();
        if password_again(self.loaded.proxy.as_ref(), now.as_ref(), typed) {
            let id = "conn-proxy-password-note".into();
            rows.push(Self::help_line(id, PROXY_PASSWORD_AGAIN, cx));
        }
        // With SSH on, the proxy carries the hop to the SSH server, not to the database.
        let note = if self.ssh_open() {
            PROXY_SSH_NOTE
        } else {
            PROXY_NOTE
        };
        rows.push(Self::help_line("conn-proxy-note".into(), note, cx));
        rows
    }

    fn swatches(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ring = cx.theme().foreground;
        let hollow = cx.theme().muted_foreground;
        let edge = cx.theme().border;
        // Every swatch is a 14 px mark inside the same 20 px slot, so "none" (a hollow ring)
        // matches the colour dots and the selection ring sits evenly around each.
        let dot = |selected: bool| {
            div()
                .size(px(20.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .border_2()
                .border_color(if selected {
                    ring
                } else {
                    gpui_kit::transparent_black()
                })
                .cursor_pointer()
        };
        let none = dot(self.color.is_none())
            .id("conn-color-none")
            .aria_label("none")
            .test_support()
            .child(
                div()
                    .id("conn-color-none-mark")
                    .test_support()
                    .size(px(14.))
                    .rounded_full()
                    .border_1()
                    .border_color(hollow),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.color = None;
                cx.notify();
            }));
        h_flex()
            .gap_1p5()
            .child(none)
            .children(SWATCHES.iter().enumerate().map(|(ix, &c)| {
                dot(self.color == Some(c))
                    .id(("conn-color", ix))
                    .aria_label(color_name(c))
                    .test_support()
                    // The hairline edge keeps pale tags visible on a light dialog.
                    .child(
                        div()
                            .id(("conn-color-mark", ix))
                            .test_support()
                            .size(px(14.))
                            .rounded_full()
                            .border_1()
                            .border_color(edge)
                            .bg(tag_color(c)),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.color = Some(c);
                        cx.notify();
                    }))
            }))
    }
}

/// The Port box's width.
const PORT_WIDTH: f32 = 96.;

/// The Test outcome's slot: two lines of small text.
const TEST_LINE_HEIGHT: f32 = 40.;

/// The label column's width, so every control starts on one line.
const LABEL_WIDTH: f32 = 96.;

impl Render for ConnectionForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let labels: [&str; ENGINES.len()] = [
            "Postgres",
            "SQLite",
            "MySQL",
            "DuckDB",
            "SQL Server",
            "SurrealDB",
            "MongoDB",
            "Redis",
            "DynamoDB",
            "S3",
            "libSQL",
        ];
        let cards = ENGINES.iter().zip(labels).map(|(&engine, label)| ui::Card {
            icon: engine_icon(engine),
            label,
            hint: engine_hint(engine),
        });
        let engine = ui::card_grid(
            "conn-engine",
            &cards.collect::<Vec<_>>(),
            engine_columns(window, cx),
            // An engine the picker does not offer highlights no card.
            ENGINES
                .iter()
                .position(|e| *e == self.engine)
                .unwrap_or(ENGINES.len()),
            cx.listener(|this, ix: &usize, window, cx| {
                this.set_engine(ENGINES[*ix], window, cx);
                this.touched(cx);
            }),
            window,
            cx,
        );
        let mut first = self.url_rows(cx);
        first.push(self.text_row("Name", "conn-name", Field::Name, cx));
        first.extend(self.error_line(Some(ErrorAt::Field(Field::Name)), cx));
        first.push(Self::row("Engine", engine, cx));
        let mut sections: Vec<(&'static str, Vec<AnyElement>)> = vec![("Connection", first)];
        // Rows join the section of the same title, so URL, Name and Engine lead Connection and the
        // common rows end Options, which SQLite's descriptor lacks.
        let form = dbento_core::connection_form(self.engine);
        for s in &form.sections {
            join(
                &mut sections,
                s.title,
                self.section_rows(&s.fields, window, cx),
            );
        }
        // SSH follows the engine's own sections but comes before Options, which most
        // descriptors open themselves.
        if takes_ssh(self.engine) {
            let rows = self.ssh_rows(window, cx);
            join(&mut sections, "SSH", rows);
            if let Some(options) = sections.iter().position(|(t, _)| *t == "Options") {
                let ssh = sections.remove(sections.len() - 1);
                sections.insert(options, ssh);
            }
        }
        // Proxy follows SSH, also before Options; a ticked proxy stays shown on an engine
        // without one so the loader's refusal can be read and the tick turned off.
        if proxy_engine(self.engine) || self.proxy_on {
            let rows = self.proxy_rows(window, cx);
            join(&mut sections, "Proxy", rows);
            if let Some(options) = sections.iter().position(|(t, _)| *t == "Options") {
                let proxy = sections.remove(sections.len() - 1);
                sections.insert(options, proxy);
            }
        }
        let read_only = Checkbox::new("conn-read-only")
            .small()
            .label("Read only")
            .checked(self.read_only)
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                this.read_only = *checked;
                // Read only shapes the session, not which databases the server holds.
                this.untested(cx);
                cx.notify();
            }));
        // Ticked by default on a red connection. A tick that lands on the colour's default
        // stores nothing, so a later colour change still decides; only an override is written.
        let asks = self.asks_before_writes(cx);
        let confirm = Checkbox::new("conn-confirm-writes")
            .small()
            .label("Ask before writes")
            .checked(asks)
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                let default = this.red_now(cx);
                this.confirm_writes = (*checked != default).then_some(*checked);
                cx.notify();
            }));
        let safety = h_flex().gap_4().child(read_only).child(confirm);
        let mut options = vec![Self::row("Safety", safety, cx)];
        if let Some(says) = form.read_only_help {
            options.push(Self::help_line("conn-read-only-help".into(), says, cx));
        }
        if !asks && self.red_now(cx) {
            let says =
                "Statements that may write run without asking on this production connection.";
            options.push(Self::help_line("conn-confirm-writes-warn".into(), says, cx));
        }
        options.push(self.text_row("Timeout", "conn-timeout", Field::Timeout, cx));
        options.extend(self.error_line(Some(ErrorAt::Field(Field::Timeout)), cx));
        let swatches = self.swatches(cx).into_any_element();
        options.push(Self::row("Colour", swatches, cx));
        options.push(self.text_row("Folder", "conn-folder", Field::Folder, cx));
        options.extend(self.error_line(Some(ErrorAt::Field(Field::Folder)), cx));
        if !self.suggestions.is_empty() {
            let items = self.suggestions.iter().map(|p| p.to_string()).collect();
            let picked: fn(&mut Self, &mut Context<Self>) = |this, _| this.suggestions.clear();
            let list =
                self.suggestion_list("conn-folder-suggestion", Field::Folder, items, picked, cx);
            options.push(list.into_any_element());
        }
        join(&mut sections, "Options", options);

        let danger = cx.theme().danger;
        let error = self.error_line(None, cx);
        let result = match &self.test {
            TestState::Idle => None,
            TestState::Testing => Some(("Testing\u{2026}".to_owned(), theme::dim(cx))),
            TestState::Connected => Some(("Connected".to_owned(), cx.theme().success)),
            TestState::Failed(why) => Some((format!("Failed: {why}"), danger)),
        };
        let result = result.map(|(says, color)| {
            div()
                .id("conn-test-result")
                .aria_label(SharedString::from(says.clone()))
                .test_support()
                .text_sm()
                .text_color(color)
                .child(says)
        });
        // The outcome, or an error about no one field, keeps a fixed slot over the footer: it
        // stays in view however the body scrolls, and its coming and going never moves the
        // buttons. Text longer than the slot wraps and scrolls inside it.
        let result = div()
            .id("conn-test-line")
            .test_support()
            .flex_none()
            .h(px(TEST_LINE_HEIGHT))
            .px_4()
            .children(error)
            .children(result)
            .scrolls(ScrollbarAxis::Vertical);
        let delete = self.previous.is_some().then(|| {
            Button::new("conn-delete")
                .h(px(32.))
                .danger()
                .label("Delete")
                .on_click(cx.listener(|_, _, _, cx| cx.emit(ConnectionFormEvent::Delete)))
        });
        let cancel = ui::secondary(Button::new("conn-cancel"))
            .h(px(32.))
            .label("Cancel")
            .on_click(cx.listener(|_, _, _, cx| cx.emit(ConnectionFormEvent::Cancel)));
        let save = Button::new("conn-save")
            .h(px(32.))
            .primary()
            .label("Save")
            .on_click(cx.listener(|_, _, _, cx| cx.emit(ConnectionFormEvent::Save)));
        let save_keys = keys_for(&SaveConnection, cx).map(|k| chip_keys(&k));
        // Delete stands alone at the far left, away from the buttons a user means to press.
        let footer = confirm::footer(cx)
            .children(delete)
            .child(div().flex_1())
            .child(
                ui::secondary(Button::new("conn-test"))
                    .h(px(32.))
                    .label("Test")
                    .disabled(self.test == TestState::Testing)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ConnectionFormEvent::Test))),
            )
            .child(with_keys(cancel, Some("Esc"), ChoiceStyle::Neutral, cx))
            .child(with_keys(
                save,
                save_keys.as_deref(),
                ChoiceStyle::Primary,
                cx,
            ));

        // Sections stack under their headings with a hairline between each pair.
        let border = cx.theme().border;
        let sections = sections
            .into_iter()
            .filter(|(_, rows)| !rows.is_empty())
            .enumerate()
            .map(|(ix, (label, rows))| {
                v_flex()
                    .gap_1p5()
                    .when(ix > 0, |el| el.pt_3().border_t_1().border_color(border))
                    .child(ui::section_label(label, cx).pb_0p5())
                    .children(rows)
            });
        v_flex()
            .id("conn-dialog")
            .test_support()
            .key_context("ConnectionForm")
            .track_focus(&self.focus)
            .on_action(
                cx.listener(|_, _: &SaveConnection, _, cx| cx.emit(ConnectionFormEvent::Save)),
            )
            .w_full()
            .flex_1()
            .min_h_0()
            .text_sm()
            // Only the body scrolls, so a short window keeps the footer in view.
            .child(
                v_flex()
                    .id("conn-body")
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .px_4()
                    .pt_3()
                    .pb_4()
                    .children(sections)
                    .scrolls(ScrollbarAxis::Vertical),
            )
            .child(result)
            .child(footer)
    }
}

// Adds `rows` to the section titled `title`, or opens it at the end.
fn join(
    sections: &mut Vec<(&'static str, Vec<AnyElement>)>,
    title: &'static str,
    rows: Vec<AnyElement>,
) {
    match sections.iter_mut().find(|(t, _)| *t == title) {
        Some((_, held)) => held.extend(rows),
        None => sections.push((title, rows)),
    }
}

/// The text and choices each control shows for a spec.
struct Shown {
    path: String,
    host: String,
    port: String,
    uri: String,
    url: String,
    namespace: String,
    database: String,
    user: String,
    env_var: String,
    tls_ca: String,
    tls_cert: String,
    tls_key: String,
    read_only_user: String,
    auth_level: String,
    region: String,
    endpoint: String,
    profile: String,
    access_key_id: String,
    buckets: String,
    timeout: String,
    folder: String,
    secret: SecretChoice,
    tls: TlsChoice,
    read_only: bool,
    flags: Flags,
    databases_choice: DatabasesChoice,
    chosen: Vec<String>,
    ssh: SshTyped,
    proxy: ProxyTyped,
}

impl Shown {
    // The text a field shows; the password and passphrase are never shown back.
    fn value(&self, field: Field) -> String {
        match field {
            Field::Path => &self.path,
            Field::Host => &self.host,
            Field::Port => &self.port,
            Field::Uri => &self.uri,
            Field::Url => &self.url,
            Field::Namespace => &self.namespace,
            Field::Database => &self.database,
            Field::User => &self.user,
            Field::EnvVar => &self.env_var,
            Field::TlsCa => &self.tls_ca,
            Field::TlsCert => &self.tls_cert,
            Field::TlsKey => &self.tls_key,
            Field::ReadOnlyUser => &self.read_only_user,
            Field::AuthLevel => &self.auth_level,
            Field::Region => &self.region,
            Field::Endpoint => &self.endpoint,
            Field::Profile => &self.profile,
            Field::AccessKeyId => &self.access_key_id,
            Field::Buckets => &self.buckets,
            Field::Timeout => &self.timeout,
            Field::Folder => &self.folder,
            Field::SshHost => &self.ssh.host,
            Field::SshPort => &self.ssh.port,
            Field::SshUser => &self.ssh.user,
            Field::SshIdentity => &self.ssh.identity_file,
            Field::ProxyHost => &self.proxy.host,
            Field::ProxyPort => &self.proxy.port,
            Field::ProxyUser => &self.proxy.user,
            Field::Name
            | Field::Password
            | Field::KeyPassphrase
            | Field::SshPassword
            | Field::SshKeyPassphrase
            | Field::ProxyPassword => "",
        }
        .to_owned()
    }

    fn of(spec: &ConnectionSpec) -> Self {
        let text = |v: &Option<String>| v.clone().unwrap_or_default();
        let (databases_choice, chosen) = match &spec.databases {
            Some(Databases::All) => (DatabasesChoice::All, Vec::new()),
            Some(Databases::Listed(names)) => (DatabasesChoice::Choose, names.clone()),
            None => (DatabasesChoice::Only, Vec::new()),
        };
        let (secret, env_var) = match &spec.secret {
            Some(SecretSource::Env(var)) => (SecretChoice::Env, var.clone()),
            Some(SecretSource::None) => (SecretChoice::None, String::new()),
            _ => (SecretChoice::Keychain, String::new()),
        };
        Shown {
            path: text(&spec.path),
            host: text(&spec.host),
            port: spec.port.map(|p| p.to_string()).unwrap_or_default(),
            uri: text(&spec.uri),
            url: text(&spec.url),
            namespace: text(&spec.namespace),
            database: text(&spec.database),
            user: text(&spec.user),
            env_var,
            tls_ca: text(&spec.tls_ca),
            tls_cert: text(&spec.tls_cert),
            tls_key: text(&spec.tls_key),
            read_only_user: text(&spec.read_only_user),
            auth_level: spec
                .auth_level
                .map(|l| l.name().to_owned())
                .unwrap_or_default(),
            region: text(&spec.region),
            endpoint: text(&spec.endpoint),
            profile: text(&spec.profile),
            access_key_id: text(&spec.access_key_id),
            buckets: spec
                .buckets
                .as_ref()
                .map(|b| b.join(", "))
                .unwrap_or_default(),
            timeout: text(&spec.statement_timeout),
            folder: spec
                .folder
                .as_ref()
                .map(|f| f.to_string())
                .unwrap_or_default(),
            secret,
            tls: match spec.tls {
                None => TlsChoice::Default,
                Some(TlsMode::Off) => TlsChoice::Off,
                Some(_) => TlsChoice::Verify,
            },
            read_only: spec.read_only.unwrap_or(false),
            flags: FLAG_FIELDS
                .into_iter()
                .map(|key| (key, flag_value(spec, key).unwrap_or(false)))
                .collect(),
            databases_choice,
            chosen,
            ssh: ssh_shown(spec.ssh.as_ref()),
            proxy: proxy_shown(spec.proxy.as_ref()),
        }
    }
}

/// The engine card's mono hint: its default port, `file`, or what it asks for first.
pub fn engine_hint(engine: Engine) -> &'static str {
    match engine {
        Engine::Postgres => ":5432",
        Engine::Sqlite | Engine::Duckdb => "file",
        Engine::Mysql => ":3306",
        Engine::Mssql => ":1433",
        Engine::Surrealdb => ":8000",
        Engine::Mongodb => ":27017",
        Engine::Redis => ":6379",
        Engine::Dynamodb => "region",
        Engine::S3 => "endpoint",
        Engine::Libsql => "url",
    }
}

/// The connection dialog's width when the window has room for it.
pub(crate) const FORM_WIDTH: Pixels = px(560.);

/// The engine cards per row: three keep "SQL Server" and its icon whole at [`FORM_WIDTH`], and
/// two keep every label whole once a narrow window squeezes the dialog. Rendering and the
/// arrow keys both take the count from here.
fn engine_columns(window: &Window, cx: &App) -> usize {
    // The kit keeps its large spacing clear beside a dialog and narrows it to fit the rest.
    let room = crate::shell::content_size(window).width - cx.theme().spacing_tokens().lg * 2.;
    if room < FORM_WIDTH { 2 } else { 3 }
}

/// The engines of `conn-engine`, in option order.
const ENGINES: [Engine; 11] = [
    Engine::Postgres,
    Engine::Sqlite,
    Engine::Mysql,
    Engine::Duckdb,
    Engine::Mssql,
    Engine::Surrealdb,
    Engine::Mongodb,
    Engine::Redis,
    Engine::Dynamodb,
    Engine::S3,
    Engine::Libsql,
];

/// Checkbox state per flag key.
type Flags = BTreeMap<&'static str, bool>;

/// Every descriptor key the form shows as a checkbox.
pub const FLAG_FIELDS: [&str; 2] = ["consistent_read", "virtual_hosted"];

// A flag's state; a key the form never set reads unticked.
fn flag(flags: &Flags, key: &str) -> bool {
    flags.get(key).copied().unwrap_or(false)
}

// The spec slot a flag key writes.
fn flag_slot<'a>(spec: &'a mut ConnectionSpec, key: &str) -> Option<&'a mut Option<bool>> {
    match key {
        "consistent_read" => Some(&mut spec.consistent_read),
        "virtual_hosted" => Some(&mut spec.virtual_hosted),
        _ => None,
    }
}

fn flag_value(spec: &ConnectionSpec, key: &str) -> Option<bool> {
    match key {
        "consistent_read" => spec.consistent_read,
        "virtual_hosted" => spec.virtual_hosted,
        _ => None,
    }
}

// A names list split on commas and whitespace, empty parts dropped; None when nothing is left.
fn names(text: &str) -> Option<Vec<String>> {
    let list: Vec<String> = text
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    (!list.is_empty()).then_some(list)
}

fn descriptor_fields(engine: Engine) -> Vec<FormField> {
    dbento_core::connection_form(engine)
        .sections
        .into_iter()
        .flat_map(|s| s.fields)
        .collect()
}

/// Whether the form that Edit opens on `conn` has an input for `key`, spelled as in `dbento.toml`.
pub(crate) fn form_shows(conn: &ConnectionConfig, key: &str) -> bool {
    match key {
        "folder" => true,
        // `identity_file` loads only with an auth whose rows include it.
        "ssh.host" | "ssh.user" | "ssh.identity_file" => takes_ssh(conn.engine()),
        "proxy.host" => conn.proxy().is_some(),
        _ => descriptor_fields(conn.engine())
            .iter()
            .any(|f| f.key == key),
    }
}

// How `field` reads a connection: a file's name may hold what no server's name does.
fn paste_into(field: Field) -> PasteInto {
    if field == Field::Path {
        PasteInto::File
    } else {
        PasteInto::Server
    }
}

// The text field and element id behind a plain descriptor key.
fn field_of(key: &str) -> Option<(Field, &'static str)> {
    Some(match key {
        "path" => (Field::Path, "conn-path"),
        "host" => (Field::Host, "conn-host"),
        "port" => (Field::Port, "conn-port"),
        "uri" => (Field::Uri, "conn-uri"),
        "url" => (Field::Url, "conn-url"),
        "tls_ca" => (Field::TlsCa, "conn-tls-ca"),
        "namespace" => (Field::Namespace, "conn-namespace"),
        "database" => (Field::Database, "conn-database"),
        "user" => (Field::User, "conn-user"),
        "read_only_user" => (Field::ReadOnlyUser, "conn-read-only-user"),
        "auth_level" => (Field::AuthLevel, "conn-auth-level"),
        "region" => (Field::Region, "conn-region"),
        "endpoint" => (Field::Endpoint, "conn-endpoint"),
        "profile" => (Field::Profile, "conn-profile"),
        "access_key_id" => (Field::AccessKeyId, "conn-access-key-id"),
        "buckets" => (Field::Buckets, "conn-buckets"),
        _ => return None,
    })
}

// The inputs a descriptor field owns: the secret and TLS kinds own several.
fn fields_owned(f: &FormField) -> Vec<Field> {
    match f.kind {
        FieldKind::Secret => vec![Field::Password, Field::EnvVar],
        FieldKind::Tls => vec![
            Field::TlsCa,
            Field::TlsCert,
            Field::TlsKey,
            Field::KeyPassphrase,
        ],
        // A flag is a checkbox and Databases a choice, not inputs, so they own none.
        FieldKind::Flag | FieldKind::Databases => Vec::new(),
        FieldKind::Text
        | FieldKind::Port { .. }
        | FieldKind::Path
        | FieldKind::Uri
        | FieldKind::Names
        | _ => field_of(f.key)
            .map(|(field, _)| field)
            .into_iter()
            .collect(),
    }
}

// Drops every key the spec's engine does not show, so a switched spec validates.
fn clear_other_engine(spec: &mut ConnectionSpec) {
    let fields = descriptor_fields(spec.engine);
    let has = |key: &str| fields.iter().any(|f| f.key == key);
    for (key, slot) in [
        ("path", &mut spec.path),
        ("host", &mut spec.host),
        ("uri", &mut spec.uri),
        ("url", &mut spec.url),
        ("namespace", &mut spec.namespace),
        ("database", &mut spec.database),
        ("user", &mut spec.user),
        ("read_only_user", &mut spec.read_only_user),
        ("region", &mut spec.region),
        ("endpoint", &mut spec.endpoint),
        ("profile", &mut spec.profile),
        ("access_key_id", &mut spec.access_key_id),
    ] {
        if !has(key) {
            *slot = None;
        }
    }
    if !has("port") {
        spec.port = None;
    }
    if !has("auth_level") {
        spec.auth_level = None;
    }
    for key in FLAG_FIELDS.into_iter().filter(|k| !has(k)) {
        if let Some(slot) = flag_slot(spec, key) {
            *slot = None;
        }
    }
    if !has("buckets") {
        spec.buckets = None;
    }
    if !has("databases") {
        spec.databases = None;
    }
    if !has("secret") {
        spec.secret = None;
    }
    // libSQL lists its CA as a plain path key, so it outlives the TLS kind's clearing.
    if !has("tls") {
        spec.tls = None;
        (spec.tls_cert, spec.tls_key) = (None, None);
        if !has("tls_ca") {
            spec.tls_ca = None;
        }
    }
    if !client_cert(spec.engine) {
        (spec.tls_cert, spec.tls_key) = (None, None);
    }
    if !takes_ssh(spec.engine) {
        spec.ssh = None;
    }
    // `proxy` stays: the form keeps the table until its tick is turned off.
}

// The form field an SSH refusal shows under.
fn ssh_field(field: SshField) -> Field {
    match field {
        SshField::Host => Field::SshHost,
        SshField::Port => Field::SshPort,
        SshField::Identity => Field::SshIdentity,
    }
}

// The form field a proxy refusal shows under.
fn proxy_field(field: ProxyField) -> Field {
    match field {
        ProxyField::Host => Field::ProxyHost,
        ProxyField::Port => Field::ProxyPort,
    }
}

// Whether the engine takes a client certificate and key: SQL Server and SurrealDB refuse both,
// DynamoDB and S3 have no TLS key at all, and libSQL takes no client certificate.
fn client_cert(engine: Engine) -> bool {
    match engine {
        Engine::Mssql | Engine::Surrealdb | Engine::Dynamodb | Engine::S3 | Engine::Libsql => false,
        Engine::Postgres
        | Engine::Sqlite
        | Engine::Mysql
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Redis => true,
    }
}

// One of the three level names, in any case; trimmed already by the caller.
fn parse_auth_level(text: &str) -> Result<AuthLevel, String> {
    let lower = text.to_lowercase();
    [AuthLevel::Root, AuthLevel::Namespace, AuthLevel::Database]
        .into_iter()
        .find(|l| l.name() == lower)
        .ok_or_else(|| "Auth level must be root, namespace or database".to_owned())
}

// Digits only: `u16::from_str` also takes a leading `+`.
pub(crate) fn parse_port(text: &str) -> Result<u16, String> {
    Some(text)
        .filter(|t| t.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|t| t.parse::<u16>().ok())
        .filter(|p| *p != 0)
        .ok_or_else(|| "Port must be a number from 1 to 65535".to_owned())
}
