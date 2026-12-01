-- Synthetic Beekeeper Studio app.db with SSH tunnels and bastions (2026 schema). Every value is fake.
CREATE TABLE connection_folder (
  id integer PRIMARY KEY AUTOINCREMENT NOT NULL, name varchar(255) NOT NULL, description text,
  expanded boolean NOT NULL DEFAULT 1, parentId integer REFERENCES connection_folder (id) ON DELETE SET NULL,
  createdAt datetime NOT NULL DEFAULT (datetime('now')), updatedAt datetime NOT NULL DEFAULT (datetime('now')),
  version integer NOT NULL DEFAULT 1);
CREATE TABLE saved_connection (
  id integer PRIMARY KEY AUTOINCREMENT NOT NULL,
  createdAt datetime NOT NULL DEFAULT (datetime('now')), updatedAt datetime NOT NULL DEFAULT (datetime('now')),
  version integer NOT NULL DEFAULT 1, connectionType varchar NOT NULL,
  host varchar, port integer, username varchar, defaultDatabase varchar, path varchar, url varchar,
  uniqueHash varchar(500) NOT NULL DEFAULT 'DEPRECATED', name varchar NOT NULL, password varchar,
  rememberPassword boolean NOT NULL DEFAULT 1, sshEnabled boolean NOT NULL DEFAULT 0,
  sshHost varchar, sshPort integer, sshUsername varchar, sshMode varchar(8) NOT NULL DEFAULT 'keyfile',
  sshPassword varchar, sshKeyfile varchar, sshKeyfilePassword varchar, ssl boolean NOT NULL DEFAULT 0,
  labelColor varchar(255) DEFAULT 'default', sslCaFile varchar, sslCertFile varchar, sslKeyFile varchar,
  sslRejectUnauthorized boolean NOT NULL DEFAULT 1, workspaceId integer NOT NULL DEFAULT -1,
  socketPathEnabled boolean NOT NULL DEFAULT 0, socketPath varchar(255), options text NOT NULL DEFAULT '{}',
  readOnlyMode boolean NOT NULL DEFAULT 0, azureAuthOptions text NOT NULL DEFAULT '{}', authId integer,
  iamAuthOptions text NOT NULL DEFAULT '{}',
  connectionFolderId integer REFERENCES connection_folder (id) ON DELETE SET NULL,
  position float NOT NULL DEFAULT 0, sshBastionHost varchar(255), sshBastionHostPort integer,
  sshBastionMode varchar(8) NOT NULL DEFAULT 'agent', sshBastionUsername varchar, sshBastionKeyfile varchar,
  sshBastionPassword varchar, sshBastionKeyfilePassword varchar);
INSERT INTO saved_connection (id, name, connectionType, host, username, defaultDatabase, sshEnabled, sshHost, sshPort, sshUsername, sshMode, sshKeyfile, sshKeyfilePassword) VALUES
  (1, 'Key tunnel', 'postgresql', '10.0.0.5', 'app', 'app', 1, 'gate.example', 2222, 'ops', 'keyfile', '/nonexistent/dbento-fixture/id_ed25519', '5a1d68c5dee2e41615078334647bb9f3964447d5cd60aa0cb78b9364f870da6f31313131313131313131313131313131tiIEzX0FdvNCGLToLOjcJQ==');
INSERT INTO saved_connection (id, name, connectionType, host, username, defaultDatabase, sshEnabled, sshHost, sshUsername, sshMode, sshPassword, sshBastionHost, sshBastionHostPort, sshBastionUsername, sshBastionMode, sshBastionPassword) VALUES
  (2, 'Bastioned', 'postgresql', '10.0.0.5', 'app', 'app', 1, 'gate.example', 'ops', 'userpass', 'df750ec08c64889a83cb168706d9211a031f241a84a4628dad40802be78737d633333333333333333333333333333333Rkjq8rNCaqqwpIDZSicZ8A==', 'bastion.example', 2200, 'edge', 'userpass', '9914d38861baa00c2a3a75d316b4c8a3462e7ec405d0008925212b31d38136e632323232323232323232323232323232caAYRIj9J97BCLTbvgSrmaCGcVdO4tatGaW7H5ZVpUU=');
INSERT INTO saved_connection (id, name, connectionType, host, username, defaultDatabase, sshEnabled, sshHost, sshUsername, sshMode, sshBastionHost, sshBastionMode, sshBastionKeyfile, sshBastionKeyfilePassword) VALUES
  (3, 'Bastion key', 'postgresql', '10.0.0.5', 'app', 'app', 1, 'gate.example', 'ops', 'agent', 'b2.example', 'keyfile', '/nonexistent/b', '84bf6962656da0bb27534452aa507e6099f96ff252bca6cdaa2087abde70169435353535353535353535353535353535lHvsyW4B/GVubFThKqd+KuGEz4GKXKhueAiKVKgRnUg=');
