# minidav

A very small CalDAV and CardDAV server for OpenWrt: calendars, tasks and
contacts for phones and computers. One C file, no libraries besides libc.

`dist/` holds a package for `mips_24kc` (big-endian), built with the OpenWrt
snapshot SDK. It needs an OpenWrt that uses `apk`.

## Install

On the computer (`-O` is needed because OpenWrt has no SFTP server):

    scp -O dist/minidav-0.1.0-r1.apk root@192.168.1.1:/tmp/

On the router:

    apk add --allow-untrusted /tmp/minidav-0.1.0-r1.apk
    minidav passwd /etc/minidav/users alice
    service minidav restart
    logread -e minidav

`--allow-untrusted` is needed because the package is not signed.

## Connect

Server `http://192.168.1.1:5232/`, with the user name and password from above.
The first login creates a calendar and an address book.

There is no HTTPS. Use it on the LAN or through a VPN such as WireGuard, and do
not open the port to the internet. For HTTPS, put a TLS proxy in front and set
`list listen '127.0.0.1:5232'`.

## Settings

`/etc/config/minidav`, then `service minidav restart`.

| Option | Default | |
|---|---|---|
| `enabled` | `1` | |
| `data` | `/srv/minidav` | A new directory is created with the right owner. An existing one must belong to `minidav`. |
| `port` | `5232` | Used with the router's LAN address |
| `listen` | | List of `ADDRESS:PORT`, replaces the LAN address and `port` |
| `verbose` | `0` | Logs every request |

## Backup

Copy `/srv/minidav` and `/etc/minidav`. Both survive `sysupgrade`, but not
`sysupgrade -n`. If you change `data`, add the new path to
`/etc/sysupgrade.conf`.

To restore, stop the service first, and delete the `.log` file in each
collection afterwards, so that all devices compare everything again. Do the same
after changing files by hand.

## Limits

- Recurring events are not expanded. A date search returns every series that
  might fall in the range, so an app may receive some extra events.
- No invitations, sharing between users, free/busy, MOVE/COPY or WebDAV files.
- One item can be at most 4 MB, one reply 24 MB.
- After 5 wrong passwords an address must wait a minute.

## Build and test

    make -C src
    tests/test.py src/minidav

For a package, copy `package/` with `cp -rL` to `package/minidav` in an OpenWrt
SDK or source tree and run `make package/minidav/compile`.
`tests/fuzz.c` fuzzes the parsers.
