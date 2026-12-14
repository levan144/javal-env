# Mailpit

Catches outgoing mail from local apps and shows it in a web inbox.

- SMTP: `127.0.0.1:1025` (any user name and password is accepted, no TLS).
- Inbox: <http://127.0.0.1:8025>.
- Mail is kept in the service's state folder (`mailpit.db`).

PHP: set `sendmail_path` or your framework's mailer to SMTP host `127.0.0.1`, port 1025.

Upstream: <https://github.com/axllent/mailpit> (MIT). Binaries come from upstream releases.
