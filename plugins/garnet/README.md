# Garnet (Redis-compatible)

[Garnet](https://github.com/microsoft/garnet) is Microsoft's open-source (MIT) cache that speaks the
Redis protocol (RESP). Redis itself has no official Windows build, so this is the default
Redis-compatible service on Windows.

- Listens on `127.0.0.1:6379`. Use any Redis client, `phpredis` or Predis.
- With "Keep data across restarts" on, writes an append-only log under the service's state
  folder and recovers it on start.
- Set Authentication to `Password` and fill in the password to require `AUTH`. Set the
  password before switching; an empty one is not a real password.

Needs Garnet 2.x (the config uses its `LogMemorySize` key; 1.x called it `MemorySize`).
Not every Redis command is supported; see Garnet's API compatibility list.
