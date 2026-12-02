-- Synthetic Beekeeper Studio app.db from before bastion auth, with one tunnel. Every value is fake.
CREATE TABLE saved_connection (
  id integer PRIMARY KEY AUTOINCREMENT NOT NULL,
  createdAt datetime NOT NULL DEFAULT (datetime('now')), updatedAt datetime NOT NULL DEFAULT (datetime('now')),
  version integer NOT NULL DEFAULT 1, connectionType varchar NOT NULL,
  host varchar, port integer, username varchar, defaultDatabase varchar, path varchar, uri varchar,
  uniqueHash varchar(500) NOT NULL DEFAULT 'DEPRECATED', name varchar NOT NULL, password varchar,
  rememberPassword boolean NOT NULL DEFAULT 1, sshEnabled boolean NOT NULL DEFAULT 0,
  sshHost varchar, sshPort integer, sshUsername varchar, sshMode varchar(8) NOT NULL DEFAULT 'keyfile',
  sshPassword varchar, sshKeyfilePassword varchar, ssl boolean NOT NULL DEFAULT 0,
  labelColor varchar(255) DEFAULT 'default', domain varchar(255),
  sslCaFile varchar, sslCertFile varchar, sslKeyFile varchar, sslRejectUnauthorized boolean NOT NULL DEFAULT 1,
  sshBastionHost varchar(255));
INSERT INTO saved_connection (id, name, connectionType, host, username, defaultDatabase, sshEnabled, sshHost, sshUsername, sshMode, sshPassword, sshBastionHost) VALUES
  (1, 'Old tunnel', 'postgresql', '10.0.0.5', 'app', 'app', 1, 'gate.example', 'ops', 'userpass', 'bfa6cee3d972f18519cc73ead1a710184af066ba289d2a0c446410092ec1500a34343434343434343434343434343434IkKnDwKWFcf1nRwZiZwECDs6MQV5z3bGQe/ktxGdss4=', 'bastion.example');
