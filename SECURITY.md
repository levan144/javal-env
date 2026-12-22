# Security

## Reporting a problem

Please report security problems privately, not in a public issue: open the repository's
**Security** tab and choose **Report a vulnerability**
(<https://github.com/levan144/javal-env/security/advisories/new>).

Say which version you used, what you did and what happened. Leave out passwords and other
private data. If the button is not there, open an issue that only asks for a private
contact, without any details.

## What counts

Javal Env runs on your own PC and trusts the user who runs it. Problems worth a private
report are, for example:

- another Windows user, a web page or another computer reaching the local API;
- another computer reaching a service, or anyone reaching a database without its password;
- a download that is installed without a valid signature or checksum;
- the hosts helper writing anything other than `.test` and `.localhost` names for this PC;
- plugin code leaving its sandbox.

Three things are by design:

- Programs that run as the same user can use the local API.
- Services listen on 127.0.0.1, which every user of the PC can reach. Some development
  services, such as Elasticsearch, have no sign-in.
- A plugin's own service is a normal program with your rights. Install plugins only from
  sources you trust.

## Supported versions

Only the latest version gets fixes.
