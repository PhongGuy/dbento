# The `dbento.toml` workspace format

A Dbento workspace is a folder holding a `dbento.toml` file and, optionally, a `queries/` folder
and a `snippets/` folder. This document describes format version 1 as the `dbento-workspace` crate
reads it. The file holds connection settings and folder colours, never a password, so it can be
committed to git.

A single SQLite or DuckDB file opened directly in the desktop app is not a workspace and has no
`dbento.toml`. Nothing is written next to it: whether it is unlocked and which tabs it has open
live in the app's own state folder, not in any workspace file. The MCP server never sees it.
**Add to workspace** in the app writes it into a workspace as an ordinary `[connections.<name>]`
entry: `path` is relative to the workspace folder when the file lies inside it and absolute
otherwise, and `read_only` is set from whether the file was unlocked.

## Stability

- The format version is the root key `dbento`. This crate reads version 1 only.
- Every error has a stable code (see [Error codes](#error-codes)). A code is never renamed. A new
  kind of error gets a new code.
- The non-error enums of the crate (`Engine`, `Color`, `TlsMode`, `AuthLevel`, `SecretSource`,
  `Databases`, `QueryLanguage` and the other kinds) are closed vocabularies of the format: a new
  variant is a format change and a breaking release. The error enums stay `#[non_exhaustive]`.

## Root keys

```toml
dbento = 1

[folders."Prod/EU"]
color = "orange"

[connections.app-prod]
engine = "postgres"
host = "db.example.com"
database = "app"
user = "readonly"
read_only = true
folder = "Prod/EU"
```

| Key | Type | Meaning |
| --- | --- | --- |
| `dbento` | integer, required | The format version; must be `1`. |
| `connections` | table of tables | One table per connection, keyed by its name. |
| `folders` | table of tables | One table per folder path, holding only `color`. |

Unknown keys are refused at every level: the root, a folder table, a connection table, and a
`secret = { env = "..." }` table (see Secrets for the variable names it reads).

A connection name matches `[A-Za-z0-9_-]+`.

## Keys every connection takes

| Key | Type | Meaning |
| --- | --- | --- |
| `engine` | string, required | The engine (next section). |
| `read_only` | bool | Every statement runs read-only, enforced by the database where it can be and best effort elsewhere. Defaults to `false`. |
| `color` | string | One of `red`, `orange`, `yellow`, `green`, `teal`, `blue`, `purple`, `gray`. Red marks production. |
| `confirm_writes` | bool | Ask before any statement that may write runs, in the app and the CLI. Defaults to `true` on a production connection (effective colour red) and `false` elsewhere. |
| `folder` | string | The folder path the connection sits in. |
| `statement_timeout` | string | A duration such as `30s` or `5m`, above zero and at most 2147483647 ms. |
| `transaction_mode` | string | `"auto"` (default) or `"manual"`: how the desktop app opens transactions on the connection's query tabs. |

`transaction_mode` is read only by the desktop app; the CLI and MCP ignore it. `"manual"` opens a
transaction before a query tab's first statement, and an open transaction rolls back after 15
minutes without a statement. A manual run never sends a statement once the transaction has ended: it
stops there and says which statements did not run. It is accepted on Postgres, SQLite, MySQL,
MariaDB, DuckDB and SQL Server: another engine, or `read_only = true` written in the file, is
`invalid` at precedence step 6's keys for the engine (a session forced read-only at run time refuses
to begin one instead). Databases under `databases` inherit it.

On MySQL and MariaDB, DDL (GRANT and REVOKE included), BEGIN, START TRANSACTION, LOCK TABLES and SET
autocommit = 1 commit the open transaction; when it holds earlier statements, the app asks before
running one. Other statements that commit, such as OPTIMIZE or FLUSH, are not asked about; in Manual
mode the run stops after them. Manual mode's START TRANSACTION releases LOCK TABLES; use Auto mode
with LOCK TABLES. On MySQL, after an error inside an open transaction, a following SHOW WARNINGS or
GET DIAGNOSTICS is empty; the error itself is still shown.

On DuckDB, by default any error inside the transaction fails it, after which only Roll back ends it.
DuckDB's `default_transaction_invalidation_policy` setting can spare parser and binder errors, such
as a missing table, in transactions begun after it is set.

On SQL Server, the check runs between batches (the script split on `GO`): a batch's statements have
all run before Dbento sees any of them, so a batch that commits midway runs to its end and the next
batch stops. An error that dooms the transaction rolls it back when its batch ends (error 3998), so
the next batch stops too.

## Keys per engine

`engine` takes `postgres`, `mysql` (alias `mariadb`), `mssql` (alias `sqlserver`), `sqlite`,
`duckdb`, `mongodb` (alias `mongo`), `surrealdb` (alias `surreal`), `redis` (alias `valkey`),
`dynamodb` (alias `dynamo`), `s3` or `libsql` (alias `turso`). A key that belongs to another engine is refused with `invalid`.

| Engine | Required | Optional |
| --- | --- | --- |
| `sqlite`, `duckdb` | `path` (relative paths resolve against the workspace folder) | none |
| `postgres` | `host`, `database`, `user` | `port` (5432), `secret`, `tls`, `tls_ca`, `tls_cert`, `tls_key`, `settings`, `databases`, `ssh`, `proxy` |
| `mysql` | `host`, `user` | `database`, `port` (3306), `secret`, `tls`, `tls_ca`, `tls_cert`, `tls_key`, `ssh`, `proxy` |
| `mssql` | `host`, `user` | `database`, `port` (1433), `secret`, `tls`, `tls_ca`, `databases`, `read_only_user`, `ssh`, `proxy` |
| `mongodb` | `uri` (`mongodb://` or `mongodb+srv://`) | `secret`, only with a user in `uri` (`"none"` is always accepted), `ssh`, `proxy` |
| `surrealdb` | `host`, `namespace`, `database` | `port` (8000), `user`, `auth_level` (`root`, `namespace` or `database`, required with `user`), `secret` (only with `user`; `"none"` is always accepted), `tls`, `tls_ca`, `ssh`, `proxy` |
| `redis` | none | `host` (`127.0.0.1`), `port` (6379), `database` (a DB index, `0`), `user`, `secret`, `tls`, `tls_ca`, `tls_cert`, `tls_key`, `ssh`, `proxy` |
| `dynamodb` | none | `region`, `endpoint`, `access_key_id`, `profile`, `secret` (only with `access_key_id`, and never `"none"` there), `consistent_read` (bool), `ssh`, `proxy` |
| `s3` | none | `region`, `endpoint`, `access_key_id`, `profile`, `secret` (only with `access_key_id`, and never `"none"` there), `virtual_hosted` (bool, only with `endpoint`), `buckets` (a non-empty list of distinct bucket names, each without whitespace, a comma or `/`) |
| `libsql` | `url` | `secret` (`"keychain"` by default, `"none"` for a server without auth), `tls_ca` |

Further rules:

- `tls` is `"verify"` or `"off"`. Postgres, MySQL and Redis default to `off` on `localhost`, a
  loopback address or a unix socket directory (a host starting with `/`), else `verify`. SQL
  Server and SurrealDB default to `verify` on every host. `tls_cert` and `tls_key` go together and
  need `tls = "verify"`.
- `settings` (Postgres only) is a table of strings. A name is an identifier or two identifiers
  joined by one dot. `client_encoding`, `bytea_output`, `statement_timeout` and
  `default_transaction_read_only` are reserved.
- `databases` (Postgres and SQL Server) is `"all"` or a non-empty list of distinct names matching
  `[A-Za-z0-9_-]+`; SQL Server also refuses two names that differ only in case. Each database is a
  child connection named `<parent>/<database>`.
- `read_only_user` (SQL Server only) is the non-blank (not empty or only whitespace) reader user
  that read-only work impersonates.
- `endpoint` (DynamoDB and S3) is an `http` or `https` URL with no user, path, query or fragment. Plain
  `http` is allowed only to `localhost` or a loopback address. `region`, `access_key_id` and
  `profile` must be non-blank (not empty or only whitespace), and `profile` must not contain
  control characters.
- `profile` (DynamoDB and S3) names a profile in the AWS config and credentials files. It
  supplies its own keys, so it is exclusive with `access_key_id`. Without either, the credentials
  come from the AWS default chain.
- `url` (libsql) is `libsql://` (read as `https://`), `https://`, or `http://` only to
  `localhost` or a loopback address, with a host. A path is allowed as a proxy prefix. It holds
  no user, query or fragment; a `tls` parameter is refused with a pointer to
  `http://127.0.0.1:<port>` for a local server without TLS.
- `ssh` is a sub-table; see [SSH tunnels](#ssh-tunnels).
- `proxy` is a sub-table; see [Proxies](#proxies).

## SSH tunnels

A server connection (`postgres`, `mysql`, `mssql`, `surrealdb`, `redis`, `mongodb` or `dynamodb`) may be
reached through an SSH tunnel, written as a sub-table directly under its entry:

```toml
[connections.prod.ssh]
host = "bastion"
```

| Key | Meaning | When absent |
| --- | --- | --- |
| `host` (required) | the SSH host or a `Host` alias of `~/.ssh/config` | refused |
| `port` | the SSH port, 1-65535 | `Port` from `~/.ssh/config`, else 22 |
| `user` | the SSH user | `User` from `~/.ssh/config`, else the local user |
| `auth` | `"agent"`, `"key"` or `"password"`: only that way is tried | the agent, then key files, then a stored password, then keyboard-interactive |
| `identity_file` | the private key; `~/` is the home folder, a relative path the workspace folder | `IdentityFile` from `~/.ssh/config`, else `~/.ssh/id_ed25519`, `id_ecdsa` and `id_rsa` |
| `keepalive` | whether the tunnel sends keepalives (bool) | `true` |
| `jump` | jump hosts, outermost first, each `[user@]host[:port]`, `ssh://[user@]host[:port]` or `[user@][v6]:port` | `ProxyJump` from `~/.ssh/config`; `[]` connects directly |

The connection's own `host` and `port` are then resolved on the SSH host's side. Values written
in `dbento.toml` win over `~/.ssh/config`. A derived child connection uses its parent's tunnel.

Keyboard-interactive is also tried after a partial success, and on jump hosts. Its first round takes
the stored SSH password unasked only when it is one hidden question containing "password", and
not after a server that listed `password` refused that password in the same connect (if the
server refused it before saying which methods it takes, the password still fills the question once).
Every other question goes to a person: the app's prompt, or the terminal for `dbento` when stdin
and stderr are both terminals. `auth = "password"` fills the password question but never asks a
person. The MCP server never asks and refuses such a server. Each connect makes one attempt, the
app's sessions of one connection and its derived children share one SSH connection, so a
one-time-code server asks once until it closes (Test connection always signs in on its own), and
while someone types, a session to the same SSH address can time out when all four of its handshake
slots are held. Answers are never stored or logged.

For MongoDB, the hosts in `uri` and the members a replica set reports are resolved on the SSH
host's side, while the SRV and TXT records of a `mongodb+srv` uri are resolved on this machine.

For DynamoDB, the `endpoint` host is resolved on the SSH host's side and its certificate is
checked against that name; a plain `http` endpoint must then be the SSH host's own loopback.
Credentials are still resolved on this machine. `HTTPS_PROXY`, `HTTP_PROXY` and `ALL_PROXY` are
never used; a connection reaches a proxy only through its `proxy` table.

Refused with `invalid` when the file is read:

- `ssh` on `s3`, `sqlite` or `duckdb`;
- `ssh` on `libsql`;
- `ssh` on a Postgres connection whose `host` is a unix socket directory (starts with `/`);
- `ssh` on a MongoDB connection whose `uri` names a unix socket host (ending in `.sock`);
- an empty or blank `host`, a `port` of 0, or an `auth` word other than the three above;
- `identity_file` together with `auth = "agent"` or `auth = "password"`;
- a `jump` that is not a list of strings, or an entry with an empty or `-`-led user, a user
  with spaces, a host other than letters, digits, `.`, `-` and `_` (or an IPv6 address in
  `[]`), a host starting with `-`, more than one `:` outside `[]`, a port outside 1-65535, a
  `,` anywhere, or `%` in the `ssh://` form;
- any other key in the table, and a `password` key, which is refused as a secret.

Refused when the connection is opened, since `~/.ssh/config` is read then, never at load.

With `ssh` on the PATH, `host` is resolved by `ssh -G`, so `Match` blocks and `%` tokens work.
Dbento then refuses:

- a resolved `ProxyUseFdpass`, `HostKeyAlias`, `KnownHostsCommand`, `UserKnownHostsFile`,
  `GlobalKnownHostsFile`, `RevokedHostKeys` or `CanonicalizeHostname` that differs from
  OpenSSH's default, for the host or any jump host;
- a `ProxyCommand` on any jump host but the first dialled, or on a host routed by a non-empty
  `jump` list, and `ProxyCommand -` on any host;
- in a `ProxyCommand`, a `%` token other than `%h`, `%n`, `%p`, `%r` and `%%`, or a `%h` or
  `%r` value holding anything but letters, digits, `.`, `_`, `-`, `:` and `@` (or starting
  with `-`);
- an `IdentityFile` `%` token other than `%d`, `%u`, `%h`, `%r`, `%p` and `%%`, when
  `dbento.toml` does not set `identity_file`, and such a token in any `CertificateFile`;
- an `IdentityAgent` holding `${`, or a `$` not followed by a plain variable name;
- a `host` holding anything but letters, digits, `.`, `-`, `_` and `:`, or starting with `-`;
- any failure or timeout of `ssh`; the host is then never read another way.

A `ProxyCommand` on the first server dialled runs on Unix through your shell, in your home
directory, and is not supported on Windows.

It follows the resolved `ProxyJump` (unless `jump` is written) the way `ssh -J` does: each jump
host gets its own `ssh -G` call with the entry's user and port as `-l` and `-p`, and every
entry but the first, and a host routed by `jump`, is resolved with `-o ProxyJump=none`. Unlike
`ssh -J`, a `ProxyCommand` on any jump host but the first dialled, or on a host routed by a
non-empty `jump` list, is refused rather than ignored. A `ProxyJump` entry is read by the same
rules as a `jump` entry, before `ssh` runs for it, and a loop, more than 8 jump hosts or the
same host and port twice is refused.

Without `ssh` on the PATH, Dbento reads `~/.ssh/config` itself and refuses:

- a `Match` block anywhere in `~/.ssh/config` or a file it `Include`s;
- `ProxyCommand` (other than `none`) for the host;
- a `%` token in a value Dbento would use: `HostName`, `IdentityAgent`, `CertificateFile`,
  and `User` or `IdentityFile` when `dbento.toml` does not set them;
- an `IdentityAgent` holding `${`, or a `$` not followed by a plain variable name;
- an `IdentitiesOnly` other than `yes`, `no`, `true` or `false`.

It follows the host's `ProxyJump` (unless `jump` is written) the way `ssh -J` does: each jump
host is resolved from its own `Host` block, and only the first entry's own `ProxyJump` is
followed. It refuses, before any traffic:

- a jump host whose `ProxyCommand` is set, or a `%` token in its `HostName`, `User`,
  `IdentityFile`, `IdentityAgent` or `CertificateFile`;
- a `ProxyJump` entry it cannot read, by the same rules as a `jump` entry;
- a loop, more than 8 jump hosts, or the same host and port twice in the route.

In each of these cases, write `host`, `port`, `user` and `identity_file` in `dbento.toml` instead.

An `identity_file` written as an absolute path outside the home folder loads with a warning,
since a teammate sharing the workspace will rarely have the key at that path; prefer `~/` or a
`~/.ssh/config` alias.

### Agent and identities

Both ways of reading `~/.ssh/config` honour three more settings, for the host and for every jump
host on its own:

- `IdentityAgent` picks the agent that host signs in with: `none` asks no agent,
  `SSH_AUTH_SOCK` or `$SSH_AUTH_SOCK` asks the one the environment names, `$NAME` reads that
  variable when connecting, and anything else is a socket path, with `~/` and relative paths
  taken against the home folder. A named agent that is unset, missing or not answering ends the
  agent step; Dbento never falls back to the default agent. On Windows only named pipes
  (`\\.\pipe\...`) are reached this way.
- `IdentitiesOnly yes` offers only the agent keys an identity file names, by its public half:
  `<file>.pub`, the file itself, or the public section of an OpenSSH private key. The agent's
  certificates for those keys are offered too, and a failed sign-in counts the keys left out.
- `CertificateFile` certificates are offered first, with the matching key file or a key the
  agent holds.
  `${VAR}` in the path is not expanded. A certificate nothing could be paired with says so in a
  failed sign-in, naming where its key was looked for.

Without `ssh` on the PATH, three limits apply that `ssh -G` does not have:

- only one `CertificateFile` per host is read;
- within one `Host` block the last `IdentityAgent`, `IdentitiesOnly` and `CertificateFile` line
  wins, where OpenSSH takes the first;
- a quoted `IdentityAgent` has `\\` read as `\`, so write a pipe path unquoted.

### Certificates

A line `@cert-authority <patterns> <CA public key>` in Dbento's `ssh_known_hosts` or the user's
`known_hosts` makes Dbento ask a host it names for a host certificate. The patterns match like
OpenSSH's:

- a comma-separated list, with `*` and `?` globs, letter case ignored;
- a pattern starting with `!` that matches rules the line out for that host;
- a hashed `|1|` name matches only the exact name it was made from;
- the name matched is the host on port 22 and `[host]:port` on any other port, so
  `*.example.com` does not match `[db.example.com]:2222`; write `[*.example.com]:2222` for that.

`@cert-authority *` trusts that CA for every host Dbento connects to, jump hosts included. Name
only the hosts the CA really signs for.

A presented host certificate is trusted only when all of these hold, and is otherwise refused with
the first that fails and the line that refused it:

| Check | Refused as |
| --- | --- |
| no `@revoked` line holds the certificate's key or its CA | revoked key, or revoked CA |
| every `@revoked` line, and every `@cert-authority` line for the host, can be read | unreadable line |
| a matching `@cert-authority` line holds the CA that signed it, and the signature is valid | untrusted CA |
| the CA did not sign it with `ssh-rsa` (SHA-1) | SHA-1 signature |
| the current time is within its validity period | not yet valid, or expired |
| it is a host certificate, not a user certificate | not a host certificate |
| one principal equals the host name exactly; wildcard principals are not supported | wrong principal |
| it carries no critical options | unknown option |

A certificate from a revoked CA is refused outright. After any other failure the server's plain key
is checked against the plain lines: a plain line can still trust or refuse it, and a key no plain line
lists keeps the certificate's refusal. A failed certificate is never offered for trust.
`dbento ssh trust` stores plain keys only and is not needed for a host a `@cert-authority` line
covers; pinning that host's plain key would let a broken certificate (other than from a revoked
CA) connect through the plain-key check.

For signing in, Dbento offers user certificates held by the SSH agent, `<identity_file>-cert.pub`
next to a key file it opens, and each `CertificateFile` (see Agent and identities). A certificate is
not offered when it belongs to another key, is a host certificate, or is outside its validity period,
and a failed sign-in says why. RSA certificates sign in with the strongest RSA signature the
server lists, so OpenSSH 8.8 and later accept them, with a key file or the agent.

### Imported tunnels

`dbento import` writes a source's tunnel as this table, using only `host`, `port`, `user`,
`auth`, `identity_file` and `jump`. It never writes `keepalive` or a secret. A port the source
leaves unset (or sets to 0, DataGrip's unset) is left out, and so is `jump` when the source has
no jump hosts, so a `ProxyJump` in `~/.ssh/config` still applies. What each reader carries:

- DataGrip: the SSH configuration a data source names by id, looked up in the project's `.idea`
  and then in each JetBrains product folder's `options/sshConfigs.xml`, newest first; the first
  match wins. A key path under any auth but key, or one holding an IDE macro such as
  `$USER_HOME$`, is dropped with a warning. A configuration with a proxy, or a proxy setting
  that cannot be read, skips the data source. DataGrip has no jump hosts.
- DBeaver: the tunnel and its jump hosts. A tunnel kept in a network profile is used only when
  the profile's tunnel is enabled. A key pasted as text is never kept; with no key path beside
  it, that gets a warning.
- Beekeeper Studio: the tunnel, and its bastion host as the one `jump` entry. The bastion's key
  file has no place in the table and is dropped with a warning.

Host keys are always verified against `known_hosts`, so a source setting that skips that check
is not carried over; DBeaver's gives an `ssh_host_key_verified` warning. A tunnel Dbento cannot
express skips its connection with an `ssh_tunnel` reason whose detail names the gap:

- `config_missing`: DataGrip names no SSH configuration id, one no file holds, or the legacy
  inline form.
- `remote_forward`: a DBeaver tunnel forwards a remote port.
- `network_profile`: a DBeaver network profile holding the tunnel cannot be found.
- `too_many_jumps`: more than 8 jump hosts.
- `bad_host`: an SSH host, user or port it cannot write.
- `engine`: a SQLite connection.

A tunnel through a proxy skips with the `proxy` reason, and a tunnelled Postgres unix socket
with `unix_socket`. SSH passwords and key
passphrases saved by DBeaver or Beekeeper Studio go to the keychain under the login the tunnel
resolves to; one already there is kept. Every SSH secret still missing is listed as a
`dbento secret set` step.

## Proxies

A server connection (`postgres`, `mysql`, `mssql`, `surrealdb`, `redis`, `mongodb` or `dynamodb`) may
be reached through a SOCKS5 or HTTP CONNECT proxy, written as a sub-table directly under its entry:

```toml
[connections.prod.proxy]
type = "socks5"
host = "proxy.corp"
port = 1080
user = "alice"
```

| Key | Meaning |
| --- | --- |
| `type` (required) | `"socks5"` or `"http"` (an HTTP proxy's `CONNECT` tunnel) |
| `host` (required) | the proxy host |
| `port` (required) | the proxy port, 1-65535 |
| `user` | the proxy user; without it no proxy password is looked up and the proxy is offered no auth |

The connection's own host is sent to the proxy unresolved, so its name is resolved at the proxy,
and TLS still checks the certificate against the database host, not the proxy. The proxy user
and password are sent to the proxy in clear (SOCKS5 user/password auth, or HTTP Basic), so use a
proxy you trust on a network you trust. A derived child connection uses its parent's proxy.
Without `ssh`, a stored database password is tied to the proxy's type, host and port as well, so
one saved without a proxy, or for another proxy, is not sent through this one; beside `ssh` the
proxy is not part of that tie. `HTTPS_PROXY`, `HTTP_PROXY` and `ALL_PROXY` are never used; a
connection reaches a proxy only through its `proxy` table. A DynamoDB connection's credentials are
still resolved on this machine, directly.

Refused with `invalid` when the file is read:

- `proxy` on `s3`, `sqlite`, `duckdb` or `libsql`;
- without `ssh`, `proxy` on a Postgres connection whose `host` is a unix socket directory
  (starts with `/`);
- without `ssh`, `proxy` on a MongoDB connection whose `uri` names a unix socket host (ending in
  `.sock`);
- without `ssh`, `proxy` on a DynamoDB connection whose `endpoint` uses plain `http` (any letter
  case), even to a loopback address;
- a `type` other than `"socks5"` or `"http"`;
- an empty or blank `host`, or a `host` holding whitespace or a control character;
- a `port` of 0;
- an empty `user`, a `user` over 255 bytes, or one holding `:` or a control character.

A missing `type`, `host` or `port`, or any other key in the table, is refused with `parse`, and a
`password` key is refused as a secret.

### Proxy and SSH together

A connection may hold both `proxy` and `ssh`. The proxy then carries only the TCP link to the
first SSH server: the first jump host, else the `ssh` host, whose name the proxy resolves. The
database host is resolved by the SSH server, and the proxy sees only SSH traffic. A `ProxyCommand`
from `~/.ssh/config` on that first server is refused alongside a proxy.

## AI access

A `postgres`, `sqlite`, `mysql`, `mariadb` or `mssql` (SQL Server) connection may carry an `ai` sub-table that shapes
every MCP session on it: the login those sessions use, and the columns whose values the AI may not
read.

```toml
[connections.prod.ai]
user = "dbento_ai"
hidden = ["public.users.email", "public.users.ssn"]
```

| Key | Meaning |
| --- | --- |
| `user` | Postgres, MySQL and MariaDB: the login every MCP session uses instead of the connection's `user`. Required when `hidden` is not empty. It needs its own password in the keychain, never the main one. SQL Server: a database user, ideally `CREATE USER ... WITHOUT LOGIN`, which every AI session impersonates after the main login, with no password of its own. |
| `hidden` | the columns the AI may not read, as exact names with no patterns. Defaults to none. |

Names in `hidden`:

- Postgres: `schema.table.column`, or `database.schema.table.column` to apply to that database
  only. SQLite: `table.column`, in the `main` schema.
- SQL Server: the Postgres form. Every part, the database included, matches ignoring ASCII case,
  so `dbo.t.email` and `DBO.T.Email` are the same column; on a case-sensitive collation a name
  cased differently from the server's fails the check as unseen.
- MySQL and MariaDB: exactly three parts, `database.table.column`. The database and table match
  as written and the column ignoring ASCII case, as the server resolves them; on a server with
  `lower_case_table_names` set, a differently cased database or table name fails the check.
- Each part is taken literally, with no case folding. A part that holds `.` is double-quoted, as
  in SQL, and `""` inside quotes is one `"`: `public."Odd.Table".email`.
- Postgres names match as stored, so `public.t.email` and `public.t.Email` are two columns; SQLite
  names match regardless of ASCII case, as SQLite resolves them.
- On a connection with `databases`, every name must have four parts. A 3-part name applies to
  whatever database the session is on; a 4-part name only when the session's database is its
  first part.

Both keys are optional, and an empty `ai` table is allowed. A derived child connection inherits
its parent's `ai` table. MCP schema tools still show hidden columns' names and types; only their
values are hidden.

Refused with `invalid-ai` when the file is read:

- `ai` on an engine other than `postgres`, `sqlite`, `mysql`, `mariadb` or `mssql`;
- `ai.user` on `sqlite`, or an empty or blank `ai.user`;
- a non-empty `hidden` on `postgres`, `mysql` or `mssql` without `ai.user`;
- `ai` on a connection with `tls_cert`, since the same client certificate would log the AI in as
  the main user.

Refused with `invalid-hidden`, naming the entry (by its place where it may hold a login): a wrong number of parts, an empty part, an
unclosed or stray quote, a name listed twice, a name without its database part on a connection
with `databases`, or a MySQL name without exactly three parts. Any other key in the table is
refused with `parse`.

On MySQL and MariaDB, grant the AI login ``REFERENCES (`col`)`` on each hidden column. It shows
the column to the login and reads nothing, so a typo in a name fails the check instead of hiding
nothing. On MariaDB a hidden column hides its whole table, since `HANDLER` in older releases reads
every column once the login can select any. Also on MariaDB, if the marker was the login's only grant on the
database, revoking it leaves a login that cannot connect with that database selected: the session
fails with a connection error (access denied to the database) instead of the missing-marker
message. Grant the marker back.

## Secrets

No secret is ever written in `dbento.toml`.

- A key named `password`, in any letter case, at any depth (including inside arrays and inline
  tables), is refused with `password` and its dotted key, such as `connections.a.settings.password`.
- `secret` says where the secret comes from: `"keychain"` (the default for server engines),
  `"none"`, or `{ env = "NAME" }`. Any other word is refused without quoting it, since it may be
  the password itself.
- `{ env = "NAME" }` only reads a variable named `DBENTO_SECRET_` followed by one or more ASCII
  letters, digits or `_`, such as `DBENTO_SECRET_SHARED`. Loading accepts any name; the refusal
  happens when the secret is read, fails only that connection, and does not quote the refused
  name. The message names the `DBENTO_SECRET_<NAME>` variable to export instead.
- A secret read from the environment, through `{ env }` or the `DBENTO_SECRET_<NAME>`,
  `DBENTO_AI_PASSWORD_<NAME>`, `DBENTO_SSH_PASSWORD_<NAME>`, `DBENTO_SSH_JUMP_PASSWORD_<HOP>` and
  `DBENTO_PROXY_PASSWORD_<NAME>` fallbacks, is pinned on each machine to the target it was first
  sent to. A connection that later points the same variable at another target is refused before
  connecting until `dbento secret pin <connection>` confirms the new target. Key passphrase variables, `DBENTO_SSH_JUMP_KEY_PASSPHRASE_<HOP>`
  included, are not pinned.
- A saved password, from the keychain or the environment, is also tied to the connection's
  effective `tls` mode and, with a `tls_ca`, to that path and the file's contents, so a changed
  CA file asks for the password again. A password saved by an older Dbento carries over on its
  own, except for a remote connection with `tls = "off"` or any connection with a `tls_ca`: those
  wait for `dbento secret pin <connection>` or the app's confirm.
- A MongoDB `uri` is refused with `secret` (key `uri`) when any `:` appears anywhere before its
  last `@`, since a password may hold `/` and `?`. This also refuses an `@` written after a
  `host:port`, as in `mongodb://h:27017/db?appName=a@b`: write that `@` as `%40`. The uri is
  also refused when it holds the option `tlsCertificateKeyFilePassword`, `proxyPassword`,
  or `authMechanismProperties` holding `AWS_SESSION_TOKEN`. Option keys match in any case.
- A MongoDB `uri` holding `proxyHost`, `proxyPort` or `proxyUsername` is refused with `invalid`
  on every MongoDB connection, since Dbento sets the proxy itself.
- A DynamoDB or S3 `endpoint` holding a user or password is refused with `secret` (key `endpoint`).
- A libsql `url` holding a user, a password or an `authToken` parameter (any letter case) is
  refused with `secret` (key `url`); the token goes in the keychain or a `DBENTO_SECRET_*`
  variable.
- A MongoDB `uri` port, when written for a host, must be ASCII digits in 1-65535, bracketed IPv6
  hosts and `mongodb+srv://` included; otherwise `invalid`. The message never quotes the uri, so a
  uri such as `mongodb://u:secret/` can never be shown as the connection's target.

No error message quotes the value of `uri`, `endpoint` or `secret`.
No error message quotes the value of a libsql `url` either.

Any other text an error quotes from the file, such as an unknown engine, key or colour, is replaced
by `(withheld)` where it may hold a login: with a `:` or an `@` in it, `%3A` and `%40` included, or a
password set by name, as in `pwd=x`. That covers the `name`, `folder` and `key` of an error too:
there a withheld part also gives its line, as in `(withheld, line 7)`. A withheld
entry of `databases` or `ai.hidden` is named by its place in the list. An entry of `ssh.jump`
is always named that way, and neither a refused Redis `database` nor a value of the wrong type is ever
quoted.

An SSH tunnel's password and key passphrase are secrets too, kept in the OS keychain beside the
database secret, or read from `DBENTO_SSH_PASSWORD_<NAME>` and `DBENTO_SSH_KEY_PASSPHRASE_<NAME>`
when the keychain has none (`<NAME>` is the connection name upper-cased, `-` written `_`). The stored SSH password is tied to the resolved `user@host:port`, so a
changed SSH host, port or user does not reuse it.

Each jump host has its own keychain entries for a password and a key passphrase, tied to the jump
host's resolved `user@host:port` and sent only to that login, so a changed jump host login does not
reuse the entry. Without a keychain entry, a jump host's password is read from
`DBENTO_SSH_JUMP_PASSWORD_<HOP>`, `<HOP>` being the jump host as written (a `jump` entry's host or
the `~/.ssh/config` `Host` name, never its user or port), upper-cased, with every character other
than `A`-`Z` and `0`-`9` written `_` (`jump-1.example.com` reads
`DBENTO_SSH_JUMP_PASSWORD_JUMP_1_EXAMPLE_COM`). The value is pinned to the jump host login it
first went to. Names that map to one variable (`bastion-1` and `bastion.1`, or `ops@bastion` and
`root@bastion`) share it: the first use pins one login, and `dbento secret pin` can add the other,
which then receives the same value. A jump host's key is opened with its own passphrase first:
its keychain entry, else `DBENTO_SSH_JUMP_KEY_PASSPHRASE_<HOP>` with the same `<HOP>` naming
(`DBENTO_SSH_JUMP_KEY_PASSPHRASE_JUMP_1_EXAMPLE_COM`). That variable unlocks a local key and is
never sent, so it is not pinned. Then the key is tried with the connection's key passphrase (the
keychain entry, or `DBENTO_SSH_KEY_PASSPHRASE_<NAME>`).

A proxy password is used only with `proxy.user`. It is kept in the OS keychain beside the
database secret, tied to `<type>://<user>@<host>:<port>` (an IPv6 host in `[]`), so a changed
proxy type, host, port or user does not reuse it. When the keychain has none it is read from
`DBENTO_PROXY_PASSWORD_<NAME>`, `<NAME>` being the connection name, or a derived child's parent,
upper-cased with `-` written `_`.

The AI login (`ai.user`) has its own password, never the connection's main one. It is kept in
the OS keychain under the connection's name, or a derived child's parent, tied to the
connection's target with `ai.user` as the account, so a changed `ai.user`, host or port does not
reuse it. When the keychain has none it is read from `DBENTO_AI_PASSWORD_<NAME>`, named like the
proxy variable. It is required: without it an AI session refuses to connect rather than log in
any other way. A `secret = "none"` connection's AI login takes no password. After a
rename, the app moves the AI password along with the connection's other secrets; without the app,
store it again under the new name.

The full MongoDB driver syntax check is not part of the format: Dbento runs it when it connects
and when it saves a connection, so a malformed but secret-free uri fails that one connection only.

## Folders and colours

A folder path is `/`-separated, for example `Prod/EU`. Every segment is non-empty, has no leading
or trailing whitespace and no control character. Zero-width characters (U+200B, U+FEFF) are
dropped before the path is read. A folder table holds only `color`.

A connection's effective colour is its own `color`, else the colour of the nearest ancestor
folder (its own folder included) that declares one, else none. Folders a connection names but
`[folders]` does not declare still exist in the tree, without a colour of their own.

A red folder also turns on `confirm_writes` for its connections unless they set it.

## The `queries/` folder

Saved queries are files below `queries/` with the extension of their language, in any case:

| Extension | Language |
| --- | --- |
| `.sql` | SQL |
| `.js` | MongoDB shell |
| `.surql` | SurrealQL |
| `.redis` | Redis commands |
| `.partiql` | PartiQL |
| `.s3` | S3 commands |

- The first folder below `queries/` names the connection the file runs on:
  `queries/app-prod/report.sql` runs on `app-prod`. A file directly in `queries/` binds nothing.
  Under a parent with `databases`, `queries/<parent>/<database>/...` runs on the child
  `<parent>/<database>`, and a file directly in `queries/<parent>/` runs on the parent.
- Every read and write stays inside `queries/`: a path that leaves it, lexically or through a
  symlink, is refused.
- A query file is at most 16 MiB (`MAX_QUERY_FILE_BYTES`, 16777216 bytes) and must be UTF-8.

## The `snippets/` folder

Each file is one snippet that the desktop app's SQL editor offers. Typing the start of its word as
the first word of a statement shows it in the completion list; accepting it inserts the file's
text. Nothing runs until you run it. For a single database file opened on its own, no folder is
read.

| File | Offered on |
| --- | --- |
| `snippets/<word>.sql` | PostgreSQL, SQLite, libSQL, MySQL and MariaDB, SQL Server and DuckDB |
| `snippets/<word>.<engine>.sql` | One engine: `postgres`, `sqlite`, `libsql`, `mysql`, `mssql` or `duckdb` |

- `<word>` is 2 to 32 letters (A to Z), digits or `_`, starting with a letter. Case does not
  matter anywhere in the name. Names Windows reserves, such as `con`, `nul` and `com1`, are
  refused on every system.
- Every other engine name is refused here, including those `dbento.toml` takes: write `mysql` for
  `mariadb`, `mssql` for `sqlserver` and `libsql` for `turso`.
- On its engine, `<word>.<engine>.sql` is offered instead of `<word>.sql`.
- A file never replaces a snippet that comes with Dbento. With the same word both are offered, the
  built-in one first, and yours says `workspace snippet`.
- Files in subfolders, files with another extension and names starting with `.` are ignored.

The whole file, in UTF-8, is the text to insert. `snippets/recent.postgres.sql` could hold:

```sql
SELECT ${1:*}
FROM ${2:table}
WHERE created_at > now() - interval '${3:1 day}'
ORDER BY created_at DESC
LIMIT ${4:100};
```

| Write | Meaning |
| --- | --- |
| `${1}` | A stop. Tab goes to the next number, Shift+Tab back. |
| `${1:text}` | A stop that holds `text`, selected on arrival so that typing replaces it. |
| `${0}` or `${0:text}` | Where Tab ends. Without it, the end of the text. |
| `\${` | A plain `${`. |
| `\}` and `\\` | A plain `}` and `\`, inside a stop's text only. |

Everything else is taken as it is, `$1` and `$$` included. A stop's number is 0 to 999, is used
once, and has no leading zero. Stops cannot stand inside each other, and a file has at most 50 with
the final one. Line breaks at the end of the file are dropped, and lines after the first are
indented like the line you typed the word on.

A file is refused when one of these holds. A line above the editor names the first such file with
the reason and counts the rest, and **Show all** lists every one:

- its name or engine is wrong, or another file's name differs from it only in case (then both are);
- it is a link or not a regular file;
- it cannot be read, is larger than 16 KiB, is not UTF-8, or is empty;
- it holds a hidden character: a control character other than tab and line breaks, a zero-width,
  filler or text-direction character, a space other than the ordinary one, a variation selector (as
  in some emoji), or a private or unassigned code point. A byte order mark at the start is allowed;
- a stop is malformed.

The other files still load. A file that could not be read may need **Reload** once it is fixed. The
folder holds at most 48 `.sql` files and 1,000 entries of any kind; with more, none load.
`snippets/` itself must be a real folder, not a link. When too many database files are in use at
once, the files not read yet are left out until you reload.

In a team workspace the folder is synced like `queries/`. If `.gitignore` excludes it, new files in
it stay out of the sync, while files the team already tracks still follow. New databases, their side
files and keys stay out whatever `.gitignore` says: `*.db`, `*.db3`, `*.sqlite`, `*.sqlite3`,
`*.duckdb`, `*.wal`, `*-wal`, `*-shm`, `*-journal`, `*.pem`, `*.key`, `*.p12`, `*.pfx` and
`.dbento-export-*`. To share one, add it once with `git add -f` and commit it.

These patterns match folders too, such as `queries/trade-journal/` of a connection `trade-journal`. A
sync asks about the saved queries in such a folder and sends them after a yes; later edits follow,
and a new query there is asked about again. Every other file in it goes only by `git add -f`, and
`git status` shows the folder as ignored. After you rename the connection in Dbento, new queries
there sync without a question, and those that a sync has asked about still wait for your answer. If
you rename the folder by hand, everything in it but databases and keys goes to the team, also what
you kept. To keep the folder to yourself without the question, add it to `.git/info/exclude`. Keep
private files outside `snippets/`. Nothing looks for secrets in snippets, so never write one there.
A new link inside these folders stays on your machine.

A sync never overwrites a file of yours that it has not saved. It stops, names the file and changes
nothing when:

- the team added a file where you have one that stayed out of the sync, or changed a file Dbento does
  not sync, such as `README.md`, that you changed too. Move yours out of `queries/` and
  `snippets/` to keep it to yourself, then sync again; under a new name inside them it syncs like a
  new file, also if you had kept it here. The team's file then takes its place, and what you saved is
  sent after that. A missing file that Dbento does not sync does not stop a sync: the team's version
  is written;
- the team changed a file that you staged by hand, or a query that git was told not to look at. Commit
  it or undo that in git; a member who may only read has to undo it;
- a file still has a conflict from git, as after `git stash pop`, or a `git revert` or
  `git cherry-pick` is not finished. Settle or undo it in git;
- the team changed a SQLite database that has a `-wal` or `-journal` file beside it. Close the
  database and move both files out of the folder;
- `queries/`, `snippets/` or a folder in them that holds files of the team is a link, a file or a
  folder that cannot be read;
- a link stands where the team has a file. A folder may take the place of a query or snippet, once
  it holds a file that syncs, but not that of `dbento.toml`.

Anything else that is gone from these folders is deleted for the team as well, and a file that is
empty here becomes empty for the team. Before a sync takes much of what the team has, it stops and
asks. It does so when these are missing, or are here with 0 bytes while the team's have text:

- `dbento.toml`; or
- `.gitignore`, as its rules would go for the whole team; or
- five or more files of `queries/` and `snippets/` together; or
- two or more files that are at least half of the team's files in one of the two folders.

Without `.gitignore`, your own files that it kept on this machine would be sent as well. The question
names them all, and nothing of them is saved before you answer. When there are any it asks too if a
`.gitignore` further down, such as `queries/.gitignore`, is gone or empty, or one that the team does
not have. A file that you only shortened never counts, nor does one that the team has empty already.
If git was told not to look at such a `.gitignore`, no answer could settle its loss. The sync then
stops, and names the flag and the command that takes it off. After that it asks as usual.

Deletes that an earlier sync saved but could not send count too. A file that only moved or was
renamed within these folders is not missing, nor is one that git was told not to look at. A file
that was renamed and edited is, and so is one that moved anywhere else, or whose place a git
repository took. Of several missing files with the same text, each new file with it stands for one.

Until you answer, nothing is sent. You can sync anyway, which deletes or empties the files for
everyone, or bring them back. If the team changed or deleted some of them meanwhile, those stay as
the team has them. In a script, the sync stops with exit code 6 and prints the two commands:
`dbento team sync --delete <CODE>`, where the code stands for just these files, and
`dbento team sync --bring-back`, which puts every missing file and the text of every emptied one
back, even one that needs no question. One that the team deleted as well stays gone, but for a
`.gitignore` that kept files here. If such files were saved for the team but not sent yet, they are
taken out of what the next sync sends, and it names them. If something stands in the place of a
missing file, such as a folder of that name, it says so, and you move that away first.

Files are kept on this machine only as long as the team has the `.gitignore` too. If the team deletes
or changes it, a sync takes that over, and a later one sends your files as new ones without a
question, even if you brought it back before. Move such files out of `queries/` and `snippets/`
first.

Fewer files are deleted or emptied without a question. That goes for the only file of a folder, for
several small deletes in a row once each was sent, and for the few files still missing from a folder
that you partly refilled. So put a folder's files back before you sync.

After an interrupted sync, the next one puts the files back first. If something else was in their
place by then, it keeps a copy and says where. If git was cut off and left a lock file, the sync
names the lock file; delete it only when no other program is using the folder.

Versions of Dbento from before this folder existed ignore it and never commit it. A snippet
changed by hand there can stop that version's sync until the change is committed or undone.

## Conflicts in a team workspace

When you and the team changed the same file, a sync puts the team's version in the folder and saves
yours until you settle the conflict. It is never sent to the team server, and no other clone has it.
Your versions are inside the folder's git data, normally in the hidden folder
`.git/dbento-conflicts/`. They are plain files that you can open or copy:

| Path | Holds |
| --- | --- |
| `<n>/mine/<path>` | your text, byte for byte, at the file's own path |
| `<n>/deleted/<path>` | an empty file, when you had deleted the file |
| `<n>/about` | a line each: what kind of conflict it is, the git id of what the team's side put there (`-` for nothing), and the path in hex |
| `new-*`, `old-*`, `moving-*` | work in progress; the next sync finishes or undoes it |
| `left-*` | files that another program, such as your editor, had put beside a version that is settled now |

Each conflict has its own number, and a higher one is newer. A second conflict on a file is saved
beside the first and never replaces it. The same text of the same file is kept once.

You may edit your version where it is; what you save there is what you settle. An editor often puts
files of its own beside it, which may hold unsaved text. They are no conflicts, and Dbento never
deletes them: once the conflict is settled they are in `left-*`, which you can delete.

- The versions move with the folder. A second clone or a git worktree has its own.
- On Linux and macOS only you can read them. A file you settle has its usual rights again.
- **Deleting the whole folder, or its `.git`, deletes them too.** Settle the conflicts first, or copy
  the files out.
- `dbento team unlink` keeps them, and so does joining again in the same folder.
- `git worktree remove` deletes the versions of that worktree without a warning.
- `git clean` and switching branches do not touch them. Do not edit `about` or rename anything.
- If an entry cannot be read, the sync fails and names its folder, and the other conflicts are listed
  as ever. Update Dbento, or move that folder out of `dbento-conflicts/`.

`dbento team sync` and `dbento team status` list every open conflict with the commands that settle
it, and a sync that went well then exits with code 4, or with 1 if an entry cannot be read. The
commands name the version by its code (`--copy CODE`), so one that you paste later settles that
version or nothing. `dbento team sync --help` lists every exit code.

Dbento replaces a file in the folder only if it still is what the sync put there, or if you agreed to
replace that very text. Anything saved there since is kept.

Older versions of Dbento kept these copies in their own data folder instead, on Linux
`~/.local/share/dbento/team-conflicts/`. They still count as open conflicts, are listed with their
path and are settled in the same way, as long as the workspace folder has not moved. Files there
with the name of an editor's or a file manager's own file, such as `.a.sql.swp`, are left alone.

## Error codes

`OpenError::code()` returns one of these codes:

| Code | Meaning | Names |
| --- | --- | --- |
| `not-found` | No `dbento.toml` in the folder (or its parents, when discovering). | |
| `io` | The file exists but cannot be read. | |
| `parse` | Not valid TOML, a missing or non-integer `dbento`, a key the format does not know, or a value of the wrong type or range for its key (such as `read_only = "yes"` or `port = 70000`). | |
| `password` | A `password` key. | `key` |
| `unsupported-version` | `dbento` is an integer other than 1. | |
| `invalid-name` | A connection name outside `[A-Za-z0-9_-]+`. | `name` |
| `invalid` | A connection's keys are wrong for its engine. | `connection` |
| `invalid-folder` | A `[folders]` path or colour is wrong. | `folder` |
| `secret` | A secret in a MongoDB `uri`, a DynamoDB or S3 `endpoint`, or a libsql `url`. | `connection`, `key` |
| `invalid-ai` | A connection's `ai` table is wrong for its engine, its `ai.user` or its `tls_cert`. | `connection` |
| `invalid-hidden` | One `ai.hidden` entry is malformed, repeated, or lacks its database part. | `connection`, `name` |

### Precedence

Reading stops at the first fault, checked in this order:

1. TOML syntax (`parse`).
2. The `dbento` version (`parse` or `unsupported-version`).
3. A `password` key anywhere (`password`), so it wins over an unknown key.
4. The typed shape with unknown keys refused (`parse`).
5. Folders, in key order (`invalid-folder`).
6. Connections, in name order. Each checks its name (`invalid-name`), then its keys for the engine
   (`invalid`), then the `uri` or `endpoint` (`invalid` or `secret`). A MongoDB `secret` is
   checked after the `uri`, whose user it depends on. The `ai` table comes last (`invalid-ai`, then
   `invalid-hidden` per entry in order).

The `endpoint` check tests that the value parses and is `http` or `https` before it looks for a
user, so `ftp://u:p@h` reports `invalid`, not `secret`.

## Fixtures

`fixtures/` holds example workspaces that the crate's tests read with `Workspace::from_text`:

- `fixtures/valid/<case>/dbento.toml` opens. Its `expect.toml` holds one
  `[connections.<name>]` table per connection, with `read_only = <bool>` and, when the effective
  colour exists, `color = "<colour>"`.
- `fixtures/invalid/<case>/dbento.toml` fails. Its `expect.toml` holds `code = "<code>"`, plus
  `key = "<dotted key>"` and `connection = "<name>"` where the error names them. `connection`
  is compared with the connection of `invalid` and `secret`, and with the name of `invalid-name`.

Each invalid case holds exactly one fault, except `password-wins`, which pins step 3 of the
precedence, and `dynamodb-endpoint-scheme-first`, which pins the endpoint order. No fixture holds
a real secret: any password-shaped value is the literal `x`.
