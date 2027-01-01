# <img src="assets/icon/dbento-32.svg" alt="" width="40" height="40" align="top"> Dbento

**A fast, native database client.** Dbento is free and open source, written in Rust and drawn on the GPU: no Electron, no webview. It comes as a desktop app, a command line, and an MCP server that gives an AI client read-only access to your databases by default. It speaks SQL to Postgres, SQLite, libSQL (Turso and sqld), MySQL, SQL Server and DuckDB, and each NoSQL store's own language to MongoDB, SurrealDB, Redis and DynamoDB, and it browses Amazon S3 and S3-compatible object stores read-only. Server connections can go through an SSH tunnel or a SOCKS5 or HTTP proxy. The name is db + bento: data in neat compartments.

![Dbento with the demo shop open: the explorer on the left, a saved query in the editor and its result in the grid](assets/screenshots/hero.png)

## Why Dbento

- **Native and fast.** The desktop app is built on GPUI and rendered through the GPU. Results stream into a virtualized grid, so a large result scrolls as smoothly as a small one.
- **Your workspace is a folder.** Connections live in `dbento.toml` and saved queries in plain text files, so a team can review them in git. No password is ever written to a file.
- **The database enforces safety.** Where the database can hold a connection to reads, it does, rather than Dbento guessing from the SQL whether a statement writes. Where it cannot, Dbento refuses the writes it can see and calls the session best effort.
- **AI access with you in the loop.** The MCP server is read-only by default. A write runs only after you approve that exact call in the desktop app, and the AI can never approve itself.

## Supported databases

| Database | `engine` in `dbento.toml` | Query language | Saved query files |
| --- | --- | --- | --- |
| PostgreSQL | `postgres` | SQL | `.sql` |
| SQLite | `sqlite` | SQL | `.sql` |
| libSQL: Turso Cloud and self-hosted sqld | `libsql` (or `turso`) | SQL, as SQLite | `.sql` |
| MySQL and MariaDB | `mysql` (or `mariadb`) | SQL | `.sql` |
| SQL Server | `mssql` (or `sqlserver`) | T-SQL | `.sql` |
| DuckDB | `duckdb` | SQL | `.sql` |
| MongoDB | `mongodb` (or `mongo`) | a subset of mongosh: `find`, `aggregate`, `insertOne`, `updateMany` and more | `.js` |
| SurrealDB | `surrealdb` (or `surreal`) | SurrealQL, over WebSocket | `.surql` |
| Redis and Valkey | `redis` (or `valkey`) | Redis commands, one per line | `.redis` |
| Amazon DynamoDB | `dynamodb` (or `dynamo`) | PartiQL | `.partiql` |
| Amazon S3 and S3-compatible stores | `s3` | S3 browse commands, one per line or `;`: `ls`, `ls [-r] s3://bucket[/prefix]`, `stat s3://bucket/key` and `cat s3://bucket/key` | `.s3` |

Other engines are tracked in the [issue tracker](https://github.com/PhongGuy/dbento/issues).

## Features

### A result grid that keeps up

Results stream in as the database sends them, into a virtualized grid that fetches the next batch as you scroll; turn off "Load rows on scroll" in Settings under Results to load more only with Fetch next and Fetch all. A row limit (1k, 10k, 100k or 1M rows, or none, with only a memory budget) stops collecting and marks the result truncated. A result that pauses before its end keeps its query open on the database, which can hold a snapshot and block schema changes on that table, so it closes 2 minutes after it first pauses, or after at most 1 minute on a connection tagged production; the footer says so, Run again starts over, and a table browse carries on after the last row it loaded, by itself as you scroll, sorted or not. Scrolling stops loading by itself at 500,000 rows, or when one result fills half its memory budget. A sort on a column whose values Dbento cannot compare exactly, such as a SQLite BLOB or a MySQL FLOAT, instead re-reads the table from the start, skips the rows already loaded and says so. Change the time, or turn it off, with "Close paused results after" in Settings under Results. It also stops once all open results together reach the "Memory for all results" limit in Settings under Results (1 GiB by default, or Off); the footer says how much they hold and offers Raise limit, nothing loaded is dropped, and Fetch next and Fetch all still load more. A result left waiting at the limit ends there, marked truncated, instead of filling on to its row limit; its loaded rows stay, and for a query the footer offers Run again once there is room. "Close results in other tabs" in a tab's menu and in the command palette frees the results of every other tab, except tabs that are still working or hold an open transaction or unsaved edits; a notice names the ones it kept. Close one result with the X on its tab, a middle click or "Close result" in the command palette; a right-click on the tab also offers Close others and Close all. Closing the last one gives the editor the whole page until the next result or error arrives. Closing a read that is still loading or paused stops it. A result stays, and a notice says why, when closing it could cost something, such as an open transaction, a setting or temporary table of the session, or the statements still to run after it, and Dbento asks before it discards edits you have not saved. Dbento never rewrites your SQL to add a `LIMIT`, and a type it does not know is shown, never turned into NULL. Copy cells as TSV, CSV, JSON, Markdown or `INSERT` statements, export loaded rows to CSV, TSV, JSON, JSON Lines, Markdown, SQL `INSERT` or XLSX (pick XLSX for spreadsheets: its cells are never run as formulas, a date or time Excel can hold exactly is a real date cell, and a result past a sheet's million rows goes on into the next sheet; or tick the export option that puts a `'` before CSV and TSV cells starting with `=`, `+`, `-`, `@`, a tab or a carriage return; it is off by default, so the data round-trips unchanged), and step through one row in the record view. Export can also run the statement again and stream the whole result straight to a file without loading it, with a progress line and Cancel. The re-run is read-only. The database enforces it on Postgres, SQLite and DuckDB, writable connections included, and on any other SQL or document connection whose read-only mode the database itself enforces. On a writable or `best_effort` MySQL or MariaDB connection it runs in a read-only transaction. On SQLite a pragma is re-run only when it is a plain lookup that returns rows, such as `PRAGMA table_info(orders)`. On DuckDB, Dbento also refuses to re-run a statement that is not a plain query, or one that would change your session, such as a call to `enable_logging()`. On Redis, DynamoDB and S3 the re-run passes Dbento's own read-only gate for that store whatever the connection's setting, and a command that writes, or that Dbento cannot classify, is not offered. A statement that writes is never run again. A file is replaced only once every row is written, and the statement timeout covers the whole export. If Dbento is killed or crashes during an export, the next start of the app removes the unfinished file left beside yours. An export, of the loaded rows or the whole result, never replaces a database file, and neither does a download from S3. Count in the toolbar next to Run (Ctrl+Shift+C, Cmd+Shift+C on macOS) runs the statement again under the same read-only rules and counts every row without loading them, with a running total you can click to cancel; the footer then shows the total and when it was taken. It is not offered on MongoDB, Redis, DynamoDB or S3, once every row is loaded, or while a transaction is open. Count and Export close a paused result's open query before they start, and the footer says so.

Shift with the arrow keys, Page Up, Page Down, Home or End, or Shift+click, selects a range of cells, and Ctrl+click (Cmd+click on macOS) adds or removes whole rows; copy and Delete row act on the whole selection. Double-click a column header's border to fit the column to its content, as the header menu's Fit width does.

A browsed Postgres, SQLite, MySQL or MariaDB table has a filter field under each column name. Type in one and press Enter, and the database filters the whole table, not only the loaded rows. Plain text finds the values that contain it, or in a number column that number, and `=5`, `!=x`, `>100`, `null` and `!null` work too; double quotes take the text as written. A row has to match every field and the WHERE text above. Each text is checked against the column's type first: one that does not fit, such as `abc` in a number column, turns red and nothing runs. The result of your own query has the same row, and so have the tables of the other databases. There it searches the loaded rows as you type, without changing your SQL, and the footer always says how many rows that was. On Postgres, SQLite, MySQL and MariaDB, Add to query in the footer opens a new tab with your query and these filters as conditions, so the database searches everything. It does not run until you run it. Ctrl+F (Cmd+F on macOS) opens the field of the current column, and Hide filter row in the footer hides the row and keeps its filters.

The value panel (Ctrl+Shift+J, Cmd+Shift+J on macOS, or its button after Export in the results toolbar) shows the selected cell by its type: JSON pretty-printed and foldable, text wrapped with its character and byte count, binary as a hex dump, and PNG, JPEG, GIF and WebP images as a preview. NULL and values of unknown types are shown as what they are. In an editable table it also edits the value: Apply stages the draft like a grid edit, so it goes through the same commit or roll back prompt, and invalid JSON in a JSON column cannot be applied. Set NULL, Replace from file (binary columns, up to 32 MiB) and Save to file, which writes the whole value but never over a database file, are there too.

### An editor that knows your schema

SQL highlighting, formatting, and completion of schemas, tables, columns and keywords from the connection's live catalog. In SQL, type `selw`, `insv`, `updw`, `delw`, `cte` or `exa` (not on SQL Server) at the start of a statement and accept the row to insert a snippet; Tab and Shift+Tab move between its stops and Escape leaves it. `updw` and `delw` end in an empty `WHERE`, so they do not run until you type a condition. Add your own in the workspace: a file `snippets/top.sql` holding `SELECT * FROM ${1:table} LIMIT ${2:10}` is offered when you type `top`, and `snippets/top.postgres.sql` takes its place on Postgres. A file named like a built-in snippet is listed below it and never replaces it, and the app says above the editor which files it cannot use and why. [The workspace format](crates/dbento-workspace/FORMAT.md#the-snippets-folder) has the rules. Queries open in tabs, saved queries are plain `.sql` files, listed by connection in a panel of their own (Ctrl+Shift+O, Cmd+Shift+O on macOS), every run lands in a searchable history, and the command palette (Ctrl+P, Cmd+P on macOS) finds tables, saved queries and commands. Ctrl+/ (Cmd+/) toggles line comments, a tab with unsaved changes is marked and asks before it closes, SQL you have not saved comes back the next time you open the workspace, and a running query can be cancelled. Ctrl+E (Cmd+E) explains the statement at the cursor, or the selection, on Postgres, SQLite, libSQL, MySQL and MariaDB, and shows the plan as a tree or as the database's raw output; Ctrl+Shift+E (Cmd+Shift+E) runs `EXPLAIN ANALYZE`. ANALYZE executes the statement, so one that could write asks first and its changes are rolled back. MySQL and MariaDB keep ANALYZE for reads only, and SQLite shows the plan instead. The `exa` snippet is different: on Postgres and DuckDB it inserts a plain `EXPLAIN ANALYZE`, which executes the statement and keeps its changes. Ctrl+Shift+E does not cover DuckDB.

![Completion in a WHERE clause offering the columns of orders, the customers table and SQL keywords](assets/screenshots/completion.png)

### An explorer down to the indexes

The schema tree shows tables, views, materialized views and foreign tables, and under each one its columns, keys, indexes, checks and triggers, plus types and routines on Postgres and SQL Server and routines on MySQL. Open an object to read its definition, where the engine gives one, copy it, or open it in a query tab. Rows in a colored folder or connection have a faint background in that color, so a table on a red production connection looks different from the same table elsewhere; turn it off with "Folder and connection backgrounds" in Settings under Appearance.

On Postgres and SQLite, New index... in a table's menu, on its Indexes folder or in the command palette opens a form that writes the `CREATE INDEX` statement. You see the whole statement, then run it in a query tab, with that tab's usual prompts, or only open it there. After a tab runs `CREATE`, `ALTER` or `DROP` on Postgres, SQLite, libSQL, MySQL, MariaDB, SQL Server or DuckDB, the explorer refreshes itself. Shift+F10 opens the menu of the selected row.

![The orders table expanded in the explorer, with its index's CREATE INDEX statement in the definition dock](assets/screenshots/explorer.png)

### Documents, keys, items and objects

The NoSQL stores and S3 share the same explorer, editor and grid, each in its own language.

- **MongoDB:** databases and collections, with fields inferred from a sample of documents, and indexes. Opening a collection runs its `find()`. Columns come from the first documents, and fields that appear later land in a `(more fields)` column.
- **Redis and Valkey:** each DB index with its key count, and the keys grouped into folders by `:`. Keys are listed with a `SCAN` walk that shows each key's type and TTL, and the filter takes a pattern plus `type:<kind>`. Opening a string, hash, list, set, sorted set or stream shows its value in a paged grid, with its type, length and TTL. A stream's Follow button tails new entries as they arrive, with Pause to hold it. Command completion comes from the server's `COMMAND DOCS`.
- **DynamoDB:** one schema per region, with tables, their key attributes, indexes, and attributes sampled from items. Opening a table or an index runs a PartiQL `SELECT`, and attributes beyond the first items land in a `(more attributes)` column.
- **SurrealDB:** the namespace's databases and their tables, read from `INFO` and sampled rows, with fields, indexes and triggers. Opening a table runs `SELECT * FROM` it.
- **S3:** buckets, then prefixes and objects one level at a time, 500 entries per page with a Load more row. A bucket or prefix opens its `ls` listing in a query tab, and a prefix or object copies its key or `s3://` URL. Opening an object gives it its own tab: a metadata line with its URL, size, last write, etag, storage class and content type, and a preview of its first MiB as text, pretty-printed JSON or a `hexdump -C` style hex view, whichever its bytes allow. Download saves an object to a file you choose, with its progress in a strip above the status bar and a button to cancel it.

### Editing you review before it lands

Edit cells, add rows and delete rows in a browsed Postgres, SQLite, MySQL or MariaDB table. Changes are staged, then applied in one transaction with typed parameters, after a prompt that says how many rows they affect and asks you to commit or roll back. Rows without a primary key are found by `ctid` and `xmin` on Postgres and by `rowid` on SQLite. MySQL and MariaDB need a primary key or a unique key on NOT NULL columns, an invisible one included; a table with neither, a view, and a table whose engine cannot roll back, such as MyISAM, are shown but not edited. A row someone else changed or deleted in the meantime is marked instead of overwritten.

Import a CSV, JSON array or JSON Lines file into a Postgres, SQLite, MySQL or MariaDB table with Import data... in the table's menu in the explorer. The format follows the file's extension and can be changed, and the encoding comes from a byte order mark (UTF-8 without one) or is chosen from a list such as Windows-1252 or UTF-16. For CSV, choose the header, delimiter, quote and NULL marker; an empty unquoted field is NULL and `""` is empty text, as `dbento query --format csv` writes them. A binary column takes bytes as `\x` hex, the form export writes, and on MySQL, MariaDB and SQLite a value that is not hex stops the import with its record and column. For JSON, each object is a row and its keys name the columns; a number keeps its exact text, a nested object or array goes in as JSON text, and a missing key or a key the preview did not show stops the import unless Missing keys are NULL or Ignore keys not in the preview is ticked. Check the first 20 rows and which column each file column fills, and the rows go in as one transaction; the same prompt then says how many rows were added and asks you to commit or roll back. The database converts every value, and a value it refuses is reported with its record, and with its column when the database names one. On a `read_only` connection the database refuses the import, and a connection that confirms writes, such as a production one, asks before it starts.

A query tab runs in Auto mode, where each statement commits on its own, or in Manual mode, where its statements share one transaction until you press Commit or Roll back, with the time it has been open and its statement count on show. `transaction_mode = "manual"` in `dbento.toml` makes Manual a connection's default. Manual mode works on Postgres, SQLite, MySQL, MariaDB, DuckDB and SQL Server, and not on a read-only connection. A manual run stops before any statement that would run after the transaction ended, and says which statements did not run. On MySQL and MariaDB, DDL (GRANT and REVOKE included), BEGIN, START TRANSACTION, LOCK TABLES and a SET that may turn autocommit on (`SET autocommit = 1`, `= 'ON'` or `= DEFAULT`) commit the open transaction, so the tab asks before running one while the transaction holds earlier statements. On MariaDB a compound statement run from the client (`BEGIN NOT ATOMIC`, `IF`, `CASE`, `LOOP`, `WHILE`, `REPEAT` or `FOR`) asks only when a statement inside it would commit. Manual mode's START TRANSACTION releases LOCK TABLES, so use Auto mode with them. On MySQL, after an error inside an open transaction, a following SHOW WARNINGS or GET DIAGNOSTICS is empty; the error itself is still shown. On DuckDB, by default any error inside an open transaction fails it, and only Roll back ends it; DuckDB's `default_transaction_invalidation_policy` setting can spare parser and binder errors, such as a missing table, in transactions begun after it is set. On SQL Server the stop acts between batches (split on `GO`): a batch that commits midway runs to its end, and the next batch does not run. Closing a tab or the app with a transaction open asks whether to commit or roll back first, and a transaction left idle for 15 minutes is rolled back.

In a browsed table, the grid marks primary and foreign key columns, and the row inspector lists the rows a row's foreign keys point at or come from, each a link that opens that table filtered to them.

![Two staged price changes on products and the prompt: affects 2 rows, roll back or commit](assets/screenshots/editing.png)

### AI access through MCP

`dbento mcp` serves a workspace to an AI client over MCP on stdio, with thirteen tools: `list_connections`, `list_databases`, `list_schemas`, `list_tables`, `describe_table`, `query`, `export`, `explain`, `list_saved_queries`, `read_saved_query`, `execute`, `get_limits` and `set_limits`.

- `query` always runs read-only, one statement in the connection's own language: SQL, a mongosh statement, SurrealQL, one Redis command, PartiQL, or one S3 command. Redis commands in the `@dangerous`, `@blocking`, `@scripting` and `@pubsub` categories are refused. By default it returns 100 rows and at most 1,000, within a byte budget of about 64 KiB and with long cells cut at 4 KiB, under a statement timeout of 30 seconds. Each result names the row limit it ran under in `row_limit`, and a `max_rows` above the maximum is lowered to it with `max_rows_capped` set, so the AI can tell the cap from the end of the data. These are defaults: `get_limits` shows the limits in force, and `set_limits` lets the AI tune them for its session, but only when the user turns this on for the workspace and only within the user's ceilings. You do this in the app, on the AI page of Settings (Ctrl+, or Cmd+, on macOS): a switch turns tuning on for the workspace, the row, size and cell limits each take a ceiling and a lock, the timeout takes a lock, the page names the production connections that are tighten-only, a change log shows every change the AI tried and whether it was applied or refused, and Reset tuned values drops what it tuned. The same page lists what the AI can never change, always on: the read-only session, your approval of every write or DDL statement, hidden columns, and a connection's AI login. A locked limit cannot be changed, the timeout and the limits of a production (red) connection can only be tightened, a change that breaks any of these is rejected, and each change and each refusal is logged.
- On S3, `list_schemas` lists the buckets (the connection's `buckets`, else every bucket `ListBuckets` returns), and `query` takes `ls`, `ls [-r] 's3://bucket/prefix'`, `stat 's3://bucket/key'` or `cat 's3://bucket/key'`, with keys in single quotes. `cat` returns an object's first bytes: text whole up to the byte budget, other bytes as hex cut at half the cell cut (by default 64 KiB and half of 4 KiB), with the object's size and whether it was cut. `list_tables` and `describe_table` are refused with a pointer to `ls`, there is no download, and `execute` answers `not_a_write` to every S3 command, since none of them writes (or `read_only_connection` on a `read_only` connection).
- `explain` shows the plan of one statement on Postgres, SQLite, libSQL, MySQL and MariaDB in the same read-only session, so an AI can preview an `UPDATE` or `DELETE` without running it. On MySQL and MariaDB the read-only session refuses a plan of `INSERT`, `UPDATE`, `DELETE` or `REPLACE`, so only reads can be explained there. `ANALYZE` is refused.
- On libSQL, give the connection MCP uses a read-only token (`turso db tokens create --read-only`), so the server itself refuses writes. `list_connections` lists a libSQL connection's level as `unknown`, since it follows the token and is known only after connecting; each `query` result carries the level. With such a token `execute` answers `read_only_connection` and files no request, so use a token that can write if the AI should be able to ask for writes.
- `list_saved_queries` and `read_saved_query` read the saved query files (`.sql`, `.js`, `.surql`, `.redis`, `.partiql`, `.s3`) under the workspace's `queries/` folder and nothing outside it, not even through a symlink. A folder there that cannot be read is named, and the rest is still listed.
- `execute` never runs a write on its own. Each call files a request and waits for you to approve or deny that exact call in the desktop app, up to `--approval-wait` seconds (40 by default, at most 600); the approvals panel counts down the time the waiting call has left. Approved, it runs once; denied, the AI gets `denied` and any reason you typed. An approval is spent once the call takes it, whatever happens next. A statement whose whole effect ends with its own session, such as `ATTACH` on SQLite, `SET` on DuckDB or a plain `CREATE TEMP TABLE`, is refused, since running it would change nothing. The approvals panel then shows whether the write ran, failed, never reached the database, or has no recorded outcome, because Dbento cannot tell whether it was saved. That happens when the connection is lost, the server stops, or a write is stopped, times out or fails where part of it may already be saved. An ordinary write that fails on Postgres, SQLite or DuckDB saves nothing and shows as failed, and on Postgres and SQLite so does one that is stopped or times out. On SQLite that cannot be told after a `FAIL` conflict rule, with the rollback journal off, or when saving itself breaks off. On the other databases a write shows as failed only when the answer proves that nothing was saved, such as a syntax error or a missing table on MySQL, MariaDB and libSQL, and some refusals on MongoDB, DynamoDB, Redis and SurrealDB. No error that SQL Server answers a write with proves it, so even a typo there has no recorded outcome. When the AI gets an answer it says the same. With no recorded outcome, check the data before approving the same write again. If you do not answer in time, the request closes and the AI gets `no_response`, which is not a denial: it should tell you and then retry the same call, which files a new request. With `--approval-wait 0` the call answers `approval_required` with a `request_id` at once, and the AI's retry of the same call runs it once or gets the denial. Cancelling a waiting call runs nothing in that call; if another identical call used the approval, the statement may still have run. Clients with a 60 s tool timeout need `--approval-wait` 40 or less, and less again for statements that run long. The approval dialog shows hidden characters, such as bidi controls and zero-width spaces, as visible escapes like `\u{202e}`, and a long statement scrolls, so what you read is what would run. It says when the connection, or what it points at, changes while the dialog is open, and when the same statement was recently approved for another target or other settings. When you deny a call you can type a reason, and the AI gets it back with the denial. If an identical call was approved while the denied one waited, the denial says that the statement may have run; a call that only comes for the denial later is told of any earlier approval still on record. If the connection's target, session settings or `ai` table change after you approve, the old approval never runs against the changed connection; the AI gets `connection_changed` with a new request to approve. The same goes for what the connection points at: another SQLite or DuckDB file at the same path, another server or user on the SSH route, or another DynamoDB region or AWS account. Dbento does not notice a database file overwritten in place, a changed DNS answer, or an account switch behind temporary AWS keys that name no account. When the change comes while a call is being checked, `connection_changed` can also come without a new request, and its message then says whether to retry. When it reports your denial, it files no new request.
- `export` writes the whole result of one read-only statement to a new file and answers with the file's path and a summary (columns, row count, size, whether a cap cut it), never the rows, so an AI can work through a result too large for `query`. It runs in the same read-only session as `query`. It is off until you turn it on for the workspace in `ai_policy.json`, the file the app writes in your config folder, and no tool can change it. The workspace's entry takes an `export` section, shown here with its defaults:

  ```json
  "export": {
    "enabled": false,
    "production": false,
    "max_rows": 1000000,
    "max_bytes": 268435456,
    "quota_bytes": 1073741824,
    "keep_hours": 24,
    "dir": null
  }
  ```

  `export.enabled` turns export on; `production` also allows it on production (red) connections; `max_rows` (1,000,000) and `max_bytes` (256 MiB) cap one file, cut at a row boundary; `quota_bytes` (1 GiB) caps the folder, and a new export is refused while the folder is full; `keep_hours` (24) is how long a file is kept. Files go to a per-workspace subfolder of `~/.cache/dbento/mcp-exports` on Linux, `~/Library/Caches/dbento/mcp-exports` on macOS and `%LOCALAPPDATA%\dbento\mcp-exports` on Windows, and a file older than `keep_hours` is removed at the next export or server start, but never while `ai_policy.json` cannot be read. On Linux and macOS the folder and its files are readable by you alone, and a folder another user can reach is refused. `dir` names your own folder instead: it must exist, be an absolute path and be `chmod 700`, and Dbento never cleans it. On Windows, Dbento relies on the per-user access rules of `%LOCALAPPDATA%` and does not check a folder's ACL; it refuses only symlinks and junctions. The statement timeout is the practical size limit: an export that cannot finish in it is discarded, though one whose file is already being committed finishes. One export runs at a time on each server, that is each `dbento mcp` process. `max_rows` takes 1 to 10,000,000, `max_bytes` 1 MiB to 1 GiB, `quota_bytes` up to 10 GiB and never less than `max_bytes`, and `keep_hours` 1 to 168; a value out of range is clamped into it. The tool's own `max_rows` argument can only lower the row cap; the summary gives the cap it ran under as `row_limit` and sets `max_rows_capped` when it asked for more. `XDG_CACHE_HOME` on Linux moves the folder with the rest of the cache, and `DBENTO_STATE_DIR` moves it to `mcp-exports` in that folder; a Claude Code `Read` rule for the folder must follow it. `format` is `jsonl` (the default), which writes hidden characters as JSON `\u` escapes, or `csv`, which keeps the data as it is, starts a field a spreadsheet would run as a formula with `'`, and counts the data cells holding hidden characters; column names are written as they are and not counted. The untrusted-data fence of the tool results does not follow the file when the AI reads it later with other tools, so treat the file as untrusted data from your databases.

Each tool result Dbento produces, an error included, is one text block: a notice line saying the content is untrusted data from your databases, then the result as JSON between `<untrusted-data-…>` tags that carry a random nonce, new on every call, so the data cannot forge the closing tag. Hidden characters, such as control characters, bidi controls, zero-width and Unicode tag characters, arrive as JSON `\u` escapes, so the model never reads them raw and a JSON parser still gets the exact value back. Results carry no structured content and the tools declare no output schema, so every client shows the model the fenced copy and nothing else. A program reading results drops the first two lines and the last one and parses the rest as JSON. The fence only nudges the model to treat the data as data; what keeps your data safe is the read-only session, the approval in the app and the limits. The app's approvals panel shows the command to connect your AI client.

To keep some columns' data from the AI, add an `ai` table to the connection in `dbento.toml`, such as `[connections.prod.ai]` with `user = "dbento_ai"` and `hidden = ["public.users.email"]`. Postgres, SQLite, MySQL, MariaDB and SQL Server are supported; Dbento refuses the `ai` table on every other engine when it loads the workspace. On Postgres, every MCP session, approved writes included, logs in as `ai.user`, a separate login you create and grant what the AI needs; Dbento grants and revokes nothing. Before serving each call, it checks in the catalog that this login, and every role it can switch to or grant itself, cannot read a hidden column: not by a grant on the table, a column or a parent or partition, not as a superuser or a holder of `pg_execute_server_program`, `pg_read_server_files` or `pg_write_server_files`, not through a view or materialized view that is not `security_invoker`, not through an executable `SECURITY DEFINER` routine whose owner can read it by any of these paths, and not through extended statistics. A failed check refuses the call with the column, the role or object at fault and the `REVOKE` or other change that fixes it. The routine rule is strict: where many `SECURITY DEFINER` functions are executable by PUBLIC, as on Supabase-style schemas, the check fails until EXECUTE is revoked on them. On SQLite, which has no logins, every MCP session installs an authorizer that makes SQLite refuse any statement reading a hidden column, as well as `ATTACH`, `VACUUM INTO`, `PRAGMA writable_schema = ON`, the `sqlite_stat3` and `sqlite_stat4` tables, `ALTER TABLE` on a table holding one, and any statement that meets a table or column name that is not UTF-8. An approved `ANALYZE` or `VACUUM` still runs. The check also refuses a generated column that is not itself hidden, a view, virtual or shadow table as a hidden column's table (an ordinary table named like a virtual table's shadow table, such as `docs_meta` next to an FTS5 table `docs`, counts as one), and any virtual table whose definition names the hidden column's table or a view over it, such as an FTS5 index with `content=`. This rule is strict: any mention of the name in the definition counts. A hidden name that does not exist in the session's database fails the check, so a typo never leaves the real column readable. The schema tools still show the hidden columns' names and types.

On MySQL (8.0.13 or later) and MariaDB, a hidden column is named `database.table.column`, and the column part matches regardless of case. Every MCP session logs in as `ai.user`, so the server itself refuses any read or write that login has no privilege for; such a write fails when it is prepared, before any approval is asked. Before serving each call, the check runs as that login in every role state it can reach (on MySQL with all its roles active, on MariaDB with no role and then with each role granted to it) and refuses the call unless the server denies every read of each hidden column. The login keeps `SELECT` on the columns the AI may read and holds `REFERENCES` on each hidden column, a marker that makes the column visible to the check, so a misspelt name or a missing marker fails the check. The check also refuses any global privilege but `USAGE` and `SHOW DATABASES`, any grant that reaches the `mysql`, `performance_schema` or `sys` databases, a view or routine the login can use that runs with another account's rights, a generated column that is not itself hidden, and on MySQL a histogram of a hidden column. On MySQL a routine granted to the login only through a role is refused even when it is `SQL SECURITY INVOKER`, because the server hides it from the catalog; grant such routines to the login directly. On MariaDB, `HANDLER` in older releases reads every column of a table once the login can select any of them (11.4.14 refuses it), so a table holding a hidden column is hidden from the AI as a whole: the login keeps only the `REFERENCES` markers on it.

On SQL Server, a hidden column is named `schema.table.column` (`database.schema.table.column` on a connection with `databases`), and every part matches regardless of case. `ai.user` is a database user, not a login, such as one made with `CREATE USER dbento_ai WITHOUT LOGIN`, and it must exist in every database the connection serves. Every MCP session, approved writes included, logs in with the connection's own login and password and then switches to that user with `EXECUTE AS USER ... WITH NO REVERT`, so nothing the AI sends can switch back. There is no AI password, and `dbento secret set --ai-password` refuses a SQL Server connection. The main login needs `IMPERSONATE` on the AI user and `VIEW ANY DEFINITION` on the server; if it is not a sysadmin, it also needs a user in every online database, and `SELECT` on `sys.sql_expression_dependencies` in master, msdb, tempdb and the connection's database. Each AI session is checked in two passes before it serves the AI. The first runs as the main login, before the switch, over every database the AI could reach (the connection's database, master, msdb, tempdb and any database where `guest` can connect), and refuses the session over: any module that runs as another user (`EXECUTE AS` other than caller), is signed or is CLR, even one the AI cannot see; `DB_CHAINING` on a user database, `TRUSTWORTHY` on any but msdb, or the server's `cross db ownership chaining` option; another user database where `guest` can connect; and a computed column, CHECK or DEFAULT that calls a function or a CLR type, or a bound rule or default. It also refuses, asking you to retry, while any online database on the server is in `SINGLE_USER` mode, since opening one could take its only connection. The second runs as the AI user and refuses the session unless the server denies every read of each hidden column; it also refuses db_owner membership, any database or server permission beyond connecting, reading, writing and executing, a view, function or procedure the AI can use that has the table's owner (SQL Server skips permission checks along a chain of objects with one owner), any synonym the AI can use (the AI reads a denied column through a synonym over its table), a trigger with that owner on a table the AI can write, change data capture or a full-text index on the table, and a computed column the AI can read that is not itself hidden. These rules are strict: any `EXECUTE AS` or signed module in reach fails the check, and in a database where dbo owns everything, every dbo view the AI can use fails it, so give the AI's views and routines another owner. A table-wide `GRANT SELECT` on a table made after a column's `DENY` undoes that `DENY`, and the check then refuses until the `DENY` is run again.

In the app, a column's menu in the explorer has **Hide from AI** and **Unhide from AI** on Postgres, SQLite, MySQL, MariaDB and SQL Server connections, and a hidden column shows an eye-off mark. On Postgres, MySQL, MariaDB and SQL Server, Hide from AI first asks for the AI login (on SQL Server, the AI user) when `ai.user` is not set, writes `ai.hidden` and shows the `REVOKE` and `GRANT` SQL to run as the table's owner (on MySQL and MariaDB, as an account that can grant on the table; on SQL Server, as the table's owner or a db_owner, and with a `DENY` on each hidden column); Dbento runs none of it. The MySQL SQL names the login at host `'%'`, so change it if the AI login has another host, and an error 1147 on its `REVOKE` only means there was no table-wide `SELECT` to revoke. The SQL follows the engine named in `dbento.toml`, while the check follows the server, so a MariaDB server declared as `mysql` needs the MariaDB grants. A connection with an `ai` table also has **Check AI access**, which opens one AI session and shows the fix to run when the check fails, or asks for the AI login's password when none is stored.

This hides a column's values in place, and nothing else. It does not cover:

- Data copied elsewhere: another column, a trigger's audit table, a log table, an extension's table, or a full-text index filled by triggers.
- On Postgres, a function that escapes the database, such as an untrusted `plpython3u` routine, a foreign table, or `dblink` to a server with other credentials. A `SECURITY DEFINER` trigger function fires on an approved write without the AI login holding EXECUTE on it.
- A grant made after the check. The check runs at the start of every tool call, not during one, so a grant, view or `SECURITY DEFINER` function created inside an approved write takes effect for the rest of that call; you see the SQL in the approval prompt.
- Row-level security, and the existence and types of the hidden columns.
- Your own sessions in the app and on the command line, which use the connection's own login.
- Side channels such as timing, differences in error messages, and statistics other than the ones the check reads.
- On MySQL, `CHECKSUM TABLE`, which returns a checksum of the whole table, hidden columns included, to a login that can select any of its columns.
- On MySQL and MariaDB, triggers and events, which run with their definer's rights, so one fired by an approved write can copy hidden values into a table the AI reads; and probing unique or foreign-key errors inside approved writes.
- An approved write that adds a histogram or turns a routine into `SQL SECURITY DEFINER`: the check catches it at the next call, not during the one that made it.
- On SQL Server, Microsoft-shipped modules in master and msdb; row-level security predicates that read a hidden column (at most they show whether a row passes); a module hidden from the main login by `DENY VIEW DEFINITION`, which the check then cannot see; and copies kept by replication, backups or audit.
- On MariaDB servers before 10.11.16, 11.4.10 or 12.2.2, `INSERT ... RETURNING` returns columns the login cannot select, if you grant the AI login `INSERT` on the table.
- On MariaDB, a login whose only grant on the database was the `REFERENCES` marker you revoked gets a connection error (access denied to the database), not the message about the missing marker.

**Where the MCP protections stop.** The read-only session, the approval in the app, the limits, the hidden columns and the untrusted-data fence cover what goes through `dbento mcp`, and nothing else. An AI client that can also run commands on your machine can run the `dbento` command line, `psql` or any other database client, and those act as you: `dbento query` and `dbento run` log in with the connection's own login rather than `ai.user`, return every column, apply none of the MCP limits and never ask the app to approve a write. The command line still asks before an `UPDATE` or `DELETE` without `WHERE`, a `MERGE` that nothing limits, a `DROP` or a `TRUNCATE`, and before any write on a connection that confirms writes, but `--yes` answers for it, and it does not try to tell an AI from you. The keychain cannot tell them apart either: a command the AI runs as you reads the same entries and `DBENTO_SECRET_*` variables you do. What still holds:

- A `read_only` connection is read-only in every Dbento session, on the command line as well as over MCP, enforced as described below.
- The database's own permissions hold for every client. For a connection that matters, use a login granted only what you would let the AI do.
- Do not give an agent both a shell and credentials you would not hand it directly. Deny the `dbento` command and other database clients in the AI client's command permissions, or run the agent where your keychain and secret variables are out of reach.

![The app asking whether to approve an AI's UPDATE on the shop connection](assets/screenshots/approval.png)

### Safety the database enforces

- A `read_only` connection runs every statement in `BEGIN READ ONLY` on Postgres and opens SQLite and DuckDB read-only, so the database itself refuses a write. A `read_only` DuckDB connection also has file access off, so `read_csv` and Parquet reads of local files do not work there.
- On SQLite a read-only session also refuses a `PRAGMA` that changes a session setting, such as `PRAGMA locking_mode = EXCLUSIVE`; without a value the pragma still reads the setting. `PRAGMA auto_vacuum = N` is the exception: the file is not changed, but the session may then report the new value. No SQLite session, writable or not, may set `hard_heap_limit`, `soft_heap_limit`, `temp_store_directory` or `data_store_directory`, which SQLite keeps once for the whole process. In a file opened on its own, outside a workspace, no script may turn `trusted_schema` on, so the file's views and triggers cannot call functions with side effects.
- On Postgres the server still lets a few things through: functions that open their own connections, such as `dblink_exec` where the dblink extension is installed, and admin functions whose effect is not transactional, such as `pg_terminate_backend`, `pg_cancel_backend` and `pg_stat_reset`. For a production database, use a role without the privileges the rest need; it can still cancel or terminate backends of its own role.
- A MySQL or MariaDB `read_only` connection, and every MCP session on one, is enforced by the database where the server offers XA transactions: Dbento runs each statement, and each Explain, inside a read-only transaction that the statement cannot end. Such a session also refuses statements the server cannot run in that transaction: `CHECK TABLE`, `ANALYZE TABLE`, `FLUSH`, `LOCK TABLES`, and turning autocommit back on inside one statement, as a stored procedure can. A `SET autocommit = 1` on its own passes and changes nothing. A server without XA transactions, such as a Galera cluster, gives a `best_effort` session: Dbento runs each statement in `START TRANSACTION READ ONLY`, which some statements can end. The app's read-only badge and each MCP `query` result state the level of the session, and the command line prints a note when it is best effort. At either level the server still lets a few things through: `SELECT ... INTO OUTFILE` or `DUMPFILE`, `SET GLOBAL` and `SET PERSIST`, and `GET_LOCK`. A `best_effort` session also lets `FLUSH` through. On MariaDB an account with administrative rights, or one that can read the server's statement logs, can still get around it. The best protection is an account granted only SELECT.
- On SQL Server, give a `read_only` connection a `read_only_user` (a login that can only read) and the database enforces it. Without one the session is best effort: Dbento fences each batch in a transaction it rolls back and refuses the batches it can parse as writes, but a login with the rights can get past the fence with a hidden commit. `list_connections` states this level to an AI client. For MySQL, MariaDB, MongoDB, SurrealDB, Redis and libSQL it says `unknown`, since the level is known only after connecting; each `query` result carries it.
- On MongoDB, Dbento reads the user's privileges when it connects. A user that can only read is enforced by the server; for any other user Dbento refuses every command it cannot show reads.
- On libSQL the level follows the auth token. A read-only token (`turso db tokens create --read-only`) makes the server refuse every write. With any other token read-only is best effort: Dbento refuses `ATTACH`, `DETACH`, `PRAGMA` and every statement the server describes as a write, before sending it.
- On SurrealDB each statement runs in a transaction that is cancelled, and a VIEWER login is enforced by the server. At either level, stored logic reached from a `SELECT` can still advance sequences, call `http::*` functions or write files, and a root OWNER or anonymous login can run `ALTER SYSTEM`.
- On Redis and Valkey, Dbento checks the user's ACL against the server's command table when it connects. A user whose ACL refuses every write is enforced by the server; otherwise Dbento refuses writes and commands it cannot classify. The check runs once, so a later `ACL SETUSER` can widen the user.
- DynamoDB has no read-only session. A read-only connection sends only `ListTables`, `DescribeTable`, `Scan` and PartiQL `SELECT`, but only IAM stops someone with the same keys from writing, so give a production connection keys that can only read.
- S3 browsing is read-only by design: Dbento sends only `ListBuckets`, `ListObjectsV2`, `HeadObject` and `GetObject`, and has no command that writes or deletes. IAM still decides what the keys may do, so give a production connection keys granted only `s3:ListAllMyBuckets`, `s3:ListBucket` and `s3:GetObject`.
- A connection tagged red, or in a red folder, is marked as production in its query tab's toolbar and the status bar, and asks before any statement that may write, unless it sets `confirm_writes = false`. On Postgres, SQLite, DuckDB, MySQL, MariaDB and SQL Server, transaction control (`BEGIN`, `COMMIT`, `ROLLBACK`, savepoints) and session settings (`SET`) do not ask; `SET GLOBAL`, `SET PERSIST` and a `SET` to an expression or variable still do. On SQLite a `PRAGMA` asks when it writes to the file, and one that only changes a session setting does not. `confirm_writes = true` asks the same way on any connection. The connection dialog's Ask before writes checkbox sets it.
- `UPDATE` or `DELETE` without `WHERE`, `DROP` (and MongoDB's `drop`, a `renameCollection` with `dropTarget`, or SurrealDB's `REMOVE`), `TRUNCATE`, `updateMany` or `deleteMany` with an empty filter (also inside a MongoDB `bulkWrite`), and `FLUSHDB` or `FLUSHALL` ask before they run. So does a `MERGE` on Postgres, DuckDB or SQL Server with an `UPDATE` or `DELETE` branch that has no `AND` condition, when its `ON` names no column of the target as `<target>.<column>` (or, for `WHEN NOT MATCHED BY SOURCE`, whatever its `ON` says). DynamoDB statements ask only on a connection that confirms writes.
- The app's questions show hidden characters in the SQL, such as a no-break space, as visible escapes like `\u{a0}`, and say so. What runs is the text as you wrote it.
- Write detection follows each engine: `pg_query` for Postgres and DuckDB, plus DuckDB's own syntax, so a write hidden in a CTE is still caught; SQLite's own read-only check; the server's describe for libSQL, except a `PRAGMA`, which Dbento judges from its own list of known reads; sqlparser for MySQL and SQL Server, where a statement inside MariaDB's `SET STATEMENT ... FOR` is read as if it stood alone; an allowlist of read methods for MongoDB; the server's command table for Redis; a keyword scan for SurrealDB; and the first keyword of a PartiQL statement for DynamoDB. In SurrealQL a `/` can start a regular expression or divide; where Dbento cannot tell, any writing word or `USE` after it counts, even in a comment or a string, and if the server still runs more statements than Dbento counted, a warning says so. Outside a read-only session, a statement the parser cannot handle is never blocked for that reason alone.

### Also

- Light and dark themes, or follow the system.
- Settings (Ctrl+, or Cmd+, on macOS) has pages for appearance, fonts, results, keyboard, AI and updates, and a search across every setting. On the Keyboard page, click a command's keys to record a new shortcut, add a second one, or reset it to the default; a shortcut another command already uses is named before you save it. Recorded shortcuts go to `keymap.json`, which you can also edit by hand and reload from the same page.
- `dbento import datagrip`, `dbento import dbeaver` and `dbento import beekeeper` bring over Postgres, SQLite, MySQL and MariaDB connections and saved queries from DataGrip, DBeaver and Beekeeper Studio; connections to other engines are skipped and listed in the report. A connection with a field that looks like it holds a password, such as a login typed into the host, is not imported either; the report names the connection and the field, never the value. SSH tunnels and their jump hosts come across too. Passwords and SSH secrets saved in DBeaver or Beekeeper Studio go to the keychain (`--no-secrets` skips them); DataGrip's are not imported, so store them with `dbento secret set`, and a DataGrip tunnel's SSH password with `dbento secret set <name> --ssh-password`. The report lists every secret still to set.
- In the connection dialog, **Paste URL** fills the form from a copied connection URL, such as `postgres://app:secret@db.example.com/shop?sslmode=require`; pasting one into Host, URI or URL does the same. A SQL Server connection string, such as `Server=db.example.com;Database=shop;User Id=app;Password=...`, fills it too; choose SQL Server first, since other databases use the same words. It does not read URLs for SurrealDB, DynamoDB or S3; fill those in by hand. The password goes to the keychain on Save and never into a file, and the dialog lists what it did not use from the URL.
- The app checks for a new release once a day, and also when it starts after an update was begun, until that update has left nothing to clear up. Settings has a switch to turn that off and a Check now button (also Ctrl+K U, or "Check for updates" in the palette). A banner offers the release or lets you skip it, and its What's new button shows the notes of every release newer than yours; the download is verified against a signed manifest, then Dbento closes, installs it and starts again. If the update can't be put in place, the version you have starts again and says why, where it knows the reason. If you keep the window open instead, it is installed the next time you quit and Dbento does not start again by itself. On Windows, signing out with the window still open skips the install, and the next check offers the release again. This works for the AppImage, the macOS `.app` and the Windows installer. The `.deb` and anything else under `/usr`, builds from source, and a copy running from the mounted disk image are left to you.
- `dbento update` checks for a newer release and replaces a standalone `dbento` download in place; `--yes` skips the question, and `--check` only reports (it exits 2 when a release is available). The CLI that ships with the app updates with the app.
- If Dbento crashes on an error in its own code (a panic), the next start offers a report. **Report on GitHub** shows you the whole text first, and only **Open GitHub** there opens the bug form in your browser, filled in for you to submit; **Copy details** copies it and **Dismiss** deletes it. Dbento sends nothing itself. The report holds the version of Dbento, the system and processor, the kind of thread and the place in the code that failed, the same for an error shortly before, and function names where the build has them; never the error text or anything from your databases. **Don't show again**, or "Crash reports" in Settings under Updates, turns it off.
- Try it from a checkout without a database server: `make demo` (see [Try the demo](#try-the-demo)).

![The Keyboard page of Settings, listing commands with their shortcuts](assets/screenshots/settings.png)

## How it works

### One core, thin shells

All of the logic lives in one core library with no UI: the workspace format, the keychain, the database drivers behind one async interface, streamed results, and the safety checks. The `dbento` command line, the MCP server it hosts (`dbento mcp`) and the `dbento-app` desktop app are thin shells over it, so all three behave the same. The crates are described in [CONTRIBUTING.md](CONTRIBUTING.md#layout).

### A workspace is a folder

A workspace is any folder with a `dbento.toml` in it. Connections live in that file, and saved queries in `queries/<connection>/`, as `.sql` files or the extension of the connection's language, so a query file knows which connection it runs on. Folders group connections and give them a color. Every key, rule and error code is described in [the workspace format](crates/dbento-workspace/FORMAT.md).

```toml
dbento = 1

[connections.app-dev]
engine = "postgres"
host = "localhost"
database = "app"
user = "app"

[connections.app-prod]
engine = "postgres"
host = "db.example.com"
database = "app"
user = "readonly"
read_only = true
color = "red"

[connections.local]
engine = "sqlite"
path = "data/app.db"
```

The NoSQL stores, libSQL and S3 take their own keys:

```toml
[connections.docs]
engine = "mongodb"
uri = "mongodb://app@localhost:27017/app?authSource=admin"

[connections.cache]
engine = "redis"
host = "localhost"
database = "2"
secret = "none"

[connections.items]
engine = "dynamodb"
region = "eu-north-1"
access_key_id = "AKIAEXAMPLEKEYID"
consistent_read = true

[connections.assets]
engine = "s3"
region = "eu-north-1"
profile = "assets-reader"
buckets = ["app-assets", "app-exports"]

[connections.graph]
engine = "surrealdb"
host = "localhost"
namespace = "app"
database = "main"
user = "reader"
auth_level = "database"

[connections.edge]
engine = "libsql"
url = "libsql://app-acme.turso.io"
```

- **MongoDB** takes everything in `uri`, options such as `authSource` and `tls=true` included. A password in `uri` is refused; the secret is stored like any other.
- **libSQL** takes a `url`: `libsql://` (read as `https://`), `https://`, or `http://` only to this machine (`localhost` or a loopback address). A path after the host is allowed, for a server behind a proxy prefix. A query string is refused, and an `authToken` in it is refused with a pointer to the keychain. The auth token is the connection's secret, kept in the keychain by default, or `secret = "none"` for an sqld without auth. `tls_ca` names a CA certificate to trust, and `ssh` is refused. Three limits are worth knowing: inside an open transaction, about 10 seconds idle ends the session and the server rolls the transaction back; an infinite float and TEXT that is not valid UTF-8 show as errors (`CAST(col AS TEXT)` shows the float, `CAST(col AS BLOB)` the text); and statements sqld refuses, such as `VACUUM`, `CREATE TEMP TABLE` and connection `PRAGMA`s like `PRAGMA query_only = 1`, show the server's error. Dbento's tests run against self-hosted sqld v0.24.32, and the project has not yet verified Turso Cloud. Turso Cloud speaks the same Hrana 3 protocol, so expect the same behaviour, except that its idle timeout, response size cap and refusal texts may differ; a mismatch shows as an error or as best-effort read-only, never as a silent write.
- **Redis and Valkey** take `host` (default `127.0.0.1`), `port` (6379), `user`, and `database` as a DB index (0 when left out).
- **DynamoDB** takes its region from `region`, else the profile's region, else `AWS_REGION` or `AWS_DEFAULT_REGION`, and on the default chain last from the profile named by `AWS_PROFILE`, else `default`. It takes an `endpoint` for a local server; plain `http` is allowed only on this machine. Its credentials come from one of three places (see [AWS credentials](#aws-credentials) below): with `access_key_id` the secret access key is the connection's secret; with `profile` they come from that profile in `~/.aws/config`; with neither, from the AWS default chain. `profile` and `access_key_id` are exclusive. `consistent_read = true` makes reads strongly consistent.
- **S3** takes `region` and its credentials the same way as DynamoDB, and an `endpoint` for an S3-compatible store such as MinIO, with the same rule for plain `http`. With an `endpoint` requests use path-style URLs, unless `virtual_hosted = true` puts the bucket in the host name; without one they go to AWS. `secret` is allowed only with `access_key_id`, and never as `"none"`. `buckets` lists the buckets to show, for keys that may not call `ListBuckets`; without it the explorer and `ls` list every bucket the keys can see.
- **SurrealDB** takes `host`, `port` (8000), `namespace`, `database`, and with a `user` an `auth_level` of `root`, `namespace` or `database`. Without a user the session is anonymous.
- **SQL Server** can take a `read_only_user`, a user that can only read, for its read-only work (see [Safety the database enforces](#safety-the-database-enforces)).
- **TLS** on Postgres, MySQL and MariaDB, Redis, SQL Server and SurrealDB is set with `tls = "verify"` or `"off"`. Postgres, MySQL and Redis default to `off` on `localhost`, a loopback address or a socket and to `verify` elsewhere; SQL Server and SurrealDB always default to `verify`. `tls_ca` names a CA certificate to trust, and on Postgres, MySQL and Redis `tls_cert` and `tls_key` give a client certificate.

A Postgres or SQL Server connection can also reach the other databases on its server. Set `databases` to a list of names, such as `databases = ["billing", "audit"]`, or to `"all"`, and each database becomes a child connection named `<parent>/<database>`, for example `app-dev/billing`. A child uses its parent's credentials and safety settings, and works anywhere a connection name does: the app's explorer, `dbento query`, `dbento run`, `dbento connections`, and the MCP server, where `list_databases` lists a parent's databases. In the app, the connection dialog's Databases field sets the same list.

### AWS credentials

A DynamoDB or S3 connection with `profile` uses that profile from `~/.aws/config` and `~/.aws/credentials`: static keys, `source_profile` with `role_arn`, `credential_process`, or IAM Identity Center (SSO). An explicit profile never uses the `AWS_*` key variables. With neither `profile` nor `access_key_id`, Dbento walks the AWS default chain in this order: the environment (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`), the profile named by `AWS_PROFILE` or else `default`, web identity, the container's credentials, and the instance metadata service. When nothing works, the error names every step it tried and why each failed; an expired SSO login also suggests running `aws sso login --profile <name>`. Expiring role and SSO credentials refresh during a session.

Dbento stores no AWS credential and copies nothing from `~/.aws` into its own files, keychain or caches. The one write is the AWS SDK's own: refreshing an SSO token rewrites the token file in `~/.aws/sso/cache`, exactly as the AWS CLI does. A `credential_process` command runs as written in your config; if it outlives Dbento's time limit for loading credentials, the connection fails but the command is not killed. A global `AWS_ENDPOINT_URL` also redirects the STS and SSO calls, as it does for the AWS CLI; set `endpoint` on the connection to point only DynamoDB or S3 elsewhere. For the MCP server, use a profile that assumes a read-only role: IAM is what stops an AI client from writing to DynamoDB or S3.

### SSH tunnels

A Postgres, MySQL or MariaDB, SQL Server, SurrealDB, MongoDB, Redis or DynamoDB connection can go through an SSH server, written as an `ssh` sub-table under the connection. `host` can be a `Host` alias from `~/.ssh/config`, which also supplies the port, user and key unless `dbento.toml` sets them. The connection's own `host` is then resolved on the SSH server's side, and TLS still checks the database's name, not the tunnel's. For MongoDB the hosts in `uri` and the members a replica set reports are resolved on the SSH server, while a `mongodb+srv` uri's SRV and TXT records are looked up on this machine. For DynamoDB the API requests go through the tunnel, while profiles, SSO and instance-metadata credentials are still resolved on this machine. A plain `http` endpoint then means the SSH server's own loopback. S3 connections cannot use an SSH tunnel.

```toml
[connections.app-prod.ssh]
host = "bastion"
user = "deploy"
identity_file = "~/.ssh/id_ed25519"
```

`auth` can pin the sign-in to `"agent"`, `"key"` or `"password"`; without it Dbento tries the SSH agent, then key files, then a stored password, then keyboard-interactive. When OpenSSH's `ssh` is on the PATH, Dbento asks it to resolve the host (`ssh -G`), so `Match` blocks and `%` tokens in `~/.ssh/config` work. On Windows, Dbento uses the system's own OpenSSH (`System32\OpenSSH\ssh.exe`) before any `ssh.exe` on the PATH. A host whose resolved settings use `ProxyUseFdpass`, `HostKeyAlias`, `CanonicalizeHostname` or a known-hosts setting of its own is still refused. Without `ssh` on the PATH, Dbento reads `~/.ssh/config` itself and refuses `Match` and `ProxyCommand`. Either way, the values can be written in `dbento.toml` instead. Both ways honour `IdentityAgent` (which agent to ask, or `none`; a named agent that fails is never swapped for the default one), `IdentitiesOnly` and `CertificateFile`, for the host and each jump host. All the keys are in [the workspace format](crates/dbento-workspace/FORMAT.md#ssh-tunnels).

A `ProxyCommand` in `~/.ssh/config` (such as `aws ssm start-session`, `gcloud compute start-iap-tunnel` or `cloudflared access ssh`) is run for the first server Dbento dials: the host itself, or its first jump host. It needs `ssh` on the PATH, runs through your shell in your home directory, and may use `%h`, `%n`, `%p`, `%r` and `%%`; a host name or user that would put anything but letters, digits, `.`, `_`, `-`, `:` and `@` into the command is refused. Only your ssh config can supply the command; `dbento.toml` cannot. When the connection fails, the error names the command, how it ended and the last lines of its error output, after the SSH error when the command itself had not failed. Dbento stops the command and every process it started when the connection closes or Dbento exits. Unlike `ssh`, it also stops the command's whole process group as soon as the command itself exits, so a wrapper that starts a worker in the background and exits is not supported. `dbento` also stops it when it panics, and when it gets SIGTERM or SIGHUP (exiting with 143 or 129); `dbento mcp` also on SIGINT (130). The desktop app stops it when it quits, crashes on a panic, or gets SIGTERM, SIGHUP or SIGINT (on Linux exiting with 143, 129 or 130). The command is stopped even when the connection is dropped in the middle of the SSH key exchange, and nothing starts one after Dbento has begun to stop. If Dbento is killed with SIGKILL or the machine loses power, a command that ignores the end of its input can be left running. A `ProxyCommand` behind a jump host, `ProxyCommand -`, `ProxyUseFdpass`, and `ProxyCommand` on Windows are refused. The app started from a desktop launcher may have a shorter PATH than your terminal, so a command it cannot find there needs its full path; a command that takes long to start may need a higher `ConnectTimeout` in its `Host` block.

A tunnel can pass through jump hosts. Write them in `dbento.toml` as `jump = ["ops@bastion", "inner:2222"]`, outermost first (`jump = []` connects directly), or let the host's `ProxyJump` in `~/.ssh/config` supply them; a written `jump` wins. Each jump host is resolved from its own config the way `ssh -J` does, and its host key is checked and asked about like any other. A jump host signs in with the SSH agent, its own `IdentityFile` (else the default keys), then a password stored for that jump host (set in the app under Edit connection, Jump hosts, or with `dbento secret set --jump`). The connection's `auth`, `identity_file` and password apply only to the last host and are never sent to a jump host. A jump-host key is opened with that jump host's own stored passphrase first, then the connection's. A route may hold at most 8 jump hosts, and a loop or the same host and port twice is refused before anything connects. A `Host *` block with `ProxyJump bastion` that does not exclude the bastion itself is such a loop (OpenSSH recurses on it without end); write `Host * !bastion` instead. Three limits are worth knowing:

- A `ProxyCommand` on any jump host but the first, or on a host routed by a non-empty `jump` list, is refused, where `ssh -J` would silently ignore it; use a `Host` block without it, or a `jump` list that avoids that host.
- A host behind a jump host has its key recorded under the name the jump host resolves, as in OpenSSH, so two jump hosts routing one private name to different machines show a changed key.
- With `keepalive = false`, a jump host that stalls without closing is noticed only when TCP gives up, as with a direct tunnel.

Dbento keeps its own `ssh_known_hosts` and also reads `~/.ssh/known_hosts`, but never writes to it. The first time the app meets an SSH server, it shows the key's fingerprint and asks whether to trust it, once for every tab on that server. A key that changed is never trusted from the dialog: it names the command that clears the old one. From the command line, `dbento ssh trust <connection>` checks and stores the key, asking once for each jump host on the route and then for the last host (pass `--fingerprint SHA256:...` when no terminal is attached; it decides one key per run, so a route of unknown hosts takes one run per host). `dbento ssh forget <connection>` removes the last host's key only; a jump host's stored key is removed by deleting its line from `ssh_known_hosts`.

A server can also prove itself with a host certificate. An `@cert-authority` line for the host in either known_hosts file makes Dbento ask the server for a certificate and check it: it must be signed by that CA, be within its validity period, be a host certificate rather than a user one, list the host name exactly as a principal, carry no critical options, and not be signed with SHA-1 (`ssh-rsa`). A certificate from a CA marked `@revoked` is refused outright. Any other failed certificate is checked again as the server's plain key against the plain lines, as OpenSSH does, and is refused when no plain line lists that key; it is never offered for trust. `dbento ssh trust` stores plain keys only, and a host that a `@cert-authority` line already covers does not need it. Trusting such a host's plain key anyway lets a broken certificate still connect through that plain key, unless its CA is revoked.

To sign in, Dbento also offers user certificates: those held by the SSH agent, a `<identity_file>-cert.pub` file next to the key it opens, and the SSH config's `CertificateFile`, paired with its key file or the agent's key. RSA certificates sign in with the strongest RSA signature the server lists, so OpenSSH 8.8 and later accept them, whether the key is in a file or the agent.

Some SSH servers sign in by asking questions (keyboard-interactive): a PAM password, a one-time code, or both. Without `auth`, Dbento tries keyboard-interactive last. It also runs after a server accepts a key but asks for more, with no `auth` or with `auth` set to `"key"` or `"agent"`, so `AuthenticationMethods publickey,keyboard-interactive` bastions work. Jump hosts do the same. A stored SSH password answers the first round by itself only when that round is one hidden question containing "password". It is not filled in when the server listed `password` among its methods and then refused the stored password in the same connect. If the server refused the password before saying which sign-in methods it takes, the stored password still fills the question once. Every other question goes to a person. The app shows the server's questions in a prompt, with hidden answers masked. From the command line, `dbento` asks on the terminal, and only when both stdin and stderr are terminals; otherwise the connect fails and says why. `auth = "password"` also answers a PAM password question, but never asks a person, so a server that asks for more fails with a step that says so. The MCP server never asks: it refuses such a server and says to open the connection in the app. Answers are never stored or logged.

Each connect makes one keyboard-interactive attempt, so a wrong answer means connecting again. A question left unanswered for five minutes ends the attempt. Two limits are worth knowing:

- In the app, the sessions of one connection share one SSH connection: its tabs, the editor's completion, row rereads, saves and downloads, and those of its derived child connections. A one-time-code server asks once, when the connection opens. **Test** in the connection dialog always signs in on its own, so it checks what the form holds. The SSH connection closes with the last session on it, and the next session signs in again (a one-time-code server asks again). The command line and the MCP server sign in once per session. A time-based code may be reused within its window if the server allows it; a server that refuses a reused code needs the next one.
- While someone is typing, the sign-in keeps its handshake slot. Each SSH address has four, so another session to it can time out when every slot is held.

In the app, the connection dialog's **Connect through an SSH server** section edits the same settings.

### Proxies

A Postgres, MySQL or MariaDB, SQL Server, SurrealDB, MongoDB, Redis or DynamoDB connection can go through a SOCKS5 proxy or an HTTP proxy's `CONNECT` tunnel, written as a `proxy` sub-table under the connection:

```toml
[connections.app-prod.proxy]
type = "socks5"   # or "http"
host = "proxy.corp"
port = 1080
user = "alice"    # optional; without it the proxy is offered no login
```

The connection's own host is sent to the proxy unresolved, so the name is resolved at the proxy, and TLS still checks the database's name, not the proxy's. The proxy password is kept in the keychain with `dbento secret set --proxy-password <connection>` (removed with `dbento secret delete --proxy-password`), or read from `DBENTO_PROXY_PASSWORD_<NAME>`; it is looked up only when `user` is set. Some limits are worth knowing:

- With an `ssh` table as well, the proxy carries the connection to the first SSH server (the first jump host, or the SSH host), and the proxy resolves that server's name. The database is still reached through the tunnel, its host resolved by the SSH server, so the proxy sees only SSH traffic. A `ProxyCommand` from `~/.ssh/config` for that first server cannot be combined with a proxy.
- S3, SQLite, DuckDB and libSQL connections cannot use a proxy. Neither can a Postgres unix socket or a MongoDB socket host, which cannot use `ssh` either. A DynamoDB `endpoint` over plain `http` can use a proxy only beside an `ssh` table, which carries it inside the tunnel.
- The proxy user and password reach the proxy in clear (SOCKS5 user/password, or HTTP Basic), so use a proxy you trust on a network you trust.
- A `mongodb+srv` uri's SRV and TXT records are still looked up on this machine; the hosts they name are resolved at the proxy. DynamoDB credentials (profiles, SSO, instance metadata) are resolved on this machine, directly.
- `HTTPS_PROXY`, `HTTP_PROXY` and `ALL_PROXY` are never used; only the `proxy` table routes a connection.
- The app connects through a proxy written in `dbento.toml`, using the proxy password from the keychain or the environment, and keeps the table on Edit, Duplicate and rename. The connection dialog's **Connect through a proxy** section edits the same table and stores the proxy password in the keychain; on the command line, store it with `dbento secret set --proxy-password`.

All the keys are in [the workspace format](crates/dbento-workspace/FORMAT.md#proxies).

### Secrets stay out of files

No password is ever written to `dbento.toml`. A server connection's secret is stored in the OS keychain (the Secret Service on Linux, Keychain on macOS, Credential Manager on Windows), and only the secret, never the whole connection URL. When the keychain has no entry, Dbento reads the environment variable `DBENTO_SECRET_<NAME>`, the connection name in upper case with `-` as `_` (so `app-prod` reads `DBENTO_SECRET_APP_PROD`). A connection can also name its own variable with `secret = { env = "DBENTO_SECRET_SHARED" }`, or say it needs none with `secret = "none"`. `{ env }` reads only variables named `DBENTO_SECRET_*`, so a shared `dbento.toml` cannot make Dbento send another variable, such as a cloud key or a token, to a server. Any other name fails when the connection connects, and the error names the variable to export instead.

If a plain field of `dbento.toml` looks like it holds a password anyway, such as a whole URL in `host`, Dbento shows `(withheld)` in its place in connection lists, errors, approvals and answers to an AI client. A block at the top of the explorer names the connection and the field, and `dbento` prints a warning. Take the password out of the file, and change it if the file was ever shared, since a git history keeps the old one. Dbento never changes the field for you.

An SSH tunnel's password and key passphrase are kept the same way. The connection dialog stores them on Save, `dbento secret set --ssh-password <connection>` and `--ssh-key-passphrase` store them from the command line, and without a keychain entry Dbento reads `DBENTO_SSH_PASSWORD_<NAME>` and `DBENTO_SSH_KEY_PASSPHRASE_<NAME>`. A proxy's password is kept the same way, tied to the proxy's type, user, host and port: `dbento secret set --proxy-password <connection>` stores it, and without a keychain entry Dbento reads `DBENTO_PROXY_PASSWORD_<NAME>`. The AI login's password, for a connection with `ai.user`, is kept the same way, tied to the connection's server and the AI login: `dbento secret set --ai-password <connection>` stores it, `dbento secret delete --ai-password` removes it, and without a keychain entry Dbento reads `DBENTO_AI_PASSWORD_<NAME>`. MCP never falls back to the main password for the AI login. SQL Server has no AI password: its AI sessions log in with the main password and then switch to `ai.user`. The passphrase of an encrypted `tls_key` is stored with `dbento secret set --tls-key <connection>`, removed with `dbento secret delete --tls-key`, and otherwise read from `DBENTO_KEY_PASSPHRASE_<NAME>`.

Each jump host has its own password and key passphrase in the keychain, tied to its resolved `user@host:port`, and each is sent only to that exact login. `dbento secret set --ssh-password --jump <N|alias|user@host:port> <connection>` stores a jump host's password, and `--ssh-key-passphrase --jump` stores its key passphrase. `dbento secret delete` with the same flags removes them, and a delete by `user@host:port` also works after the host has left the route. In the app, Edit connection, Jump hosts stores the same password and key passphrase for each jump host. Without a keychain entry, a jump host's password is read from `DBENTO_SSH_JUMP_PASSWORD_<HOP>`, the jump host's name upper-cased with every character other than letters and digits written `_` (`jump-1.example.com` reads `DBENTO_SSH_JUMP_PASSWORD_JUMP_1_EXAMPLE_COM`), and is pinned to the jump host login it first went to. A jump host's key passphrase is read from its keychain entry, then from `DBENTO_SSH_JUMP_KEY_PASSPHRASE_<HOP>` with the same naming (`DBENTO_SSH_JUMP_KEY_PASSPHRASE_JUMP_1_EXAMPLE_COM`), then falls back to the connection's key passphrase.

When `dbento.toml` changes while the app is open (a `git pull`, another editor) and a connection was renamed, the app moves its keychain password, key passphrase, SSH secrets, proxy password and AI login password to the new name. It does so without asking when only the name changed, asks first when the server and user stay the same but another setting changed, and never moves them when the server or user changed. A password kept in an environment variable such as `DBENTO_SECRET_<NAME>` cannot be moved, so the app names the variable to rename instead. A rename made while the app was closed, such as a pull before starting it, is caught the next time the app opens that workspace, as long as the app had opened it at least once before the change. If the keychain is locked at that moment, the app says which connection is waiting: unlock the keychain and choose **Try again**, or choose **Not now** to have it checked again the next time the workspace opens, or **Leave it there** to keep the password under the old name. The command line and the MCP server leave the move to the app: until the app has opened the workspace, `dbento` finds no password under the new name; store it with `dbento secret set`. Deleting a connection in the app removes its keychain password, key passphrase and AI login password.

A saved database password is tied to the server it was saved for: its host, port and user (for MongoDB its URI, for libSQL its URL, for DynamoDB and S3 its access key, region and endpoint) and the SSH server it goes through, or without an SSH tunnel the proxy. It is also tied to the connection's `tls` mode and, with a `tls_ca`, to that path and the file's contents, so a changed CA file asks for the password again. If `dbento.toml` points a connection somewhere else, for example after a teammate's change, Dbento does not send the saved password there and asks for it again. Passwords saved by an older Dbento are tied to their server the first time the new app opens the workspace, as long as the connection still points where it did. Otherwise the app asks you to enter the password in the connection's form, and on the command line `dbento secret pin <connection>` shows the server and, once you confirm it (or with `--yes`), sends the old password there from then on. After upgrading, a password saved by an older Dbento carries over on its own, except for a remote connection with `tls = "off"` or any connection with a `tls_ca`: those wait for `dbento secret pin` or the app's confirm.

A value read from `DBENTO_SECRET_*`, `DBENTO_AI_PASSWORD_*`, `DBENTO_SSH_PASSWORD_*`, `DBENTO_SSH_JUMP_PASSWORD_*` or `DBENTO_PROXY_PASSWORD_*` is tied to its server too, separately on each machine, and to its TLS settings like a saved password: a changed `tls_ca` file counts as a new server, and after upgrading, a remote `tls = "off"` or `tls_ca` connection waits for `dbento secret pin` or **Allow new target**. The first time Dbento sends it, it records where it went in `env_secret_targets` in its data folder; that file holds variable names and digests of the targets, never values or host names. From then on Dbento refuses to send the variable anywhere else, including to another connection that names the same variable, so a changed `dbento.toml` cannot redirect it. If you made the change, `dbento secret pin <connection>`, run with the variable set, shows the new server and, once you confirm it (or with `--yes`, which is required without a terminal), allows it as well. In the app, the connect error's **Allow new target** button lists each refused variable with its new server, never the value, and once you confirm, records the same trust as `dbento secret pin` and connects again; keeping the password in the keychain, entered in the connection's form, stays the other way out. Key passphrases (`DBENTO_SSH_KEY_PASSPHRASE_*`, `DBENTO_SSH_JUMP_KEY_PASSPHRASE_*` and `DBENTO_KEY_PASSPHRASE_*`) are not pinned, since they unlock a local key and are never sent. On a machine whose home folder is read-only, set `DBENTO_STATE_DIR` to a writable folder; otherwise the first use fails, because Dbento cannot record where the value went.

## Download

| System | Desktop app | Command line |
| --- | --- | --- |
| Linux x86_64 | [.deb](https://github.com/PhongGuy/dbento/releases/latest/download/dbento-app_amd64.deb) · [AppImage](https://github.com/PhongGuy/dbento/releases/latest/download/dbento-app_x86_64.AppImage) | [tar.gz](https://github.com/PhongGuy/dbento/releases/latest/download/dbento-x86_64-unknown-linux-gnu.tar.gz) |
| Linux arm64 | [.deb](https://github.com/PhongGuy/dbento/releases/latest/download/dbento-app_arm64.deb) · [AppImage](https://github.com/PhongGuy/dbento/releases/latest/download/dbento-app_aarch64.AppImage) | [tar.gz](https://github.com/PhongGuy/dbento/releases/latest/download/dbento-aarch64-unknown-linux-gnu.tar.gz) |
| macOS Apple silicon | [Dbento_aarch64.dmg](https://github.com/PhongGuy/dbento/releases/latest/download/Dbento_aarch64.dmg) | [tar.gz](https://github.com/PhongGuy/dbento/releases/latest/download/dbento-aarch64-apple-darwin.tar.gz) |
| macOS Intel | [Dbento_x86_64.dmg](https://github.com/PhongGuy/dbento/releases/latest/download/Dbento_x86_64.dmg) | [tar.gz](https://github.com/PhongGuy/dbento/releases/latest/download/dbento-x86_64-apple-darwin.tar.gz) |
| Windows x64 | [Installer (.exe)](https://github.com/PhongGuy/dbento/releases/latest/download/dbento-app_x64-setup.exe) | [zip](https://github.com/PhongGuy/dbento/releases/latest/download/dbento-x86_64-pc-windows-msvc.zip) |

The links point to the latest release; to build it yourself, see [Build from source](#build-from-source). The macOS and Windows packages have not yet been tested on those systems.

Releases are listed on the [releases page](https://github.com/PhongGuy/dbento/releases), with checksums. See [Install notes](#install-notes) for the first launch on macOS and Windows.

### Install notes

A release holds these files, where `<v>` is the version. Each one also has a copy without the version in its name, which is what the download links above point to.

| Platform | Desktop app | Command line |
| --- | --- | --- |
| Linux x86_64 | `dbento-app_<v>_amd64.deb`, `dbento-app_<v>_x86_64.AppImage` | `dbento-<v>-x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64 | `dbento-app_<v>_arm64.deb`, `dbento-app_<v>_aarch64.AppImage` | `dbento-<v>-aarch64-unknown-linux-gnu.tar.gz` |
| macOS Apple silicon | `Dbento_<v>_aarch64.dmg` | `dbento-<v>-aarch64-apple-darwin.tar.gz` |
| macOS Intel | `Dbento_<v>_x86_64.dmg` | `dbento-<v>-x86_64-apple-darwin.tar.gz` |
| Windows x64 | `dbento-app_<v>_x64-setup.exe` | `dbento-<v>-x86_64-pc-windows-msvc.zip` |

**Linux:** the `.deb` installs both `/usr/bin/dbento` and `/usr/bin/dbento-app`. The AppImage cannot put `dbento` on your `PATH`, so AppImage users also take the CLI archive for their architecture.

**macOS:** the app is ad-hoc signed and not notarized, so Gatekeeper blocks the first open. Move `Dbento.app` to `/Applications` before the first launch, then clear the quarantine flag:

```sh
xattr -dr com.apple.quarantine /Applications/Dbento.app
```

The app carries the `dbento` command. "Install dbento shell command" in the command palette (Cmd+P) links it to `~/.local/bin/dbento` and shows the line to add to your shell's startup file if that folder is not on your `PATH`. It replaces only a link the app made, so a `dbento` from `make install` or anywhere else is left alone. "Remove dbento shell command" takes the link away. Updates to the app update the command too.

**Windows:** the installer and `dbento.exe` are not code-signed, so SmartScreen warns about an unknown publisher; choose "More info", then "Run anyway". The installer offers to add its folder to your user `PATH` so `dbento` works in new terminals; pass `/ADDTOPATH` to say yes in a scripted (`/S`) install. Uninstalling removes only the entry it added. The Windows build includes Postgres, SQLite, MySQL and MariaDB, and SQL Server; DuckDB, libSQL, MongoDB, SurrealDB, Redis, DynamoDB and S3 are Linux and macOS only for now.

**Checksums:** every package and archive carries `THIRD-PARTY-NOTICES.html`, the licenses of the crates it is built from. One `SHA256SUMS` file covers every package and archive in the table, the unversioned copies included; check your downloads with:

```sh
sha256sum -c --ignore-missing SHA256SUMS
```

Every file, `SHA256SUMS` included, also carries a build attestation, which `gh attestation verify <file> --repo PhongGuy/dbento` checks.

The release also holds files that only the updater downloads. It checks them against a signed manifest; apart from `notes.json` they are not in `SHA256SUMS`. All of them carry the build attestation.

## Build from source

You need Rust 1.101 or newer, a C and C++ compiler and libclang, and on Linux the system libraries listed in [CONTRIBUTING.md](CONTRIBUTING.md#requirements). From a checkout, `make` builds `dbento` and `dbento-app` and puts them in `~/.local/bin`, and on Linux adds a desktop entry and the icon under `~/.local/share`. If `~/.local/bin` is not on your `PATH`, it prints the line to add to your shell's startup file. A copy that an older `make` left in `~/.cargo/bin` is moved over once. It never overwrites a symlink, and `make uninstall` removes only the files `make` put there. On Windows, or without `make`:

    cargo install --locked --path crates/dbento-cli
    cargo install --locked --path crates/dbento-app

The install options, the Cargo features and the demo workspace are in [CONTRIBUTING.md](CONTRIBUTING.md#build-from-source).

## Quick start

### Try the demo

From a checkout, `make demo` opens the app on a small SQLite shop with saved queries to try, with no database server or keychain needed. [CONTRIBUTING.md](CONTRIBUTING.md#try-the-demo) says what it holds.

### Your own workspace

Create a workspace in a new folder:

```sh
mkdir my-databases && cd my-databases
dbento init
```

This writes `dbento.toml` and an empty `queries/` folder. Add a connection to `dbento.toml`, such as `app-dev` from the example [above](#a-workspace-is-a-folder), then store its password in the keychain. `dbento secret set` prompts for it, or reads the first line of stdin, and never takes it from the command line:

```sh
dbento secret set app-dev
dbento connections
```

Run SQL on a connection, or run a saved query file. A file under `queries/app-dev/` runs on `app-dev`; pass `--conn` for a file anywhere else:

```sh
dbento query app-dev "select * from users order by created_at desc"
dbento run queries/app-dev/recent-orders.sql
dbento run report.sql --conn app-dev --format csv > report.csv
dbento run report.sql --conn app-dev -o report.xlsx
```

To open the file in the desktop app instead of running it, pass just the path: `dbento queries/app-dev/recent-orders.sql` (see [The desktop app](#the-desktop-app)).

On a MongoDB, SurrealDB, Redis, DynamoDB or S3 connection, `dbento query` takes that engine's language instead of SQL (`dbento query assets "ls s3://app-assets/images/"`), and `dbento run` refuses a file whose extension belongs to another language.

Both commands take `--format table|json|csv|jsonl|markdown|sql|xlsx`, `--max-rows N`, `--read-only`, `--timeout 30s`, `--param NAME=VALUE` and `--param-null NAME` (see Parameters below), and `--yes` to run an `UPDATE` or `DELETE` without `WHERE`, a `MERGE` that nothing limits, a `DROP`, a `TRUNCATE`, or a write on a connection that confirms writes, without asking. A table shows the first 1,000 rows of each result unless `--max-rows` says otherwise; the other formats write every row. If a write may have been saved when the connection is lost, or when it is stopped, times out or fails, the error says so, and in JSON it carries `"write_unconfirmed": true`. A lost connection counts on DynamoDB too, where a lost connection does not end the session unless it was the SSH tunnel that closed. `--format sql` writes one `INSERT` per row into `--table [SCHEMA.]NAME`, or into the one table a single `SELECT` reads; SQL Server always needs `--table SCHEMA.NAME`. `--output <file>` (`-o`) writes the output to a file instead of stdout, and only once the run succeeds: after a failed statement, a refusal or Ctrl-C nothing is written, so any file already there stays as it was. An existing file is replaced only with `--force`, and a database file never is; through a symbolic link, the file it leads to is replaced. The extension picks the format (`.csv`, `.json`, `.jsonl`, `.md`, `.sql` or `.xlsx`) unless `--format` is given; any other extension needs `--format`, and a `--format` the extension contradicts is refused. `--format xlsx` needs one statement and `--output` or stdout redirected to a file; pick it over `csv` for spreadsheets, since its cells are never run as formulas. `dbento download <conn> s3://bucket/key -o <file>` saves one S3 object; it refuses to replace an existing file without `--force`, a database file even with it, and an object larger than `--max-size` (1GiB by default).

`dbento import-data <conn> <table> <file>` imports a CSV, JSON or JSON Lines file into `[SCHEMA.]NAME` the way the app's Import data... does, in one transaction, then asks whether to commit; `--yes` commits without asking and is required without a terminal. The extension picks the format unless `--format csv|json|jsonl` is given, and file columns fill the table's columns by name, or in order with `--by-position`. CSV takes `--no-header`, `--delimiter`, `--quote` and `--null empty|never|text:<marker>`, JSON takes `--missing-keys null` and `--extra-keys ignore`, and both take `--encoding`. It exits 0 once committed, 1 on an error, 2 when rolled back or refused, and 130 on Ctrl-C during the import (1 on Windows); a Ctrl-C at the prompt rolls back and exits 2.

Every command finds the nearest `dbento.toml` above the working directory, or takes `--workspace <dir>`.

**Parameters.** On Postgres and SQLite, a statement can use placeholders (`:name` and `$1` on Postgres; `:name`, `@name`, `$name`, `?` and `?1` on SQLite) and take their values from `--param NAME=VALUE` or `--param-null NAME`, each repeatable:

```sh
dbento query app-dev "select * from orders where customer_id = :id" --param id=42
```

Values are sent to the database as bound parameters, never spliced into the SQL, and nothing is ever bound NULL unless you ask with `--param-null`. NAME is the placeholder as written (`:id`, `$1`), a bare name for a `:name`, or a bare number for a numbered placeholder (`$1`, `?` or `?1`). `$1` and `?1` mean parameter 1 in every statement of the run. A missing, unknown or repeated value, or numbering with a gap, is refused before anything connects (exit 3). Values show up in `ps` and in your shell history, so do not pass secrets this way. Inside `ARRAY[...]`, a `:name` is found only right after the `[` or a `,`: write `ARRAY[:a]`, not `ARRAY[lower(:a)]`. Two more forms are not placeholders and are left to the database as written, where they fail as a syntax error: on Postgres, a `:name` glued to the word or number before it, such as `THEN:a` (write `THEN :a`), which also means no prompt for any other placeholder in that statement; on SQLite, a quoted name such as `:"x"` (write `:x`).

In the app, Run on a Postgres or SQLite statement with placeholders first asks you for a value for each one, with a NULL checkbox beside it. Dbento remembers the values per saved file (or per unsaved tab) until you quit, so the next run fills them in; they are never written to disk or to the query history. One exception on both the CLI and the app: a database error message can repeat a value you typed, for example one that is not a valid number, and the app keeps that message in the query history like any other error.

### Shell completions

`dbento completions <shell>` prints a completion script for bash, zsh, fish, PowerShell or Elvish, covering every subcommand and flag. Save it where your shell looks:

```sh
dbento completions bash > ~/.local/share/bash-completion/completions/dbento
dbento completions zsh > ~/.zfunc/_dbento   # with ~/.zfunc on your fpath
dbento completions fish > ~/.config/fish/completions/dbento.fish
dbento completions elvish >> ~/.config/elvish/rc.elv
dbento completions powershell >> $PROFILE
```

Run it again after an update, since the script lists the commands of the version that wrote it.

### The desktop app

Open the app on a workspace by passing its folder:

```sh
dbento-app ~/my-databases
```

The workspace name in the title bar opens a menu of recent workspaces, Open workspace and Close workspace (Ctrl+K Ctrl+O and Ctrl+K F), so you can switch without restarting the app.

You can run Dbento more than once on the same workspace. A tab that is open in one window is not opened in the next one, which says how many it left out. A setting you change in one window shows in the other when you switch to it.

You can also open a single SQLite or DuckDB file without a workspace:

```sh
dbento-app ~/Downloads/chinook.sqlite
```

Dbento tells SQLite from DuckDB by the file's header, not its extension. An empty file opens as a new SQLite database only when its name ends in `.sqlite`, `.sqlite3` or `.db`. The file opens read-only, enforced by the database engine, and the status bar says **Read-only**. Click **Unlock** there to write to it. The unlock is remembered in the app's recent files list, which the welcome view shows next to **Open file…**. Remove a file from that list to forget its unlock. Unsaved SQL is kept and comes back when you open the file again. Dbento writes nothing of its own next to the file; tabs and drafts live in the app's state folder. A file opened this way has no `dbento.toml`, so the AI client (`dbento mcp`) never sees it, and its connection cannot be edited. **Save** (Ctrl+S) on a tab not yet saved asks for a `.sql` file to save its query to, and refuses the open database, its `-wal`, `-shm` or `-journal` files, another database and a read-only file. **Add to workspace** next to the badge writes the connection into a workspace you pick, by a path relative to the workspace when the file is inside it and an absolute path otherwise, read-only unless you unlocked it.

A `.sql` script opens the same way, with `dbento-app script.sql` or **Open file…**. Dbento shows its first lines and asks which connection to open it on: the SQL connections of your recent workspaces, your recent database files, or a database file you choose. The script never runs on open. Its tab is bound to the script, so **Save** writes back to that file.

From the command line, `dbento <path>` opens a workspace folder, a database file or a `.sql` script in the app, the same as `dbento-app <path>`:

```sh
dbento ~/my-databases
dbento open run        # a file named like a dbento command
dbento open -- -x.sql  # a path that starts with a hyphen
```

It takes one path and returns at once, leaving the app running. A subcommand of the same name wins, so a file called `run` opens with `dbento open run` or `dbento ./run`. Dbento looks for the app beside the `dbento` command, then on your `PATH`.

Double-clicking a SQLite (`.sqlite`, `.sqlite3`, `.db`, `.db3`), DuckDB (`.duckdb`) or `.sql` file in Finder, Explorer or a Linux file manager opens it this way. A folder handed to the app the same way, such as one dropped on its Dock icon, opens as a workspace. Dbento registers as one of the apps that can open these files and never takes over `.db` or `.sql` from another app. On Windows, `.duckdb` is not registered, since the Windows build has no DuckDB. On Linux the `.deb` registers all of them and `make install` registers SQLite files and `.sql` scripts; the AppImage carries the same entry, but the association takes effect only once an AppImage integrator installs it.

### Connect an AI client

Register `dbento mcp` as a stdio MCP server in your AI client. Most clients take a JSON entry like this one:

```json
{
  "mcpServers": {
    "dbento": {
      "command": "dbento",
      "args": ["--workspace", "/home/you/my-databases", "mcp"]
    }
  }
}
```

`--connection <name>` (repeatable) exposes only the connections you name, `--timeout <secs>` sets the statement timeout for every call (30 by default), and `--approval-wait <secs>` sets how long `execute` waits for your answer (40 by default, 0 answers at once, at most 600). Keep the desktop app open on the same workspace to approve or deny the writes the AI asks for.

To let Claude Code read exports without asking each time, add `Read(~/.cache/dbento/mcp-exports/**)` (on macOS `Read(~/Library/Caches/dbento/mcp-exports/**)`, on Windows `Read(~/AppData/Local/dbento/mcp-exports/**)`) to `permissions.allow` in `~/.claude/settings.json`. The rule also covers Grep and Glob.

## Contributing

Issues and pull requests from anyone are welcome, first ones included, and I'll help get a pull request over the line. What I check before merging is in [Sending a change](CONTRIBUTING.md#sending-a-change). Building from source, the layout, the tests and checks, CI, the conventions for issues and pull requests, and the gpui-pilot QA setup are in [CONTRIBUTING.md](CONTRIBUTING.md).

## License

Dbento is dual-licensed under either of

- the MIT license ([LICENSE-MIT](LICENSE-MIT)), or
- the Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)),

at your option. The bundled fonts and icons keep their own licenses, in [licenses/](licenses/).
