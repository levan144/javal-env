# Mailpit

Catches outgoing mail from local apps and shows it in a web inbox.

- SMTP: `127.0.0.1:1025` (any user name and password is accepted, no TLS).
- Inbox: <https://mailpit.test/> through the front proxy, or <http://127.0.0.1:8025>.
- Mail is kept in the service's state folder (`mailpit.db`).

PHP on Windows: set `SMTP = 127.0.0.1` and `smtp_port = 1025` in `custom.ini`, or point your
framework's SMTP mailer (Laravel `MAIL_HOST`/`MAIL_PORT`, WordPress SMTP plugin) at
`127.0.0.1:1025`.

Upstream: <https://github.com/axllent/mailpit> (MIT). Binaries come from upstream releases.
