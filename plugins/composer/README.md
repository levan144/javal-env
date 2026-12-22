# Composer

Adds the command `composer`. It needs an installed PHP and runs nothing in the background.

```sh
jve plugin install ge.javal.env.composer
jve install composer
composer --version
```

- It runs with the PHP version of the current folder, and with the limits and extensions
  you chose for that version (`jve php 8.4`).
- To update Composer use `jve install composer` rather than `composer self-update`.
