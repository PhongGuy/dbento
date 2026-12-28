valkey-9.0.7-command.resp3 and valkey-9.0.7-command-docs.resp3 are the raw RESP3 replies to
COMMAND and COMMAND DOCS from docker.io/valkey/valkey:9.0.7-alpine, captured 2026-11-06.
Valkey is BSD-3-Clause, Copyright (c) Valkey contributors; the replies are its command metadata.
They are kept byte for byte, CRLFs included (see .gitattributes).
sha256:
aa6bfbacee10204b8ce2334847c5784222bceca23b4ab7f126a9a76db92d58e9  valkey-9.0.7-command.resp3
c4811a459d7675b3cf3cee7508f8d57327084ff78e69f31f32e80078c0f2641b  valkey-9.0.7-command-docs.resp3

refusals.txt is Dbento's own: command lines that a server must refuse. redis_fate.rs runs them, and a
unit test keeps their commands equal to the driver's list.
