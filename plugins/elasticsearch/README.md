# Elasticsearch

Runs Elasticsearch as one node for local development.

- HTTP API on <http://127.0.0.1:9200>, security turned off (no password, no TLS), machine
  learning off, disk watermarks off so a full laptop disk does not block writes.
- Data in the service's state folder, logs in the Javal Env logs folder.
- Heap size is a setting (default 1 GB).
- Actions install, list and remove Elastic's official plugins. Install and remove only run
  while Elasticsearch is stopped (Windows keeps the running plugin files locked). Plugins
  live in the Elasticsearch version folder, so install them again after a version update.

Elasticsearch is started through `elasticsearch.bat`, and `cmd.exe` cannot be given the
characters `( ) & ! % ^` safely. If your Windows user folder contains one of them (for
example `C:\Users\Ann (Work)`), Javal Env refuses to start Elasticsearch: set
`JAVAL_ENV_HOME` to a folder without them.

Elastic ships Windows as a zip with `bin\elasticsearch.bat` and a bundled JDK; the plugin runs
that script. Elasticsearch is licensed by Elastic (AGPLv3, SSPL or Elastic License); this
plugin only starts it.
