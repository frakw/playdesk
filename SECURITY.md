# Security

**Report a problem privately** through [GitHub Security Advisories](https://github.com/frakw/playdesk/security/advisories/new), not in a public issue.

## playdesk

- The host opens no network port. It listens on a local socket or named pipe of your user account.
- Clients must present a random token from a file that only your account can read.
- Remote control goes through your own SSH, with its logins and permissions.
- Anything an agent can do with playdesk happens with your rights. Connect it only to agents you trust.
- Text and package names for Android are quoted or checked, so they cannot run commands on the device.

## playdesk-hub

- It listens on `127.0.0.1` unless you change `bind`. **Do not put it on the internet**: use a private network, a VPN, or an HTTPS proxy with its own login. Its own traffic is plain HTTP.
- Every request needs the token from `data/token.txt`, or a login session made with it. Logging out ends the session at once.
- Whoever has the token can start builds and read their results. They cannot send commands: machines run only the targets on their list, with scripts from your repository.
- Requests from other websites are refused. Web previews run on a separate port with their own short-lived login, so a previewed app cannot reach the hub.
- File names and build numbers are checked, so a request cannot leave the data directory.

## playdesk-probe

- On the desktop it listens on a local socket. Any program of the same user can query it, so leave it out of release builds.
- Log sending is off until your app turns it on. An app that sends logs contains the hub's token: use it for test builds only.
